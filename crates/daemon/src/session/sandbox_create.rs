//! Creating a sandboxed session: what it works on in place of a host worktree,
//! and what its worker launches.

// Rust guideline compliant 2026-12-23

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use pohunek_sandbox::control::GuestFile;
use pohunek_sandbox::egress::Policy;
use pohunek_sandbox::login::Protocol;
use pohunek_sandbox::{Checkout, ExtraRef};
use pohunek_worker_protocol::{BaseEnv, SandboxLaunch};
use protocol::{
    ErrorClass, ProtocolError, SandboxAttestation, SandboxKind, SandboxNetwork, SandboxProvider,
    SessionId, SessionNewParams, SessionSandbox, SessionWarning, SessionWarningKind,
    SANDBOX_AGENT_UNSUPPORTED_CODE, SANDBOX_LOGIN_REFUSED_CODE, SANDBOX_UNAVAILABLE_CODE,
};

use super::sandbox::refuse_head_as_branch;
use super::target::TargetResolution;
use super::{runtime_error, SessionRegistry};
use crate::agent::host::{
    RuntimeDefinition, SandboxBase, SandboxFirstRun, SandboxLoginRule, SandboxRecipe,
    MAX_FIRST_RUN_VALUE_BYTES,
};
use crate::agent::ResolvedAgent;
use crate::integration::launch_input::{FileKind, LaunchInputContext, LaunchKind};
use crate::sandbox_host::{Budget, Work};
use crate::store::ProjectRecord;
use crate::worktree::{StartPoint, WorktreeRequest};

/// The built-in runtime that runs without a recipe.
const SHELL_RUNTIME: &str = "shell";
/// The shell of the root image, which a sandboxed `shell` session runs.
pub(super) const GUEST_SHELL: &str = "/bin/bash";
/// Where the root image keeps its programs.
const GUEST_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// Private guest directory where launch hook scripts and settings live.
pub(super) const GUEST_LAUNCH_DIR: &str = "/run/pohunek/launch";
/// Loopback port inside the guest forwarded to the host login proxy.
pub(super) const GUEST_LOGIN_PORT: u16 = 15_002;
/// Fixed non-secret placeholder handed to agents in place of a real credential.
pub(super) const LOGIN_PLACEHOLDER: &str = "pohunek-proxy-placeholder";
/// Longest host `first_run` JSON file read to extract safe scalar keys.
const MAX_FIRST_RUN_FILE_BYTES: u64 = 1024 * 1024;
/// Longest native conversation reference accepted from a guest hook report.
const MAX_GUEST_REFERENCE_BYTES: usize = 128;
/// Mode of rendered recipe and first-run files inside the guest home.
const GUEST_DATA_MODE: u32 = 0o600;
/// Mode of executable launch-hook scripts inside the guest.
const GUEST_EXEC_MODE: u32 = 0o500;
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
    /// Guest executable path for a recipe agent; `None` runs [`GUEST_SHELL`].
    pub(super) guest_program: Option<String>,
    /// Launch arguments for a recipe agent; empty for `shell`.
    pub(super) guest_args: Vec<String>,
    /// Extra environment pairs for a recipe agent (recipe + launch hooks).
    pub(super) guest_env: Vec<(String, String)>,
    /// Login metadata selected for recipe rendering (never holds a secret).
    pub(super) login_context: Option<SandboxLoginContext>,
    /// Whether this launch creates a new session or resumes an existing one.
    pub(super) launch_kind: LaunchKind,
}

