//! Launch-target resolution (project / in-place / worktree) and PTY registration.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::Path;

use pohunek_worker_protocol::{
    read_frame, DaemonId, Dimensions, FrameKind, Initialize, InitializeLimits, InputPolicy,
    LaunchIdentity as WorkerLaunchIdentity, SecretEnv, SessionId as WorkerSessionId, StopPolicy,
    StreamId, StreamMode, TransactionId, Version,
};

use super::rights::launched_bare;
use super::sandbox_create::{self, SandboxStart};
use super::settle::RescanSignal;
use super::{
    build_pty_command, debug, detect_at, event, host, mpsc, plan_initial_input_delivery,
    runtime_error, timestamp_now, warn, watch, Arc, CancellationToken, CwdAssociation, CwdSource,
    DesiredState, DetectedProject, DetectorConfig, DetectorConfigUpdate, DetectorInputs,
    DetectorScope, InputRules, LaunchCommand, LaunchOpts, Manifest, Mutex, Ordering, PathBuf,
    ProjectRecord, ProtocolError, ResolvedAgent, ResumeBinding, ResumeSnapshot, RuntimeHandle,
    RuntimeHost, RuntimeRecord, RuntimeRef, RuntimeState, RuntimeWatchIdentity, SessionEntry,
    SessionId, SessionInfo, SessionNewParams, SessionRecord, SessionRefKind, SessionRegistry,
    SessionRuntime, SessionState, SessionTransaction, SessionWarning, StateSource, TransactionKind,
    Worker, WorktreeRequest, DEFAULT_WORKER_SUBSCRIBER_BYTES, DEFAULT_WORKER_TERMINAL_RETENTION,
    DEFAULT_WORKER_WRITE_DEDUP_ENTRIES, SESSION_RECORD_SCHEMA_VERSION,
};
use crate::procwatch::{ProcessIdentity, StartIdentity};
use crate::runtime::lifecycle::{
    Generation, LaunchFailure, Lifecycle, LifecycleGuard, PreviousGeneration,
    SUPERVISION_UNAVAILABLE,
};
use crate::store::{CreateRequest, StoredInputRules};
use crate::worktree::HookStderrTail;

/// Everything needed to spawn and register one PTY-backed session, shared by
/// first launch (`create`) and resume (`resume_binding`).
/// The worker supervision an active [`SessionRegistry`] launches with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveSupervision {
    /// Worker executable every new generation runs.
    pub(crate) worker_executable: PathBuf,
    /// Whether workers are native service-manager jobs (`--service-config`)
    /// rather than direct children (`--dev-subprocess`).
    pub(crate) native: bool,
}

/// Input that follows a PTY registration and is delivered only once the agent
/// shows an editable prompt.
///
/// The variant decides what the committed state records: an `--input` prompt is
/// the live `initial_input` marker a client can read, while a crash-recovery
/// note is live-only state ([`super::recovery_note`]) that never reaches the
/// record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FollowUpInput {
    /// The launch carries everything the agent needs.
    None,
    /// The `--input` prompt of a `session new`.
    Initial,
    /// The crash-recovery note of a resumed lost runtime.
    RecoveryNote,
}

impl FollowUpInput {
    /// Whether the detector must keep publishing `input_ready` until the write
    /// is attempted, so a pending follow-up never waits for a stale readiness.
    pub(super) const fn waits_for_input_ready(self) -> bool {
        !matches!(self, Self::None)
    }

    /// Whether the committed record carries the `initial_input` marker.
    pub(super) const fn records_initial_input(self) -> bool {
        matches!(self, Self::Initial)
    }
}

#[derive(Debug)]
pub(super) struct PtySessionSpec {
    pub(super) id: SessionId,
    /// Lifecycle operation that owns this runtime launch.
    pub(super) registration: PtyRegistration,
    /// Owner-set display name, frozen at creation and restored on resume. `None`
    /// shows the session by id.
    pub(super) name: Option<String>,
    /// Resolved agent NAME (a host-profile name, or a bare base-kind name).
    pub(super) agent: String,
    /// Resolved base kind backing the agent (detection/resume/handshake env).
    pub(super) agent_base: RuntimeRef,
    /// Input-framing rules for this session (base-kind defaults, profile-overridden).
    pub(super) input_rules: InputRules,
    /// Frozen structural relaunch snapshot (C.4): launch program/args + the resolved
    /// resume template (`None` ⇒ not resumable). Persisted verbatim so a restart
    /// resumes with the launch-time shape even after the profile changes.
    pub(super) snapshot: ResumeSnapshot,
    /// Detection-manifest override (a profile's `manifest =`), threaded to the
    /// detector at spawn. `None` ⇒ inherit the base kind's manifest. Re-resolved by
    /// agent name on the resume path (never persisted).
    pub(super) manifest_override: Option<Manifest>,
    pub(super) cwd: PathBuf,
    pub(super) cols: u16,
    pub(super) rows: u16,
    pub(super) command: LaunchCommand,
    /// Native id when relaunching a captured session (`None` on first launch).
    pub(super) native_session_id: Option<String>,
    /// Native transcript path when relaunching a path-resuming captured session.
    pub(super) native_session_path: Option<String>,
    /// Project this session belongs to (derived id), when one was resolved.
    pub(super) project_id: Option<String>,
    /// Whether the session's checkout is a linked worktree (`None` if no git).
    pub(super) is_linked_worktree: Option<bool>,
    /// Source repository, when the session is bound to a worktree.
    pub(super) repo: Option<PathBuf>,
    /// Branch checked out in the bound worktree.
    pub(super) branch: Option<String>,
    /// Bound worktree path (equal to `cwd` for worktree sessions).
    pub(super) worktree_path: Option<PathBuf>,
    /// Owner-controlled metadata attached to the session.
    pub(super) metadata: BTreeMap<String, String>,
    /// Origin of the request that created the session, carried unchanged by
    /// every later registration of it.
    pub(super) spawned_by: Option<protocol::SpawnedBy>,
    /// Whether the session skips the in-repo hook layer, carried unchanged by
    /// every later registration of it.
    pub(super) skip_repo_hooks: bool,
    /// Idempotency key of the creating request, carried unchanged by every
    /// later registration of the session.
    pub(super) create_request: Option<Box<CreateRequest>>,
    /// Non-fatal worktree-setup warnings to surface on the session.
    pub(super) warnings: Vec<SessionWarning>,
    /// The association a session created by `project`/`repo` in a directory
    /// outside every repository returns to; a relaunch of the same session in
    /// this daemon run carries the live entry's.
    pub(super) reference_launch: Option<Box<CwdAssociation>>,
    /// Whether an initial input follows the commit; the committed record
    /// then carries the `initial_input` marker until it is delivered.
    pub(super) follow_up: FollowUpInput,
    /// Whether the launch command line carries the first prompt, which the
    /// agent answers without any later input.
    pub(super) prompt_in_argv: bool,
    /// Shared package authority a launch holds until its registration ends,
    /// for launches that pin a package outside the create transaction.
    pub(super) package_authority: Option<crate::packages::OwnedLaunchGuard>,
    /// The search path snapshot of the operation that built this
    /// registration; the worker's base environment follows its manager
    /// `PATH`.
    pub(super) search_path: crate::runtime::SearchPath,
    /// The sandbox this launch runs in.
    pub(super) sandbox: Option<Box<SandboxStart>>,
}

/// `base_branch` only branches a worktree; it is meaningless in-place.
fn refuse_base_without_branch(params: &SessionNewParams) -> Result<(), ProtocolError> {
    if params.base_branch.is_some() && params.branch.is_none() {
        return Err(ProtocolError::bad_request(
            "session.new base_branch requires branch",
        ));
    }
    Ok(())
}

/// The canonical form of `path` when it is an absolute path of an existing
/// directory on this host.
///
/// The canonical path is the one the process tree reports for it, so a later
/// cwd observation of the session compares equal to the launch directory.
async fn canonical_usable_dir(path: &std::path::Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let probe = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        std::fs::canonicalize(&probe)
            .ok()
            .filter(|canonical| canonical.is_dir())
    })
    .await
    .unwrap_or(None)
}

/// Checks the launch directory a caller named for a project-bound session.
///
/// # Errors
///
/// Returns `bad_request` naming the path when it is relative, missing, or not a
/// directory.
async fn validated_launch_dir(cwd: &std::path::Path) -> Result<PathBuf, ProtocolError> {
    if !cwd.is_absolute() {
        return Err(ProtocolError::bad_request(format!(
            "session.new cwd '{}' must be an absolute path on the host",
            cwd.display()
        )));
    }
    canonical_usable_dir(cwd).await.ok_or_else(|| {
        ProtocolError::bad_request(format!(
            "session.new cwd '{}' is not an existing directory on the host",
            cwd.display()
        ))
    })
}

fn next_runtime_generation(
    registration: &PtyRegistration,
) -> Result<protocol::RuntimeGeneration, ProtocolError> {
    match registration {
        PtyRegistration::Create => Ok(protocol::RuntimeGeneration::new(1)),
        PtyRegistration::Recover {
            previous_runtime_generation,
            ..
        } => previous_runtime_generation
            .get()
            .checked_add(1)
            .map(protocol::RuntimeGeneration::new)
            .ok_or_else(|| {
                ProtocolError::new(
                    protocol::ErrorClass::Runtime,
                    "runtime_generation_exhausted",
                    "session runtime generation counter is exhausted",
                    Some("create a new logical session instead of resuming this one".to_owned()),
                )
            }),
    }
}

