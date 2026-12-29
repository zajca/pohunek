//! `project.remove` and `worktree.remove`, and the rule that keeps a session's
//! process tree to the worktrees of its own descendants.

// Rust guideline compliant 2026-11-15

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use protocol::{ProjectRemoveResult, ProtocolError, SessionId, SessionInfo, WorktreeRemoveResult};
use tracing::warn;

use super::custody::unnamed_host;
use super::rights::descends_from;
use super::{
    custody, runtime_error, LaunchReservation, LaunchReservationGuard, RuntimeRef, SessionEntry,
    SessionRegistry,
};
use crate::store::{MoveRole, WorktreeBinding};
use crate::worktree::{
    canonical_or_original, HeldCheckout, PruneClaim, PruneRequest, RemovalLimit, RemoveOne,
};

/// Why a removal did not happen.
#[derive(Debug)]
pub(crate) enum RemovalError {
    /// A worktree the request would delete belongs to this session, which the
    /// caller's session neither is nor spawned.
    Outside(String),
    /// Every other failure, as the method answers it.
    Failed(ProtocolError),
}

impl From<ProtocolError> for RemovalError {
    fn from(error: ProtocolError) -> Self {
        Self::Failed(error)
    }
}

impl RemovalError {
    /// The error of a removal without a caller limit, which has no
    /// `Outside` outcome.
    fn unlimited(self) -> ProtocolError {
        match self {
            Self::Failed(error) => error,
            Self::Outside(_) => ProtocolError::session_right_denied("not_descendant"),
        }
    }
}

impl SessionRegistry {
    /// Forget a project (`project rm`), optionally pruning the worktrees pohunek
    /// created for it (`--prune-worktrees`), with owner rights.
    ///
    /// # Errors
    ///
    /// Returns a [`ProtocolError`] when projects are not configured, the
    /// reference does not resolve, a store fails, or the blocking task panics.
    pub async fn remove_project(
        &self,
        reference: &str,
        prune_worktrees: bool,
    ) -> Result<ProjectRemoveResult, ProtocolError> {
        self.remove_project_for(reference, prune_worktrees, None)
            .await
            .map_err(RemovalError::unlimited)
    }

    /// Remove a single pohunek-owned worktree by path with owner rights.
    ///
    /// # Errors
    ///
    /// Returns a [`ProtocolError`] when worktrees are not configured, the
    /// worktree is in use, the worktree is not owned, the binding store fails, or
    /// the blocking task panics.
    pub async fn remove_worktree(
        &self,
        path: &Path,
    ) -> Result<WorktreeRemoveResult, ProtocolError> {
        self.remove_worktree_for(path, None)
            .await
            .map_err(RemovalError::unlimited)
    }

    /// What the tree of `caller` may delete: the worktrees of itself and its
    /// descendants along `spawned_by`, unless a session outside that tree
    /// (managed, in-flight launch, or external) holds one by `worktree_path`,
    /// launch directory, or current directory. A worktree of the caller's own
    /// live session stays subject to the live-session refusal. A session the
    /// registry no longer holds is in no tree.
    async fn removal_limit(&self, caller: &SessionId) -> RemovalLimit {
        let mut limit = RemovalLimit::default();
        let mut raw_outside: Vec<RawLiveUser> = Vec::new();
        {
            let sessions = self.inner.sessions.read().await;
            let launching = self
                .inner
                .launching
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (id, entry) in sessions.iter() {
                let in_tree = id == caller
                    || descends_from(|id| sessions.get(id).map(|held| &held.info), id, caller);
                if in_tree {
                    limit.sessions.insert(id.0.clone());
                } else {
                    raw_outside.push(RawLiveUser::from_entry(entry));
                }
            }
            for (id, reservation) in launching.iter() {
                let in_tree = id == caller
                    || limit.sessions.contains(&id.0)
                    || reservation.spawned_by.as_ref().is_some_and(|parent| {
                        parent == caller || limit.sessions.contains(&parent.0)
                    });
                if in_tree {
                    limit.sessions.insert(id.0.clone());
                } else {
                    raw_outside.push(RawLiveUser::from_launch(id, reservation));
                }
            }
        }
        for info in self.inner.external.list().await {
            raw_outside.push(RawLiveUser {
                id: info.id.0,
                spawned_by: None,
                launch_dir: None,
                cwd: info.cwd,
                worktree_path: info.worktree_path,
            });
        }
        limit.held = tokio::task::spawn_blocking(move || {
            raw_outside
                .into_iter()
                .map(|raw| HeldCheckout {
                    session_id: raw.id,
                    launch_dir: raw.launch_dir.as_deref().map(canonical_resolving_ancestors),
                    cwd: canonical_resolving_ancestors(&raw.cwd),
                    worktree_path: raw
                        .worktree_path
                        .as_deref()
                        .map(canonical_resolving_ancestors),
                })
                .collect()
        })
        .await
        .unwrap_or_default();
        limit
    }