/// Non-secret facts about the login chosen for a recipe launch.
#[derive(Debug, Clone)]
pub(super) struct SandboxLoginContext {
    pub(super) source: pohunek_sandbox::login::Source,
    pub(super) protocol: Protocol,
    pub(super) model: Option<String>,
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
/// `base` and `launch`, the recipe and launch-hook pairs in `extra`, and the
/// guest's own `PATH` and `SHELL`.
pub(super) fn guest_environment(
    base: &BaseEnv,
    launch: &[(String, String)],
    extra: &[(String, String)],
) -> BTreeMap<String, String> {
    let mut environment: BTreeMap<String, String> = guest_variables(base.iter())
        .into_iter()
        .chain(guest_variables(
            launch
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str())),
        ))
        .collect();
    for (name, value) in extra {
        environment.insert(name.clone(), value.clone());
    }
    environment.insert("PATH".to_owned(), GUEST_PATH.to_owned());
    environment.insert("SHELL".to_owned(), GUEST_SHELL.to_owned());
    environment
}

/// Whether `reference` reported by a guest hook matches a safe id format:
/// never a path, never `..`, never used to open anything on the host.
#[must_use]
pub(super) fn is_safe_guest_reference(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_GUEST_REFERENCE_BYTES
        && !value.starts_with('.')
        && !value.contains("..")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// Checks whether a native-id hook report may update a session (A12 & A13).
///
/// Host sessions always pass; sandboxed sessions require a safe id reference
/// and preserve the first recorded launch identity against nested reports.
#[must_use]
pub(super) fn admit_guest_reference(
    sandboxed: bool,
    ref_kind: crate::agent::SessionRefKind,
    value: &str,
    already_recorded: bool,
) -> bool {
    !sandboxed
        || (ref_kind == crate::agent::SessionRefKind::Id
            && is_safe_guest_reference(value)
            && !already_recorded)
}

/// Expands the four recipe placeholders (`{base_url}`, `{placeholder}`,
/// `{model}`, `{workdir}`) and leaves all other braces untouched.
fn render_placeholders(
    template: &str,
    base_url: &str,
    model: Option<&str>,
    workdir: &Path,
) -> String {
    let mut rendered = template
        .replace("{base_url}", base_url)
        .replace("{placeholder}", LOGIN_PLACEHOLDER)
        .replace("{workdir}", &workdir.to_string_lossy());
    if let Some(model) = model {
        rendered = rendered.replace("{model}", model);
    }
    rendered
}

/// The guest loopback base URL for `rule`.
fn base_url_for(rule: &SandboxLoginRule, protocol: Protocol) -> String {
    match rule.base() {
        SandboxBase::Origin => format!("http://127.0.0.1:{GUEST_LOGIN_PORT}"),
        SandboxBase::Api => format!(
            "http://127.0.0.1:{GUEST_LOGIN_PORT}{}",
            protocol.guest_prefix()
        ),
    }
}

/// Renders the environment pairs of a recipe's matching login rule.
///
/// # Errors
///
/// Returns `sandbox_login_refused` when no rule matches or when the rule needs
/// `{model}` and the login has none.
fn render_recipe_env(
    recipe: &SandboxRecipe,
    login: &SandboxLoginContext,
    workdir: &Path,
) -> Result<(Vec<(String, String)>, String), ProtocolError> {
    let rule = recipe
        .login_rule(login.source, login.protocol)
        .ok_or_else(|| {
            ProtocolError::new(
                ErrorClass::Daemon,
                SANDBOX_LOGIN_REFUSED_CODE,
                "the selected login does not match any [[sandbox.login]] rule",
                Some("choose a login matching this agent's recipe with --login".to_owned()),
            )
        })?;
    if recipe.needs_model(rule) && login.model.is_none() {
        return Err(ProtocolError::new(
            ErrorClass::Daemon,
            SANDBOX_LOGIN_REFUSED_CODE,
            "this agent's sandbox recipe requires {model}, but the login lists no model",
            Some("re-add the login with --model <name>".to_owned()),
        ));
    }
    let base_url = base_url_for(rule, login.protocol);
    let env = rule
        .env()
        .iter()
        .map(|(name, value)| {
            (
                name.clone(),
                render_placeholders(value, &base_url, login.model.as_deref(), workdir),
            )
        })
        .collect();
    Ok((env, base_url))
}

/// Reads safe top-level scalar values (`bool` or plain printable ASCII string
/// of at most [`MAX_FIRST_RUN_VALUE_BYTES`]) from a host JSON file without
/// following symlinks.
fn read_first_run_file(home: &Path, entry: &SandboxFirstRun) -> Option<GuestFile> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let host_path = home.join(entry.file());
    let no_follow = rustix::fs::OFlags::NOFOLLOW.bits().cast_signed();
    let mut file = std::fs::File::options()
        .read(true)
        .custom_flags(no_follow)
        .open(&host_path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_FIRST_RUN_FILE_BYTES {
        return None;
    }
    let mut body = Vec::new();
    file.read_to_end(&mut body).ok()?;
    let serde_json::Value::Object(map) = serde_json::from_slice(&body).ok()? else {
        return None;
    };
    let mut kept = serde_json::Map::new();
    for key in entry.keys() {
        let Some(value) = map.get(key) else { continue };
        let allowed = match value {
            serde_json::Value::Bool(_) => true,
            serde_json::Value::String(text) => {
                text.len() <= MAX_FIRST_RUN_VALUE_BYTES
                    && text.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
            }
            _ => false,
        };
        if allowed {
            kept.insert(key.clone(), value.clone());
        }
    }
    if kept.is_empty() {
        return None;
    }
    let bytes = serde_json::to_vec(&serde_json::Value::Object(kept)).ok()?;
    Some(GuestFile {
        path: host_path.to_string_lossy().into_owned(),
        bytes,
        mode: GUEST_DATA_MODE,
    })
}

/// Resolves `{file:<name>}` placeholders inside `value` to the guest launch
/// directory path.
fn resolve_guest_file_placeholders(value: &str) -> String {
    let mut out = value.to_owned();
    while let Some(start) = out.find("{file:") {
        let rest = &out[start + "{file:".len()..];
        let Some(end) = rest.find('}') else { break };
        let name = &rest[..end];
        let replacement = Path::new(GUEST_LAUNCH_DIR)
            .join(pohunek_platform::paths::launch_input_file_name(name))
            .to_string_lossy()
            .into_owned();
        out.replace_range(start..=(start + "{file:".len() + end), &replacement);
    }
    out
}

/// Builds the guest files, root launch arguments and environment pairs for one
/// sandboxed agent launch (create or resume).
///
/// The launch hook contributor runs with `config_home = None` and
/// `private_dir = /run/pohunek/launch`, so it never reads the owner's host
/// settings or writes host launch-input files.
///
/// # Errors
///
/// Returns an error if the recipe login rule fails, a hook contributor refuses
/// the launch, or a declared static guest file is missing or not UTF-8.
/// Rendered files, hook root arguments, recipe arguments and environment pairs
/// for one sandboxed agent launch.
pub(super) struct GuestLaunch {
    pub(super) files: Vec<GuestFile>,
    pub(super) root_args: Vec<String>,
    pub(super) recipe_args: Vec<String>,
    pub(super) env: Vec<(String, String)>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "renders hook contributor, static files, first_run keys and login env in one step"
)]
pub(super) fn build_guest_launch(
    session_id: &SessionId,
    kind: LaunchKind,
    definition: &RuntimeDefinition,
    recipe: &SandboxRecipe,
    home: &Path,
    login: Option<&SandboxLoginContext>,
    workdir: &Path,
    frozen_args: &[String],
) -> Result<GuestLaunch, ProtocolError> {
    let (mut env, base_url) = match login {
        Some(login) => render_recipe_env(recipe, login, workdir)?,
        None => (Vec::new(), format!("http://127.0.0.1:{GUEST_LOGIN_PORT}")),
    };
    let model = login.and_then(|login| login.model.as_deref());
    let mut files = Vec::new();
    let mut root_args = Vec::new();

    if let Some(contributor) = crate::integration::launch_contributor(definition) {
        let context = LaunchInputContext {
            session_id,
            kind,
            // Never inspect the owner's host config home for a sandbox launch (A11).
            config_home: None,
            env: &env,
            args: frozen_args,
            private_dir: Path::new(GUEST_LAUNCH_DIR),
            hook_trace_path: None,
        };
        let input = contributor.contribute(&context)?;
        for file in input.files {
            let mode = match file.kind {
                FileKind::Executable => GUEST_EXEC_MODE,
                FileKind::Data => GUEST_DATA_MODE,
            };
            let path = Path::new(GUEST_LAUNCH_DIR)
                .join(pohunek_platform::paths::launch_input_file_name(&file.name))
                .to_string_lossy()
                .into_owned();
            files.push(GuestFile {
                path,
                bytes: file.bytes,
                mode,
            });
        }
        for arg in input.root_args {
            root_args.push(resolve_guest_file_placeholders(&arg));
        }
        for (name, value) in input.env {
            env.push((name, resolve_guest_file_placeholders(&value)));
        }
    }

    for entry in recipe.files() {
        let raw = recipe.file_bytes(entry.source()).ok_or_else(|| {
            unavailable(
                format!(
                    "sandbox recipe file `{}` is missing from the loaded package",
                    entry.source()
                ),
                "reinstall the runtime package",
            )
        })?;
        let text = std::str::from_utf8(raw).map_err(|_err| {
            unavailable(
                format!("sandbox recipe file `{}` is not UTF-8", entry.source()),
                "fix the runtime package",
            )
        })?;
        let rendered = render_placeholders(text, &base_url, model, workdir);
        files.push(GuestFile {
            path: home.join(entry.path()).to_string_lossy().into_owned(),
            bytes: rendered.into_bytes(),
            mode: GUEST_DATA_MODE,
        });
    }

    if kind == LaunchKind::Create {
        for entry in recipe.first_run() {
            if let Some(guest_file) = read_first_run_file(home, entry) {
                files.push(guest_file);
            }
        }
    }

    let recipe_args = recipe
        .args()
        .iter()
        .map(|arg| render_placeholders(arg, &base_url, model, workdir))
        .collect();

    Ok(GuestLaunch {
        files,
        root_args,
        recipe_args,
        env,
    })
}