/// Durable lifecycle context for a PTY runtime launch.
#[derive(Debug, Clone)]
pub(super) enum PtyRegistration {
    /// First runtime of a newly-created logical session.
    Create,
    /// Explicit provider-native recovery of an existing logical session.
    Recover {
        /// Stable transaction identifier persisted before worker replacement.
        transaction_id: String,
        /// Worker generation being replaced, when known.
        previous_worker_id: Option<String>,
        /// Runtime generation being replaced, when known.
        previous_worker_instance_id: Option<String>,
        /// Whether the lost runtime's marker cleanup still needs proof.
        previous_cleanup_unconfirmed: bool,
        /// Worker job being replaced, when the record names one.
        previous_job: Option<Generation>,
        /// Monotonic generation being replaced.
        previous_runtime_generation: protocol::RuntimeGeneration,
        /// Original logical-session creation time.
        created_at: String,
        /// Ordering key of the reference the superseded runtime accepted. The
        /// recovered record keeps it, so the keyed record stays the newer side
        /// of any record-versus-projection reconciliation.
        previous_native_report: Option<Box<crate::store::NativeIdentityOrdering>>,
        /// Cancels reconnect attempts owned by the superseded runtime.
        runtime_watch_cancel: CancellationToken,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LaunchCommandPlan {
    pub(super) command: LaunchCommand,
    pub(super) pending_initial_input: Option<String>,
    /// Whether the first prompt is part of `command`.
    pub(super) prompt_in_argv: bool,
}

/// The resolved launch target for a `session.new`: where the agent runs and the
/// project/worktree metadata to stamp on the session (see
/// [`SessionRegistry::resolve_target`]).
#[derive(Debug)]
pub(super) struct TargetResolution {
    /// Directory the agent is launched in (an in-place checkout or a worktree).
    pub(super) launch_cwd: PathBuf,
    /// Source repository, set for a worktree session.
    pub(super) repo: Option<PathBuf>,
    /// Branch checked out in the bound worktree, set for a worktree session.
    pub(super) branch: Option<String>,
    /// Bound worktree path, set for a worktree session.
    pub(super) worktree_path: Option<PathBuf>,
    /// Project the session belongs to (derived id), when one resolved.
    pub(super) project_id: Option<String>,
    /// Whether the checkout is a linked worktree (`None` if no git identity).
    pub(super) is_linked_worktree: Option<bool>,
    /// Non-fatal worktree-setup warnings to surface on the session.
    pub(super) warnings: Vec<SessionWarning>,
    /// Whether a session created by `project`/`repo` starts in a directory that
    /// provably lies outside every repository, so its reference association
    /// outlives the directory it observes.
    pub(super) reference_outside_repository: bool,
    /// Stderr tails of the failing create hooks among [`Self::warnings`], for
    /// the `session.new` result only.
    pub(super) hook_stderr_tails: Vec<HookStderrTail>,
    /// The commit a `branch_source: remote` worktree was built from, for the
    /// `session.new` result only.
    pub(super) worktree_source: Option<protocol::WorktreeSource>,
    /// The extra ref a `fetch_ref` request pinned, for the `session.new`
    /// result only. Never persisted: binding cleanup deletes the ref.
    pub(super) fetched_ref: Option<protocol::FetchedRef>,
    /// The sandbox of a sandboxed session, whose `launch_cwd` is a path in it.
    pub(super) sandbox: Option<Box<SandboxStart>>,
}

impl TargetResolution {
    /// The association the session returns to outside every repository, when
    /// it was created by reference in a directory outside every repository.
    pub(super) fn reference_launch(&self) -> Option<Box<CwdAssociation>> {
        self.reference_outside_repository.then(|| {
            Box::new(CwdAssociation {
                project_id: self.project_id.clone(),
                is_linked_worktree: self.is_linked_worktree,
                repo: self.repo.clone(),
                branch: self.branch.clone(),
                worktree_path: self.worktree_path.clone(),
            })
        })
    }
}

impl SessionRegistry {
    /// Roll back the worktrees bound for a create whose runtime never ran or
    /// is proven ended, removing each checkout and its binding so the branch
    /// is freed for a retry.
    ///
    /// `git worktree remove --force` deletes uncommitted work, so callers
    /// reach this only when no runtime of the session can still use the
    /// checkout. A checkout that could not be removed keeps its binding
    /// ([`crate::worktree::WorktreeManager::compensate_session`]), so the
    /// caller keeps the session's record and a later reconciliation retries.
    /// Failures are logged and never mask the original launch error. A no-op
    /// when worktree binding is not configured.
    ///
    /// Returns whether the session is left without a worktree or binding:
    /// `false` when a checkout could not be removed or the binding store
    /// could not be read or updated.
    pub(super) async fn cleanup_bound_worktree(&self, id: &SessionId) -> bool {
        let Some(manager) = self.inner.worktree.clone() else {
            return true;
        };
        let session_id = id.0.clone();
        let search_path = self.search_path_snapshot();
        match tokio::task::spawn_blocking(move || {
            // Remove-hook warnings on the rollback path are logged (the launch error
            // is what the caller surfaces).
            let mut hook_warnings = Vec::new();
            let result = manager.compensate_session(&session_id, &search_path, &mut hook_warnings);
            for warning in &hook_warnings {
                warn!(
                    session_id = %session_id,
                    warning = %warning.message,
                    detail = ?warning.detail,
                    "remove hook warning during worktree rollback"
                );
            }
            result
        })
        .await
        {
            Ok(Ok(cleanup)) if cleanup.failed == 0 => {
                if cleanup.attempted() > 0 {
                    debug!(
                        session_id = %id.0,
                        removed = cleanup.removed,
                        "rolled back worktree after a failed launch"
                    );
                }
                true
            }
            Ok(Ok(cleanup)) => {
                warn!(
                    session_id = %id.0,
                    removed = cleanup.removed,
                    failed = cleanup.failed,
                    "worktree rollback left checkouts in place; their bindings are kept"
                );
                false
            }
            Ok(Err(err)) => {
                warn!(
                    session_id = %id.0,
                    error = %err,
                    "failed to roll back worktree after a failed launch"
                );
                false
            }
            Err(_) => {
                warn!(
                    session_id = %id.0,
                    "worktree rollback task panicked"
                );
                false
            }
        }
    }

    /// [`Self::create_outcome`] recording `spawned_by`, the origin of the
    /// creating request, on the new session.
    ///
    /// # Errors
    ///
    /// As [`Self::create`].
    pub async fn create_outcome_spawned_by(
        &self,
        params: SessionNewParams,
        spawned_by: Option<protocol::SpawnedBy>,
    ) -> Result<super::CreateOutcome, ProtocolError> {
        self.create_outcome_asking(params, spawned_by, false).await
    }

    /// Resolve the session's target: the project it belongs to and where the
    /// agent runs (in-place checkout vs a freshly bound worktree), per Decisions
    /// 1 & 3. Runs the blocking git/store work on blocking threads.
    pub(super) async fn resolve_target(
        &self,
        id: &SessionId,
        params: &SessionNewParams,
        fallback_cwd: PathBuf,
        search_path: &crate::runtime::SearchPath,
        ask_repo_hooks: bool,
    ) -> Result<TargetResolution, ProtocolError> {
        refuse_base_without_branch(params)?;

        // The directory the caller named is where an in-place session starts. A
        // project-bound request must name a usable one; without a project
        // reference a directory that is not usable falls through to detection
        // and the launch's own missing-directory report. A worktree session
        // runs in the worktree, so `cwd` does not apply to it.
        let launch_dir = match params.cwd.as_deref() {
            Some(cwd) if params.branch.is_none() => {
                if params.project.is_some() || params.repo.is_some() {
                    Some(validated_launch_dir(cwd).await?)
                } else {
                    canonical_usable_dir(cwd).await
                }
            }
            _ => None,
        };

        // Phase 1: resolve the project (by reference, else by detecting a path).
        let (project, detected) = self.resolve_project(params, search_path).await?;

        // Phase 2: isolation (Decision 3).
        let Some(branch) = params.branch.clone() else {
            // A bare project has no working tree, so an in-place agent would land
            // in the bare git dir (objects/refs, no files) — useless. Refuse and
            // steer to `--branch`, which takes the worktree path below (a worktree
            // can be added off a bare repo). Detection auto-registers a bare repo
            // with `is_bare`, and a `--project` reference carries it too, so this
            // one check covers both ways a bare project reaches an in-place start.
            if project.as_ref().is_some_and(|record| record.is_bare) {
                return Err(ProtocolError::bad_request(
                    "cannot start an in-place session in a bare repository; \
                     use --branch to create a worktree",
                ));
            }
            let by_reference = params.project.is_some() || params.repo.is_some();
            let reference_outside_repository = match launch_dir.clone() {
                Some(dir) if by_reference && project.is_some() => {
                    let search_path = search_path.clone();
                    tokio::task::spawn_blocking(move || {
                        crate::project::detect::confirmed_outside_repository(&dir, &search_path)
                    })
                    .await
                    .unwrap_or(false)
                }
                _ => false,
            };
            let judged = project.clone();
            let mut target = Self::in_place_target(project, detected, fallback_cwd, launch_dir);
            target.reference_outside_repository = reference_outside_repository;
            if let Some(project) = judged.filter(|_| !params.skip_repo_hooks) {
                target.warnings.extend(
                    self.check_hook_answers(
                        project,
                        target.launch_cwd.clone(),
                        None,
                        ask_repo_hooks,
                    )
                    .await?,
                );
            }
            return Ok(target);
        };

        // Worktree-per-session. The source repo is an explicit `--repo`, else the
        // resolved project's main checkout; the base is `--base-branch`, else the
        // project's configured default (`None` ⇒ the repo's HEAD at creation). The
        // project id is stamped onto both the session and the worktree binding.
        let project_id = project.as_ref().map(ProjectRecord::id);
        let repo = params
            .repo
            .clone()
            .or_else(|| project.as_ref().map(|record| record.repo_root.clone()))
            .ok_or_else(|| {
                ProtocolError::bad_request(
                    "session.new branch requires --repo or a resolvable --project",
                )
            })?;
        let base_branch = params
            .base_branch
            .clone()
            .or_else(|| project.as_ref().and_then(|r| r.default_base_branch.clone()));
        let bound = self
            .bind_worktree(
                search_path,
                WorktreeRequest {
                    session_id: id.0.clone(),
                    repo,
                    branch,
                    base_branch,
                    project_id: project_id.clone(),
                    agent: params.agent.clone(),
                    branch_source: params
                        .branch_source
                        .unwrap_or(protocol::BranchSource::Local),
                    on_diverged: params.on_diverged,
                    fetch_ref: params.fetch_ref.clone(),
                    skip_repo_hooks: params.skip_repo_hooks,
                    ask_repo_hooks,
                },
            )
            .await?;
        Ok(TargetResolution {
            launch_cwd: bound.path.clone(),
            repo: Some(bound.repository),
            branch: Some(bound.branch),
            worktree_path: Some(bound.path),
            project_id,
            is_linked_worktree: Some(true),
            warnings: bound.warnings,
            reference_outside_repository: false,
            hook_stderr_tails: bound.stderr_tails,
            worktree_source: bound.source,
            fetched_ref: bound.fetched,
            sandbox: None,
        })
    }

    /// Whether the host's `hooks.required` names `post-create`.
    pub(crate) fn requires_post_create(&self) -> bool {
        self.inner
            .config
            .hook_required
            .contains(&pohunek_service_config::RequiredHook::PostCreate)
    }

    /// Judges the repository scripts a launch in `directory` can fire: the line
    /// it starts with, or `hook_answer_needed` when `ask` is set. A resumed
    /// worktree session names the `repository` of its worktree, whose
    /// `post-remove` script and worktree events count too.
    ///
    /// # Errors
    ///
    /// `hook_answer_needed`.
    pub(crate) async fn check_hook_answers(
        &self,
        project: ProjectRecord,
        directory: PathBuf,
        repository: Option<PathBuf>,
        ask: bool,
    ) -> Result<Option<SessionWarning>, ProtocolError> {
        let requires_post_create = self.requires_post_create();
        tokio::task::spawn_blocking(move || {
            let events: &[protocol::RepoHookKind] = if repository.is_some() {
                &crate::worktree::RESUMED_WORKTREE_EVENTS
            } else {
                &crate::worktree::IN_PLACE_EVENTS
            };
            let gate = crate::worktree::Gate {
                project: &project,
                requires_post_create,
            };
            let repository = repository.as_deref().unwrap_or(&directory);
            crate::worktree::check_directory(&gate, &directory, repository, events, ask)
        })
        .await
        .map_err(|_join_error| {
            runtime_error(
                "hook_check_failed",
                "reading the repository scripts panicked",
            )
        })?
    }

    /// Build the in-place (no-worktree) target: run the agent in the project's
    /// checkout as-is (Decision 3), in `launch_dir` when the caller named one for
    /// a project-bound session, or in `fallback_cwd` when no project resolved.
    ///
    /// A bare project never reaches here: [`Self::resolve_target`] refuses an
    /// in-place start on a bare repo (no working tree to run in) and steers the
    /// caller to `--branch`. So every project passed in has a real checkout.
    fn in_place_target(
        project: Option<ProjectRecord>,
        detected: Option<DetectedProject>,
        fallback_cwd: PathBuf,
        launch_dir: Option<PathBuf>,
    ) -> TargetResolution {
        let (checkout_cwd, project_id, is_linked_worktree) = match (project, detected) {
            // Detected from a path: launch in this work tree's root.
            (Some(record), Some(detected)) => (
                detected.checkout_path,
                Some(record.id()),
                Some(detected.is_linked_worktree),
            ),
            // Resolved by `--project`: the in-place checkout is its main checkout.
            (Some(record), None) => {
                let id = record.id();
                (record.repo_root, Some(id), Some(false))
            }
            // No project: a plain shell in the fallback cwd.
            (None, _) => (fallback_cwd, None, None),
        };
        TargetResolution {
            launch_cwd: launch_dir.unwrap_or(checkout_cwd),
            repo: None,
            branch: None,
            worktree_path: None,
            project_id,
            is_linked_worktree,
            warnings: Vec::new(),
            reference_outside_repository: false,
            hook_stderr_tails: Vec::new(),
            worktree_source: None,
            fetched_ref: None,
            sandbox: None,
        }
    }

    /// Resolve the project this session belongs to, doing the blocking git
    /// detection + store I/O on a blocking thread.
    ///
    /// Order (Decision 1): a `--project <id|label>` reference resolves against the
    /// store (bumping its `last_used_at`); otherwise detect at the explicit
    /// `--repo` path, else — for a local session — the CLI's own `--cwd`,
    /// auto-registering the result. `--project` and `--repo` are mutually exclusive
    /// (rejected earlier by [`validate_new_params`]). An **explicit** `--repo` that
    /// is not a git work tree is an error (no silent fallback to a different dir),
    /// whereas an **implicit** non-git `--cwd` is the normal plain-shell case.
    /// Returns the record and, when detection ran, the [`DetectedProject`] (the
    /// in-place path needs its `checkout_path`/`is_linked_worktree`).
    pub(super) async fn resolve_project(
        &self,
        params: &SessionNewParams,
        search_path: &crate::runtime::SearchPath,
    ) -> Result<(Option<ProjectRecord>, Option<DetectedProject>), ProtocolError> {
        let Some(projects) = self.inner.projects.clone() else {
            // No project subsystem (store unconfigured, e.g. some unit tests): a
            // `--project` reference cannot be honored; otherwise there is simply no
            // project, and worktree binding via `--repo`/`--branch` still works.
            if params.project.is_some() {
                return Err(runtime_error(
                    "projects_not_configured",
                    "the daemon is not configured for projects (no metadata store)",
                ));
            }
            return Ok((None, None));
        };
        let reference = params.project.clone();
        let repo = params.repo.clone();
        let cwd = params.cwd.clone();
        let search_path = search_path.clone();
        tokio::task::spawn_blocking(move || -> Result<_, ProtocolError> {
            // 1. Reference resolves against the store; a session start bumps recency.
            if let Some(reference) = reference {
                let record = projects.resolve(&reference)?;
                let record = projects.touch(&record.git_common_dir)?.unwrap_or(record);
                return Ok((Some(record), None));
            }
            // 2. Explicit --repo: must be a git work tree, else error — never
            // silently launch somewhere else (no-silent-defaults).
            if let Some(repo) = repo {
                let detected = detect_at(&repo, &search_path)?
                    .ok_or_else(|| crate::project::not_a_git_repo(&repo, &search_path))?;
                let record = projects.register(&detected, false)?;
                return Ok((Some(record), Some(detected)));
            }
            // 3. Implicit --cwd (local): a non-git cwd is the normal plain shell.
            let Some(cwd) = cwd else {
                return Ok((None, None));
            };
            let Some(detected) = detect_at(&cwd, &search_path)? else {
                return Ok((None, None));
            };
            let record = projects.register(&detected, false)?;
            Ok((Some(record), Some(detected)))
        })
        .await
        .map_err(|_join_error| {
            runtime_error("project_resolve_failed", "project resolution task panicked")
        })?
    }

    /// Bind (or reuse) a worktree for `(session, repo, branch)` on a blocking
    /// thread. Errors when worktree binding is not configured.
    async fn bind_worktree(
        &self,
        search_path: &crate::runtime::SearchPath,
        request: WorktreeRequest,
    ) -> Result<crate::worktree::WorktreeBound, ProtocolError> {
        let Some(manager) = self.inner.worktree.clone() else {
            return Err(runtime_error(
                "worktree_not_configured",
                "the daemon is not configured for worktree binding",
            ));
        };
        // The manager writes the registry's store itself, so the write gate is
        // taken here and the write is tracked like the registry's own.
        self.store_for_write()?;
        let search_path = search_path.clone();
        self.inner
            .background
            .spawn_blocking("bind_target", move || manager.bind(&request, &search_path))
            .await
            .map_err(|_join_error| {
                runtime_error("worktree_bind_failed", "worktree bind task panicked")
            })?
    }

    /// Returns the worker supervision this registry launches sessions with, or
    /// `None` when it cannot launch workers.
    pub(crate) fn active_supervision(&self) -> Option<ActiveSupervision> {
        self.inner
            .config
            .supervision
            .as_ref()
            .map(|supervision| ActiveSupervision {
                worker_executable: supervision.worker_executable.clone(),
                native: supervision.service_config.is_some(),
            })
    }

    /// What `daemon.doctor` reports about memory bounds and pressure, when the
    /// daemon supervises workers natively.
    pub(crate) fn memory_diagnostics(
        &self,
    ) -> Option<Arc<crate::memory_doctor::MemoryDiagnostics>> {
        self.inner
            .config
            .supervision
            .as_ref()
            .and_then(|supervision| supervision.memory_diagnostics.clone())
    }

    /// The owner of the package lifecycle and of the trust that authorizes
    /// official packages.
    pub(crate) fn package_authority(&self) -> &Arc<crate::packages::PackageAuthority> {
        &self.inner.packages
    }

    /// The `package.*` methods and the integration install, run against this
    /// registry's sessions and profiles.
    #[must_use]
    pub fn packages(&self) -> crate::packages::PackageService {
        self.inner.packages.service(self.clone())
    }

    /// Returns the lifecycle engine, or `worker_backend_required` when this
    /// registry cannot launch workers.
    pub(super) fn lifecycle(&self) -> Result<Lifecycle<'_>, ProtocolError> {
        let config = &self.inner.config;
        match (
            self.inner.launcher.as_ref(),
            config.supervision.as_ref(),
            config.worker_runtime_root.as_deref(),
            config.worker_state_root.as_deref(),
        ) {
            (Some(supervisor), Some(supervision), Some(runtime_root), Some(state_root)) => {
                Ok(Lifecycle {
                    supervisor,
                    tasks: &self.inner.background,
                    config: supervision,
                    runtime_root,
                    state_root,
                    daemon_instance_id: self.daemon_instance_id(),
                    connect_deadline: config.worker_connect_deadline,
                    exchange_deadlines: config.worker_exchange_deadlines,
                    inspector: self.inner.inspector.as_ref(),
                    dialer: self.worker_dialer(),
                })
            }
            _ => Err(runtime_error(
                "worker_backend_required",
                "session launch requires a worker supervisor, durable worker roots, and supervision",
            )),
        }
    }

    /// Refuses a session whose worker socket could never be bound, before
    /// anything of it is written or launched.
    ///
    /// A registry without worker roots has no socket to check; launching
    /// reports that through [`Self::lifecycle`].
    ///
    /// # Errors
    ///
    /// Returns `worker_socket_path_invalid` naming the path and the limit.
    pub(super) fn ensure_worker_socket(&self, id: &SessionId) -> Result<(), ProtocolError> {
        match self.inner.config.worker_runtime_root.as_deref() {
            Some(runtime_root) => {
                crate::runtime::lifecycle::worker_socket(runtime_root, &id.0).map(drop)
            }
            None => Ok(()),
        }
    }

    /// Test-only (M-TEST-UTIL): how many callers hold or wait for the
    /// lifecycle authority of `id`, so a scenario knows that a request waits
    /// behind a step under way.
    #[cfg(feature = "test-util")]
    #[must_use]
    pub fn lifecycle_claims(&self, id: &SessionId) -> usize {
        self.inner.lifecycle_locks.claims(&id.0)
    }

    /// Waits for exclusive lifecycle authority over one session.
    pub(super) async fn lock_lifecycle(&self, id: &SessionId) -> LifecycleGuard {
        self.inner.lifecycle_locks.acquire(&id.0).await
    }

    /// Spawn a PTY for `spec.command`, register the session, and start its
    /// detector and exit watcher. Shared by `create` (first launch) and
    /// `resume_binding` (relaunch after a daemon restart).
    ///
    /// The registration runs as a detached task that owns `guard`, so a caller
    /// dropped after the job was registered (a client disconnect) cannot leave
    /// an untracked job: the task still commits the session or retires the
    /// exact generation ([`Self::run_pty_registration`]).
    ///
    /// # Errors
    ///
    /// Returns the launch error; `runtime_supervision_unavailable` leaves the
    /// session visible as `Reconnecting` for reconciliation.
    pub(super) async fn register_pty_session(
        &self,
        spec: PtySessionSpec,
        guard: LifecycleGuard,
    ) -> Result<SessionInfo, ProtocolError> {
        let registry = self.clone();
        self.spawn_transaction("pty_registration", async move {
            Box::pin(registry.run_pty_registration(spec, guard)).await
        })
        .await
        .map_err(|join_error| {
            if join_error.is_cancelled() {
                // Only a refused spawn is cancelled: the registry has shut down.
                ProtocolError::new(
                    protocol::ErrorClass::Daemon,
                    "daemon_shutting_down",
                    "the daemon is shutting down and accepts no new sessions",
                    Some("retry once the daemon is running again".to_owned()),
                )
            } else {
                runtime_error("session_launch_failed", "session launch task panicked")
            }
        })?
    }

    /// Registers `spec` while holding `guard`, then compensates a failed
    /// first launch.
    ///
    /// A create whose generation is proven ended ([`LaunchFailure::Cleaned`]:
    /// never started, or retired by exact generation) is compensated here,
    /// worktree first and record last
    /// ([`Self::compensate_abandoned_create`]), so the durable record guards
    /// the rollback until it is complete. A generation that may still run
    /// ([`LaunchFailure::Unavailable`]) keeps its worktree, binding, and
    /// `Reconnecting` record; reconciliation compensates it once the job is
    /// proven ended. A recovery never removes its session's worktree.
    ///
    /// # Errors
    ///
    /// Returns the launch error; for a kept worktree it names the checkout
    /// left in place.
    pub(super) async fn run_pty_registration(
        self,
        spec: PtySessionSpec,
        _guard: LifecycleGuard,
    ) -> Result<SessionInfo, ProtocolError> {
        let id = spec.id.clone();
        let creating = matches!(spec.registration, PtyRegistration::Create);
        let worktree_path = spec.worktree_path.clone();
        match Box::pin(self.transact_pty_registration(spec)).await {
            Ok(info) => Ok(info),
            Err(LaunchFailure::Cleaned(mut error)) => {
                if creating && !self.compensate_abandoned_create(&id).await {
                    error.msg = super::unfinished_compensation_message(&error.msg, &id);
                }
                Err(error)
            }
            Err(LaunchFailure::Unavailable(mut error)) => {
                if let (true, Some(path)) = (creating, worktree_path) {
                    error.msg = format!(
                        "{}; session {} keeps its worktree {} until its runtime is proven ended",
                        error.msg,
                        id.0,
                        path.display()
                    );
                }
                Err(error)
            }
        }
    }

    /// The registration transaction of [`Self::run_pty_registration`].
    ///
    /// # Errors
    ///
    /// Returns [`LaunchFailure::Cleaned`] when no runtime of this registration
    /// can be running, and [`LaunchFailure::Unavailable`] when one may still
    /// run, with the session recorded for reconciliation.
    #[expect(
        clippy::too_many_lines,
        reason = "session registration assembles one protocol snapshot plus task handles"
    )]
    async fn transact_pty_registration(
        &self,
        spec: PtySessionSpec,
    ) -> Result<SessionInfo, LaunchFailure> {
        let PtySessionSpec {
            id,
            registration,
            name,
            agent,
            agent_base,
            input_rules,
            snapshot,
            manifest_override,
            cwd,
            cols,
            rows,
            command,
            native_session_id,
            native_session_path,
            project_id,
            is_linked_worktree,
            repo,
            branch,
            worktree_path,
            metadata,
            spawned_by,
            skip_repo_hooks,
            create_request,
            warnings,
            reference_launch,
            follow_up,
            prompt_in_argv,
            package_authority: _package_authority,
            search_path,
            sandbox,
        } = spec;
        if sandbox.is_none() {
            self.refuse_where_required(&cwd, project_id.as_deref(), true, &search_path)
                .await
                .map_err(LaunchFailure::Cleaned)?;
        }
        let sandbox_env = sandbox
            .as_ref()
            .map(|start| start.guest_env.clone())
            .unwrap_or_default();
        let command = match &sandbox {
            Some(start) => sandboxed_command(command, start),
            None => command,
        };

        // A relaunch keeps the key of the session's creating request, which the
        // session's live entry and its durable record both hold.
        let create_request = match (&registration, create_request) {
            (PtyRegistration::Recover { .. }, None) => {
                let live = self
                    .inner
                    .sessions
                    .write()
                    .await
                    .get(&id)
                    .map(|entry| entry.create_request.clone());
                match live {
                    Some(request) => request,
                    None => self
                        .load_durable_session_record(&id)
                        .await
                        .map_err(LaunchFailure::Cleaned)?
                        .and_then(|record| record.create_request),
                }
            }
            (_, request) => request,
        };
        let created_at = match &registration {
            PtyRegistration::Create => timestamp_now(),
            PtyRegistration::Recover { created_at, .. } => created_at.clone(),
        };
        let capabilities = protocol::SessionCapabilities {
            // A sandboxed program starts again on its session disk.
            resume: snapshot.native.is_some() || sandbox.is_some(),
            ..protocol::SessionCapabilities::default()
        };
        let carried_native_report = match &registration {
            PtyRegistration::Create => None,
            PtyRegistration::Recover {
                previous_native_report,
                ..
            } => previous_native_report.clone(),
        };
        let runtime_generation =
            next_runtime_generation(&registration).map_err(LaunchFailure::Cleaned)?;
        let lifecycle = self.lifecycle().map_err(LaunchFailure::Cleaned)?;
        let (transaction_id, transaction_kind, previous_worker_id, previous_worker_instance_id) =
            match &registration {
                PtyRegistration::Create => (
                    format!("create-{}", id.0),
                    TransactionKind::Create,
                    None,
                    None,
                ),
                PtyRegistration::Recover {
                    transaction_id,
                    previous_worker_id,
                    previous_worker_instance_id,
                    previous_cleanup_unconfirmed,
                    previous_job,
                    runtime_watch_cancel,
                    ..
                } => {
                    // The superseded runtime must be proven ended and its job
                    // retired while the durable record still names it, so a
                    // crash here never leaves an unrecorded live generation.
                    runtime_watch_cancel.cancel();
                    tokio::task::yield_now().await;
                    lifecycle
                        .retire_previous(&PreviousGeneration {
                            session_id: id.0.clone(),
                            generation: previous_job.clone(),
                            worker_id: previous_worker_id.clone(),
                        })
                        .await
                        .map_err(|previous| LaunchFailure::Cleaned(previous.into_error()))?;
                    if *previous_cleanup_unconfirmed {
                        self.confirm_recovery_cleanup(
                            &id,
                            previous_job.as_ref(),
                            previous_worker_id.as_deref(),
                            previous_worker_instance_id.as_deref(),
                        )
                        .await
                        .map_err(LaunchFailure::Cleaned)?;
                    }
                    (
                        transaction_id.clone(),
                        TransactionKind::Recover,
                        previous_worker_id.clone(),
                        previous_worker_instance_id.clone(),
                    )
                }
            };
        let generation = Generation::mint(&id.0, lifecycle.config.worker_executable.clone())
            .map_err(LaunchFailure::Cleaned)?;
        let preparing_runtime = SessionRuntime {
            state: RuntimeState::Starting,
            runtime_generation,
            worker_id: None,
            worker_instance_id: None,
            started_at: None,
            last_connected_at: None,
            loss_reason: None,
            exit: None,
            loss_cause: None,
            loss_detected_at: None,
            loss_group: None,
            generation_recorded: None,
        };
        let preparing_info = SessionInfo {
            blocked_kind: None,
            agent_error: None,
            attention_isolated_by: None,
            initial_input: None,
            recovery_note: None,
            activity_epoch: None,
            activity_revision: None,
            id: id.clone(),
            external: Some(false),
            capabilities: capabilities.clone(),
            name: name.clone(),
            agent: agent.clone(),
            agent_base: agent_base.clone(),
            agent_display_name: None,
            cwd: cwd.clone(),
            cwd_source: Some(CwdSource::Launch),
            pid: 0,
            runtime: Some(preparing_runtime),
            cols,
            rows,
            attach_ownership: None,
            state: SessionState::Starting,
            state_source: StateSource::Process,
            activity: None,
            subagents: Vec::new(),
            background: None,
            active_agent: None,
            active_agent_base: None,
            active_agent_pid: None,
            active_agent_session_id: None,
            active_agent_session_path: None,
            native_session_id: native_session_id.clone(),
            native_session_path: native_session_path.clone(),
            native_last_activity_at: None,
            project_id: project_id.clone(),
            project_label: None,
            is_linked_worktree,
            repo: repo.clone(),
            branch: branch.clone(),
            worktree_path: worktree_path.clone(),
            metadata: metadata.clone(),
            spawned_by: spawned_by.clone(),
            skip_repo_hooks,
            warnings: warnings.clone(),
            capability_refusals: None,
            children: None,
            placement: None,
            output_force_closed: false,
            preparation: None,
            custody: None,
            created_at: created_at.clone(),
            updated_at: created_at.clone(),
            ended_at: None,
            exit_code: None,
            agent_options: snapshot.agent_options.clone(),
            sandbox: sandbox.as_ref().map(|start| Box::new(start.info.clone())),
        };
        // The rights are read once, before any runtime exists, so every record
        // of this launch carries the snapshot its entry will hold.
        let bare = launched_bare(&snapshot, &agent, &agent_base);
        let mut launch_rights = self.profile_rights_of_launch(&agent, bare).await;
        // Rights only narrow for a session that moved between hosts.
        if let Some(held) = self.moved_rights(&id).await {
            launch_rights = held.narrowed_by(&launch_rights);
        }
        let mut preparing_record = SessionRecord {
            schema_version: SESSION_RECORD_SCHEMA_VERSION,
            session_id: id.0.clone(),
            desired_state: DesiredState::Running,
            transaction: Some(SessionTransaction {
                id: transaction_id.clone(),
                kind: transaction_kind,
                phase: "preparing".to_owned(),
                previous_worker_id: previous_worker_id.clone(),
                previous_worker_instance_id: previous_worker_instance_id.clone(),
                daemon_instance_id: None,
            }),
            info: preparing_info,
            active_agent_origin: None,
            create_request: create_request.clone(),
            launch_rights: Some(launch_rights.to_record()),
            worker_process: None,
            custody: None,
            native_identity_ordering: carried_native_report.as_deref().cloned(),
            recovery: Some(ResumeBinding {
                session_id: id.0.clone(),
                name: name.clone(),
                agent: agent.clone(),
                agent_base: agent_base.clone(),
                cwd: cwd.clone(),
                cols,
                rows,
                native_session_id: native_session_id.clone(),
                native_session_path: native_session_path.clone(),
                project_id: project_id.clone(),
                is_linked_worktree,
                metadata: metadata.clone(),
                spawned_by: spawned_by.clone(),
                skip_repo_hooks,
                program: snapshot.program.clone(),
                args: snapshot.args.clone(),
                input_rules: StoredInputRules::from(input_rules),
                native_launch: snapshot.native.clone(),
                launch_binding: snapshot.launch_binding.clone(),
                native_reference_provenance: snapshot.reference_provenance,
                profile_revision: snapshot.profile_revision.clone(),
                native_launch_unresolved: false,
                launch_checkout: snapshot.launch_checkout.clone(),
                context_pin: snapshot.context_pin.clone(),
                agent_options: snapshot.agent_options.clone(),
            }),
            runtime: RuntimeRecord {
                state: RuntimeState::Starting,
                worker_id: None,
                worker_instance_id: None,
                service_id: None,
                generation: None,
                executable: None,
                reason: None,
            },
        };
        generation.record_into(&mut preparing_record.runtime);
        self.write_session_record(preparing_record.clone())
            .await
            .map_err(LaunchFailure::Cleaned)?;

        let pinned = self
            .inner
            .profiles
            .runtimes()
            .pinned_definition(&agent_base, &snapshot.launch_binding);
        let launch_name = super::launch_input::launch_name(pinned.as_deref(), name.as_deref());
        let mut default_detector_config = DetectorConfig::for_pinned(
            self.inner.profiles.runtimes(),
            &agent_base,
            &snapshot.launch_binding,
            manifest_override,
        );
        default_detector_config.launch_name.clone_from(&launch_name);
        let runtime_version = command.runtime_version.clone();
        default_detector_config.runtime_version = runtime_version.clone();
        let gate = default_detector_config.authority_gate();
        tracing::info!(
            target: "session.program_status.gate",
            session = %id.0,
            runtime = %agent_base,
            runtime_version = ?gate.runtime_version.map(|version| version.to_string()),
            authority_from = ?gate.authority_from.map(|version| version.to_string()),
            gate_open = gate.open,
            reason = gate.reason.as_str(),
            answer_probe = default_detector_config.answers_program_status_probe(),
            "program-status authority gate evaluated"
        );
        let hook_schema = self.session_hook_schema(&agent_base, &snapshot.launch_binding);
        let answers_program_status_probe = default_detector_config.answers_program_status_probe();
        let placement_check = (sandbox.is_none()
            && pinned
                .as_deref()
                .is_some_and(|definition| definition.placement().is_some()))
        .then_some(self.inner.config.placement_check_interval);
        // A runtime that declares owned helpers gets them on the worker's
        // placement check, which only runs when the check is armed.
        let owned_helpers = pinned
            .as_deref()
            .and_then(|definition| definition.placement())
            .map_or_else(Vec::new, |placement| {
                placement
                    .owned_helpers()
                    .iter()
                    .map(|helper| pohunek_worker_protocol::PlacementOwnedHelper {
                        executable: helper.executable().to_owned(),
                        argv1: helper.argv1().to_owned(),
                    })
                    .collect()
            });
        // Held until this function returns: the entry is installed by then,
        // or the launch failed. Callers in `create_transaction` and `resume`
        // already hold a reservation installed before target resolution and
        // binding; update its hook schema (and keep a fallback guard only for
        // direct callers of `register_pty_session`).
        let _fallback_reservation = if self.set_launch_hook_schema(&id, hook_schema) {
            None
        } else {
            Some(
                self.reserve_launch(
                    &id,
                    agent_base.clone(),
                    hook_schema,
                    super::worktree_removal::LaunchPaths {
                        cwd: cwd.clone(),
                        launch_dir: snapshot.launch_checkout.as_ref().map(|lc| lc.cwd.clone()),
                        worktree_path: worktree_path.clone(),
                    },
                    spawned_by.as_ref().map(|s| s.session_id.clone()),
                    Some(cwd.clone()),
                )
                .await
                .map_err(LaunchFailure::Cleaned)?,
            )
        };
        let started = match self
            .start_runtime(
                &lifecycle,
                &generation,
                &id,
                &agent,
                agent_base.clone(),
                hook_schema,
                answers_program_status_probe,
                placement_check,
                owned_helpers,
                snapshot.native_ref_kind(),
                command,
                sandbox_env,
                &transaction_id,
                runtime_generation,
                &search_path,
            )
            .await
        {
            Ok(started) => started,
            Err(cleaned @ LaunchFailure::Cleaned(_)) => return Err(cleaned),
            Err(LaunchFailure::Unavailable(error)) => {
                // The job may still be live; it stays recorded for
                // reconciliation instead of being deleted or killed.
                // The retry is scheduled whether or not the listing was committed.
                preparing_record.worker_process = self
                    .launch_reservation(&id)
                    .and_then(|reservation| reservation.worker_root)
                    .and_then(super::worker_process_record);
                let _persisted = self
                    .insert_unavailable_record(
                        preparing_record,
                        RuntimeState::Reconnecting,
                        SUPERVISION_UNAVAILABLE,
                    )
                    .await;
                self.schedule_supervision_retry(&id);
                return Err(LaunchFailure::Unavailable(error));
            }
        };
        let detector_cancel = self.background_token();
        let procwatch_cancel = self.background_token();
        let runtime_watch_cancel = self.background_token();
        let procwatch_rescan = RescanSignal::new(self.inner.settle.gate(&id));
        let (detector_resize, detector_resize_rx) = watch::channel((rows, cols));
        let (detector_config, detector_config_rx) = watch::channel(DetectorConfigUpdate {
            generation: 0,
            config: self.apply_detector_startup_grace(default_detector_config.clone()),
        });
        let (detector_preview, detector_preview_rx) = mpsc::channel(1);
        let (input_ready_tx, input_ready) = watch::channel(false);
        let initial_input_done = CancellationToken::new();
        if !follow_up.waits_for_input_ready() {
            initial_input_done.cancel();
        }
        let root_pid = started.root_process.pid;

        let now = timestamp_now();
        let mut info = SessionInfo {
            blocked_kind: None,
            agent_error: None,
            attention_isolated_by: None,
            initial_input: None,
            recovery_note: None,
            activity_epoch: None,
            activity_revision: None,
            id: id.clone(),
            external: Some(false),
            capabilities,
            name,
            agent,
            agent_base,
            agent_display_name: None,
            cwd,
            cwd_source: Some(CwdSource::Launch),
            pid: root_pid,
            runtime: started.runtime_info,
            cols,
            rows,
            attach_ownership: None,
            state: SessionState::Running,
            state_source: StateSource::Process,
            activity: None,
            subagents: Vec::new(),
            background: None,
            active_agent: None,
            active_agent_base: None,
            active_agent_pid: None,
            active_agent_session_id: None,
            active_agent_session_path: None,
            native_session_id,
            native_session_path,
            native_last_activity_at: None,
            project_id,
            // Denormalized for display, resolved fresh at `session.list` time.
            project_label: None,
            is_linked_worktree,
            repo,
            branch,
            worktree_path,
            metadata,
            spawned_by,
            skip_repo_hooks,
            warnings,
            capability_refusals: None,
            children: None,
            placement: None,
            output_force_closed: false,
            preparation: None,
            custody: None,
            created_at,
            updated_at: now,
            ended_at: None,
            exit_code: None,
            agent_options: snapshot.agent_options.clone(),
            sandbox: sandbox.as_ref().map(|start| Box::new(start.info.clone())),
        };

        let entry = SessionEntry {
            info: info.clone(),
            activity_revision: 0,
            entry_incarnation: super::next_entry_incarnation(),
            agent_incarnation: 0,
            activity_evidence: VecDeque::new(),
            hook_agent_error: None,
            prompt_acceptances: VecDeque::new(),
            prompt_sequence_seen: None,
            input_gate: Arc::new(Mutex::new(())),
            identity_commit: Arc::new(Mutex::new(())),
            identity_fence: None,
            identity_observed: None,
            pending_activity: None,
            pending_release: None,
            displaced_pending: Vec::new(),
            not_durable_logged: HashSet::new(),
            runtime: started.handle.clone(),
            #[cfg(feature = "test-util")]
            detection_startup_grace: self.inner.config.detection_startup_grace,
            job: Some(generation.clone()),
            generation_malformed: false,
            desired_state: DesiredState::Running,
            detector_cancel: detector_cancel.clone(),
            detector_resize,
            detector_config,
            detector_preview,
            input_ready,
            initial_input_done: initial_input_done.clone(),
            default_detector_config,
            launch_name,
            runtime_version,
            hook_spoke: None,
            probe_answered: answers_program_status_probe,
            pinned,
            procwatch_cancel: procwatch_cancel.clone(),
            runtime_watch_cancel: runtime_watch_cancel.clone(),
            procwatch_rescan: Arc::clone(&procwatch_rescan),
            procwatch_scan: Arc::new(Mutex::new(())),
            stopping: false,
            stop_transaction_id: None,
            input_rules,
            snapshot,
            active_agent: None,
            foreground_process_group: None,
            last_agent_report: None,
            last_native_report: carried_native_report.as_deref().cloned(),
            observed_agents: Vec::new(),
            bound_reporter: None,
            cwd_observed_at: crate::time::now(),
            reference_launch,
            initial_input_owner: follow_up
                .records_initial_input()
                .then(|| self.daemon_instance_id().to_owned()),
            deferred_initial_input: None,
            recovery_note: None,
            create_request,
            root_process: Some(started.root_process),
            worker_root: Some(started.worker_root),
            recorded_worker: super::RecordedWorker::Unrecorded,
            launch_rights: Some(Box::new(launch_rights)),
            custody: None,
        };
        #[cfg(test)]
        self.hold_launch_commit().await;
        let committed_metadata = match Box::pin(self.commit_session_entry(&id, entry)).await {
            Ok(metadata) => metadata,
            Err(error) => {
                self.stop_uncommitted_runtime(&id, &started.handle).await;
                return Err(match lifecycle.abandon(&generation, error).await {
                    cleaned @ LaunchFailure::Cleaned(_) => cleaned,
                    LaunchFailure::Unavailable(error) => {
                        // The half-launched runtime could not be retired, so the
                        // job may still be live; the preparing record stays
                        // classified for reconciliation instead of being deleted
                        // or killed.
                        // The retry is scheduled whether or not the listing was
                        // committed.
                        preparing_record.worker_process =
                            super::worker_process_record(started.worker_root);
                        let _persisted = self
                            .insert_unavailable_record(
                                preparing_record,
                                RuntimeState::Reconnecting,
                                SUPERVISION_UNAVAILABLE,
                            )
                            .await;
                        self.schedule_supervision_retry(&id);
                        LaunchFailure::Unavailable(error)
                    }
                });
            }
        };
        info.metadata = committed_metadata;
        if prompt_in_argv {
            self.inner.turns.note_input(&id);
        }
        match registration {
            PtyRegistration::Create => self.emit(event::SESSION_CREATED, &info),
            PtyRegistration::Recover {
                previous_worker_instance_id,
                ..
            } => self.emit_native_recovered(&info, previous_worker_instance_id),
        }
        let expected = RuntimeWatchIdentity::from_info(&info)
            .expect("committed live runtime has a complete watcher identity");
        self.spawn_detector(DetectorInputs {
            scope: DetectorScope {
                id: id.clone(),
                runtime: expected.clone(),
            },
            output: started.detector_output,
            initial_size: (rows, cols),
            cancel: detector_cancel,
            resize: detector_resize_rx,
            config: detector_config_rx,
            preview: detector_preview_rx,
            input_ready: input_ready_tx,
            initial_input_done,
        });
        self.spawn_procwatch(
            id.clone(),
            expected.clone(),
            started.root_process,
            procwatch_cancel,
            procwatch_rescan,
        );
        match started.handle {
            RuntimeHandle::Worker(worker) => {
                self.spawn_worker_exit_watcher(id, worker, expected, runtime_watch_cancel);
            }
            RuntimeHandle::Unavailable(state) => {
                // The session is committed; its runtime stays for
                // reconciliation.
                return Err(LaunchFailure::Unavailable(
                    super::unavailable_runtime_error(&id, state, None),
                ));
            }
        }
        Ok(info)
    }

    pub(super) async fn commit_session_entry(
        &self,
        id: &SessionId,
        entry: SessionEntry,
    ) -> Result<BTreeMap<String, String>, ProtocolError> {
        let committed = Self::session_record(id, &entry, DesiredState::Running, None);
        // Boxed so the entry does not widen the futures of the callers.
        Box::pin(self.write_record_and_install(id, committed, entry)).await
    }

    async fn stop_uncommitted_runtime(&self, id: &SessionId, runtime: &RuntimeHandle) {
        let RuntimeHandle::Worker(worker) = runtime else {
            return;
        };
        let transaction = format!(
            "rollback-{}",
            self.inner.next_write_id.fetch_add(1, Ordering::Relaxed)
        );
        let Ok(transaction) = TransactionId::new(transaction) else {
            return;
        };
        if let Err(error) = worker.stop(transaction).await {
            warn!(
                session_id = %id.0,
                error = %error,
                "failed to stop an uncommitted session runtime"
            );
        }
    }

    /// Launches `generation` and initializes its worker (commit points 2-4).
    ///
    /// A worker that connected but cannot be initialized is retired by exact
    /// generation before the failure is returned.
    #[expect(
        clippy::too_many_arguments,
        reason = "runtime activation needs the persisted launch and generation identity fields"
    )]
    async fn start_runtime(
        &self,
        lifecycle: &Lifecycle<'_>,
        generation: &Generation,
        id: &SessionId,
        agent: &str,
        agent_base: RuntimeRef,
        hook_schema: Option<&'static pohunek_worker_protocol::HookSchema>,
        answers_program_status_probe: bool,
        placement_check: Option<std::time::Duration>,
        owned_helpers: Vec<pohunek_worker_protocol::PlacementOwnedHelper>,
        reference_kind: Option<SessionRefKind>,
        command: LaunchCommand,
        sandbox_env: Vec<(String, String)>,
        transaction_id: &str,
        runtime_generation: protocol::RuntimeGeneration,
        search_path: &crate::runtime::SearchPath,
    ) -> Result<StartedRuntime, LaunchFailure> {
        // Nothing of the generation exists yet, so a refused directory leaves
        // nothing to retire.
        self.prepare_session_tmpdir(id, &command.env)
            .await
            .map_err(LaunchFailure::Cleaned)?;
        // The machine of a sandbox is ended by its worker, also when the service
        // manager stops the job.
        let main_first = command
            .sandbox
            .is_some()
            .then(|| self.inner.config.sandbox_exit_timeout());
        let worker = lifecycle.launch_stopping(generation, main_first).await?;
        // The worker forks the PTY child during initialization, so its identity
        // is recorded first: a process of the session can reach the control
        // socket before the entry exists, and it is placed below this worker.
        let worker_root = match worker.inspect().await {
            Ok(snapshot) => ProcessIdentity {
                pid: snapshot.worker_process.pid,
                start_identity: StartIdentity::new(snapshot.worker_process.start_identity),
            },
            Err(error) => {
                let error = super::worker_error_to_protocol(error);
                return Err(lifecycle.abandon(generation, error).await);
            }
        };
        self.record_launch_worker(id, worker_root);
        match self
            .initialize_runtime(
                lifecycle,
                worker,
                id,
                agent,
                agent_base,
                hook_schema,
                answers_program_status_probe,
                placement_check,
                owned_helpers,
                reference_kind,
                command,
                sandbox_env,
                transaction_id,
                runtime_generation,
                search_path,
            )
            .await
        {
            Ok(started) => Ok(started),
            Err(error) => Err(lifecycle.abandon(generation, error).await),
        }
    }

    /// The programs whose OSC 7501 probe the worker answers while they run in
    /// the PTY foreground of a session that does not answer it itself: every
    /// installed runtime that opts in with `answer_probe`, identified by the
    /// same `[process]` matchers that find an agent below a shell.
    fn probe_foreground_programs(
        &self,
        own_runtime: &RuntimeRef,
    ) -> Vec<pohunek_worker_protocol::ProcessPatterns> {
        let mut programs = Vec::new();
        let mut serialized = 0_usize;
        for definition in self.inner.profiles.runtimes().registry().definitions() {
            // A runtime that answers for itself needs no foreground match, and
            // a session of that runtime whose manifest opts out must stay silent.
            if definition.runtime_id().as_str() == own_runtime.as_wire()
                || !definition
                    .manifest()
                    .program_status()
                    .is_some_and(crate::detect::ProgramStatusConfig::answer_probe)
            {
                continue;
            }
            let Some(matchers) = definition.manifest().process_matchers() else {
                continue;
            };
            if matchers.is_empty() {
                continue;
            }
            let entry = pohunek_worker_protocol::ProcessPatterns {
                comm: matchers.comm_patterns().map(str::to_owned).collect(),
                cmdline: matchers.cmdline_patterns().map(str::to_owned).collect(),
            };
            // An oversized entry costs only that runtime its nested answers.
            let size = serde_json::to_vec(&entry).map_or(usize::MAX, |bytes| bytes.len());
            if !entry.within_bounds()
                || programs.len() >= pohunek_worker_protocol::MAX_PROBE_FOREGROUND_PROGRAMS
                || serialized.saturating_add(size)
                    > pohunek_worker_protocol::MAX_PROBE_FOREGROUND_JSON_BYTES
            {
                tracing::warn!(
                    runtime = definition.runtime_id().as_str(),
                    "probe foreground program skipped: over the wire bounds"
                );
                continue;
            }
            serialized += size;
            programs.push(entry);
        }
        programs
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "worker initialization carries the persisted launch identity fields and builds the whole runtime record"
    )]
    async fn initialize_runtime(
        &self,
        lifecycle: &Lifecycle<'_>,
        worker: Worker,
        id: &SessionId,
        agent: &str,
        agent_base: RuntimeRef,
        hook_schema: Option<&'static pohunek_worker_protocol::HookSchema>,
        answers_program_status_probe: bool,
        placement_check: Option<std::time::Duration>,
        owned_helpers: Vec<pohunek_worker_protocol::PlacementOwnedHelper>,
        reference_kind: Option<SessionRefKind>,
        command: LaunchCommand,
        sandbox_env: Vec<(String, String)>,
        transaction_id: &str,
        runtime_generation: protocol::RuntimeGeneration,
        search_path: &crate::runtime::SearchPath,
    ) -> Result<StartedRuntime, ProtocolError> {
        // Every launch passes here: one that carries no sandbox runs on the
        // host, which a sandboxed session never does.
        if command.sandbox.is_none() {
            self.refuse_host_launch(id).await?;
        }
        let worker_id = worker.worker_id().await;
        let dimensions = Dimensions::new(command.cols, command.rows)
            .map_err(|error| runtime_error("worker_initialize_invalid", error.to_string()))?;
        let output_history_bytes = u64::try_from(self.inner.config.output_history_limit_bytes)
            .map_err(|error| runtime_error("worker_initialize_invalid", error.to_string()))?;
        let retention_ms = u64::try_from(DEFAULT_WORKER_TERMINAL_RETENTION.as_millis())
            .map_err(|error| runtime_error("worker_initialize_invalid", error.to_string()))?;
        let limits = InitializeLimits::new(
            output_history_bytes,
            DEFAULT_WORKER_SUBSCRIBER_BYTES,
            DEFAULT_WORKER_WRITE_DEDUP_ENTRIES,
            retention_ms,
        )
        .map_err(|error| runtime_error("worker_initialize_invalid", error.to_string()))?;
        let stop_grace = self.inner.config.stop_grace_of(command.sandbox.is_some());
        let stop_grace_ms = u64::try_from(stop_grace.as_millis())
            .map_err(|error| runtime_error("worker_initialize_invalid", error.to_string()))?;
        let kill_reap = self.inner.config.kill_reap_deadline.max(stop_grace);
        let kill_reap_ms = u64::try_from(kill_reap.as_millis())
            .map_err(|error| runtime_error("worker_initialize_invalid", error.to_string()))?;
        let stop_policy = StopPolicy::with_kill_reap(stop_grace_ms, kill_reap_ms)
            .map_err(|error| runtime_error("worker_initialize_invalid", error.to_string()))?;
        let input_stall_ms = u64::try_from(self.inner.config.input_write_stall_timeout.as_millis())
            .map_err(|error| runtime_error("worker_initialize_invalid", error.to_string()))?;
        let input_policy = InputPolicy::new(input_stall_ms)
            .map_err(|error| runtime_error("worker_initialize_invalid", error.to_string()))?;
        let environment = SecretEnv::new(command.env.iter().cloned().collect())
            .map_err(|error| runtime_error("worker_initialize_invalid", error.to_string()))?;
        let base_environment = crate::runtime::environment::base_environment_following(
            &lifecycle.config.environment_allowlist,
            &lifecycle.config.environment_source,
            search_path.manager(),
        )
        .map_err(|error| runtime_error("worker_initialize_invalid", error.to_string()))?;
        // A guest gets the allowed variables of both, recipe/hook variables,
        // and nothing else.
        let (environment, base_environment) = match command.sandbox {
            Some(_) => {
                let guest = sandbox_create::guest_environment(
                    &base_environment,
                    &command.env,
                    &sandbox_env,
                );
                (
                    SecretEnv::new(BTreeMap::new()).map_err(|error| {
                        runtime_error("worker_initialize_invalid", error.to_string())
                    })?,
                    pohunek_worker_protocol::BaseEnv::new(guest).map_err(|error| {
                        runtime_error("worker_initialize_invalid", error.to_string())
                    })?,
                )
            }
            None => (environment, base_environment),
        };
        let transaction_id = TransactionId::new(transaction_id)
            .map_err(|error| runtime_error("worker_initialize_invalid", error.to_string()))?;
        let worker_session_id = WorkerSessionId::new(&id.0)
            .map_err(|error| runtime_error("worker_initialize_invalid", error.to_string()))?;
        let launch_cwd = command.cwd.clone();
        let worker_instance_id = worker
            .initialize(Initialize {
                session_id: worker_session_id,
                transaction_id,
                expected_worker_id: worker_id.clone(),
                daemon_instance_id: Some(DaemonId::new(self.daemon_instance_id()).map_err(
                    |error| runtime_error("worker_initialize_invalid", error.to_string()),
                )?),
                launch: WorkerLaunchIdentity {
                    agent: agent.to_owned(),
                    agent_base: super::agent_kind_label(&agent_base).to_owned(),
                    reference_kind: reference_kind.map(|kind| match kind {
                        SessionRefKind::Id => "id".to_owned(),
                        SessionRefKind::Path => "path".to_owned(),
                    }),
                },
                executable: PathBuf::from(&command.program),
                arguments: command.args,
                cwd: command.cwd,
                dimensions,
                environment,
                base_environment,
                limits,
                stop_policy,
                input_policy,
                hook_protocol_version: Version::new(1)
                    .expect("worker hook protocol version is nonzero"),
                public_protocol_version: protocol::PROTOCOL_VERSION.get(),
                hook_schema: hook_schema.map(|schema| schema.id.to_owned()),
                answers_program_status_probe,
                probe_foreground_programs: if command.sandbox.is_some() {
                    Vec::new()
                } else {
                    self.probe_foreground_programs(&agent_base)
                },
                placement_check_interval_ms: placement_check
                    .map(|interval| u64::try_from(interval.as_millis()))
                    .transpose()
                    .map_err(|error| {
                        runtime_error("worker_initialize_invalid", error.to_string())
                    })?,
                placement_owned_helpers: owned_helpers,
                handshake_file: command.worker_file,
                sandbox: command.sandbox.map(|launch| *launch),
            })
            .await
            .map_err(|error| match error {
                super::WorkerError::Rejected {
                    code: pohunek_worker_protocol::ControlCode::LaunchCwdMissing,
                    ..
                } => launch_cwd_missing_error(
                    &launch_cwd,
                    // The metadata store lives directly in the data directory.
                    self.inner
                        .config
                        .store_path
                        .as_deref()
                        .and_then(std::path::Path::parent)
                        .map(|data_dir| {
                            data_dir.join(pohunek_platform::paths::ASSISTANT_WORKDIR_SUBDIR)
                        })
                        .as_deref(),
                ),
                other => super::worker_error_to_protocol(other),
            })?;
        let snapshot = worker
            .inspect()
            .await
            .map_err(super::worker_error_to_protocol)?;
        let child = snapshot.child_process.ok_or_else(|| {
            runtime_error(
                "worker_initialize_failed",
                format!("worker {} did not report a child process", id.0),
            )
        })?;
        let detector_output = self.open_detector_output(&worker, id).await?;
        let connected_at = timestamp_now();
        Ok(StartedRuntime {
            handle: RuntimeHandle::Worker(worker),
            detector_output,
            root_process: ProcessIdentity {
                pid: child.pid,
                start_identity: StartIdentity::new(child.start_identity),
            },
            worker_root: ProcessIdentity {
                pid: snapshot.worker_process.pid,
                start_identity: StartIdentity::new(snapshot.worker_process.start_identity),
            },
            runtime_info: Some(SessionRuntime {
                state: RuntimeState::Live,
                runtime_generation,
                worker_id: Some(worker_id.to_string()),
                worker_instance_id: Some(worker_instance_id.to_string()),
                started_at: Some(connected_at.clone()),
                last_connected_at: Some(connected_at),
                loss_reason: None,
                exit: None,
                loss_cause: None,
                loss_detected_at: None,
                loss_group: None,
                generation_recorded: None,
            }),
        })
    }
}

