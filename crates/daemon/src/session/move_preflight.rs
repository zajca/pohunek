//! `handover.check` on the target: everything that stands in the way of a move,
//! found before the source stops anything.
//!
//! The check reads only. It writes no record, ref or staged data; the scratch
//! directory it needs to list commits is removed with it. Every probe that
//! fails becomes a finding, so one answer names them all.

// Rust guideline compliant 2026-06-26

use std::fmt::Write as _;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use protocol::CustodyState;
use sha2::{Digest, Sha256};

use protocol::{
    HandoverCheckParams, HandoverCheckResult, MoveFinding, MoveRequestedBy, MoveTargetLimits,
    ProjectInfo, ProtocolError, SessionId,
};
use tokio::sync::Semaphore;

use super::custody::checked_move_ids;
use super::move_archive::awaits_archive;
use super::SessionRegistry;
use crate::agent::host::{self, FolderLayout, TrustState};
use crate::agent::profile::{OptionRequest, ResolvedAgent};
use crate::checkpoint::{missing_filters, ContentError};
use crate::runtime::environment::effective_variable;
use crate::session_move::repository;
use crate::store::MoveRole;

/// Login checks that run at once: a peer triggers them.
static LOGIN_CHECKS: Semaphore = Semaphore::const_new(2);
/// Claude keeps a conversation in a folder named after the worktree path, and a
/// longer path is stored under a name this daemon cannot derive.
const MAX_SLUG_PATH_UNITS: usize = 200;

/// The digest of a profile's launch arguments, compared between the hosts.
pub(crate) fn launch_args_digest(args: &[String]) -> String {
    let mut hasher = Sha256::new();
    for arg in args {
        hasher.update(arg.len().to_le_bytes());
        hasher.update(arg.as_bytes());
    }
    let mut digest = String::from("sha256:");
    for byte in hasher.finalize() {
        let _ = write!(digest, "{byte:02x}");
    }
    digest
}

/// Bytes free on the file system that holds `path`, or its nearest existing
/// ancestor.
fn free_bytes(path: &Path) -> Option<u64> {
    let existing = path.ancestors().find(|ancestor| ancestor.exists())?;
    let stats = rustix::fs::statvfs(existing).ok()?;
    Some(stats.f_bavail.saturating_mul(stats.f_frsize))
}

/// The login check a runtime package declares.
#[derive(Clone, Copy)]
struct LoginCheck<'a> {
    args: &'a [String],
    conclusive: bool,
}

/// Whether the check exits successfully in time. A check that hangs is killed
/// with every process it started.
async fn run_login_check(mut command: tokio::process::Command, limit: Duration) -> bool {
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    let group = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(rustix::process::Pid::from_raw);
    let waited = tokio::time::timeout(limit, child.wait()).await;
    if let Some(group) = group {
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    }
    matches!(waited, Ok(Ok(status)) if status.success())
}