/// Writes the rendered guest files for `start` and populates its launch args
/// and environment pairs.
#[expect(
    clippy::too_many_arguments,
    reason = "bridges SessionRegistry::create_spec and build_guest_launch without growing session/mod.rs"
)]
pub(super) fn apply_guest_launch(
    host: &crate::sandbox_host::SandboxHost,
    id: &SessionId,
    start: &mut SandboxStart,
    definition: &RuntimeDefinition,
    recipe: &SandboxRecipe,
    launch_cwd: &Path,
    frozen_args: &[String],
    assigned_argv: &[String],
) -> Result<(), ProtocolError> {
    let g = build_guest_launch(
        id,
        start.launch_kind,
        definition,
        recipe,
        host.home(),
        start.login_context.as_ref(),
        launch_cwd,
        frozen_args,
    )?;
    host.write_guest_files(&id.0, &g.files)?;
    let mut guest_args = definition.default_args().to_vec();
    guest_args.extend(g.recipe_args);
    guest_args.extend(g.root_args);
    if start.launch_kind == LaunchKind::Create {
        guest_args.extend(assigned_argv.iter().cloned());
    }
    start.guest_args = guest_args;
    start.guest_env = g.env;
    Ok(())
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
    supported: bool,
    secret_env: bool,
    profile_key: Option<&str>,
) -> Result<(), ProtocolError> {
    let what = if !supported {
        "an agent runtime without a [sandbox] recipe".to_owned()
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
        Some("start a shell session or an agent with a [sandbox] recipe".to_owned()),
    ))
}