/// `command` as a sandboxed session runs it: the guest executable and recipe
/// arguments for an agent, or `/bin/bash` without arguments for `shell`.
fn sandboxed_command(mut command: LaunchCommand, start: &SandboxStart) -> LaunchCommand {
    if let Some(program) = &start.guest_program {
        command.program.clone_from(program);
        command.args.clone_from(&start.guest_args);
    } else {
        sandbox_create::GUEST_SHELL.clone_into(&mut command.program);
        command.args = Vec::new();
    }
    command.worker_file = None;
    command.sandbox = Some(Box::new(start.launch.clone()));
    command
}

/// The refusal of a launch whose working directory does not exist. The hint
/// names the directory; the assistant working directory also names the
/// command that creates it.
pub(super) fn launch_cwd_missing_error(
    cwd: &Path,
    assistant_workdir: Option<&Path>,
) -> ProtocolError {
    let mut hint = format!(
        "the working directory {} does not exist; nothing was started",
        cwd.display()
    );
    // `Path` equality compares components, so a `.` or a repeated or trailing
    // separator in the requested path still names the assistant directory. A
    // `..` is not folded: after a missing or symlinked component it is not the
    // lexical parent.
    if assistant_workdir == Some(cwd) {
        hint.push_str(
            "; `pohunek assistant` creates it (run `pohunek assistant setup` first if the assistant is not installed)",
        );
    }
    ProtocolError::new(
        protocol::ErrorClass::Runtime,
        "session_cwd_missing",
        format!("working directory does not exist: {}", cwd.display()),
        Some(hint),
    )
}

