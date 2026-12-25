//! Creating a sandboxed session: what it works on in place of a host worktree,
//! and what its worker launches.

// Rust guideline compliant 2026-12-23

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use pohunek_sandbox::egress::Policy;
use pohunek_sandbox::{Checkout, ExtraRef};
use pohunek_worker_protocol::{BaseEnv, SandboxLaunch};
use protocol::{
    ErrorClass, ProtocolError, SandboxAttestation, SandboxKind, SandboxNetwork, SandboxProvider,
    SessionId, SessionNewParams, SessionSandbox, SessionWarning, SessionWarningKind,
    SANDBOX_AGENT_UNSUPPORTED_CODE, SANDBOX_UNAVAILABLE_CODE,
};

use super::sandbox::refuse_head_as_branch;
use super::target::TargetResolution;
use super::{runtime_error, SessionRegistry};
use crate::agent::ResolvedAgent;
use crate::sandbox_host::{Budget, Work};
use crate::store::ProjectRecord;
use crate::worktree::{StartPoint, WorktreeRequest};

/// The one runtime a sandboxed session runs.
const SHELL_RUNTIME: &str = "shell";
/// The shell of the root image, which a sandboxed `shell` session runs.
pub(super) const GUEST_SHELL: &str = "/bin/bash";
/// Where the root image keeps its programs.
const GUEST_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// Most ignored entries of a checkout that a warning names.
const MAX_NAMED_IGNORED: usize = 8;
/// Host variables the guest gets, beside those whose name starts with
/// [`LOCALE_PREFIX`]. Nothing else of the host's environment enters; the worker
/// adds the session's `POHUNEK_*` identity itself.
const GUEST_VARIABLES: [&str; 4] = ["TERM", "COLORTERM", "LANG", "TZ"];
const LOCALE_PREFIX: &str = "LC_";

/// What a launch of a sandboxed session carries beside its command.
#[derive(Debug, Clone)]
pub(super) struct SandboxStart {
    /// What the session record says of its sandbox.
    pub(super) info: SessionSandbox,
    /// What the worker starts.
    pub(super) launch: SandboxLaunch,
}

/// What a session's machine reaches, as `policy` allows it.
///
/// A policy that names what may be reached is a list; a policy without names
/// lets the machine reach the network, which the record says as `public`.
pub(super) fn network_of(policy: &Policy) -> SandboxNetwork {
    if policy.names.is_some() {
        SandboxNetwork::List
    } else {
        SandboxNetwork::Public
    }
}

/// The record of a sandboxed session before its instance is prepared, so that
/// no record of it ever reads as a host session.
pub(super) fn pending(network: SandboxNetwork) -> SessionSandbox {
    SessionSandbox {
        provider: SandboxProvider::Firecracker,
        kind: SandboxKind::Vm,
        network,
        attestation: SandboxAttestation::Channel,
        login: None,
        login_use: None,
        image: String::new(),
        base_commit: String::new(),
        branch: String::new(),
        result: None,
        fully_exported: false,
        only_memory_left: false,
        taken: None,
        refused: Vec::new(),
    }
}

/// [`pending`] for a session of `registry`: the network is what the policy of
/// its host allows, or `public` when no host is configured.
pub(super) fn pending_for(registry: &SessionRegistry) -> SessionSandbox {
    pending(
        registry
            .sandbox_host()
            .as_deref()
            .map_or(SandboxNetwork::Public, |host| network_of(host.policy())),
    )
}

/// The variables of `entries` a guest gets.
pub(super) fn guest_variables<'a>(
    entries: impl Iterator<Item = (&'a str, &'a str)>,
) -> Vec<(String, String)> {
    entries
        .filter(|(name, _)| GUEST_VARIABLES.contains(name) || name.starts_with(LOCALE_PREFIX))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

/// The environment of a sandboxed program: the allowed host variables of
/// `base` and `launch`, and the guest's own paths.
pub(super) fn guest_environment(
    base: &BaseEnv,
    launch: &[(String, String)],
) -> BTreeMap<String, String> {
    let mut environment: BTreeMap<String, String> = guest_variables(base.iter())
        .into_iter()
        .chain(guest_variables(
            launch
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str())),
        ))
        .collect();
    environment.insert("PATH".to_owned(), GUEST_PATH.to_owned());
    environment.insert("SHELL".to_owned(), GUEST_SHELL.to_owned());
    environment
}

