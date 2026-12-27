//! Application of a runtime's per-launch input to a session launch.
//!
//! All three launch paths (create, resume, fork) compose the environment and
//! the root-position arguments here, so the contribution of the runtime's
//! [`LaunchContributor`](crate::integration::launch_input::LaunchContributor)
//! reaches every relaunch and is never part of the frozen resume snapshot.

// Rust guideline compliant 2026-10-27

use std::path::{Path, PathBuf};
use std::sync::Arc;

use protocol::{ErrorClass, ProtocolError, RuntimeRef, SessionId};
use tracing::warn;

use super::{validate_session_name, SessionRegistry};
use crate::agent::host::RuntimeDefinition;
use crate::agent::LaunchEnv;
use crate::checkout_trust::{CheckoutFacts, Outcome};
use crate::integration::launch_input::{
    place, LaunchInput, LaunchInputContext, LaunchKind, LAUNCH_INPUT_UNAVAILABLE_CODE,
};
use crate::project::ProjectManager;
use crate::runtime::environment::effective_variable;
use crate::store::ResumeBinding;
use crate::worktree::{
    git_config_count, git_hooks_env_conflict, git_hooks_off_pairs, list_config_hooks,
};
use pohunek_worker_protocol::BaseEnv;

/// What a launch of one session runs: its kind, the arguments it would
/// otherwise run with and the session name it uses.
#[derive(Debug, Clone, Copy)]
pub(super) struct LaunchSubject<'a> {
    /// Create or resume.
    pub(super) kind: LaunchKind,
    /// The arguments the launch would otherwise run with; they are only read.
    pub(super) frozen_args: &'a [String],
    /// The session name this launch uses, if any.
    pub(super) name: Option<&'a str>,
    /// The runtime's trusted-checkout arguments when this launch's checkout
    /// passed the trust predicate, else empty; see
    /// [`SessionRegistry::trusted_checkout_args`].
    pub(super) trusted_args: &'a [String],
    /// The operation's search path snapshot, whose manager `PATH` the base
    /// environment follows.
    pub(super) search_path: &'a crate::runtime::SearchPath,
}

/// The environment and root-position arguments of one launch.
#[derive(Debug)]
pub(super) struct LaunchInputs {
    /// The full launch environment, contribution included.
    pub(super) env: LaunchEnv,
    /// Arguments that follow the frozen arguments and precede the native
    /// session arguments: the contributor's, then the runtime's `[placement]`
    /// and `[naming]` arguments; empty for a runtime with none of them.
    pub(super) root_args: Vec<String>,
    /// Absolute path of the file the session worker writes before it starts
    /// the agent, when the contribution names one.
    pub(super) worker_file: Option<PathBuf>,
}

impl SessionRegistry {
    /// Replaces the GitHub URL the trusted-checkout predicate fetches a
    /// repository's remote `HEAD` from, for an embedder or a test with no route
    /// to GitHub; the replacement is a local path. The resolver gets the
    /// lower-cased `owner/repo`; `None` is a failed lookup, which trusts nothing.
    pub fn set_checkout_remote_source<F>(&self, resolver: F)
    where
        F: Fn(&str) -> Option<String> + Send + Sync + 'static,
    {
        if let Ok(mut slot) = self.inner.checkout_remote_source.lock() {
            *slot = Some(crate::checkout_trust::RemoteSourceResolver::new(resolver));
        }
    }

    /// Runs `observe` at each step of the trusted-checkout predicate's read of
    /// the declared paths (right before a path is opened, and before a file's
    /// bytes are read) with the absolute path concerned, and once with the
    /// launch directory after the evaluation recorded its answer, for an
    /// embedder or a test that must act at an exact point of the evaluation.
    pub fn set_checkout_read_observer<F>(&self, observe: F)
    where
        F: Fn(crate::checkout_trust::CheckoutReadStep, &Path) + Send + Sync + 'static,
    {
        if let Ok(mut slot) = self.inner.checkout_read_observer.lock() {
            *slot = Some(crate::checkout_trust::ReadObserver::new(observe));
        }
    }

