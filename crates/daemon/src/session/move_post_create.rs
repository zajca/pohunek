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
use crate::store::{MoveRecord, MoveRole, PostCreate};
use crate::worktree::RepoHookLayer;

/// What running an owed `post-create` leaves to note on the session.
#[derive(Debug, Default)]
pub(super) struct PreparedWorktree {
    /// The move whose hook ran; absent when none was owed.
    move_id: Option<String>,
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
        let Some(_running) = self.try_drive_move(&move_id) else {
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
        self.write_post_create(&move_id, PostCreate::Started)
            .await?;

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
            return Err(error);
        }
        self.write_post_create(&move_id, PostCreate::Done).await?;
        Ok(PreparedWorktree {
            move_id: Some(move_id),
            warnings,
        })
    }

    /// Puts the warnings of the hook on the started session, and ends a failed
    /// start of its move.
    pub(super) async fn note_moved_post_create(
        &self,
        mut info: SessionInfo,
        prepared: PreparedWorktree,
    ) -> SessionInfo {
        let Some(move_id) = prepared.move_id else {
            return info;
        };
        if !prepared.warnings.is_empty() {
            let mut sessions = self.inner.sessions.write().await;
            if let Some(entry) = sessions.get_mut(&info.id) {
                entry.info.warnings.extend(prepared.warnings);
                info = entry.published_info();
            }
            drop(sessions);
            self.emit(protocol::event::SESSION_UPDATED, &info);
        }
        let _guard = self.lock_lifecycle(&info.id).await;
        let failed_before = self
            .find_move(&move_id)
            .await
            .ok()
            .flatten()
            .filter(|record| record.step == MoveStep::StartFailed);
        if let Some(mut record) = failed_before {
            record.step = MoveStep::Running;
            record.reason = None;
            record.updated_at = timestamp_now();
            if let Err(error) = self.commit_move_step(None, &record).await {
                tracing::warn!(move_id, code = %error.code, "the start of a move was not written");
            }
        }
        info
    }

    /// The incoming move whose `post-create` `id` still owes, while this host
    /// owns the session.
    async fn owed_post_create(&self, id: &SessionId) -> Result<Option<MoveRecord>, ProtocolError> {
        let move_id = {
            let sessions = self.inner.sessions.read().await;
            sessions
                .get(id)
                .and_then(|entry| entry.custody.as_deref())
                .filter(|custody| custody.state == CustodyState::Owner)
                .and_then(|custody| custody.move_id.clone())
        };
        let Some(move_id) = move_id else {
            return Ok(None);
        };
        Ok(self.find_move(&move_id).await?.filter(|record| {
            record.role == MoveRole::Target
                && matches!(
                    record.post_create,
                    Some(PostCreate::Pending | PostCreate::Started | PostCreate::Failed)
                )
        }))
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