    /// The worktrees of copies that may hold work the owner of their session
    /// does not have, each with the session and the host that owns it.
    async fn newer_work_worktrees(&self) -> Vec<(PathBuf, SessionInfo)> {
        self.list_raw()
            .await
            .into_iter()
            .filter(|session| {
                session
                    .custody
                    .as_ref()
                    .is_some_and(|custody| custody.newer_work_here)
            })
            .filter_map(|session| {
                let path = canonical_or_original(session.worktree_path.as_ref()?);
                Some((path, session))
            })
            .collect()
    }

    /// The worktrees of sessions that a move is arriving in: it may commit into
    /// them, so each stays until the move is settled.
    async fn arriving_worktrees(&self) -> Result<Vec<(PathBuf, String)>, ProtocolError> {
        // A registry without a store has never recorded a move.
        if self.inner.store.is_none() {
            return Ok(Vec::new());
        }
        let arriving: HashSet<String> = self
            .load_moves()
            .await?
            .into_iter()
            .filter(|record| record.role == MoveRole::Target && record.outcome.is_none())
            .map(|record| record.session_id)
            .collect();
        Ok(self
            .list_raw()
            .await
            .into_iter()
            .filter(|session| arriving.contains(&session.id.0))
            .filter_map(|session| {
                session
                    .worktree_path
                    .map(|path| (canonical_or_original(&path), session.id.0))
            })
            .collect())
    }

    /// What a prune leaves in place that is tracked outside the session map and
    /// launching table (arriving moves, newer-work copies, external sessions).
    async fn external_and_move_holds(&self) -> Result<MoveAndExternalHolds, ProtocolError> {
        let external = self
            .inner
            .external
            .list()
            .await
            .into_iter()
            .filter(custody::holds_worktree)
            .map(|info| {
                let cwd = canonical_or_original(&info.cwd);
                let worktree_path = info.worktree_path.as_deref().map(canonical_or_original);
                LiveUser {
                    id: info.id.0,
                    spawned_by: None,
                    launch_dir: None,
                    cwd,
                    worktree_path,
                }
            })
            .collect();
        let arriving = self.arriving_worktrees().await?;
        let newer = self.newer_work_worktrees().await;
        Ok(MoveAndExternalHolds {
            external,
            arriving,
            newer,
        })
    }

    /// Snapshots all live managed sessions and in-flight launches as raw
    /// (uncanonicalized) path tuples, without performing filesystem I/O under
    /// the locks.
    fn snapshot_live_raw(&self) -> Vec<RawLiveUser> {
        let mut users = Vec::new();
        {
            let sessions = self.inner.sessions.blocking_read();
            for entry in sessions.values() {
                if !custody::holds_worktree(&entry.info) {
                    continue;
                }
                users.push(RawLiveUser::from_entry(entry));
            }
        }
        {
            let launching = self
                .inner
                .launching
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (id, reservation) in launching.iter() {
                users.push(RawLiveUser::from_launch(id, reservation));
            }
        }
        users
    }

