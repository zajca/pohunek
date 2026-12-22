//! The repository hook rules for a worktree another host moves here.
//!
//! A move runs no hook and carries no permission. The rules of `session.new`
//! still say which scripts are off here and whether a required one stands in
//! the way.

// Rust guideline compliant 2026-06-26

use std::path::Path;

use pohunek_service_config::repo_hooks::{self, Script};
use protocol::{HandoverHookScript, RepoHookKind};

use super::{host_hook_script, HookEvent, WorktreeManager};
use crate::store::ProjectRecord;

/// What the hook rules of this host say about a moved worktree.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct MovedHooks {
    /// The code of the required-hook rule that refuses the move.
    pub(crate) refused: Option<&'static str>,
    /// Events whose script would not run, sorted and without repeats.
    pub(crate) off: Vec<RepoHookKind>,
}

/// The repository hook scripts of the worktree `checkout`, as a move names them.
/// Events looked up in the repository the worktree comes from are left out.
pub(crate) fn worktree_scripts(checkout: &Path) -> Vec<HandoverHookScript> {
    repo_hooks::scripts(checkout, checkout)
        .into_iter()
        .filter(|(event, _)| !repo_hooks::FROM_REPOSITORY.contains(event))
        .map(|(event, script)| HandoverHookScript {
            event,
            sha256: match script {
                Script::Ready { sha256, .. } => Some(sha256),
                Script::Absent | Script::Unusable { .. } => None,
            },
        })
        .collect()
}

impl WorktreeManager {
    /// Judges the worktree of a session that would move into `project`.
    ///
    /// `scripts` are those of the moving worktree. The events looked up in the
    /// repository a worktree is created from are read from `project` here.
    pub(crate) fn moved_hooks(
        &self,
        project: &ProjectRecord,
        repo_root: &Path,
        skips_repo_layer: bool,
        scripts: &[HandoverHookScript],
    ) -> MovedHooks {
        let required = self.required_hooks.contains(&HookEvent::PostCreate);
        if skips_repo_layer {
            let host_has =
                host_hook_script(self.config_dir.as_deref(), HookEvent::PostCreate).is_some();
            return MovedHooks {
                refused: (required && !host_has).then_some("hook_required_skipped"),
                off: Vec::new(),
            };
        }
        let allowed = |event: RepoHookKind, sha256: &str| {
            project
                .allowed_hooks
                .iter()
                .any(|hook| hook.event == event && hook.sha256 == sha256)
        };
        let mut off: Vec<RepoHookKind> = scripts
            .iter()
            .filter(|script| !repo_hooks::FROM_REPOSITORY.contains(&script.event))
            .filter(|script| {
                !script
                    .sha256
                    .as_deref()
                    .is_some_and(|sha256| allowed(script.event, sha256))
            })
            .map(|script| script.event)
            .collect();
        off.extend(
            repo_hooks::FROM_REPOSITORY.into_iter().filter(|event| {
                match repo_hooks::read(repo_root, *event) {
                    Script::Absent => false,
                    Script::Ready { sha256, .. } => !allowed(*event, &sha256),
                    Script::Unusable { .. } => true,
                }
            }),
        );
        off.sort_unstable();
        off.dedup();
        MovedHooks {
            refused: (required && off.contains(&RepoHookKind::PostCreate))
                .then_some("hook_required_not_allowed"),
            off,
        }
    }
}