/// Creates the directory of the move data, private to the owner.
fn create_private(dir: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// Blocks a move the limits or the disk of this host cannot take.
async fn check_space(
    move_id: &str,
    size: u64,
    limits: pohunek_service_config::MoveLimits,
    staging_root: &Path,
    findings: &mut Findings,
) {
    if size > limits.max_move_bytes {
        findings.block(
            "move_too_large",
            "the content is larger than one move may be; raise max_move_bytes under [move] in \
             its service.toml",
        );
    }
    let (root, move_id) = (staging_root.to_path_buf(), move_id.to_owned());
    let measured = tokio::task::spawn_blocking(move || {
        let used = crate::checkpoint::claimed_elsewhere(&root, &move_id).ok()?;
        Some((used, free_bytes(&root)?))
    })
    .await;
    let Ok(Some((used, free))) = measured else {
        findings.block(
            "staging_unreadable",
            "the move data directory cannot be measured; run `pohunek doctor` there",
        );
        return;
    };
    if size > limits.max_staging_bytes.saturating_sub(used) {
        findings.block(
            "staging_full",
            "the staging limit is used up; raise max_staging_bytes under [move] in its \
             service.toml",
        );
    }
    if size > free {
        findings.block(
            "disk_full",
            "the disk is too full; free space there, then run this again",
        );
    }
}

/// What the target knows about one move before it starts.
#[derive(Debug, Default)]
struct Findings {
    blockers: Vec<MoveFinding>,
    warnings: Vec<MoveFinding>,
}

impl Findings {
    fn block(&mut self, code: &str, detail: impl Into<String>) {
        self.blockers.push(MoveFinding {
            code: code.to_owned(),
            detail: detail.into(),
            names: Vec::new(),
            count: None,
            on_target: false,
        });
    }

    fn warn(&mut self, code: &str, detail: impl Into<String>) {
        self.warnings.push(MoveFinding {
            code: code.to_owned(),
            detail: detail.into(),
            names: Vec::new(),
            count: None,
            on_target: false,
        });
    }
}

impl SessionRegistry {
    /// Lists what stands in the way of the move `params` describes.
    ///
    /// # Errors
    ///
    /// Returns the store error; a probe that fails is a finding instead.
    ///
    /// `staging_root` is the directory of the daemon's move data.
    pub async fn preflight_incoming(
        &self,
        params: &HandoverCheckParams,
        host_id: String,
        staging_root: &Path,
    ) -> Result<HandoverCheckResult, ProtocolError> {
        let limits = self.inner.config.move_limits;
        checked_move_ids(&params.session_id, &params.move_id, params.epoch_to)?;
        let mut findings = Findings::default();
        self.expire_incoming_moves(Some(&params.session_id)).await;
        self.check_ownership(params, &mut findings).await?;
        let project = self.check_project(params, &mut findings).await;
        if let Some(project) = project.as_ref() {
            if let Some(detail) = self.arrival_refusal(&project.id, &project.repo_root).await {
                findings.block("sandbox_required", detail);
            }
        }
        self.check_agent(params, &mut findings).await;
        check_space(
            &params.move_id,
            params.size_bytes,
            limits,
            staging_root,
            &mut findings,
        )
        .await;
        self.check_folder_trust(params, project.as_ref(), &mut findings)
            .await;
        if let Some(project) = project.as_ref() {
            self.check_hooks(params, project, &mut findings).await;
        }
        if let Some(project) = project.as_ref() {
            self.check_filters(params, &project.repo_root, staging_root, &mut findings)
                .await;
        }
        let repo = project.map(|project| project.repo_root);
        let branch = match repo.as_deref() {
            Some(repo) => {
                self.predict_branch(params, repo, staging_root, &mut findings)
                    .await
            }
            None => None,
        };
        let haves = match repo {
            Some(repo) => self.commits_of(repo, staging_root, &mut findings).await,
            None => Vec::new(),
        };
        Ok(HandoverCheckResult {
            host_id,
            blockers: findings.blockers,
            warnings: findings.warnings,
            limits: MoveTargetLimits {
                max_part_bytes: limits.max_part_bytes,
                max_move_bytes: limits.max_move_bytes,
            },
            haves,
            branch,
            prepared_commit: self
                .held_preparation(&params.session_id, &params.source_host_id)
                .await,
        })
    }

    /// Refuses content under a filter this repository has no driver for: the
    /// files arrive as they stand on the source, so a commit here would store
    /// them without it.
    async fn check_filters(
        &self,
        params: &HandoverCheckParams,
        repo: &Path,
        staging_root: &Path,
        findings: &mut Findings,
    ) {
        if params.filters.is_empty() {
            return;
        }
        let context = self.move_context().await;
        let (repo, root, filters) = (
            repo.to_path_buf(),
            staging_root.to_path_buf(),
            params.filters.clone(),
        );
        let missing = tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&root).map_err(ContentError::io("open the move data"))?;
            missing_filters(&context, &repo, &root, &filters)
        })
        .await;
        match missing {
            Ok(Ok(missing)) if missing.is_empty() => {}
            Ok(Ok(missing)) => findings.block(
                "filter_not_configured",
                format!(
                    "the worktree uses the git filter `{}`, which the repository there does not \
                     configure; set it up there first (for git-crypt, `git-crypt unlock`)",
                    missing.join("`, `")
                ),
            ),
            _ => findings.block(
                "filter_not_configured",
                "the filters of the repository there cannot be read",
            ),
        }
    }

    async fn check_ownership(
        &self,
        params: &HandoverCheckParams,
        findings: &mut Findings,
    ) -> Result<(), ProtocolError> {
        for (code, detail) in self
            .incoming_blockers(&params.session_id, &params.move_id, params.epoch_to)
            .await?
        {
            findings.block(code, detail);
        }
        Ok(())
    }

    /// Why this host cannot take `session_id` at `epoch_to` with the move
    /// `move_id`: each reason's code and text.
    pub(super) async fn incoming_blockers(
        &self,
        session_id: &SessionId,
        move_id: &str,
        epoch_to: u64,
    ) -> Result<Vec<(&'static str, &'static str)>, ProtocolError> {
        let mut blockers = Vec::new();
        let id = session_id.0.clone();
        let owned = self
            .with_store(move |store| store.highest_owned_epoch(&id))
            .await?;
        if epoch_to <= owned {
            blockers.push((
                "epoch_stale",
                "a newer copy of the session is recorded there; look at it on that host",
            ));
        }
        let running = self.load_moves().await?.into_iter().any(|record| {
            record.session_id == session_id.0
                && record.move_id != move_id
                && record.role == MoveRole::Target
                && record.outcome.is_none()
        });
        if running {
            blockers.push((
                "move_running",
                "another move of the session is open there; wait for it to end",
            ));
        }
        // The move back installs the only copy of the conversation.
        let custody = self
            .inner
            .sessions
            .read()
            .await
            .get(session_id)
            .and_then(|entry| entry.custody.as_deref().cloned());
        let unarchived = self
            .load_moves()
            .await?
            .iter()
            .any(|record| awaits_archive(custody.as_ref(), record));
        if unarchived {
            blockers.push((
                "archive_pending",
                "the conversation it sent is not put away yet; restart its daemon, then run this \
                 again",
            ));
        }
        let sessions = self.inner.sessions.read().await;
        // Only a copy another host owns is replaced by a move back.
        if sessions.get(session_id).is_some_and(|entry| {
            !matches!(
                entry.custody.as_deref().map(|custody| custody.state),
                Some(CustodyState::Away | CustodyState::Superseded)
            )
        }) {
            blockers.push((
                "session_owned_here",
                "that host already holds the session; use it there",
            ));
        }
        Ok(blockers)
    }

    /// Which repository hooks of the moved worktree are off here, and whether a
    /// required one refuses the move before anything stops.
    async fn check_hooks(
        &self,
        params: &HandoverCheckParams,
        project: &ProjectInfo,
        findings: &mut Findings,
    ) {
        let (Some(manager), Some(projects)) = (self.inner.worktree.clone(), self.projects()) else {
            return;
        };
        let (id, repo_root) = (project.id.clone(), project.repo_root.clone());
        let (skips, scripts) = (params.skip_repo_hooks, params.hook_scripts.clone());
        let judged = tokio::task::spawn_blocking(move || {
            let record = projects.find_by_id(&id).ok().flatten()?;
            Some(manager.moved_hooks(&record, &repo_root, skips, &scripts))
        })
        .await;
        let Ok(Some(hooks)) = judged else {
            findings.block(
                "projects_unreadable",
                "the project record cannot be read; run `pohunek doctor` there",
            );
            return;
        };
        if let Some(code) = hooks.refused {
            findings.block(
                code,
                if code == "hook_required_skipped" {
                    "hooks.required of this host lists post-create, the session skips the \
                     repository's hooks and the host has no post-create script"
                        .to_owned()
                } else {
                    format!(
                        "hooks.required of this host lists post-create and the repository's \
                         script is not allowed here; `pohunek project hooks {}` there shows the \
                         script and asks to allow it, with --checkout when only another \
                         checkout holds it",
                        project.id
                    )
                },
            );
        }
        if !hooks.off.is_empty() {
            let events: Vec<&str> = hooks.off.iter().map(|event| event.as_str()).collect();
            findings.warn(
                "repo_hooks_off",
                format!(
                    "repository hooks of this checkout are off on this host: {}",
                    events.join(", ")
                ),
            );
        }
    }

    /// Whether the agent would ask about the session's worktree, which shares
    /// the answer of the repository's main checkout.
    async fn check_folder_trust(
        &self,
        params: &HandoverCheckParams,
        project: Option<&ProjectInfo>,
        findings: &mut Findings,
    ) {
        let state = match project.filter(|project| !project.is_bare) {
            Some(project) => self.folder_trust(params, &project.repo_root).await,
            None => TrustState::Unknown,
        };
        let code = match state {
            TrustState::Trusted => return,
            TrustState::NotTrusted => "folder_trust_missing",
            TrustState::Unknown => "folder_trust_unknown",
        };
        if params.requested_by != MoveRequestedBy::Owner || params.unattended {
            findings.block(
                code,
                if state == TrustState::NotTrusted {
                    "nobody can answer the folder trust question of this move; trust the \
                     repository's folder in the agent on this host, or run the move in a \
                     terminal and answer after attaching"
                } else {
                    "nobody can answer a folder trust question of this move, and whether the \
                     agent will ask is unknown; run the move in a terminal and answer after \
                     attaching"
                },
            );
        } else {
            findings.warn(
                code,
                "the agent may ask to trust the folder; attach and answer",
            );
        }
    }

    /// What the configuration the agent would launch with says about `folder`.
    async fn folder_trust(&self, params: &HandoverCheckParams, folder: &Path) -> TrustState {
        let request = OptionRequest::Recorded(&params.agent_options);
        let Ok(agent) = self
            .inner
            .profiles
            .resolve_agent_with(&params.agent, request)
        else {
            return TrustState::Unknown;
        };
        let definition = &agent.definition;
        let (Some(trust), Some(home)) = (
            definition
                .transfer()
                .and_then(|transfer| transfer.trust().cloned()),
            definition.config_home(),
        ) else {
            return TrustState::Unknown;
        };
        let search_path = self.refreshed_search_path().await;
        let Ok(base) = self.launch_base_environment(&search_path) else {
            return TrustState::Unknown;
        };
        let profile_env = agent
            .profile
            .as_ref()
            .map_or(&[][..], |profile| profile.env.as_slice());
        let Some(file) = trust.locate(home, &|name| effective_variable(&base, profile_env, name))
        else {
            return TrustState::Unknown;
        };
        let Some(folder) = folder.to_str().map(str::to_owned) else {
            return TrustState::Unknown;
        };
        tokio::task::spawn_blocking(move || trust.read(&file, &folder))
            .await
            .unwrap_or(TrustState::Unknown)
    }

    /// The registered repository of the move, when exactly one matches.
    async fn check_project(
        &self,
        params: &HandoverCheckParams,
        findings: &mut Findings,
    ) -> Option<ProjectInfo> {
        match self.project_of(&params.repository).await {
            Ok(project) => Some(project),
            Err((code, detail)) => {
                findings.block(code, detail);
                None
            }
        }
    }

    /// The one registered project of the repository `repository`, or the code
    /// and text of why there is none.
    pub(super) async fn project_of(
        &self,
        repository: &str,
    ) -> Result<ProjectInfo, (&'static str, String)> {
        let wanted = repository::identity(repository);
        let Some(projects) = self.projects() else {
            return Err((
                "project_not_registered",
                "that host registers no projects; run `pohunek project add` in a clone there"
                    .to_owned(),
            ));
        };
        let Ok(Ok(listed)) = tokio::task::spawn_blocking(move || projects.list(&[])).await else {
            return Err((
                "projects_unreadable",
                "the project list cannot be read; run `pohunek doctor` there".to_owned(),
            ));
        };
        let mut matching = listed.into_iter().filter(|project| {
            wanted.is_some()
                && project.origin_url.as_deref().and_then(repository::identity) == wanted
        });
        match (matching.next(), matching.next()) {
            (Some(project), None) => Ok(project),
            (None, _) => Err((
                "project_not_registered",
                "the repository is not registered there; run `pohunek project add` in a clone"
                    .to_owned(),
            )),
            (Some(first), Some(second)) => Err((
                "project_ambiguous",
                format!(
                    "several projects there have this repository; keep one, and remove another \
                     with `pohunek project rm {}` or `pohunek project rm {}`",
                    second.id, first.id
                ),
            )),
        }
    }

    /// The profile, package, program and login the session needs here.
    async fn check_agent(&self, params: &HandoverCheckParams, findings: &mut Findings) {
        let request = OptionRequest::Recorded(&params.agent_options);
        let agent = match self
            .inner
            .profiles
            .resolve_agent_with(&params.agent, request)
        {
            Ok(agent) => agent,
            Err(error) => {
                findings.block(
                    "agent_unavailable",
                    format!(
                        "the agent `{}` cannot be used there ({}); add the profile or install its \
                         runtime package",
                        params.agent, error.code
                    ),
                );
                return;
            }
        };
        if agent.base != params.binding.runtime_id {
            findings.block(
                "profile_runtime_differs",
                "the profile of this name runs another runtime there; make the two profiles agree",
            );
            return;
        }
        if agent.definition.binding() != &params.binding {
            findings.warn(
                "package_differs",
                "this host runs another version of the runtime package",
            );
        }
        if self
            .inner
            .profiles
            .runtimes()
            .verify_launchable(&agent.definition)
            .is_err()
        {
            findings.block(
                "runtime_unavailable",
                "the runtime package cannot launch; reinstall it with `pohunek plugin` there",
            );
        }
        let profile_env = agent
            .profile
            .as_ref()
            .map_or_else(Vec::new, |profile| profile.env.as_slice().to_vec());
        if agent
            .profile
            .as_ref()
            .is_some_and(|profile| !profile.secret_env.is_empty())
        {
            findings.block(
                "profile_uses_secret_env",
                "the profile there needs secret variables, which a move cannot supply; use a \
                 profile without secret_env",
            );
        }
        let args = agent
            .profile
            .as_ref()
            .map_or(&[][..], |profile| profile.args.as_slice());
        if params
            .launch_args_digest
            .as_ref()
            .is_some_and(|digest| *digest != launch_args_digest(args))
        {
            findings.warn(
                "launch_arguments_differ",
                "the profile here launches with other arguments",
            );
        }
        let Some(transfer) = agent.definition.transfer() else {
            findings.block(
                "move_runtime_unsupported",
                "the agent's runtime cannot be moved; start a new session there instead",
            );
            return;
        };
        let login = LoginCheck {
            args: transfer.login_check(),
            conclusive: transfer.login_check_conclusive(),
        };
        self.check_program(params, &agent, &profile_env, login, findings)
            .await;
    }

    /// The branch the session would get here, with the length of the worktree
    /// path it gives.
    async fn predict_branch(
        &self,
        params: &HandoverCheckParams,
        repo: &Path,
        staging_root: &Path,
        findings: &mut Findings,
    ) -> Option<String> {
        let search_path = self.refreshed_search_path().await;
        let path = search_path.as_os_str().map(std::ffi::OsStr::to_os_string);
        let limits = self.inner.config.move_limits;
        let (root, repo_path) = (staging_root.to_path_buf(), repo.to_path_buf());
        let (branch, head, move_id) = (
            params.branch.clone(),
            params.head.clone(),
            params.move_id.clone(),
        );
        let kept = self.kept_worktree(&params.session_id).await.ok()?;
        let planned = tokio::task::spawn_blocking(move || {
            create_private(&root).ok()?;
            let context = crate::checkpoint::Context::new(path, limits);
            crate::checkpoint::planned_branch(
                &context,
                &repo_path,
                &root,
                &branch,
                &head,
                &move_id,
                kept.as_ref(),
            )
            .ok()
        })
        .await;
        let Ok(Some((branch, renamed))) = planned else {
            findings.block(
                "branch_unusable",
                "no branch can be made for the session there; look at the branches of the clone",
            );
            return None;
        };
        if renamed {
            findings.warn("branch_renamed", "the session gets a new branch name here");
        }
        self.check_path_length(params, repo, &branch, findings);
        Some(branch)
    }

    /// A runtime whose conversation folder follows from the path takes only a
    /// short one.
    fn check_path_length(
        &self,
        params: &HandoverCheckParams,
        repo: &Path,
        branch: &str,
        findings: &mut Findings,
    ) {
        let request = OptionRequest::Recorded(&params.agent_options);
        let slug_folder = self
            .inner
            .profiles
            .resolve_agent_with(&params.agent, request)
            .is_ok_and(|agent| {
                agent
                    .definition
                    .transfer()
                    .is_some_and(|transfer| transfer.folder() == FolderLayout::CwdSlugV1)
            });
        let Some(worktrees) = self.inner.worktree.as_ref().filter(|_| slug_folder) else {
            return;
        };
        match worktrees.worktree_path(&params.session_id.0, repo, branch) {
            Ok(path) if path.to_string_lossy().encode_utf16().count() > MAX_SLUG_PATH_UNITS => {
                findings.block(
                    "cwd_too_long",
                    "the worktree path there would be too long; use a shorter branch name or \
                     repository path",
                );
            }
            Ok(_) => {}
            Err(_) => findings.block(
                "branch_unusable",
                "the branch name gives no worktree path there; rename the branch",
            ),
        }
    }

    async fn check_program(
        &self,
        params: &HandoverCheckParams,
        agent: &ResolvedAgent,
        profile_env: &[(String, String)],
        login: LoginCheck<'_>,
        findings: &mut Findings,
    ) {
        let search_path = self.refreshed_search_path().await;
        let Ok(base) = self.launch_base_environment(&search_path) else {
            findings.block(
                "launch_environment_unavailable",
                "no launch environment can be built; run `pohunek doctor` there",
            );
            return;
        };
        let environment =
            host::ProbeEnvironment::for_launch(&base, profile_env, search_path.as_os_str());
        let program = agent.profile.as_ref().map_or_else(
            || agent.definition.program().as_str().to_owned(),
            |profile| profile.program.clone(),
        );
        let resolved = program.clone();
        let launch_path = environment.search_path.clone();
        let definition = std::sync::Arc::clone(&agent.definition);
        let probed = tokio::task::spawn_blocking(move || {
            host::validate_launch_runtime(&definition, host::Spawn::Program(&program), &environment)
        })
        .await;
        let validated = match probed {
            Ok(Ok(validated)) => validated,
            Ok(Err(error)) => {
                findings.block(
                    &error.code,
                    "the agent program cannot run there; run `pohunek doctor` there",
                );
                return;
            }
            Err(_) => {
                findings.block(
                    "agent_probe_failed",
                    "the agent program cannot be probed; run `pohunek doctor` there",
                );
                return;
            }
        };
        if validated.is_none() {
            findings.warn(
                "program_not_probed",
                "the runtime declares no probe of its program",
            );
        }
        let Some(validated) = validated.or_else(|| {
            crate::agent::ValidatedLaunchProgram::resolve(&resolved, launch_path.as_deref())
        }) else {
            findings.block(
                "agent_binary_missing",
                "the agent program is not installed there; install it, then run this again",
            );
            return;
        };
        let there = params
            .program_version
            .as_deref()
            .and_then(package::version_probe::ProbeVersion::parse_prerelease);
        match (validated.version(), there) {
            (Some(here), Some(there)) if *here < there => findings.block(
                "runtime_older",
                "the agent program there is older than this one; update it there",
            ),
            (Some(_), Some(_)) => {}
            _ => findings.warn(
                "version_not_compared",
                "the versions of the agent program cannot be compared",
            ),
        }
        if login.args.is_empty() {
            findings.warn("login_not_checked", "whether a login exists is not checked");
            return;
        }
        let mut command = tokio::process::Command::new(validated.as_path());
        command
            .args(login.args)
            .env_clear()
            .envs(base.iter())
            .envs(profile_env.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true);
        let passed = {
            let _permit = LOGIN_CHECKS.acquire().await;
            run_login_check(command, self.inner.config.move_login_check_timeout).await
        };
        if passed {
            return;
        }
        if login.conclusive {
            findings.block(
                "login_missing",
                "the agent is not logged in there; log in on that host, then run this again",
            );
        } else {
            findings.warn("login_unconfirmed", "the login check of the agent failed");
        }
    }

    /// The commits of `repo`, or none when they cannot be listed: the source
    /// then sends more.
    async fn commits_of(
        &self,
        repo: PathBuf,
        staging_root: &Path,
        findings: &mut Findings,
    ) -> Vec<String> {
        let search_path = self.refreshed_search_path().await;
        let root = staging_root.to_path_buf();
        let limits = self.inner.config.move_limits;
        let path = search_path.as_os_str().map(std::ffi::OsStr::to_os_string);
        let listed = tokio::task::spawn_blocking(move || {
            let context = crate::checkpoint::Context::new(path, limits);
            create_private(&root).ok()?;
            crate::checkpoint::target_haves(&context, &repo, &root).ok()
        })
        .await;
        let Ok(Some(haves)) = listed else {
            findings.warn(
                "commits_not_listed",
                "the whole history of the branch will be sent",
            );
            return Vec::new();
        };
        haves
    }
}