    /// The runtime's `trusted_checkout_args` for a relaunch of `binding`: the
    /// arguments when the relaunch directory is the directory the session was
    /// created in and that checkout is trusted, else empty.
    ///
    /// The predicate runs on the create-time directory and project of
    /// `binding`, never on the current ones, which terminal output and the
    /// focus process can move. A binding without them, or one relaunched in
    /// another directory, gets no arguments and one `checkout_trust.failed`
    /// warning; a runtime without trusted arguments and a host that trusts no
    /// repository stay silent.
    pub(super) async fn trusted_relaunch_args(
        &self,
        definition: &RuntimeDefinition,
        binding: &ResumeBinding,
        search_path: &crate::runtime::SearchPath,
    ) -> Vec<String> {
        if definition.checkout_trust().is_none()
            || self.inner.config.trusted_repositories.is_empty()
        {
            return Vec::new();
        }
        let reason = match &binding.launch_checkout {
            None => "the session has no recorded launch checkout",
            Some(launch) if launch.cwd.as_os_str() != binding.cwd.as_os_str() => {
                "the relaunch directory is not the launch directory"
            }
            Some(launch) => {
                return self
                    .trusted_checkout_args(
                        definition,
                        &launch.cwd,
                        launch.project_id.as_deref(),
                        search_path,
                    )
                    .await;
            }
        };
        warn!(
            event = "checkout_trust.failed",
            checkout = %binding.cwd.display(),
            reason,
            "the checkout trust predicate could not be evaluated; the checkout is not trusted"
        );
        Vec::new()
    }

    /// Whether an abandoned evaluation of `checkout` is still blocked, which
    /// refuses a new one; an unreadable record counts as stalled. Logs the
    /// refusal.
    fn checkout_is_stalled(&self, checkout: &Path) -> bool {
        let stalled = self
            .inner
            .stalled_checkouts
            .lock()
            .map_or(true, |stalled| stalled.contains(checkout));
        if stalled {
            warn!(
                event = "checkout_trust.failed",
                checkout = %checkout.display(),
                reason = "an earlier evaluation of this checkout is still stalled",
                "the checkout trust predicate could not be evaluated; the checkout is not trusted"
            );
        }
        stalled
    }

    /// The runtime's `trusted_checkout_args` when the checkout at `cwd` is
    /// trusted, else empty.
    ///
    /// A runtime that declares none, a host that trusts no repository and
    /// every error or ambiguity give no arguments. The predicate fetches the
    /// remote `HEAD` into a private repository and reads the declared paths
    /// on disk, so it runs off the async threads. `project_id` names the
    /// project record whose stored origin must be a trusted repository.
    pub(super) async fn trusted_checkout_args(
        &self,
        definition: &RuntimeDefinition,
        cwd: &Path,
        project_id: Option<&str>,
        search_path: &crate::runtime::SearchPath,
    ) -> Vec<String> {
        let Some(trust) = definition.checkout_trust() else {
            return Vec::new();
        };
        let repositories = self.inner.config.trusted_repositories.clone();
        let (Some(projects), Some(project_id)) = (self.inner.projects.clone(), project_id) else {
            return Vec::new();
        };
        if repositories.is_empty() {
            return Vec::new();
        }
        let Some(scratch_root) = self
            .inner
            .config
            .worker_state_root
            .as_deref()
            .map(|root| root.join(CHECKOUT_TRUST_SCRATCH_DIR))
        else {
            return Vec::new();
        };
        let remote_source = self
            .inner
            .checkout_remote_source
            .lock()
            .ok()
            .and_then(|resolver| resolver.clone());
        let read_observer = self
            .inner
            .checkout_read_observer
            .lock()
            .ok()
            .and_then(|observer| observer.clone());
        let checkout = cwd.to_path_buf();
        if self.checkout_is_stalled(&checkout) {
            return Vec::new();
        }
        let (cwd, project_id, paths, search_path) = (
            checkout.clone(),
            project_id.to_owned(),
            trust.paths().to_vec(),
            search_path.clone(),
        );
        let run = Arc::new(EvaluationRun::default());
        let (task_run, stalled) = (Arc::clone(&run), Arc::clone(&self.inner.stalled_checkouts));
        let task_checkout = checkout.clone();
        let evaluation = tokio::task::spawn_blocking(move || {
            let outcome = evaluate_checkout(
                &projects,
                &project_id,
                &CheckoutFacts {
                    cwd: &cwd,
                    stored_origin: None,
                    trusted_repositories: &repositories,
                    paths: &paths,
                    scratch_root: &scratch_root,
                    remote_source: remote_source.as_ref(),
                    read_observer: read_observer.as_ref(),
                    search_path: &search_path,
                },
            );
            let trusted = outcome.trusted();
            if !task_run.finish(&stalled, &task_checkout, trusted) {
                outcome.log(&cwd);
            }
            if let Some(observer) = read_observer.as_ref() {
                observer.observe(crate::checkout_trust::CheckoutReadStep::Evaluated, &cwd);
            }
            trusted
        });
        let trusted = match tokio::time::timeout(crate::checkout_trust::TOTAL_DEADLINE, evaluation)
            .await
        {
            Ok(Ok(trusted)) => trusted,
            Ok(Err(_join_error)) => {
                warn!(
                    event = "checkout_trust.task_failed",
                    "the checkout trust predicate task failed; the checkout is not trusted"
                );
                false
            }
            Err(_elapsed) => match run.abandon(&self.inner.stalled_checkouts, &checkout) {
                AtDeadline::Abandoned => {
                    warn!(
                        event = "checkout_trust.failed",
                        checkout = %checkout.display(),
                        reason = "the evaluation did not finish within its total deadline",
                        "the checkout trust predicate could not be evaluated; the checkout is not trusted"
                    );
                    false
                }
                // The run recorded its answer by the time the launch stopped waiting for
                // it; its thread logs that outcome right after recording it, so the log
                // line may still be pending.
                AtDeadline::Finished { trusted } => trusted,
            },
        };
        if trusted {
            trust.args().to_vec()
        } else {
            Vec::new()
        }
    }

