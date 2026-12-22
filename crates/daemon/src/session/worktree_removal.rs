//! `project.remove` and `worktree.remove`, and the rule that keeps a session's
//! process tree to the worktrees of its own descendants.

// Rust guideline compliant 2026-11-15

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use protocol::{ProjectRemoveResult, ProtocolError, SessionId, WorktreeRemoveResult};
use tracing::warn;

use super::rights::descends_from;
use super::{runtime_error, SessionRegistry};
use crate::worktree::{canonical_or_original, PruneRequest, RemovalLimit, RemoveOne};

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
    /// descendants along `spawned_by`, unless a session outside that tree records
    /// one as its `worktree_path`. A worktree of the caller's own session stays subject to the
    /// live-session refusal. A session the registry no longer holds is in no
    /// tree.
    async fn removal_limit(&self, caller: &SessionId) -> RemovalLimit {
        let sessions = self.inner.sessions.read().await;
        let mut limit = RemovalLimit::default();
        let mut outside = HashMap::new();
        for (id, entry) in sessions.iter() {
            let in_tree = id == caller
                || descends_from(|id| sessions.get(id).map(|held| &held.info), id, caller);
            if in_tree {
                limit.sessions.insert(id.0.clone());
            } else if let Some(path) = &entry.info.worktree_path {
                outside.insert(path.clone(), id.0.clone());
            }
        }
        drop(sessions);
        limit.held = outside
            .into_iter()
            .map(|(path, id)| (canonical_or_original(&path), id))
            .collect();
        limit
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
        // Gather the worktree paths of LIVE sessions up front (the session map is
        // an async lock we cannot take inside `spawn_blocking`). The prune skips a
        // worktree a live session is still using, so its checkout is not pulled out
        // from under it; an in-place session (no worktree path) never blocks a
        // prune. "Live" is the non-terminal set (`Starting`/`Running`) — a session
        // still starting up holds its worktree too — matching `project show`'s own
        // live-session filter. Keyed canonical so it matches the binder's paths.
        let live: Vec<(PathBuf, String)> = if prune_worktrees {
            self.list_raw()
                .await
                .into_iter()
                .filter(|session| !session.state.is_terminal())
                .filter_map(|session| {
                    session
                        .worktree_path
                        .map(|path| (canonical_or_original(&path), session.id.0))
                })
                .collect()
        } else {
            Vec::new()
        };
        let reference = reference.to_owned();
        let search_path = self.search_path_snapshot();
        self.store_for_write()?;
        self.inner
            .background
            .spawn_blocking(
                "remove_project",
                move || -> Result<ProjectRemoveResult, RemovalError> {
                    // Resolve first so a missing/ambiguous reference errors before any
                    // worktree is touched, and so we have the id to scope the prune.
                    let record = projects.resolve(&reference)?;
                    let (pruned_count, skipped_worktrees) = if prune_worktrees {
                        match &worktree {
                            Some(manager) => {
                                let skip: HashSet<PathBuf> =
                                    live.iter().map(|(path, _)| path.clone()).collect();
                                // Remove-hook warnings have no field on the prune response, so
                                // log them: the prune is a fire-and-forget admin action.
                                let mut hook_warnings = Vec::new();
                                let id = record.id();
                                let prune = manager.cleanup_project(
                                    PruneRequest {
                                        project_id: &id,
                                        within: within.as_ref(),
                                    },
                                    &skip,
                                    &search_path,
                                    &mut hook_warnings,
                                )?;
                                if let Some(owner) = prune.outside {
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
                                // Map each skipped worktree path back to its live session id.
                                let skipped = prune
                                    .skipped
                                    .iter()
                                    .filter_map(|path| {
                                        live.iter()
                                            .find(|(live_path, _)| live_path == path)
                                            .map(|(_, id)| id.clone())
                                    })
                                    .collect();
                                (prune.removed, skipped)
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
                    let removed = if skipped_worktrees.is_empty() {
                        projects.remove(&reference)?
                    } else {
                        false
                    };
                    Ok(ProjectRemoveResult {
                        removed,
                        pruned_worktrees: pruned_count,
                        skipped_worktrees,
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
        if let Some(owner) = within.as_ref().and_then(|limit| limit.held.get(&target)) {
            return Err(RemovalError::Outside(owner.clone()));
        }
        // Refuse to remove a worktree a live (non-terminal) session still uses —
        // matching the prune's live-session skip, but surfaced as a hard error
        // for a targeted single-worktree removal instead of a silent skip.
        let in_use = self
            .list_raw()
            .await
            .into_iter()
            .filter(|session| !session.state.is_terminal())
            .filter_map(|session| session.worktree_path)
            .any(|worktree_path| canonical_or_original(&worktree_path) == target);
        if in_use {
            return Err(ProtocolError::worktree_in_use().into());
        }
        let path = path.to_owned();
        let search_path = self.search_path_snapshot();
        self.store_for_write()?;
        self.inner
            .background
            .spawn_blocking(
                "remove_worktree",
                move || -> Result<WorktreeRemoveResult, RemovalError> {
                    let mut warnings = Vec::new();
                    match manager.remove_one(&path, within.as_ref(), &search_path, &mut warnings)? {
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