/// [`check_agent`] for a resolved agent: allows `shell` or any runtime with a
/// `[sandbox]` recipe, while refusing `secret_env` and profile `env`,
/// `program`, or `args` overrides (A16, E9).
pub(super) fn check_agent_of(
    resolved: &ResolvedAgent,
    secret_env: bool,
) -> Result<(), ProtocolError> {
    let profile = resolved.profile.as_ref();
    let key = profile.and_then(|profile| {
        if !profile.env.is_empty() {
            Some("env")
        } else if profile.program != resolved.definition.program().as_str() {
            Some("program")
        } else {
            (!profile.args.is_empty()).then_some("args")
        }
    });
    let supported =
        resolved.base.as_str() == SHELL_RUNTIME || resolved.definition.sandbox().is_some();
    check_agent(supported, secret_env, key)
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
    #[expect(
        clippy::too_many_arguments,
        reason = "dispatches between host target resolution and sandbox recipe preparation"
    )]
    pub(super) async fn target_of(
        &self,
        id: &SessionId,
        params: &SessionNewParams,
        resolved: &ResolvedAgent,
        fallback_cwd: PathBuf,
        search_path: &crate::runtime::SearchPath,
        ask_repo_hooks: bool,
        sandbox_budget: Option<Budget>,
    ) -> Result<TargetResolution, ProtocolError> {
        if params.sandbox {
            self.sandbox_target(id, params, resolved, search_path, sandbox_budget)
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
    #[expect(
        clippy::too_many_lines,
        reason = "resolves git checkout, login, program disk and prepared sandbox instance together"
    )]
    pub(super) async fn sandbox_target(
        &self,
        id: &SessionId,
        params: &SessionNewParams,
        resolved: &ResolvedAgent,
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
        let recipe = resolved.definition.sandbox();
        let (login_name, login_use, login_context) = if let Some(recipe) = recipe {
            let selected = crate::sandbox_host::login::select_for_recipe(
                &host.logins_dir(),
                params.sandbox_login.as_deref(),
                recipe,
            )?;
            let context = SandboxLoginContext {
                source: selected.login_use.source,
                protocol: selected.login_use.protocol,
                model: selected.model,
            };
            (Some(selected.name), Some(selected.login_use), Some(context))
        } else {
            let login = Self::sandbox_login_of(host.as_ref(), params.sandbox_login.as_deref())?;
            (params.sandbox_login.clone(), login, None)
        };
        let budget = budget.unwrap_or_else(|| host.start_budget());
        let prepared = match recipe {
            Some(recipe) => {
                host.prepare_agent_with_budget(
                    &id.0,
                    &Work {
                        git: git.clone(),
                        repository: repo.clone(),
                        checkout,
                    },
                    login_use,
                    resolved.definition.runtime_id().as_str(),
                    recipe.programs(),
                    budget,
                )
                .await?
            }
            None => {
                host.prepare_with_budget(
                    &id.0,
                    &Work {
                        git: git.clone(),
                        repository: repo.clone(),
                        checkout,
                    },
                    login_use,
                    budget,
                )
                .await?
            }
        };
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
        let guest_program = prepared
            .guest_program
            .map(|program| program.to_string_lossy().into_owned());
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
                    login: login_name,
                    // The record says what the machine the plan describes
                    // reaches, not what the host's default is.
                    ..pending(network_of(host.policy()))
                },
                launch: prepared.launch,
                guest_program,
                guest_args: Vec::new(),
                guest_env: Vec::new(),
                login_context,
                launch_kind: LaunchKind::Create,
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

