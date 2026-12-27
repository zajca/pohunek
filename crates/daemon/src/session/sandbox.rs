//! What the daemon decides about sandboxed sessions.
//!
//! A request for a sandbox never ends in an agent on the host: what the daemon
//! cannot run in a sandbox it refuses.

// Rust guideline compliant 2026-12-22

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use pohunek_worker_protocol::SANDBOX_STOP_GRACE;

use protocol::{
    ErrorClass, ProtocolError, SandboxLoginUse, SessionId, SessionInfo, SessionNewParams,
    SessionWarning, SessionWarningKind, SANDBOX_UNAVAILABLE_CODE,
    SESSION_NEW_SANDBOX_UNSUPPORTED_CODE,
};

use super::{SessionRegistry, SessionRegistryConfig};
use crate::sandbox_host::SandboxHost;
use crate::sandbox_policy::Requirer;

mod diff;
#[cfg(feature = "test-util")]
mod follow;
mod remove;
mod repository;
mod results;
mod resume;
mod survivors;
mod take;

pub(super) use remove::holds_work;

/// The sandbox of this daemon's host, when it runs sandboxed sessions.
pub(super) type Slot = OnceLock<Arc<SandboxHost>>;

impl SessionRegistryConfig {
    /// The stop grace of a generation: the program of a sandboxed one gets the
    /// configured grace too, and its machine the time to end with its disk
    /// synced on top.
    pub(super) fn stop_grace_of(&self, sandboxed: bool) -> Duration {
        if sandboxed {
            self.stop_grace.saturating_add(SANDBOX_STOP_GRACE)
        } else {
            self.stop_grace
        }
    }

    /// How long the service manager leaves the worker of a sandbox to stop it:
    /// the stop's grace, the wait for the root after a forced kill, the
    /// terminal commit, and as long again as the kill wait for a connected
    /// daemon to acknowledge.
    pub(super) fn sandbox_exit_timeout(&self) -> Duration {
        self.stop_grace_of(true)
            .saturating_add(self.kill_reap_deadline.saturating_mul(2))
            .saturating_add(self.terminal_commit_wait)
    }

    /// Longest the daemon waits for a worker to answer a stop.
    ///
    /// A worker's stop waits one grace for the process group after `SIGTERM`
    /// and, up to the kill reap deadline, for the root after `SIGKILL`. Its
    /// marker sweep then waits a grace after `SIGTERM`, a grace after
    /// `SIGKILL` and up to a grace re-reading unreadable markers, before the
    /// terminal-commit wait. A worker silent past all of them and the headroom
    /// is frozen; the bound is deliberately generous because only a frozen
    /// worker ever reaches it.
    pub(crate) fn worker_stop_bound(&self, sandboxed: bool) -> Duration {
        let grace = self.stop_grace_of(sandboxed);
        grace
            .saturating_mul(4)
            .saturating_add(self.kill_reap_deadline.max(grace))
            .saturating_add(self.terminal_commit_wait)
            .saturating_add(self.worker_stop_headroom)
    }
}

impl SessionRegistry {
    /// Refuses a launch on the host of a registered session that has a sandbox.
    ///
    /// The launch of a new session asks this before the session is registered,
    /// so it reads memory only.
    ///
    /// # Errors
    ///
    /// Returns `sandbox_unavailable` for such a session.
    pub(super) async fn refuse_host_launch(&self, id: &SessionId) -> Result<(), ProtocolError> {
        if self.registered_with_sandbox(id).await == Some(true) {
            return Err(not_startable());
        }
        Ok(())
    }

    /// Whether the registered session `id` has a sandbox.
    pub(super) async fn registered_with_sandbox(&self, id: &SessionId) -> Option<bool> {
        let sessions = self.inner.sessions.read().await;
        sessions.get(id).map(|entry| entry.info.sandbox.is_some())
    }

    /// The sandbox of this host, or `None` for a daemon that runs none.
    pub(crate) fn sandbox_host(&self) -> Option<Arc<SandboxHost>> {
        self.inner.sandbox.get().cloned()
    }

