//! The repository hook rules for a worktree another host moves here.
//!
//! A move carries no permission. The rules of `session.new` say which scripts
//! are off here and whether a required one stands in the way; judging runs
//! none. A worktree an import made gets its `post-create` after the commit,
//! by the same rules.

// Rust guideline compliant 2026-06-26

use std::path::Path;
use std::sync::Arc;

use pohunek_service_config::repo_hooks::{self, Script};
use protocol::{HandoverHookScript, ProtocolError, RepoHookKind, SessionWarning};

use super::{
    host_hook_script, repo_hook_permission, required_hook_error, run_hook_layers, HookContext,
    HookEvent, RepoHookLayer, RequiredHookFailure, StderrTails, WorktreeManager,
};
use crate::store::{MoveOutcome, MoveRecord, MoveRole, PostCreate, ProjectRecord, WorktreeBinding};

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

impl WorktreeManager {
    /// Runs the `post-create` hooks of a create for `binding`, the worktree a
    /// move brought. Returns their warnings, and the error of a required hook
    /// that did not succeed. Blocking.
    pub(crate) fn run_moved_post_create(
        &self,
        binding: &WorktreeBinding,
        layer: RepoHookLayer,
        search_path: &crate::runtime::SearchPath,
    ) -> (Vec<SessionWarning>, Option<ProtocolError>) {
        let ctx = HookContext {
            session_id: binding.session_id.clone(),
            project_id: binding.project_id.clone(),
            agent: binding.agent.clone(),
            repo: Some(binding.repository.clone()),
            worktree: Some(binding.path.clone()),
            branch: Some(binding.branch.clone()),
            base_branch: Some(binding.base_branch.clone()),
            stop_reason: None,
            activity: None,
            repo_layer: layer,
            permissions: Some(Arc::clone(&self.store)),
            search_path: search_path.clone(),
        };
        let mut warnings = Vec::new();
        let mut tails = Vec::new();
        let failure = run_hook_layers(
            HookEvent::PostCreate,
            &binding.path,
            &ctx,
            self.hook_timeout,
            self.config_dir.as_deref(),
            &mut warnings,
            self.hook_stderr.map(|capture| StderrTails {
                capture,
                tails: &mut tails,
            }),
            self.required_hooks.contains(&HookEvent::PostCreate),
        );
        let error = failure.map(|failure| match &failure {
            RequiredHookFailure::NotAllowed { script, reason } => {
                repo_hook_permission::required_not_allowed(
                    HookEvent::PostCreate,
                    script,
                    reason,
                    binding.project_id.as_deref(),
                    &binding.branch,
                    // Only the checkout is known to hold the content.
                    false,
                )
            }
            RequiredHookFailure::Failed { .. } => required_hook_error(
                HookEvent::PostCreate,
                &failure,
                tails.last().map(|tail| tail.text.as_str()),
                (binding.branch.as_str(), None),
            ),
        });
        (warnings, error)
    }

    /// Whether the worktree the latest incoming move made for `session_id`
    /// never ran `post-create`.
    pub(crate) fn awaits_post_create(&self, session_id: &str) -> bool {
        self.store.load_moves().is_ok_and(|moves| {
            latest_incoming(&moves, session_id)
                .is_some_and(|record| record.post_create == Some(PostCreate::Pending))
        })
    }
}

/// The latest move that brought `session_id` here and was committed.
pub(crate) fn latest_incoming<'a>(
    moves: &'a [MoveRecord],
    session_id: &str,
) -> Option<&'a MoveRecord> {
    moves
        .iter()
        .filter(|record| {
            record.role == MoveRole::Target
                && record.session_id == session_id
                && record.outcome == Some(MoveOutcome::Committed)
        })
        .max_by_key(|record| record.epoch_to)
}