/// Test-only seams so daemon integration tests can exercise recipe launch,
/// resume-argv gating, `first_run` filtering, guest hooks, and guest-reference
/// admission without a live KVM machine or unit-tier `mod tests`.
#[cfg(feature = "test-util")]
pub mod test_util {
    use super::{
        admit_guest_reference, apply_guest_launch, is_safe_guest_reference, pending, unavailable,
        LaunchKind, Path, PathBuf, Protocol, ProtocolError, RuntimeDefinition, SandboxLaunch,
        SandboxLoginContext, SandboxNetwork, SandboxRecipe, SandboxStart, SessionId,
        GUEST_LAUNCH_DIR, LOGIN_PLACEHOLDER,
    };

    /// Guest directory where launch hook scripts and settings are written.
    pub const LAUNCH_DIR: &str = GUEST_LAUNCH_DIR;
    /// Fixed placeholder substituted for `{placeholder}` in recipe templates.
    pub const PLACEHOLDER: &str = LOGIN_PLACEHOLDER;

    /// Result of applying a recipe guest launch through [`apply_guest_launch`].
    #[derive(Debug, Clone)]
    pub struct LaunchSnapshot {
        /// Guest files persisted to `guest-files.json` as `(path, bytes, mode)`.
        pub files: Vec<(String, Vec<u8>, u32)>,
        /// Computed `start.guest_args`.
        pub args: Vec<String>,
        /// Computed `start.guest_env`.
        pub env: Vec<(String, String)>,
    }