    /// Atomically checks that no live session, in-flight launch, external
    /// session, arriving move, or newer-work copy holds `target` (given all
    /// bindings pointing at `target`), and marks `target` as being removed
    /// until the returned [`RemovingWorktree`] guard drops.
    ///
    /// Runs on a blocking thread: canonicalization happens outside every lock,
    /// and the claim retries if the raw live/launching snapshot changed while
    /// canonicalizing.
    fn claim_worktree_removal<'a>(
        &'a self,
        bindings: &[WorktreeBinding],
        target: &Path,
        holds: &MoveAndExternalHolds,
        within: Option<&RemovalLimit>,
    ) -> ClaimResult<'a> {
        let owners: HashSet<&str> = bindings
            .iter()
            .map(|binding| binding.session_id.as_str())
            .collect();
        loop {
            let raw = self.snapshot_live_raw();
            let canonical: Vec<LiveUser> = raw.iter().map(RawLiveUser::canonicalize).collect();

            let sessions = self.inner.sessions.blocking_read();
            let launching = self
                .inner
                .launching
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut removing = self
                .inner
                .removing_worktrees
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            // Re-verify the raw live/launching set did not change while we
            // canonicalized paths outside the locks.
            let mut current_count = 0usize;
            let mut changed = false;
            for entry in sessions.values() {
                if !custody::holds_worktree(&entry.info) {
                    continue;
                }
                if !raw.iter().any(|candidate| candidate.matches_entry(entry)) {
                    changed = true;
                    break;
                }
                current_count += 1;
            }
            if !changed {
                for (id, reservation) in launching.iter() {
                    if !raw
                        .iter()
                        .any(|candidate| candidate.matches_launch(id, reservation))
                    {
                        changed = true;
                        break;
                    }
                    current_count += 1;
                }
            }
            if changed || current_count != raw.len() {
                drop(removing);
                drop(launching);
                drop(sessions);
                continue;
            }

            if let Some(user) = canonical
                .iter()
                .chain(holds.external.iter())
                .find(|user| user.uses(&owners, target))
            {
                if let Some(limit) = within {
                    if !limit.allows_session(&user.id, user.spawned_by.as_deref()) {
                        return ClaimResult::Outside(user.id.clone());
                    }
                }
                return ClaimResult::InUse(user.id.clone());
            }
            if let Some((_, session_id)) = holds.arriving.iter().find(|(held, _)| held == target) {
                return ClaimResult::Moving(session_id.clone());
            }
            if let Some((_, info)) = holds.newer.iter().find(|(held, _)| held == target) {
                return ClaimResult::NewerWork(Box::new(info.clone()));
            }
            *removing.entry(target.to_path_buf()).or_default() += 1;
            return ClaimResult::Claimed(RemovingWorktree {
                registry: self,
                path: target.to_path_buf(),
            });
        }
    }

    /// [`Self::remove_project`] for the process tree of `caller`; `None` is the
    /// owner.
    ///
    /// Orchestrates the two subsystems this registry owns — the project store and
    /// the worktree manager — on a blocking thread: resolve the reference, prune
    /// owned worktrees (only those with a binding for the project; never the main
    /// checkout or unowned trees), then remove the record — **unless** a worktree
    /// was skipped because a live session is still using it, in which case the
    /// record is kept (`removed: false`) so its surviving bindings keep pointing
    /// at a real project; a later `rm` succeeds once those sessions stop. A plain
    /// `rm` (no prune) only forgets the record.
    #[expect(
        clippy::map_err_ignore,
        reason = "spawn_blocking JoinError has no meaningful source to surface in ProtocolError"
    )]
    pub(crate) async fn remove_project_for(
        &self,
        reference: &str,
        prune_worktrees: bool,
        caller: Option<&SessionId>,
    ) -> Result<ProjectRemoveResult, RemovalError> {
        let Some(projects) = self.inner.projects.clone() else {
            return Err(runtime_error(
                "projects_not_configured",
                "the daemon is not configured for projects (no metadata store)",
            )
            .into());
        };
        let worktree = self.inner.worktree.clone();
        let within = match caller {
            Some(caller) => Some(self.removal_limit(caller).await),
            None => None,
        };
        // Gathered up front: external sessions and move records are read async,
        // while live managed sessions and launches are re-checked atomically
        // right before each worktree's removal starts.
        let holds = if prune_worktrees {
            self.external_and_move_holds().await?
        } else {
            MoveAndExternalHolds::default()
        };
        let reference = reference.to_owned();
        let search_path = self.search_path_snapshot();
        self.store_for_write()?;
        let registry = self.clone();
        self.inner
            .background
            .spawn_blocking(
                "remove_project",
                move || -> Result<ProjectRemoveResult, RemovalError> {
                    // Resolve first so a missing/ambiguous reference errors before any
                    // worktree is touched, and so we have the id to scope the prune.
                    let record = projects.resolve(&reference)?;
                    let mut kept_for_newer_work: Vec<String> = Vec::new();
                    let (pruned_count, skipped_worktrees) = if prune_worktrees {
                        match &worktree {
                            Some(manager) => {
                                // Remove-hook warnings have no field on the prune response, so
                                // log them: the prune is a fire-and-forget admin action.
                                let mut hook_warnings = Vec::new();
                                let id = record.id();
                                let outcome = manager.cleanup_project_guarded(
                                    PruneRequest {
                                        project_id: &id,
                                        within: within.as_ref(),
                                    },
                                    &search_path,
                                    &mut hook_warnings,
                                    |bindings, canonical| match registry.claim_worktree_removal(
                                        bindings,
                                        canonical,
                                        &holds,
                                        within.as_ref(),
                                    ) {
                                        ClaimResult::Claimed(guard) => PruneClaim::Remove(guard),
                                        ClaimResult::Outside(session_id) => {
                                            PruneClaim::Outside(session_id)
                                        }
                                        ClaimResult::InUse(session_id)
                                        | ClaimResult::Moving(session_id) => {
                                            PruneClaim::SkipLive(session_id)
                                        }
                                        ClaimResult::NewerWork(info) => {
                                            PruneClaim::SkipNewerWork(info.id.0)
                                        }
                                    },
                                )?;
                                if let Some(owner) = outcome.prune.outside {
                                    return Err(RemovalError::Outside(owner));
                                }
                                for warning in &hook_warnings {
                                    warn!(
                                        project_id = %record.id(),
                                        warning = %warning.message,
                                        detail = ?warning.detail,
                                        "remove hook warning during project prune"
                                    );
                                }
                                kept_for_newer_work = outcome.skipped_newer;
                                (outcome.prune.removed, outcome.skipped_live)
                            }
                            // No worktree manager ⇒ no worktrees were ever created.
                            None => (0, Vec::new()),
                        }
                    } else {
                        (0, Vec::new())
                    };
                    // Option (b): a skipped worktree means a live session still depends on
                    // this project, so forgetting the record would leave that worktree's
                    // binding pointing at a project that no longer exists. Keep the record
                    // (removed = false) and report the skips; the operator retries `rm`
                    // once those sessions stop. Only when nothing was skipped is the record
                    // actually forgotten.
                    let removed = if skipped_worktrees.is_empty() && kept_for_newer_work.is_empty()
                    {
                        projects.remove(&reference)?
                    } else {
                        false
                    };
                    Ok(ProjectRemoveResult {
                        removed,
                        pruned_worktrees: pruned_count,
                        skipped_worktrees,
                        newer_work_worktrees: kept_for_newer_work,
                    })
                },
            )
            .await
            .map_err(|_| runtime_error("project_remove_failed", "project remove task panicked"))?
    }

    /// [`Self::remove_worktree`] for the process tree of `caller`; `None` is the
    /// owner.
    ///
    /// Fail-closed in three ways: a worktree of a session outside the caller's
    /// tree is [`RemovalError::Outside`]; a worktree a non-terminal
    /// (`Starting`/`Running`) session still uses is refused (`worktree_in_use`)
    /// so its checkout is not pulled out from under a live session; a path with
    /// no matching binding is an external worktree pohunek never created and is
    /// refused (`worktree_not_owned`) rather than touched.
    pub(crate) async fn remove_worktree_for(
        &self,
        path: &Path,
        caller: Option<&SessionId>,
    ) -> Result<WorktreeRemoveResult, RemovalError> {
        let Some(manager) = self.inner.worktree.clone() else {
            return Err(runtime_error(
                "worktrees_not_configured",
                "the daemon is not configured for worktrees",
            )
            .into());
        };
        let within = match caller {
            Some(caller) => Some(self.removal_limit(caller).await),
            None => None,
        };
        let target = canonical_or_original(path);
        // The caller limit is checked first: a refused caller learns nothing
        // about whether the worktree is in use.
        if let Some(owner) = within.as_ref().and_then(|limit| limit.holder(&target)) {
            return Err(RemovalError::Outside(owner.to_owned()));
        }
        let holds = self.external_and_move_holds().await?;
        let path = path.to_owned();
        let search_path = self.search_path_snapshot();
        self.store_for_write()?;
        let registry = self.clone();
        self.inner
            .background
            .spawn_blocking(
                "remove_worktree",
                move || -> Result<WorktreeRemoveResult, RemovalError> {
                    let mut warnings = Vec::new();
                    match manager.remove_one_guarded(
                        &path,
                        within.as_ref(),
                        &search_path,
                        &mut warnings,
                        |bindings, canonical| match registry.claim_worktree_removal(
                            bindings,
                            canonical,
                            &holds,
                            within.as_ref(),
                        ) {
                            ClaimResult::Claimed(guard) => Ok(Ok(guard)),
                            ClaimResult::Outside(owner) => Ok(Err(owner)),
                            ClaimResult::InUse(_) => Err(ProtocolError::worktree_in_use()),
                            ClaimResult::Moving(_) => Err(ProtocolError::session_moving()),
                            ClaimResult::NewerWork(session) => {
                                let peer = session
                                    .custody
                                    .as_ref()
                                    .and_then(|custody| custody.peer.clone())
                                    .unwrap_or_else(unnamed_host);
                                Err(ProtocolError::session_remove_newer_work(
                                    session.name.as_deref().unwrap_or(&session.id.0),
                                    &session.id,
                                    &peer,
                                    None,
                                ))
                            }
                        },
                    )? {
                        RemoveOne::Removed => {}
                        RemoveOne::Outside(owner) => return Err(RemovalError::Outside(owner)),
                        RemoveOne::NotOwned => {
                            return Err(runtime_error(
                                "worktree_not_owned",
                                "pohunek did not create this worktree; remove it manually with git",
                            )
                            .into())
                        }
                    }
                    for warning in &warnings {
                        warn!(
                            warning = %warning.message,
                            detail = ?warning.detail,
                            "remove hook warning during worktree remove"
                        );
                    }
                    Ok(WorktreeRemoveResult { removed: true })
                },
            )
            .await
            .map_err(|err| {
                runtime_error(
                    "worktree_remove_failed",
                    format!("worktree remove task panicked: {err}"),
                )
            })?
    }
}

