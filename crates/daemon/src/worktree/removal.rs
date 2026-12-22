//! Removal of pohunek-owned worktrees on request: `project rm
//! --prune-worktrees` and `worktree.remove`.
//!
//! A removal can be limited to the worktrees of a set of sessions (see
//! [`RemovalLimit`]). The check reads the same bindings the removal deletes, and
//! one worktree outside the limit refuses the whole request before anything is
//! deleted.

// Rust guideline compliant 2026-11-15

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use protocol::{ProtocolError, SessionWarning};
use tracing::warn;

use super::{canonical_or_original, store_error, ProjectPrune, WorktreeManager};
use crate::store::{StoreMutation, WorktreeBinding};

/// Which worktrees a caller's session tree may delete.
#[derive(Debug, Clone, Default)]
pub(crate) struct RemovalLimit {
    /// The sessions of the caller's tree.
    pub(crate) sessions: HashSet<String>,
    /// The canonical `worktree_path` of each session outside the tree, with
    /// that session's id.
    pub(crate) held: HashMap<PathBuf, String>,
}

/// Which project a prune removes, and whose worktrees it may delete.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PruneRequest<'a> {
    /// The project whose owned worktrees are pruned.
    pub(crate) project_id: &'a str,
    /// What the caller may delete; `None` is any worktree.
    pub(crate) within: Option<&'a RemovalLimit>,
}

impl<'a> From<&'a str> for PruneRequest<'a> {
    fn from(project_id: &'a str) -> Self {
        Self {
            project_id,
            within: None,
        }
    }
}

impl<'a> From<&'a String> for PruneRequest<'a> {
    fn from(project_id: &'a String) -> Self {
        Self::from(project_id.as_str())
    }
}

/// What [`WorktreeManager::remove_one`] did with a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RemoveOne {
    /// The path was an owned worktree and its binding is gone.
    Removed,
    /// No binding names the path.
    NotOwned,
    /// A session outside the allowed set owns the worktree; nothing changed.
    Outside(String),
}

/// The session outside `within` that owns one of the worktrees of `bindings`
/// or records it as its `worktree_path`.
fn outside(bindings: &[WorktreeBinding], within: Option<&RemovalLimit>) -> Option<String> {
    let limit = within?;
    bindings.iter().find_map(|binding| {
        if limit.sessions.contains(&binding.session_id) {
            limit
                .held
                .get(&canonical_or_original(&binding.path))
                .cloned()
        } else {
            Some(binding.session_id.clone())
        }
    })
}