    /// Whether `value` satisfies the guest native-reference format rules.
    #[must_use]
    pub fn is_safe_reference(value: &str) -> bool {
        is_safe_guest_reference(value)
    }

    /// Whether a guest native-reference hook report would be admitted.
    #[must_use]
    pub fn admit_reference(
        sandboxed: bool,
        ref_kind: crate::agent::SessionRefKind,
        value: &str,
        already_recorded: bool,
    ) -> bool {
        admit_guest_reference(sandboxed, ref_kind, value, already_recorded)
    }

    /// Exercises [`apply_guest_launch`] for create or resume and reads back the
    /// persisted `guest-files.json` written by `host.write_guest_files`.
    ///
    /// # Errors
    ///
    /// Returns any error produced by [`apply_guest_launch`] or reading back
    /// `guest-files.json`.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors apply_guest_launch parameters for contract testing"
    )]
    pub fn apply_launch_snapshot(
        host: &crate::sandbox_host::SandboxHost,
        id: &SessionId,
        is_resume: bool,
        definition: &RuntimeDefinition,
        recipe: &SandboxRecipe,
        launch_cwd: &Path,
        login: Option<(pohunek_sandbox::login::Source, Protocol, Option<String>)>,
        frozen_args: &[String],
        assigned_argv: &[String],
    ) -> Result<LaunchSnapshot, ProtocolError> {
        let mut start = SandboxStart {
            info: pending(SandboxNetwork::Public),
            launch: SandboxLaunch {
                instance: id.0.clone(),
                supervisor: PathBuf::from("/nonexistent/pohunek-sandbox"),
                arguments: Vec::new(),
            },
            guest_program: Some("/opt/test-agent/bin/agent".to_owned()),
            guest_args: Vec::new(),
            guest_env: Vec::new(),
            login_context: login.map(|(source, protocol, model)| SandboxLoginContext {
                source,
                protocol,
                model,
            }),
            launch_kind: if is_resume {
                LaunchKind::Resume
            } else {
                LaunchKind::Create
            },
        };
        let instance_dir = host
            .logins_dir()
            .parent()
            .expect("logins dir sits in sandbox dir")
            .join("state/instances")
            .join(&id.0);
        std::fs::create_dir_all(&instance_dir)
            .map_err(|error| unavailable(error.to_string(), "create instance dir"))?;
        apply_guest_launch(
            host,
            id,
            &mut start,
            definition,
            recipe,
            launch_cwd,
            frozen_args,
            assigned_argv,
        )?;
        let written = pohunek_sandbox::firecracker::read_guest_files(&instance_dir)
            .map_err(|error| unavailable(error.to_string(), "check guest-files.json"))?;
        Ok(LaunchSnapshot {
            files: written
                .into_iter()
                .map(|file| (file.path, file.bytes, file.mode))
                .collect(),
            args: start.guest_args,
            env: start.guest_env,
        })
    }
}