    /// Composes the environment and root arguments of a launch of `id`.
    ///
    /// A runtime whose handler has no contributor gets exactly
    /// [`Self::launch_env`] and no contributor arguments. `frozen_args` are
    /// the arguments the launch would otherwise run with; they are only read.
    /// A runtime that declares `[naming] launch_args` gets them after the
    /// contributor's arguments, and none while the subject's name is absent
    /// or fails the session-name rule.
    ///
    /// # Errors
    ///
    /// The contributor's own refusal, `launch_input_invalid` for a
    /// contribution outside core's bounds, and `launch_input_unavailable` when
    /// a private file cannot be written, the registry has no worker state
    /// directory to write it in, or the handler uses the runtime's declared
    /// config home and it does not resolve; `worker_initialize_invalid` when
    /// the base environment cannot be built.
    pub(super) fn launch_inputs(
        &self,
        definition: &RuntimeDefinition,
        profile_env: &[(String, String)],
        agent: RuntimeRef,
        id: &SessionId,
        subject: LaunchSubject<'_>,
    ) -> Result<LaunchInputs, ProtocolError> {
        let LaunchSubject {
            kind,
            frozen_args,
            name,
            trusted_args,
            search_path,
        } = subject;
        let base = self.launch_env(definition, profile_env, agent.clone(), id);
        let mut declared_args = placement_args(definition, frozen_args);
        declared_args.extend(naming_args(definition, name, id));
        declared_args.extend_from_slice(trusted_args);
        let Some(contribution) =
            self.contribution(definition, &base, id, kind, frozen_args, search_path)?
        else {
            return Ok(LaunchInputs {
                env: base,
                root_args: declared_args,
                worker_file: None,
            });
        };
        let Some(state_root) = self.inner.config.worker_state_root.as_deref() else {
            return Err(unavailable_state_root());
        };
        let placed = place(&contribution, state_root, id)?;
        let mut root_args = placed.root_args;
        root_args.extend(declared_args);
        Ok(LaunchInputs {
            env: self.launch_env_with(definition, profile_env, &placed.env, agent, id),
            root_args,
            worker_file: placed.worker_file,
        })
    }