    /// Lets this registry set up and report the sandbox of `config`.
    ///
    /// Only a test build has this: neither a setting nor the environment turns
    /// sandboxed sessions on in a release.
    #[cfg(feature = "test-util")]
    pub fn enable_sandbox(&self, config: crate::sandbox_host::SandboxHostConfig) {
        self.enable_sandbox_host(Arc::new(SandboxHost::new(config)));
    }

    /// Lets this registry set up and report the given pre-configured sandbox
    /// host (for example one whose downloads are pinned to fixture files).
    #[cfg(feature = "test-util")]
    pub fn enable_sandbox_host(&self, host: Arc<SandboxHost>) {
        // The first configuration stays.
        if self.inner.sandbox.set(host).is_ok() {
            self.follow_sandboxed_sessions();
        }
    }
}

impl SessionRegistry {
    /// Whether evidence for `cwd` read at `observed_at` moves the session.
    ///
    /// None moves a sandboxed session: its directory is a path in the guest,
    /// which the host never resolves.
    pub(super) async fn cwd_update_needed(
        &self,
        id: &SessionId,
        cwd: &Path,
        observed_at: Instant,
    ) -> bool {
        let sessions = self.inner.sessions.write().await;
        sessions.get(id).is_some_and(|entry| {
            entry.info.sandbox.is_none() && super::cwd_evidence_moves(entry, cwd, observed_at)
        })
    }

    /// Where the owner's own hooks of a sandboxed session run: the home, since
    /// the session's directory is in its guest.
    pub(super) fn home_of_host_hooks(&self) -> PathBuf {
        match self.sandbox_host() {
            Some(host) => host.home().to_path_buf(),
            None => std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from),
        }
    }
}

/// Admits a `session.new` before anything is created for it.
///
/// # Errors
///
/// Returns `session_new_sandbox_unsupported` for a request that asks for a
/// sandbox of a daemon that runs none, and `bad_request` for a request that
/// names a sandbox login for a session that runs in no sandbox.
pub(super) fn admit(params: &SessionNewParams, sandboxes: bool) -> Result<(), ProtocolError> {
    if params.sandbox && !sandboxes {
        return Err(ProtocolError::new(
            ErrorClass::Daemon,
            SESSION_NEW_SANDBOX_UNSUPPORTED_CODE,
            "sandboxed sessions are not available in this release",
            Some("start the session without a sandbox".to_owned()),
        ));
    }
    // Refused before a session id is spent and before the request is claimed:
    // a login without a sandbox is not a session.
    super::sandbox_create::check_login(params)?;
    Ok(())
}

fn starts_at(root: &Path) -> SessionWarning {
    SessionWarning {
        kind: SessionWarningKind::SandboxStartsAtRoot,
        message: format!(
            "the sandbox starts at the root of the checkout, {}",
            root.display()
        )
        .escape_debug()
        .to_string(),
        detail: None,
    }
}

/// `HEAD` names what is checked out; git takes no branch of that name.
pub(super) fn refuse_head_as_branch(branch: &str) -> Result<(), ProtocolError> {
    if branch != "HEAD" {
        return Ok(());
    }
    Err(ProtocolError::new(
        ErrorClass::Runtime,
        "invalid_branch",
        "`HEAD` names what is checked out, not a branch".to_owned(),
        Some("give another name with `--branch`".to_owned()),
    ))
}

pub(super) fn not_startable() -> ProtocolError {
    unavailable("this daemon cannot start a session in its sandbox".to_owned())
}

pub(super) fn unavailable(message: String) -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Daemon,
        SANDBOX_UNAVAILABLE_CODE,
        message,
        Some("start a new session without a sandbox".to_owned()),
    )
}

