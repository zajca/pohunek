//! Removal of pohunek-owned worktrees on request: `project rm
//! --prune-worktrees` and `worktree.remove`.
//!
//! A removal can be limited to the worktrees of a set of sessions (see
//! [`RemovalLimit`]). The check reads the same bindings the removal deletes, and
//! one worktree outside the limit refuses the whole request before anything is
//! deleted.

// Rust guideline compliant 2026-11-15

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use protocol::{ProtocolError, SessionWarning};
use tracing::warn;

use super::{canonical_or_original, store_error, ProjectPrune, WorktreeManager};
use crate::store::{StoreMutation, WorktreeBinding};

/// Canonical checkout directories held by a session outside the caller's tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeldCheckout {
    /// Session holding the checkout.
    pub(crate) session_id: String,
    /// Canonical launch directory, if recorded.
    pub(crate) launch_dir: Option<PathBuf>,
    /// Canonical current directory.
    pub(crate) cwd: PathBuf,
    /// Canonical recorded `worktree_path`, if any.
    pub(crate) worktree_path: Option<PathBuf>,
}

impl HeldCheckout {
    /// Whether this checkout holds `canonical_worktree`: component-wise for
    /// launch and current directories, exact for `worktree_path`.
    #[must_use]
    pub(crate) fn holds(&self, canonical_worktree: &Path) -> bool {
        self.launch_dir
            .as_deref()
            .is_some_and(|dir| dir.starts_with(canonical_worktree))
            || self.cwd.starts_with(canonical_worktree)
            || self
                .worktree_path
                .as_deref()
                .is_some_and(|path| path == canonical_worktree)
    }
}

/// Which worktrees a caller's session tree may delete.
#[derive(Debug, Clone, Default)]
pub(crate) struct RemovalLimit {
    /// The sessions of the caller's tree.
    pub(crate) sessions: HashSet<String>,
    /// Checkouts held by sessions outside the caller's tree (managed sessions,
    /// in-flight launches, and external sessions).
    pub(crate) held: Vec<HeldCheckout>,
}

impl RemovalLimit {
    /// The outside session id holding `canonical_worktree`, if any.
    #[must_use]
    pub(crate) fn holder(&self, canonical_worktree: &Path) -> Option<&str> {
        self.held
            .iter()
            .find(|entry| entry.holds(canonical_worktree))
            .map(|entry| entry.session_id.as_str())
    }

    /// Whether `id` (or its immediate `spawned_by` parent) belongs to the
    /// caller's tree.
    #[must_use]
    pub(crate) fn allows_session(&self, id: &str, spawned_by: Option<&str>) -> bool {
        self.sessions.contains(id)
            || spawned_by.is_some_and(|parent| self.sessions.contains(parent))
    }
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

/// Outcome of [`WorktreeManager::cleanup_project_guarded`].
#[derive(Debug, Default)]
pub(crate) struct GuardedProjectPrune {
    /// Removed count, skipped canonical paths, or the outside session that
    /// refused the whole prune.
    pub(crate) prune: ProjectPrune,
    /// Sessions whose live use or arriving move skipped a worktree.
    pub(crate) skipped_live: Vec<String>,
    /// Sessions whose newer-work copy skipped a worktree.
    pub(crate) skipped_newer: Vec<String>,
}

/// Decision returned right before [`WorktreeManager::cleanup_project_guarded`]
/// starts removing one worktree.
#[derive(Debug)]
pub(crate) enum PruneClaim<G> {
    /// Removal may proceed while holding the returned guard.
    Remove(G),
    /// A session outside the caller's tree holds the worktree; nothing changed.
    Outside(String),
    /// A live session or arriving move keeps the worktree; carries that
    /// session's id.
    SkipLive(String),
    /// A copy that may hold newer work keeps the worktree; carries that
    /// session's id.
    SkipNewerWork(String),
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
/// or holds it through its launch directory, current directory, or
/// `worktree_path`.
fn outside(bindings: &[WorktreeBinding], within: Option<&RemovalLimit>) -> Option<String> {
    let limit = within?;
    bindings.iter().find_map(|binding| {
        if limit.sessions.contains(&binding.session_id) {
            limit
                .holder(&canonical_or_original(&binding.path))
                .map(str::to_owned)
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
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "kept for worktree unit tests; production callers use cleanup_project_guarded"
        )
    )]
    pub(crate) fn cleanup_project<'a>(
        &self,
        request: impl Into<PruneRequest<'a>>,
        skip: &HashSet<PathBuf>,
        search_path: &crate::runtime::SearchPath,
        warnings: &mut Vec<SessionWarning>,
    ) -> Result<ProjectPrune, ProtocolError> {
        self.cleanup_project_guarded(request, search_path, warnings, |_bindings, canonical| {
            if skip.contains(canonical) {
                PruneClaim::SkipLive(String::new())
            } else {
                PruneClaim::Remove(())
            }
        })
        .map(|outcome| outcome.prune)
    }