    /// The names of the variables the runtime's contributor adds to a launch of
    /// `id`, computed without writing any private file.
    ///
    /// # Errors
    ///
    /// As [`Self::launch_inputs`] for the contributor's own refusal and the
    /// unresolved environment.
    #[expect(
        clippy::too_many_arguments,
        reason = "the launch identity (definition, profile env, agent, id, kind, frozen args) plus the operation's search path"
    )]
    pub(super) fn contributed_env_names(
        &self,
        definition: &RuntimeDefinition,
        profile_env: &[(String, String)],
        agent: RuntimeRef,
        id: &SessionId,
        kind: LaunchKind,
        frozen_args: &[String],
        search_path: &crate::runtime::SearchPath,
    ) -> Result<Vec<String>, ProtocolError> {
        let base = self.launch_env(definition, profile_env, agent, id);
        Ok(self
            .contribution(definition, &base, id, kind, frozen_args, search_path)?
            .map_or_else(Vec::new, |input| {
                input.env.into_iter().map(|(name, _)| name).collect()
            }))
    }

    /// The contribution of the runtime's contributor to a launch of `id`, or
    /// `None` for a runtime without one.
    fn contribution(
        &self,
        definition: &RuntimeDefinition,
        base: &LaunchEnv,
        id: &SessionId,
        kind: LaunchKind,
        frozen_args: &[String],
        search_path: &crate::runtime::SearchPath,
    ) -> Result<Option<LaunchInput>, ProtocolError> {
        let Some(contributor) = crate::integration::launch_contributor(definition) else {
            return Ok(None);
        };
        let Some(state_root) = self.inner.config.worker_state_root.as_deref() else {
            return Err(unavailable_state_root());
        };
        let environment = self.launch_base_environment(search_path)?;
        let config_home = if crate::integration::handler_uses_config_home(definition) {
            match definition.config_home() {
                Some(home) => Some(
                    home.resolve(&|name| effective_variable(&environment, base, name))
                        .map_err(|error| {
                            ProtocolError::new(
                                ErrorClass::Runtime,
                                LAUNCH_INPUT_UNAVAILABLE_CODE,
                                format!("the runtime's config home cannot be resolved: {error}"),
                                Some(String::from("set the runtime's config home variable to an absolute path, or set HOME")),
                            )
                        })?,
                ),
                None => None,
            }
        } else {
            None
        };
        let effective: Vec<(String, String)> = environment
            .iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .chain(base.iter().cloned())
            .collect();
        let hook_trace_path = self
            .inner
            .config
            .log_dir
            .as_ref()
            .map(|dir| dir.join(pohunek_platform::logging::config::HOOK_TRACE_FILE_NAME));
        contributor
            .contribute(&LaunchInputContext {
                session_id: id,
                kind,
                config_home: config_home.as_deref(),
                env: &effective,
                args: frozen_args,
                private_dir: &state_root.join(&id.0),
                hook_trace_path: hook_trace_path.as_deref(),
            })
            .map(Some)
    }
}

/// The session name a launch under `name` hands to the agent: the validated
/// name when the runtime declares `[naming]`, the name passes the session-name
/// rule and the arguments do not withhold it, else `None`. This is the name
/// [`naming_args`] renders.
pub(super) fn launch_name(
    definition: Option<&RuntimeDefinition>,
    name: Option<&str>,
) -> Option<Arc<str>> {
    let definition = definition.filter(|definition| definition.declares_naming())?;
    match validate_session_name(name) {
        Ok(Some(name)) => definition.naming_args(&name).map(|_| Arc::from(name)),
        Ok(None) | Err(_) => None,
    }
}

/// The `[placement] keep_local_args` of a launch, none when the runtime
/// declares none or the frozen arguments already hold them.
fn placement_args(definition: &RuntimeDefinition, frozen_args: &[String]) -> Vec<String> {
    definition
        .placement()
        .map_or_else(Vec::new, |placement| placement.launch_args(frozen_args))
}

/// The `[naming]` arguments of a launch of `id` under `name`.
///
/// A stored name that no longer passes the session-name rule omits the group:
/// a record written before the rule existed must still launch. So does a name
/// the arguments withhold (a dash-leading name in the pair form).
fn naming_args(definition: &RuntimeDefinition, name: Option<&str>, id: &SessionId) -> Vec<String> {
    let Some(name) = name else {
        return Vec::new();
    };
    match validate_session_name(Some(name)) {
        Ok(Some(name)) => definition.naming_args(&name).unwrap_or_else(|| {
            warn!(
                session_id = %id.0,
                "the session name starts with a dash, which the agent's naming arguments would read as an option; launching without them"
            );
            Vec::new()
        }),
        Ok(None) => Vec::new(),
        Err(error) => {
            warn!(
                session_id = %id.0,
                error = %error.msg,
                "the session name is not valid for the agent's naming arguments; launching without them"
            );
            Vec::new()
        }
    }
}