fn unavailable(message: impl Into<String>, remedy: &str) -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Daemon,
        SANDBOX_UNAVAILABLE_CODE,
        message,
        Some(remedy.to_owned()),
    )
}

/// Refuses what only a session on the host can have.
///
/// # Errors
///
/// Returns `sandbox_agent_unsupported`, naming what is not supported.
pub(super) fn check_agent(
    shell: bool,
    secret_env: bool,
    profile_key: Option<&str>,
) -> Result<(), ProtocolError> {
    let what = if !shell {
        "an agent runtime".to_owned()
    } else if secret_env {
        "secret_env".to_owned()
    } else if let Some(key) = profile_key {
        format!("the profile's {key}")
    } else {
        return Ok(());
    };
    Err(ProtocolError::new(
        ErrorClass::Daemon,
        SANDBOX_AGENT_UNSUPPORTED_CODE,
        format!("a sandboxed session does not support {what}"),
        Some("start a shell session in the sandbox".to_owned()),
    ))
}

/// [`check_agent`] for a resolved agent.
pub(super) fn check_agent_of(
    resolved: &ResolvedAgent,
    secret_env: bool,
) -> Result<(), ProtocolError> {
    let profile = resolved.profile.as_ref();
    let key = profile.and_then(|profile| {
        // The guest runs its own shell, so none of these would take effect.
        if !profile.env.is_empty() {
            Some("env")
        } else if profile.program != resolved.definition.program().as_str() {
            Some("program")
        } else {
            (!profile.args.is_empty()).then_some("args")
        }
    });
    check_agent(resolved.base.as_str() == SHELL_RUNTIME, secret_env, key)
}

/// Refuses a login for a session that does not run in a sandbox.
///
/// # Errors
///
/// Returns `bad_request` when a login is named for a session without a
/// sandbox.
pub(super) fn check_login(params: &SessionNewParams) -> Result<(), ProtocolError> {
    if params.sandbox_login.is_some() && !params.sandbox {
        return Err(ProtocolError::bad_request(
            "a session with a sandbox login runs in a sandbox: ask for `sandbox` as well",
        ));
    }
    Ok(())
}

impl SessionRegistry {
    /// [`Self::resolve_target`] of a host session, [`Self::sandbox_target`] of
    /// a sandboxed one.
    pub(super) async fn target_of(
        &self,
        id: &SessionId,
        params: &SessionNewParams,
        fallback_cwd: PathBuf,
        search_path: &crate::runtime::SearchPath,
        ask_repo_hooks: bool,
        sandbox_budget: Option<Budget>,
    ) -> Result<TargetResolution, ProtocolError> {
        if params.sandbox {
            self.sandbox_target(id, params, search_path, sandbox_budget)
                .await
        } else {
            self.resolve_target(id, params, fallback_cwd, search_path, ask_repo_hooks)
                .await
        }
    }

    /// Requires a sandbox that can start, before anything of the session is
    /// written.
    ///
    /// # Errors
    ///
    /// Returns `sandbox_unavailable` with what is missing.
    pub(super) async fn require_ready_sandbox(
        &self,
        params: &SessionNewParams,
    ) -> Result<Option<Budget>, ProtocolError> {
        let Some(host) = self.sandbox_host().filter(|_| params.sandbox) else {
            return Ok(None);
        };
        let budget = host.start_budget();
        let status = host.status_for_launch(Some(budget)).await?;
        if status.state == protocol::SandboxSetupState::Ready {
            return Ok(Some(budget));
        }
        Err(unavailable(
            status.what.as_deref().unwrap_or("the sandbox is not ready"),
            status
                .remedy
                .as_deref()
                .unwrap_or("run `pohunek sandbox setup`"),
        ))
    }

    fn worktree_manager(&self) -> Result<Arc<crate::worktree::WorktreeManager>, ProtocolError> {
        self.inner.worktree.clone().ok_or_else(|| {
            runtime_error(
                "worktree_not_configured",
                "the daemon is not configured for worktree binding",
            )
        })
    }