impl SessionRegistry {
    /// Turns `params` into a sandboxed create when its repository requires
    /// one, whatever the client asked for, before anything is made for it.
    /// Returns the warning of a start that moved to the root of its checkout.
    ///
    /// # Errors
    ///
    /// Returns `sandbox_required` when this daemon runs no sandbox or a policy
    /// file cannot be read, and the errors of project resolution.
    pub(super) async fn require_policy(
        &self,
        params: &mut SessionNewParams,
        search_path: &crate::runtime::SearchPath,
    ) -> Result<Option<SessionWarning>, ProtocolError> {
        if params.sandbox {
            return Ok(None);
        }
        // Both reach git below as revisions.
        for (name, what) in [
            (&params.branch, "branch"),
            (&params.base_branch, "base branch"),
        ] {
            if let Some(name) = name {
                crate::worktree::validate_git_ref_arg(name, what)?;
            }
        }
        let mut project = None;
        let directory = match (self.projects(), &params.project) {
            (Some(projects), Some(reference)) => {
                let record = projects.resolve(reference)?;
                project = Some(record.id());
                Some(record.repo_root)
            }
            _ => params.repo.clone().or_else(|| params.cwd.clone()),
        };
        // Without any, the session starts where the daemon runs.
        let Some(directory) = directory.or_else(|| std::env::current_dir().ok()) else {
            return Ok(None);
        };
        let revisions = params
            .branch
            .iter()
            .chain(&params.base_branch)
            .cloned()
            .collect();
        // Without a branch, a start named by `--project` or `--repo` runs in
        // `cwd`, which may belong to another repository.
        let beside = params.cwd.clone().filter(|_| {
            params.branch.is_none() && (params.project.is_some() || params.repo.is_some())
        });
        let requiring = self
            .policy_requires(
                directory.clone(),
                project.clone(),
                revisions,
                true,
                search_path,
            )
            .await?;
        if let Some(requirer) = requiring {
            self.refuse_unmeetable(&requirer).await?;
            params.sandbox = true;
            return self.start_at_the_root(params, search_path).await;
        }
        let Some(cwd) = beside.filter(|cwd| !same_directory(cwd, &directory)) else {
            return Ok(None);
        };
        let Some(requirer) = self
            .policy_requires(cwd.clone(), project, Vec::new(), true, search_path)
            .await?
        else {
            return Ok(None);
        };
        self.refuse_unmeetable(&requirer).await?;
        // The sandbox is of the repository that requires it.
        params.sandbox = true;
        params.project = None;
        params.repo = None;
        let moved = self.start_at_the_root(params, search_path).await?;
        let root = params.cwd.as_deref().unwrap_or(&cwd);
        Ok(moved.or_else(|| Some(starts_at(root))))
    }

    /// Refuses a required sandbox that no setup would give this host, naming
    /// the owner's way out. A host that is only not set up is not refused here.
    async fn refuse_unmeetable(&self, requirer: &Requirer) -> Result<(), ProtocolError> {
        let why = match self.sandbox_host() {
            None => "this daemon runs none".to_owned(),
            Some(host) => {
                let status = host.status().await?;
                if status.state != protocol::SandboxSetupState::Unavailable {
                    return Ok(());
                }
                status
                    .what
                    .unwrap_or_else(|| "this host cannot run one".to_owned())
            }
        };
        Err(crate::sandbox_policy::required(
            &format!("this repository requires a sandbox: {why}"),
            &crate::sandbox_policy::way_out(requirer),
        ))
    }

    /// A sandboxed session starts at the root of a checkout. A client that did
    /// not ask for one may name a directory below it, or a directory beside the
    /// repository that decides anyway.
    async fn start_at_the_root(
        &self,
        params: &mut SessionNewParams,
        search_path: &crate::runtime::SearchPath,
    ) -> Result<Option<SessionWarning>, ProtocolError> {
        if params.repo.is_some() || params.project.is_some() {
            params.cwd = None;
            return Ok(None);
        }
        let Some(cwd) = params.cwd.clone() else {
            return Ok(None);
        };
        let search_path = search_path.clone();
        let detected = self
            .inner
            .background
            .spawn_blocking("sandbox_checkout_root", {
                let cwd = cwd.clone();
                move || crate::project::detect_at(&cwd, &search_path)
            })
            .await
            .map_err(|_join_error| {
                super::runtime_error("sandbox_policy_failed", "finding the checkout panicked")
            })??;
        let Some(detected) = detected.filter(|detected| !detected.is_bare) else {
            return Ok(None);
        };
        let here = std::fs::canonicalize(&cwd).unwrap_or_else(|_| cwd.clone());
        if here == detected.checkout_path {
            return Ok(None);
        }
        params.cwd = Some(detected.checkout_path.clone());
        Ok(Some(starts_at(&detected.checkout_path)))
    }