/// Directory below the worker state root that holds the scratch repositories
/// of the trusted-checkout predicate.
const CHECKOUT_TRUST_SCRATCH_DIR: &str = "checkout-trust";

/// Removes the scratch repositories a stopped daemon left below
/// `worker_state_root`; called once at startup, before any launch.
pub(super) fn sweep_checkout_trust_scratch(worker_state_root: &Path) {
    crate::checkout_trust::sweep_scratch(&worker_state_root.join(CHECKOUT_TRUST_SCRATCH_DIR));
}

fn unavailable_state_root() -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Runtime,
        LAUNCH_INPUT_UNAVAILABLE_CODE,
        "the runtime needs launch input but the daemon has no worker state directory",
        None,
    )
}

/// Reads the project record of `project_id` and evaluates the checkout of
/// `facts` against its stored origin; any failure is not trusted.
fn evaluate_checkout(
    projects: &ProjectManager,
    project_id: &str,
    facts: &CheckoutFacts<'_>,
) -> Outcome {
    let origin = match projects.resolve(project_id) {
        Ok(record) => record.origin_url,
        Err(error) => {
            warn!(
                event = "checkout_trust.project_unavailable",
                error = %error.msg,
                "the launch's project record cannot be read; the checkout is not trusted"
            );
            return Outcome::unavailable();
        }
    };
    crate::checkout_trust::evaluate_trust(&CheckoutFacts {
        stored_origin: origin.as_deref(),
        ..*facts
    })
}

/// How far one blocking evaluation of a checkout has come, shared between the
/// launch that waits for it and the thread that runs it. The state changes
/// under one lock, so the run is either abandoned or finished, never both.
#[derive(Default)]
struct EvaluationRun {
    state: std::sync::Mutex<RunState>,
}

#[derive(Default, PartialEq, Eq)]
enum RunState {
    #[default]
    Running,
    Abandoned,
    Finished {
        trusted: bool,
    },
}

/// What [`EvaluationRun::abandon`] found when the launch's deadline passed.
enum AtDeadline {
    /// The run is still blocked; the launch stopped waiting for it.
    Abandoned,
    /// The run had already recorded `trusted` as its answer.
    Finished { trusted: bool },
}

/// Directories whose abandoned evaluation is still blocked.
type StalledCheckouts = std::sync::Mutex<std::collections::HashSet<PathBuf>>;

impl EvaluationRun {
    /// Records that the launch stopped waiting for a run of `checkout` that is
    /// still blocked, or returns the answer of a run that has already recorded
    /// its outcome; that run's thread logs the outcome.
    fn abandon(&self, stalled: &StalledCheckouts, checkout: &Path) -> AtDeadline {
        let (Ok(mut state), Ok(mut stalled)) = (self.state.lock(), stalled.lock()) else {
            return AtDeadline::Abandoned;
        };
        match *state {
            RunState::Finished { trusted } => AtDeadline::Finished { trusted },
            RunState::Abandoned => AtDeadline::Abandoned,
            RunState::Running => {
                *state = RunState::Abandoned;
                stalled.insert(checkout.to_path_buf());
                AtDeadline::Abandoned
            }
        }
    }

    /// Records that the run ended with `trusted` as its answer, lifts the
    /// refusal an abandoned run caused, and returns whether the launch had
    /// abandoned it (its outcome is then not logged).
    fn finish(&self, stalled: &StalledCheckouts, checkout: &Path, trusted: bool) -> bool {
        let (Ok(mut state), Ok(mut stalled)) = (self.state.lock(), stalled.lock()) else {
            return true;
        };
        let abandoned = *state == RunState::Abandoned;
        if abandoned {
            stalled.remove(checkout);
        }
        *state = RunState::Finished { trusted };
        abandoned
    }
}