impl WorktreeManager {
    /// Remove the worktrees pohunek created for a project (`project rm
    /// --prune-worktrees`), **skipping** any whose canonical path is in `skip`
    /// (a worktree with a live session — left in place so the session keeps its
    /// checkout), then drop the dropped worktrees' bindings. Same ownership rule
    /// as [`Self::cleanup_session`]: only paths recorded in a binding are touched,
    /// so the main checkout and any worktree pohunek did not create are never
    /// removed. Returns the count removed and the canonical paths skipped.
    ///
    /// When [`PruneRequest::within`] is set and any worktree of the project,
    /// skipped or not, is owned or used by a session outside it, nothing is
    /// removed and [`ProjectPrune::outside`] names that session.
    ///
    /// Best-effort by design — a `git worktree remove` failure is logged and the
    /// binding is still dropped so a half-removed tree does not wedge the prune.
    ///
    /// # Errors
    ///
    /// Only the binding-store read/write can fail with a [`ProtocolError`]; git
    /// failures are non-fatal.
    pub(crate) fn cleanup_project<'a>(
        &self,
        request: impl Into<PruneRequest<'a>>,
        skip: &HashSet<PathBuf>,
        search_path: &crate::runtime::SearchPath,
        warnings: &mut Vec<SessionWarning>,
    ) -> Result<ProjectPrune, ProtocolError> {
        let PruneRequest { project_id, within } = request.into();
        let bindings: Vec<WorktreeBinding> = self
            .store
            .load_worktrees()
            .map_err(|err| store_error("read worktree binding store", &err))?
            .into_iter()
            .filter(|binding| binding.project_id.as_deref() == Some(project_id))
            .collect();
        let mut prune = ProjectPrune {
            outside: outside(&bindings, within),
            ..ProjectPrune::default()
        };
        if prune.outside.is_some() {
            return Ok(prune);
        }
        let mut removed_sessions = Vec::new();
        for binding in bindings {
            let canonical = canonical_or_original(&binding.path);
            if skip.contains(&canonical) {
                // A live session is using this worktree; leave it and its binding —
                // and fire NO remove hook for it (the `continue` is before the seams).
                prune.skipped.push(canonical);
                continue;
            }
            // See `cleanup_session`: the differing `warn!` (project_id field + its
            // own message) stays verbatim at this call site; the shared hook
            // bracketing + `worktree_remove` live in `cleanup_one_worktree`.
            // `project rm` reports the bindings it pruned, and a remove failure is
            // already logged by the closure below.
            let _removed = self.cleanup_one_worktree(&binding, search_path, warnings, |message| {
                warn!(
                    project_id = %project_id,
                    path = %binding.path.display(),
                    error = %message,
                    "git worktree remove failed during project prune; dropping binding anyway"
                );
            });
            // A session binds at most one worktree, so dropping by session id drops
            // exactly this binding and never a skipped (live) one.
            removed_sessions.push(binding.session_id);
            prune.removed += 1;
        }
        for session_id in &removed_sessions {
            self.store
                .remove_worktree_session(session_id)
                .map(StoreMutation::into_value)
                .map_err(|err| store_error("drop worktree bindings", &err))?;
        }
        Ok(prune)
    }

    /// Remove a single pohunek-owned worktree identified by its path, dropping
    /// its binding. The binding is the ownership proof: a path with no matching
    /// binding is an external (or already-removed) worktree, reported as
    /// [`RemoveOne::NotOwned`] so the caller can fail closed. Caller is
    /// responsible for refusing a worktree a live session still uses (this layer
    /// has no view of the session map).
    ///
    /// When `within` is set and a session outside it binds the path or records it,
    /// the result is [`RemoveOne::Outside`] and nothing is removed.
    ///
    /// # Errors
    ///
    /// Only the binding-store read/write can fail with a [`ProtocolError`]; git
    /// failures are non-fatal (the binding is dropped regardless, matching
    /// [`Self::cleanup_project`]).
    pub(crate) fn remove_one(
        &self,
        path: &Path,
        within: Option<&RemovalLimit>,
        search_path: &crate::runtime::SearchPath,
        warnings: &mut Vec<SessionWarning>,
    ) -> Result<RemoveOne, ProtocolError> {
        let target = canonical_or_original(path);
        let bindings: Vec<WorktreeBinding> = self
            .store
            .load_worktrees()
            .map_err(|err| store_error("read worktree binding store", &err))?
            .into_iter()
            .filter(|binding| canonical_or_original(&binding.path) == target)
            .collect();
        if let Some(session_id) = outside(&bindings, within) {
            return Ok(RemoveOne::Outside(session_id));
        }
        let Some(binding) = bindings.into_iter().next() else {
            return Ok(RemoveOne::NotOwned);
        };
        // A remove failure is logged by the closure and the binding is dropped
        // regardless, so `Removed` means "this path was owned".
        let _removed = self.cleanup_one_worktree(&binding, search_path, warnings, |message| {
            warn!(
                path = %binding.path.display(),
                error = %message,
                "git worktree remove failed during worktree remove; dropping binding anyway"
            );
        });
        self.store
            .remove_worktree_session(&binding.session_id)
            .map(StoreMutation::into_value)
            .map_err(|err| store_error("drop worktree binding", &err))?;
        Ok(RemoveOne::Removed)
    }
}