/// Holds checked outside the live session map and launching table.
#[derive(Debug, Default)]
struct MoveAndExternalHolds {
    /// Live external sessions (canonical paths).
    external: Vec<LiveUser>,
    /// Sessions with an arriving move into a worktree.
    arriving: Vec<(PathBuf, String)>,
    /// Sessions whose copy may hold newer work.
    newer: Vec<(PathBuf, SessionInfo)>,
}

/// Raw paths captured from a live session or in-flight launch under locks.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RawLiveUser {
    id: String,
    spawned_by: Option<String>,
    launch_dir: Option<PathBuf>,
    cwd: PathBuf,
    worktree_path: Option<PathBuf>,
}

impl RawLiveUser {
    fn from_entry(entry: &SessionEntry) -> Self {
        Self {
            id: entry.info.id.0.clone(),
            spawned_by: entry
                .info
                .spawned_by
                .as_ref()
                .map(|parent| parent.session_id.0.clone()),
            launch_dir: entry
                .snapshot
                .launch_checkout
                .as_ref()
                .map(|checkout| checkout.cwd.clone()),
            cwd: entry.info.cwd.clone(),
            worktree_path: entry.info.worktree_path.clone(),
        }
    }

    fn from_launch(id: &SessionId, reservation: &super::LaunchReservation) -> Self {
        Self {
            id: id.0.clone(),
            spawned_by: reservation
                .spawned_by
                .as_ref()
                .map(|parent| parent.0.clone()),
            launch_dir: reservation.paths.launch_dir.clone(),
            cwd: reservation.paths.cwd.clone(),
            worktree_path: reservation.paths.worktree_path.clone(),
        }
    }

