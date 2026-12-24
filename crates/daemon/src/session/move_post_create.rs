//! `post-create` of a worktree an import made: the hooks a normal create runs,
//! run after the commit and before the agent first starts, so a revoked move
//! has nothing to undo and the source does not wait for them.
//!
//! Each state is persisted before the action it names. A required hook that
//! fails keeps the agent from starting, and the next resume runs it again. No
//! lock is held while a hook runs.

// Rust guideline compliant 2026-06-26

use protocol::{
    CustodyState, MoveStep, ProtocolError, SessionId, SessionInfo, SessionWarning,
    SessionWarningKind,
};

use super::{runtime_error, timestamp_now, SessionRegistry};
use crate::store::{MoveRecord, PostCreate};
use crate::worktree::{latest_incoming, RepoHookLayer};

/// What running an owed `post-create` leaves to note on the session.
#[derive(Debug, Default)]
pub(super) struct PreparedWorktree {
    /// The move whose hook ran; absent when none was owed.
    pub(super) move_id: Option<String>,
    warnings: Vec<SessionWarning>,
}

impl SessionRegistry {
    /// Runs the `post-create` the session's worktree still owes, if any.
    ///
    /// # Errors
    ///
    /// Returns `session_starting` while another call runs it, the error of a
    /// required hook that did not succeed, or the store error.
    pub(super) async fn run_moved_post_create(
        &self,
        id: &SessionId,
    ) -> Result<PreparedWorktree, ProtocolError> {
        let nothing = PreparedWorktree::default();
        let Some(record) = self.owed_post_create(id).await? else {
            return Ok(nothing);
        };
        let move_id = record.move_id.clone();
        let Some(running) = self.try_drive_move(&move_id) else {
            return Err(runtime_error(
                "session_starting",
                "the session is being prepared to start",
            ));
        };
        // Read again as the one runner: another may have just finished it.
        let Some(record) = self.owed_post_create(id).await? else {
            return Ok(nothing);
        };
        let interrupted = record.post_create == Some(PostCreate::Started);
        let Some(manager) = self.inner.worktree.clone() else {
            return Err(runtime_error(
                "worktree_unsupported",
                "this host makes no session worktrees",
            ));
        };
        let owned = id.0.clone();
        let binding = self
            .with_store(move |store| store.find_worktree_for_session(&owned))
            .await?
            .ok_or_else(|| {
                runtime_error(
                    "worktree_unsupported",
                    "the session has no worktree binding",
                )
            })?;
        let search_path = self.refreshed_search_path().await;
        // The hook runs on the host, which a required sandbox does not allow.
        self.refuse_where_required(
            &binding.path,
            binding.project_id.as_deref(),
            false,
            &search_path,
        )
        .await?;
        self.write_post_create(&move_id, PostCreate::Started)
            .await?;
        let ran = tokio::task::spawn_blocking(move || {
            let layer = RepoHookLayer::of_session(binding.skip_repo_hooks);
            manager.run_moved_post_create(&binding, layer, &search_path)
        })
        .await
        .map_err(|_joined| runtime_error("hook_required_failed", "the post-create task failed"))?;

        let (mut warnings, failed) = ran;
        if interrupted {
            warnings.push(SessionWarning {
                kind: SessionWarningKind::Hook,
                message: "A daemon restart interrupted post-create; it ran again.".to_owned(),
                detail: None,
            });
        }
        if let Some(error) = failed {
            self.write_post_create(&move_id, PostCreate::Failed).await?;
            // A resume asked once the step says the start failed finds it free.
            drop(running);
            self.fail_moved_start(id, &move_id, &error.code).await;
            return Err(error);
        }
        self.write_post_create(&move_id, PostCreate::Done).await?;
        Ok(PreparedWorktree {
            move_id: Some(move_id),
            warnings,
        })
    }

    /// Puts the warnings of the hook on the started session.
    pub(super) async fn note_moved_post_create(
        &self,
        mut info: SessionInfo,
        prepared: PreparedWorktree,
    ) -> SessionInfo {
        if !prepared.warnings.is_empty() {
            let mut sessions = self.inner.sessions.write().await;
            if let Some(entry) = sessions.get_mut(&info.id) {
                entry.info.warnings.extend(prepared.warnings);
                info = entry.published_info();
            }
            drop(sessions);
            self.persist_resume_binding(&info.id).await;
            self.emit(protocol::event::SESSION_UPDATED, &info);
        }
        info
    }

    /// Ends the start of the move as failed with `reason`, when it is still
    /// under way.
    pub(super) async fn fail_moved_start(&self, id: &SessionId, move_id: &str, reason: &str) {
        self.end_moved_start(id, move_id, MoveStep::StartFailed, Some(reason))
            .await;
    }

    pub(super) async fn end_moved_start(
        &self,
        id: &SessionId,
        move_id: &str,
        step: MoveStep,
        reason: Option<&str>,
    ) {
        let _guard = self.lock_lifecycle(id).await;
        let under_way = self
            .find_move(move_id)
            .await
            .ok()
            .flatten()
            .filter(|record| {
                let under_way = matches!(
                    record.step,
                    MoveStep::Committed | MoveStep::Starting | MoveStep::StartFailed
                );
                // An answered question ends the wait for the person, and a
                // relaunch starts over.
                let asked = record.step == MoveStep::NeedsAttention
                    && matches!(step, MoveStep::Running | MoveStep::Starting);
                (under_way || asked) && record.step != step
            });
        if let Some(mut record) = under_way {
            record.step = step;
            record.reason = reason.map(str::to_owned);
            record.updated_at = timestamp_now();
            if let Err(error) = self.commit_move_step(None, &record).await {
                tracing::warn!(move_id, code = %error.code, "the start of a move was not written");
            }
        }
    }

    /// The incoming move whose `post-create` `id` still owes, while this host
    /// owns the session.
    async fn owed_post_create(&self, id: &SessionId) -> Result<Option<MoveRecord>, ProtocolError> {
        let owns = self
            .inner
            .sessions
            .read()
            .await
            .get(id)
            .is_some_and(|entry| {
                entry
                    .custody
                    .as_deref()
                    .is_some_and(|custody| custody.state == CustodyState::Owner)
            });
        if !owns {
            return Ok(None);
        }
        let moves = self.load_moves().await?;
        Ok(latest_incoming(&moves, &id.0)
            .filter(|record| {
                matches!(
                    record.post_create,
                    Some(PostCreate::Pending | PostCreate::Started | PostCreate::Failed)
                )
            })
            .cloned())
    }

    async fn write_post_create(
        &self,
        move_id: &str,
        state: PostCreate,
    ) -> Result<(), ProtocolError> {
        let id = SessionId(self.load_move(move_id).await?.session_id);
        let _guard = self.lock_lifecycle(&id).await;
        let mut record = self.load_move(move_id).await?;
        record.post_create = Some(state);
        record.updated_at = timestamp_now();
        self.commit_move_step(None, &record).await
    }
}