/// Turns git's own hooks and the fsmonitor hook off for the agent of a
/// session that skips its checkout's hooks: the agent runs git in that
/// checkout as the daemon user, and a relative `core.hooksPath`,
/// `core.fsmonitor` or configured hook command would resolve to a program the
/// checkout carries.
///
/// `env` is the launch environment the worker lays over `base`, so a name in
/// `env` wins. The configured hooks are those git sees in `cwd` with that
/// layered environment, listed once here: a hook configured after the launch
/// is not covered. The listing runs on the blocking pool, like the daemon's
/// other git subprocesses. The pinned `GIT_CONFIG_COUNT` pairs are appended
/// behind the pairs the agent would otherwise get, keeping them.
///
/// Not for a sandboxed session: it runs no repository hook either way, and
/// its directory is in the guest, where the host cannot list any.
///
/// # Errors
///
/// `configuration/git_hooks_env_conflict` when the environment sets
/// `GIT_CONFIG_PARAMETERS` or a non-numeric `GIT_CONFIG_COUNT`
/// ([`git_config_count`]), or when the hooks cannot be listed or one has a
/// name that is not UTF-8.
pub(super) async fn pin_git_hooks_off(
    base: &BaseEnv,
    env: &mut LaunchEnv,
    cwd: &Path,
    search_path: &crate::runtime::SearchPath,
) -> Result<(), ProtocolError> {
    let first = git_config_count(|name| {
        env.iter()
            .rev()
            .find(|(set, _)| set == name)
            .map(|(_, value)| value.as_str())
            .or_else(|| base.get(name))
    })?;
    let layered: Vec<(String, String)> = base
        .iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .chain(env.iter().cloned())
        .collect();
    let dir = cwd.to_path_buf();
    let search_path = search_path.clone();
    let hooks =
        tokio::task::spawn_blocking(move || list_config_hooks(&search_path, &dir, &layered))
            .await
            .map_err(|join| join.to_string())
            .and_then(|listed| listed)
            .map_err(|detail| {
                git_hooks_env_conflict(&format!(
                    "the configured git hooks of the agent could not be listed: {detail}"
                ))
            })?;
    env.append(LaunchEnv::new(git_hooks_off_pairs(first, &hooks)?));
    Ok(())
}

impl SessionRegistry {
    /// Refuses a first launch whose agent would keep its conversations where
    /// the existence check of its recovery cannot find them.
    ///
    /// Runs the relocation part of the check recovery will run (the assigned
    /// reference's, else the hook runtime's) against the launch environment,
    /// program arguments and working directory, off the async runtime because
    /// it reads settings files. A runtime without native recovery launches
    /// unchecked.
    ///
    /// # Errors
    ///
    /// Returns `agent_native_store_relocated` with the store variable to set.
    pub(super) async fn check_store_relocation(
        &self,
        resolved: &crate::agent::ResolvedAgent,
        cwd: &Path,
        search_path: &crate::runtime::SearchPath,
    ) -> Result<(), ProtocolError> {
        let Some(native) = resolved.native_launch() else {
            return Ok(());
        };
        let existence = match native.assigned() {
            Some(assigned) => assigned.existence().clone(),
            None => match resolved.definition.hook_existence() {
                Some(existence) => existence.clone(),
                None => return Ok(()),
            },
        };
        let base_environment = self.launch_base_environment(search_path)?;
        let profile_env = resolved
            .profile
            .as_ref()
            .map(|profile| profile.env.clone())
            .unwrap_or_default();
        let args = resolved.snapshot_args();
        let cwd = cwd.to_path_buf();
        let checked = existence.clone();
        let verdict = tokio::task::spawn_blocking(move || {
            let lookup =
                |name: &str| effective_variable(&base_environment, profile_env.as_slice(), name);
            checked.check_relocation(&crate::agent::LaunchView {
                env: &lookup,
                args: &args,
                cwd: &cwd,
            })
        })
        .await
        .map_err(|_join_error| {
            ProtocolError::new(
                ErrorClass::Daemon,
                "native_store_check_task_panicked",
                "the native session store check of the launch panicked; nothing was launched",
                None,
            )
        })?;
        verdict.map_err(|failure| {
            warn!(
                name: "session.create.store_relocated",
                failure = %failure,
                "the agent would keep its sessions outside its declared store; launch refused"
            );
            existence.refusal(failure, crate::agent::RefusalPhase::Launch)
        })
    }
}