    fn matches_entry(&self, entry: &SessionEntry) -> bool {
        self.id == entry.info.id.0
            && self.spawned_by.as_deref()
                == entry
                    .info
                    .spawned_by
                    .as_ref()
                    .map(|parent| parent.session_id.0.as_str())
            && self.launch_dir.as_deref()
                == entry
                    .snapshot
                    .launch_checkout
                    .as_ref()
                    .map(|checkout| checkout.cwd.as_path())
            && self.cwd == entry.info.cwd
            && self.worktree_path == entry.info.worktree_path
    }

    fn matches_launch(&self, id: &SessionId, reservation: &super::LaunchReservation) -> bool {
        self.id == id.0
            && self.spawned_by.as_deref()
                == reservation
                    .spawned_by
                    .as_ref()
                    .map(|parent| parent.0.as_str())
            && self.launch_dir == reservation.paths.launch_dir
            && self.cwd == reservation.paths.cwd
            && self.worktree_path == reservation.paths.worktree_path
    }

    fn canonicalize(&self) -> LiveUser {
        LiveUser {
            id: self.id.clone(),
            spawned_by: self.spawned_by.clone(),
            launch_dir: self
                .launch_dir
                .as_deref()
                .map(canonical_resolving_ancestors),
            cwd: canonical_resolving_ancestors(&self.cwd),
            worktree_path: self
                .worktree_path
                .as_deref()
                .map(canonical_resolving_ancestors),
        }
    }
}