    /// The commits the session of `request` starts with.
    async fn start_point(
        &self,
        request: WorktreeRequest,
        named: bool,
        checked_out: PathBuf,
        search_path: &crate::runtime::SearchPath,
    ) -> Result<StartPoint, ProtocolError> {
        let search_path = search_path.clone();
        self.inner
            .background
            .spawn_blocking("sandbox_start_point", move || {
                crate::worktree::start_point(&request, named, &checked_out, &search_path)
            })
            .await
            .map_err(|_join_error| {
                runtime_error("git_failed", "choosing the start commit panicked")
            })?
    }

    /// What a new sandboxed session works on: a base commit of the repository
    /// and its prepared instance. No worktree is made and no hook runs.
    ///
    /// # Errors
    ///
    /// Returns the errors of project resolution, of a request without a git
    /// repository and of the instance.
    pub(super) async fn sandbox_target(
        &self,
        id: &SessionId,
        params: &SessionNewParams,
        search_path: &crate::runtime::SearchPath,
        budget: Option<Budget>,
    ) -> Result<TargetResolution, ProtocolError> {
        let host = self.sandbox_host().ok_or_else(|| {
            unavailable(
                "this daemon runs no sandboxed sessions",
                "start the session without a sandbox",
            )
        })?;
        check_target_options(params)?;
        let git = crate::git::executable(search_path)
            .map_err(|message| runtime_error("git_failed", message))?;
        let (project, _detected) = self.resolve_project(params, search_path).await?;
        let repo = params
            .repo
            .clone()
            .or_else(|| project.as_ref().map(|record| record.repo_root.clone()))
            .ok_or_else(|| {
                crate::project::not_a_git_repo(
                    params.cwd.as_deref().unwrap_or_else(|| Path::new(".")),
                    search_path,
                )
            })?;
        let branch = params
            .branch
            .clone()
            .unwrap_or_else(|| derived_branch(params.name.as_deref(), &id.0));
        crate::worktree::validate_git_ref_arg(&branch, "branch")?;
        refuse_head_as_branch(&branch)?;
        let checked_out = checked_out_at(&git, &repo, params).await?;
        let request = start_request(id, params, &repo, &branch, project.as_ref());
        let start = self
            .start_point(
                request,
                params.branch.is_some(),
                checked_out.clone(),
                search_path,
            )
            .await?;
        let commit = start.commit.clone();
        let outside = left_outside(&git, &checked_out).await?;
        let path_of = self.worktree_manager()?;
        let path = path_of.worktree_path(&id.0, &repo, &branch)?;
        let checkout = guest_checkout(&git, &repo, &path, &branch, &start).await?;
        let login = Self::sandbox_login_of(host.as_ref(), params.sandbox_login.as_deref())?;
        let prepared = host
            .prepare_with_budget(
                &id.0,
                &Work {
                    git: git.clone(),
                    repository: repo.clone(),
                    checkout,
                },
                login.clone(),
                budget.unwrap_or_else(|| host.start_budget()),
            )
            .await?;
        let mut warnings = start.warnings.clone();
        warnings.extend(outside.map(|message| SessionWarning {
            kind: SessionWarningKind::UncommittedOutside,
            message,
            detail: None,
        }));
        warnings.extend(prepared.notes.iter().map(|note| SessionWarning {
            kind: SessionWarningKind::SandboxToolLeftOut,
            message: note.escape_debug().to_string(),
            detail: None,
        }));
        let fetched_ref = start.fetched_ref.clone();
        // Dropping it deletes the temporary refs, which runs git.
        self.inner
            .background
            .spawn_blocking("release_start_point", move || drop(start))
            .await
            .map_err(|_join_error| {
                runtime_error("git_failed", "releasing the fetched refs panicked")
            })?;
        Ok(TargetResolution {
            launch_cwd: path,
            repo: Some(repo),
            branch: Some(branch.clone()),
            worktree_path: None,
            project_id: project.as_ref().map(ProjectRecord::id),
            is_linked_worktree: None,
            warnings,
            reference_outside_repository: false,
            hook_stderr_tails: Vec::new(),
            worktree_source: None,
            fetched_ref,
            sandbox: Some(Box::new(SandboxStart {
                info: SessionSandbox {
                    image: prepared.image,
                    base_commit: commit,
                    branch,
                    login: params.sandbox_login.clone(),
                    // The record says what the machine the plan describes
                    // reaches, not what the host's default is.
                    ..pending(network_of(host.policy()))
                },
                launch: prepared.launch,
            })),
        })
    }