struct StartedRuntime {
    handle: RuntimeHandle,
    detector_output: super::detector::DetectorOutput,
    root_process: ProcessIdentity,
    worker_root: ProcessIdentity,
    runtime_info: Option<SessionRuntime>,
}

impl SessionRegistry {
    pub(super) async fn open_detector_output(
        &self,
        worker: &Worker,
        id: &SessionId,
    ) -> Result<super::detector::DetectorOutput, ProtocolError> {
        let stream_id = StreamId::new(format!("detector-{}", id.0))
            .map_err(|error| runtime_error("worker_detector_failed", error.to_string()))?;
        let data = worker
            .open_data(stream_id, StreamMode::Detector, None)
            .await
            .map_err(super::worker_error_to_protocol)?;
        let (output, receiver) =
            super::detector::DetectorOutput::channel(256, self.inner.settle.gate(id));
        self.spawn_background("detector_output_pump", async move {
            let mut stream = data.stream;
            loop {
                match read_frame(&mut stream).await {
                    Ok(Some(frame)) => {
                        let (header, payload) = frame.into_parts();
                        match header.kind {
                            FrameKind::Replay { .. }
                            | FrameKind::Output { .. }
                            | FrameKind::TerminalSnapshot { .. } => {
                                let _ = output.send(payload);
                            }
                            FrameKind::Gap { .. }
                            | FrameKind::InputAck { .. }
                            | FrameKind::Exit { .. }
                            | FrameKind::Error { .. }
                            | FrameKind::Close { .. }
                            | FrameKind::AttachOwnership { .. } => {}
                            FrameKind::Open { .. }
                            | FrameKind::AttachReady { .. }
                            | FrameKind::ObservationStart { .. }
                            | FrameKind::SearchHit { .. }
                            | FrameKind::SearchResult { .. }
                            | FrameKind::Input { .. } => {
                                warn!("worker detector received an invalid server frame");
                                break;
                            }
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        warn!(error = %error, "worker detector data stream failed");
                        break;
                    }
                }
            }
        });
        Ok(receiver)
    }
}

/// Builds the launch command of a new session.
///
/// `root_args` are the runtime's launch-input arguments; they follow the
/// runtime's fixed arguments. `native_args` is the argv fragment that hands an
/// assigned native reference to the agent; it follows `root_args` and precedes
/// the initial prompt argument.
pub(super) fn build_launch_command(
    resolved: &ResolvedAgent,
    runtimes: &RuntimeHost,
    opts: &LaunchOpts,
    root_args: &[String],
    native_args: &[String],
    guest_program: Option<&str>,
    initial_input: Option<String>,
) -> Result<LaunchCommandPlan, ProtocolError> {
    // Shell carries no agent-hook handshake, but it does carry the universal
    // `POHUNEK_SESSION_ID` marker (see `session_pty_env`) so a `pohunek attach`
    // launched inside it is still caught as a self-feeding loop.
    let mut command = if let Some(program) = guest_program {
        LaunchCommand {
            program: program.to_owned(),
            args: resolved.definition.default_args().to_vec(),
            env: opts.env_extra.clone(),
            cwd: opts.cwd.clone(),
            cols: opts.cols,
            rows: opts.rows,
            runtime_version: None,
            worker_file: None,
            sandbox: None,
        }
    } else {
        match &resolved.profile {
            // A host profile overrides the launch program/args; build via the shared
            // PATH-resolving primitive (the same one a bare runtime launches with). When the
            // options carry a validated program, that exact path bypasses resolution.
            Some(profile) => build_pty_command(&profile.program, profile.args.clone(), opts)?,
            // A bare base kind launches its definition's program and arguments.
            None => host::launch_command(runtimes, &resolved.definition, opts)?,
        }
    };
    command.args = super::resume::without_trusted_args(&command.args, &resolved.definition);
    command.args.extend_from_slice(root_args);
    command.args.extend_from_slice(native_args);
    Ok(plan_initial_input_delivery(
        resolved,
        command,
        initial_input,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_generation_increment_fails_closed_at_u64_max() {
        let registration = PtyRegistration::Recover {
            transaction_id: "recover-overflow".to_owned(),
            previous_worker_id: None,
            previous_worker_instance_id: None,
            previous_cleanup_unconfirmed: false,
            previous_runtime_generation: protocol::RuntimeGeneration::new(u64::MAX),
            previous_job: None,
            created_at: "2026-08-04T00:00:00Z".to_owned(),
            previous_native_report: None,
            runtime_watch_cancel: CancellationToken::new(),
        };

        let error = next_runtime_generation(&registration)
            .expect_err("runtime generation must never wrap or saturate");
        assert_eq!(error.code, "runtime_generation_exhausted");
    }
}