/// Canonical paths identifying a live session's worktree usage.
#[derive(Debug)]
struct LiveUser {
    id: String,
    spawned_by: Option<String>,
    launch_dir: Option<PathBuf>,
    cwd: PathBuf,
    worktree_path: Option<PathBuf>,
}

impl LiveUser {
    /// Whether this live session uses `canonical_path` owned by any session in
    /// `owners`. Paths are canonical and compared by component via
    /// [`Path::starts_with`].
    fn uses(&self, owners: &HashSet<&str>, canonical_path: &Path) -> bool {
        owners.contains(self.id.as_str())
            || self
                .launch_dir
                .as_deref()
                .is_some_and(|dir| dir.starts_with(canonical_path))
            || self.cwd.starts_with(canonical_path)
            || self
                .worktree_path
                .as_deref()
                .is_some_and(|path| path == canonical_path)
    }
}

/// Result of attempting to claim a worktree for removal.
#[derive(Debug)]
enum ClaimResult<'a> {
    Claimed(RemovingWorktree<'a>),
    Outside(String),
    InUse(String),
    Moving(String),
    NewerWork(Box<SessionInfo>),
}

/// RAII guard marking a canonical worktree path as being removed until the
/// checkout and its binding are gone.
#[derive(Debug)]
struct RemovingWorktree<'a> {
    registry: &'a SessionRegistry,
    path: PathBuf,
}

impl Drop for RemovingWorktree<'_> {
    fn drop(&mut self) {
        {
            let mut removing = self
                .registry
                .inner
                .removing_worktrees
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(count) = removing.get_mut(&self.path) {
                *count -= 1;
                if *count == 0 {
                    removing.remove(&self.path);
                }
            }
        }
        self.registry.inner.worktree_removal_done.notify_waiters();
    }
}

/// Canonicalizes `path`, resolving symlinks and existing ancestors even when
/// the target was just unlinked mid-removal.
fn canonical_resolving_ancestors(path: &Path) -> PathBuf {
    canonical_resolving_depth(path, 16)
}