    /// The login the session runs with, as the sandbox uses it.
    ///
    /// The file is read now, so the session runs with the credential the
    /// owner stored and the grant the owner confirmed.
    ///
    /// # Errors
    ///
    /// Returns `bad_request` for a name that is not a safe file stem and
    /// `sandbox_login_not_enabled` for a login that is not in the store.
    fn sandbox_login_of(
        host: &crate::sandbox_host::SandboxHost,
        name: Option<&str>,
    ) -> Result<Option<pohunek_sandbox::LoginUse>, ProtocolError> {
        let Some(name) = name else {
            return Ok(None);
        };
        Ok(Some(crate::sandbox_host::login::use_of(
            &host.logins_dir(),
            name,
        )?))
    }
}

/// The request a worktree of this session would be bound from. The host runs
/// no repository hook for it.
fn start_request(
    id: &SessionId,
    params: &SessionNewParams,
    repo: &Path,
    branch: &str,
    project: Option<&ProjectRecord>,
) -> WorktreeRequest {
    WorktreeRequest {
        session_id: id.0.clone(),
        repo: repo.to_path_buf(),
        branch: branch.to_owned(),
        base_branch: params
            .base_branch
            .clone()
            .or_else(|| project.and_then(|record| record.default_base_branch.clone())),
        project_id: project.map(ProjectRecord::id),
        agent: params.agent.clone(),
        branch_source: params
            .branch_source
            .unwrap_or(protocol::BranchSource::Local),
        on_diverged: params.on_diverged,
        fetch_ref: params.fetch_ref.clone(),
        skip_repo_hooks: true,
        ask_repo_hooks: false,
    }
}

/// What the guest checks out: `start` on `branch` at `path`, committed as the
/// owner of `repo`.
async fn guest_checkout(
    git: &Path,
    repo: &Path,
    path: &Path,
    branch: &str,
    start: &StartPoint,
) -> Result<Checkout, ProtocolError> {
    Ok(Checkout {
        path: path.to_string_lossy().into_owned(),
        commit: start.commit.clone(),
        branch: branch.to_owned(),
        author_name: git_line(git, repo, &["config", "user.name"])
            .await?
            .unwrap_or_default(),
        author_email: git_line(git, repo, &["config", "user.email"])
            .await?
            .unwrap_or_default(),
        // A clock before 1970 makes every tagged commit the session's own.
        started: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs()),
        extra_ref: start.fetched_ref.as_ref().map(|fetched| ExtraRef {
            name: fetched.fetched_ref.clone(),
            commit: fetched.commit.clone(),
        }),
    })
}

/// Refuses what a sandboxed session cannot do with its target.
///
/// # Errors
///
/// Returns `bad_request`, naming the fields.
fn check_target_options(params: &SessionNewParams) -> Result<(), ProtocolError> {
    if params.cwd.is_some() && (params.repo.is_some() || params.project.is_some()) {
        return Err(ProtocolError::bad_request(
            "a sandboxed session does not take cwd beside a repository or project: \
             it starts at the root of its checkout",
        ));
    }
    Ok(())
}

/// The checkout whose state the session starts from: the directory the caller
/// named, else the repository's main one.
///
/// # Errors
///
/// Returns `bad_request` for a directory below the root of its checkout.
async fn checked_out_at(
    git: &Path,
    repo: &Path,
    params: &SessionNewParams,
) -> Result<PathBuf, ProtocolError> {
    let Some(cwd) = params.cwd.as_deref() else {
        return Ok(repo.to_path_buf());
    };
    if git_line(git, cwd, &["rev-parse", "--show-prefix"])
        .await?
        .is_some()
    {
        return Err(ProtocolError::bad_request(
            "a sandboxed session starts at the root of a checkout, not in a subdirectory",
        ));
    }
    Ok(cwd.to_path_buf())
}