    /// Refuses to start a program on the host in `directory` when its
    /// repository requires a sandbox. Every host launch passes it, including
    /// one from a session stored before the requirement.
    ///
    /// # Errors
    ///
    /// Returns `sandbox_required`, and the errors of [`Self::require_policy`].
    pub(super) async fn refuse_where_required(
        &self,
        directory: &Path,
        project: Option<&str>,
        record: bool,
        search_path: &crate::runtime::SearchPath,
    ) -> Result<(), ProtocolError> {
        let requiring = self
            .policy_requires(
                directory.to_path_buf(),
                project.map(str::to_owned),
                Vec::new(),
                record,
                search_path,
            )
            .await?;
        let Some(requirer) = requiring else {
            return Ok(());
        };
        self.refuse_unmeetable(&requirer).await?;
        Err(crate::sandbox_policy::required(
            "this repository requires a sandbox, and this session would run on the host",
            &format!(
                "start a new session with --sandbox, or {}",
                crate::sandbox_policy::way_out(&requirer)
            ),
        ))
    }

    /// Why no moved session can start in the project at `repo_root`: it would
    /// run on the host, which the project or its repository does not allow.
    /// `None` when nothing requires a sandbox there.
    pub(super) async fn arrival_refusal(&self, project: &str, repo_root: &Path) -> Option<String> {
        let search_path = self.refreshed_search_path().await;
        let verdict = self
            .policy_requires(
                repo_root.to_path_buf(),
                Some(project.to_owned()),
                Vec::new(),
                false,
                &search_path,
            )
            .await;
        match verdict {
            Ok(None) => None,
            Ok(Some(requirer)) => Some(format!(
                "that repository requires a sandbox there, and a moved session runs on the \
                 host; {}",
                crate::sandbox_policy::way_out(&requirer)
            )),
            Err(error) => Some(error.msg),
        }
    }

    async fn policy_requires(
        &self,
        directory: PathBuf,
        project: Option<String>,
        revisions: Vec<String>,
        record: bool,
        search_path: &crate::runtime::SearchPath,
    ) -> Result<Option<Requirer>, ProtocolError> {
        let projects = self.projects();
        let search_path = search_path.clone();
        self.inner
            .background
            .spawn_blocking("sandbox_policy", move || {
                crate::sandbox_policy::requires(
                    projects.as_deref(),
                    &crate::sandbox_policy::Subject {
                        directory: &directory,
                        project_id: project.as_deref(),
                        revisions: &revisions,
                        record,
                    },
                    &search_path,
                )
            })
            .await
            .map_err(|_join_error| {
                super::runtime_error("sandbox_policy_failed", "reading the policy panicked")
            })?
    }
}

/// Whether `a` and `b` name the same directory, avoiding a second policy check
/// when `--repo` or `--project` already resolved to `cwd`.
fn same_directory(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[cfg(test)]
#[path = "sandbox_tests.rs"]
mod tests;

impl SessionRegistry {
    /// Puts what the network of a sandboxed session refused onto `info`, for
    /// the answer of `session.inspect` alone.
    pub(crate) async fn add_refused_connections(&self, info: &mut SessionInfo) {
        let (Some(host), Some(sandbox)) = (self.sandbox_host(), info.sandbox.as_mut()) else {
            return;
        };
        sandbox.refused = host.refused_connections(&info.id.0).await;
    }

    /// Puts what the login of a sandboxed session has served onto `info`, for
    /// the answer of `session.inspect` alone.
    pub(crate) async fn add_login_use(&self, info: &mut SessionInfo) {
        let (Some(host), Some(sandbox)) = (self.sandbox_host(), info.sandbox.as_mut()) else {
            return;
        };
        if sandbox.login.is_none() {
            return;
        }
        sandbox.login_use = host
            .login_usage(&info.id.0)
            .await
            .map(|usage| SandboxLoginUse {
                requests: usage.requests,
                refused: usage.refused,
            });
    }
}