fn canonical_resolving_depth(path: &Path, depth: u8) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    if depth == 0 {
        return path.to_path_buf();
    }
    let mut suffix = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(meta) = std::fs::symlink_metadata(cur) {
            if meta.file_type().is_symlink() {
                if let Ok(target) = std::fs::read_link(cur) {
                    let mut next = if target.is_absolute() {
                        target
                    } else {
                        cur.parent()
                            .map_or_else(|| target.clone(), |parent| parent.join(&target))
                    };
                    for part in suffix.into_iter().rev() {
                        next.push(part);
                    }
                    return canonical_resolving_depth(&next, depth - 1);
                }
            }
            let mut resolved = std::fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
            for part in suffix.into_iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
        let Some(name) = cur.file_name() else {
            return path.to_path_buf();
        };
        suffix.push(name);
        let Some(parent) = cur.parent() else {
            return path.to_path_buf();
        };
        if parent.as_os_str().is_empty() {
            return path.to_path_buf();
        }
        cur = parent;
    }
}

/// Directories a launch targets, held in [`LaunchReservation`] so worktree
/// removal refuses a worktree the launch is about to occupy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LaunchPaths {
    pub(super) cwd: PathBuf,
    pub(super) launch_dir: Option<PathBuf>,
    pub(super) worktree_path: Option<PathBuf>,
}

impl LaunchPaths {
    fn canonicalize(&self) -> Self {
        Self {
            cwd: canonical_resolving_ancestors(&self.cwd),
            launch_dir: self
                .launch_dir
                .as_deref()
                .map(canonical_resolving_ancestors),
            worktree_path: self
                .worktree_path
                .as_deref()
                .map(canonical_resolving_ancestors),
        }
    }

    fn overlaps(&self, canonical_worktree: &Path) -> bool {
        self.cwd.starts_with(canonical_worktree)
            || self
                .launch_dir
                .as_deref()
                .is_some_and(|dir| dir.starts_with(canonical_worktree))
            || self
                .worktree_path
                .as_deref()
                .is_some_and(|path| path == canonical_worktree)
    }
}

impl SessionRegistry {
    /// Reserves `id` for `create_transaction` before `target_of` validates
    /// `--cwd` or writes a `WorktreeBinding`.
    pub(super) async fn reserve_create_launch(
        &self,
        id: &SessionId,
        params: &protocol::SessionNewParams,
        resolved: &super::ResolvedAgent,
        fallback_cwd: &Path,
        spawned_by: Option<&protocol::SpawnedBy>,
    ) -> Result<LaunchReservationGuard, ProtocolError> {
        let (initial_cwd, launch_dir, verify_existing) = if params.branch.is_some() {
            (fallback_cwd.to_path_buf(), None, None)
        } else {
            let cwd = params
                .cwd
                .clone()
                .unwrap_or_else(|| fallback_cwd.to_path_buf());
            let verify = params.cwd.clone();
            (cwd, verify.clone(), verify)
        };
        let agent_base = RuntimeRef::from(resolved.base.clone());
        self.reserve_launch(
            id,
            agent_base,
            None,
            LaunchPaths {
                cwd: initial_cwd,
                launch_dir,
                worktree_path: None,
            },
            spawned_by.map(|parent| parent.session_id.clone()),
            verify_existing,
        )
        .await
    }

    /// Updates a create reservation with the resolved target paths without
    /// dropping coverage. If a newly resolved directory overlaps an active
    /// removal, waits for that removal and verifies the directory still exists.
    pub(super) async fn refine_launch_target(
        &self,
        id: &SessionId,
        params: &protocol::SessionNewParams,
        target: &super::target::TargetResolution,
    ) -> Result<(), ProtocolError> {
        let paths = LaunchPaths {
            cwd: target.launch_cwd.clone(),
            launch_dir: if params.branch.is_none() {
                params.cwd.as_ref().map(|_| target.launch_cwd.clone())
            } else {
                None
            },
            worktree_path: target.worktree_path.clone(),
        };
        let verify_existing = if params.sandbox {
            None
        } else {
            Some(target.launch_cwd.clone())
        };
        self.apply_launch_paths(id, paths, verify_existing, |launching, paths| {
            if let Some(reservation) = launching.get_mut(id) {
                reservation.paths = paths;
            }
        })
        .await
    }