/// The sentence that says which files of `checkout` stay on the host, or
/// `None` when the guest gets all of it. Ignored entries are named by their
/// top level.
///
/// # Errors
///
/// Returns an error when git cannot run.
async fn left_outside(git: &Path, checkout: &Path) -> Result<Option<String>, ProtocolError> {
    let output = tokio::process::Command::from(crate::git::command_of(git))
        .arg("-C")
        .arg(checkout)
        .args([
            "status",
            "--porcelain",
            "-z",
            "--ignored",
            "--untracked-files=normal",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| runtime_error("git_failed", format!("git cannot run: {error}")))?;
    if !output.status.success() {
        return Ok(None);
    }
    let listed = String::from_utf8_lossy(&output.stdout);
    let mut entries = listed.split('\0').filter(|entry| !entry.is_empty());
    let mut uncommitted = false;
    let mut ignored = BTreeSet::new();
    while let Some(entry) = entries.next() {
        let Some((state, path)) = entry.split_at_checked(3) else {
            continue;
        };
        if state.starts_with("!!") {
            ignored.insert(path.split('/').next().unwrap_or(path));
        } else {
            uncommitted = true;
            // A rename or copy is followed by the path it came from.
            if state.contains(['R', 'C']) {
                entries.next();
            }
        }
    }
    let more = ignored.len().saturating_sub(MAX_NAMED_IGNORED);
    let mut named = ignored
        .iter()
        .take(MAX_NAMED_IGNORED)
        .map(|name| name.escape_debug().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    if more > 0 {
        named = format!("{named} and {more} more");
    }
    Ok(match (uncommitted, ignored.is_empty()) {
        (false, true) => None,
        (true, true) => {
            Some("uncommitted files of the checkout are not inside the sandbox".to_owned())
        }
        (false, false) => Some(format!(
            "ignored files of the checkout are not inside the sandbox: {named}"
        )),
        (true, false) => Some(format!(
            "uncommitted and ignored files of the checkout are not inside the sandbox; \
             ignored: {named}"
        )),
    })
}

/// The first line git answers in `repository`, or `None` when it answers
/// nothing or refuses.
///
/// # Errors
///
/// Returns an error when git cannot run.
/// Longest part between slashes of a derived branch name, in characters: well
/// below what a file system takes for the file of a ref.
const BRANCH_PART_CHARS: usize = 60;

/// The branch of a session that names none: `sandbox/` and the session's name
/// as far as git takes it in a ref, else its id. A session name is never
/// refused for the branch.
fn derived_branch(name: Option<&str>, id: &str) -> String {
    let part = |text: &str| {
        let mut kept = String::new();
        for character in text.chars().take(BRANCH_PART_CHARS) {
            let character = match character {
                '.' | '_' | '-' => character,
                other if other.is_alphanumeric() => other,
                _ => '-',
            };
            // git takes no two dots in a row.
            if !(character == '.' && kept.ends_with('.')) {
                kept.push(character);
            }
        }
        let trimmed = kept.trim_matches(['.', '-']);
        match trimmed.strip_suffix(".lock") {
            Some(stem) => format!("{stem}-lock"),
            None => trimmed.to_owned(),
        }
    };
    let parts: Vec<String> = name
        .unwrap_or_default()
        .split('/')
        .map(part)
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        format!("sandbox/{id}")
    } else {
        format!("sandbox/{}", parts.join("/"))
    }
}

async fn git_line(
    git: &Path,
    repository: &Path,
    arguments: &[&str],
) -> Result<Option<String>, ProtocolError> {
    let output = tokio::process::Command::from(crate::git::command_of(git))
        .arg("-C")
        .arg(repository)
        .args(arguments)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| runtime_error("git_failed", format!("git cannot run: {error}")))?;
    if !output.status.success() {
        return Ok(None);
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .map(str::to_owned)
        .filter(|line| !line.is_empty()))
}