    /// Variant of [`Self::cleanup_project`] that decides whether to remove or
    /// skip each owned worktree immediately before removal starts, holding the
    /// returned guard until the checkout and its binding are gone.
    ///
    /// # Errors
    ///
    /// Only the binding-store read/write can fail with a [`ProtocolError`]; git
    /// failures are non-fatal.
    pub(crate) fn cleanup_project_guarded<'a, G>(
        &self,
        request: impl Into<PruneRequest<'a>>,
        search_path: &crate::runtime::SearchPath,
        warnings: &mut Vec<SessionWarning>,
        mut claim: impl FnMut(&[WorktreeBinding], &Path) -> PruneClaim<G>,
    ) -> Result<GuardedProjectPrune, ProtocolError> {
        let PruneRequest { project_id, within } = request.into();
        let bindings: Vec<WorktreeBinding> = self
            .store
            .load_worktrees()
            .map_err(|err| store_error("read worktree binding store", &err))?
            .into_iter()
            .filter(|binding| binding.project_id.as_deref() == Some(project_id))
            .collect();
        let mut outcome = GuardedProjectPrune {
            prune: ProjectPrune {
                outside: outside(&bindings, within),
                ..ProjectPrune::default()
            },
            ..GuardedProjectPrune::default()
        };
        if outcome.prune.outside.is_some() {
            return Ok(outcome);
        }
        let canonicals: Vec<PathBuf> = bindings
            .iter()
            .map(|binding| canonical_or_original(&binding.path))
            .collect();
        let mut removed = Vec::new();
        let mut guards = Vec::new();
        for (binding, canonical) in bindings.iter().zip(canonicals.iter()) {
            // Check every binding pointing at the same canonical worktree path
            // so a second binding for the same checkout is not missed.
            let same_path: Vec<WorktreeBinding> = bindings
                .iter()
                .zip(canonicals.iter())
                .filter(|(_, other)| *other == canonical)
                .map(|(other, _)| other.clone())
                .collect();
            let guard = match claim(&same_path, canonical) {
                PruneClaim::Remove(guard) => guard,
                PruneClaim::Outside(session_id) => {
                    outcome.prune.outside = Some(session_id);
                    break;
                }
                PruneClaim::SkipLive(session_id) => {
                    // A live session is using this worktree; leave it and its binding —
                    // and fire NO remove hook for it (the `continue` is before the seams).
                    outcome.prune.skipped.push(canonical.clone());
                    outcome.skipped_live.push(session_id);
                    continue;
                }
                PruneClaim::SkipNewerWork(session_id) => {
                    outcome.prune.skipped.push(canonical.clone());
                    outcome.skipped_newer.push(session_id);
                    continue;
                }
            };
            guards.push(guard);
            // See `cleanup_session`: the differing `warn!` (project_id field + its
            // own message) stays verbatim at this call site; the shared hook
            // bracketing + `worktree_remove` live in `cleanup_one_worktree`.
            // `project rm` reports the bindings it pruned, and a remove failure is
            // already logged by the closure below.
            let _removed = self.cleanup_one_worktree(binding, search_path, warnings, |message| {
                warn!(
                    project_id = %project_id,
                    path = %binding.path.display(),
                    error = %message,
                    "git worktree remove failed during project prune; dropping binding anyway"
                );
            });
            // A session that moved back can bind a second worktree, so exactly
            // this binding is dropped.
            removed.push(binding.clone());
            outcome.prune.removed += 1;
        }
        for binding in &removed {
            self.store
                .remove_worktree_binding(binding)
                .map(StoreMutation::into_value)
                .map_err(|err| store_error("drop worktree bindings", &err))?;
        }
        drop(guards);
        Ok(outcome)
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
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "kept for worktree unit tests; production callers use remove_one_guarded"
        )
    )]
    pub(crate) fn remove_one(
        &self,
        path: &Path,
        within: Option<&RemovalLimit>,
        search_path: &crate::runtime::SearchPath,
        warnings: &mut Vec<SessionWarning>,
    ) -> Result<RemoveOne, ProtocolError> {
        self.remove_one_guarded(path, within, search_path, warnings, |_bindings, _target| {
            Ok(Ok(()))
        })
    }

    /// Variant of [`Self::remove_one`] that runs `claim` against all bindings
    /// for the target canonical path immediately before removal starts, holding
    /// the returned guard until the checkout and its binding are gone.
    ///
    /// # Errors
    ///
    /// Returns any error produced by `claim` or by reading/writing the binding
    /// store; git failures are non-fatal (the binding is dropped regardless).
    pub(crate) fn remove_one_guarded<G>(
        &self,
        path: &Path,
        within: Option<&RemovalLimit>,
        search_path: &crate::runtime::SearchPath,
        warnings: &mut Vec<SessionWarning>,
        claim: impl FnOnce(&[WorktreeBinding], &Path) -> Result<Result<G, String>, ProtocolError>,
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
        if bindings.is_empty() {
            return Ok(RemoveOne::NotOwned);
        }
        let guard = match claim(&bindings, &target)? {
            Ok(guard) => guard,
            Err(session_id) => return Ok(RemoveOne::Outside(session_id)),
        };
        let binding = &bindings[0];
        // A remove failure is logged by the closure and the binding is dropped
        // regardless, so `Removed` means "this path was owned".
        let _removed = self.cleanup_one_worktree(binding, search_path, warnings, |message| {
            warn!(
                path = %binding.path.display(),
                error = %message,
                "git worktree remove failed during worktree remove; dropping binding anyway"
            );
        });
        self.store
            .remove_worktree_binding(binding)
            .map(StoreMutation::into_value)
            .map_err(|err| store_error("drop worktree binding", &err))?;
        drop(guard);
        Ok(RemoveOne::Removed)
    }
}