    /// Updates `hook_schema` on an existing launch reservation, returning
    /// whether one was already installed for `id`.
    pub(super) fn set_launch_hook_schema(
        &self,
        id: &SessionId,
        hook_schema: Option<&'static pohunek_worker_protocol::HookSchema>,
    ) -> bool {
        let mut launching = self
            .inner
            .launching
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(reservation) = launching.get_mut(id) {
            reservation.hook_schema = hook_schema;
            true
        } else {
            false
        }
    }

    /// Reserves `id` for a launch in flight, from before its target is
    /// validated/bound or its agent starts until its entry is installed or the
    /// launch fails. While the guard lives, a hook report for `id` is judged by
    /// `hook_schema`, and worktree removal refuses any worktree overlapping
    /// `paths` or owned by `id`.
    ///
    /// Waits for any in-flight removal of an overlapping worktree to finish
    /// before installing the reservation; when `verify_existing` is set and a
    /// removal had to be waited on, fails with `launch_cwd_missing` if the
    /// directory no longer exists.
    pub(super) async fn reserve_launch(
        &self,
        id: &SessionId,
        agent_base: RuntimeRef,
        hook_schema: Option<&'static pohunek_worker_protocol::HookSchema>,
        paths: LaunchPaths,
        spawned_by: Option<SessionId>,
        verify_existing: Option<PathBuf>,
    ) -> Result<LaunchReservationGuard, ProtocolError> {
        self.apply_launch_paths(id, paths, verify_existing, move |launching, paths| {
            launching.insert(
                id.clone(),
                LaunchReservation {
                    agent_base,
                    hook_schema,
                    worker_root: None,
                    paths,
                    spawned_by,
                },
            );
        })
        .await?;
        Ok(LaunchReservationGuard {
            registry: self.clone(),
            id: id.clone(),
        })
    }

    /// Waits until no active removal overlaps `paths`, optionally checks that
    /// `verify_existing` still exists after waiting, and runs `commit` while
    /// holding `launching` and `removing_worktrees`.
    async fn apply_launch_paths(
        &self,
        _id: &SessionId,
        paths: LaunchPaths,
        verify_existing: Option<PathBuf>,
        commit: impl FnOnce(&mut HashMap<SessionId, LaunchReservation>, LaunchPaths),
    ) -> Result<(), ProtocolError> {
        let mut canonical_paths: Option<LaunchPaths> = None;
        let mut waited_for_removal = false;
        let mut verified_after_wait = false;
        loop {
            let notified = self.inner.worktree_removal_done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let has_removals = !self
                .inner
                .removing_worktrees
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty();
            if has_removals && canonical_paths.is_none() {
                let raw = paths.clone();
                let computed = tokio::task::spawn_blocking(move || raw.canonicalize())
                    .await
                    .unwrap_or_else(|_| paths.clone());
                canonical_paths = Some(computed);
            }
            if waited_for_removal && !verified_after_wait {
                if let Some(dir) = &verify_existing {
                    let check = dir.clone();
                    let exists = tokio::task::spawn_blocking(move || check.is_dir())
                        .await
                        .unwrap_or(false);
                    if !exists {
                        return Err(super::target::launch_cwd_missing_error(dir, None));
                    }
                }
                verified_after_wait = true;
            }
            let overlaps = {
                let mut launching = self
                    .inner
                    .launching
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let removing = self
                    .inner
                    .removing_worktrees
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if removing.is_empty() {
                    commit(&mut launching, paths);
                    return Ok(());
                }
                let Some(canon) = &canonical_paths else {
                    drop(removing);
                    drop(launching);
                    continue;
                };
                let overlaps = removing
                    .keys()
                    .any(|removed_path| canon.overlaps(removed_path));
                if !overlaps {
                    commit(&mut launching, paths);
                    return Ok(());
                }
                overlaps
            };
            if overlaps {
                waited_for_removal = true;
                verified_after_wait = false;
                notified.await;
            }
        }
    }
}
