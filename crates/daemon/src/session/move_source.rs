//! The source of a move: what its target still has to be asked, and which
//! moves a driver of this daemon carries out.

// Rust guideline compliant 2026-06-26

use pohunek_service_config::MoveLimits;
use protocol::{HostRef, MoveStep, ProtocolError, SessionId};

use super::custody::custody_is_of;
use super::{timestamp_now, SessionRegistry};
use crate::store::{BackgroundPolicy, MoveRole};

/// A source move whose target has not answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsettledMove {
    /// The move.
    pub move_id: String,
    /// The session it moves.
    pub session_id: String,
    /// The target.
    pub peer: HostRef,
    /// Ownership epoch the commit would establish.
    pub epoch_to: u64,
    /// Whether a commit may have been sent, so custody waits for the answer.
    /// Otherwise the move was given up after content was sent and the target
    /// only has to learn that.
    pub releasing: bool,
}

impl SessionRegistry {
    /// The source moves to ask their targets about.
    ///
    /// # Errors
    ///
    /// Returns the store error.
    pub async fn unsettled_source_moves(&self) -> Result<Vec<UnsettledMove>, ProtocolError> {
        if self.inner.store.is_none() {
            return Ok(Vec::new());
        }
        Ok(self
            .load_moves()
            .await?
            .into_iter()
            .filter(|record| record.role == MoveRole::Source)
            .filter_map(|record| {
                if self.is_move_driven(&record.move_id) {
                    return None;
                }
                let releasing = record.step == MoveStep::Releasing;
                let given_up = record.step == MoveStep::RolledBack
                    && record.sent.is_some()
                    && !record.peer_acknowledged;
                (releasing || given_up).then_some(UnsettledMove {
                    move_id: record.move_id,
                    session_id: record.session_id,
                    peer: record.peer,
                    epoch_to: record.epoch_to,
                    releasing,
                })
            })
            .collect())
    }

    /// Removes what a move the settlement ended had staged here.
    pub async fn discard_settled_move(&self, move_id: &str) {
        self.discard_outgoing(move_id).await;
    }

    /// Records that the target knows how the move `move_id` ended.
    ///
    /// # Errors
    ///
    /// Returns the store error.
    pub async fn acknowledge_move(&self, move_id: &str) -> Result<(), ProtocolError> {
        let Some(record) = self.find_move(move_id).await? else {
            return Ok(());
        };
        let _guard = self
            .lock_lifecycle(&SessionId(record.session_id.clone()))
            .await;
        let Some(mut record) = self.find_move(move_id).await? else {
            return Ok(());
        };
        record.peer_acknowledged = true;
        record.updated_at = timestamp_now();
        self.commit_move_step(None, &record).await
    }

    /// The size, age and time limits of session moves.
    #[must_use]
    pub fn move_limits(&self) -> MoveLimits {
        self.inner.config.move_limits
    }

    /// Resolves once a move record was written since the last call.
    pub async fn move_written(&self) {
        self.inner.move_written.notified().await;
    }

    /// Stops the agent of the move `move_id`, which stands at `stopping` and
    /// still holds the session.
    ///
    /// # Errors
    ///
    /// Returns `move_state_invalid` when the move no longer holds the session,
    /// or the error of the stop.
    pub(crate) async fn stop_source_move(&self, move_id: &str) -> Result<(), ProtocolError> {
        let id = SessionId(self.load_move(move_id).await?.session_id);
        let _guard = self.lock_lifecycle(&id).await;
        let record = self.load_move(move_id).await?;
        let custody = self.entry_custody(&id).await?;
        if record.step != MoveStep::Stopping || !custody_is_of(custody.as_ref(), &record) {
            return Err(ProtocolError::session_moving());
        }
        self.stop_for_move(&id).await
    }

    /// Records on a releasing move that its commit got no answer.
    ///
    /// # Errors
    ///
    /// Returns the store error.
    pub(crate) async fn note_unanswered_commit(&self, move_id: &str) -> Result<(), ProtocolError> {
        let id = SessionId(self.load_move(move_id).await?.session_id);
        let _guard = self.lock_lifecycle(&id).await;
        let mut record = self.load_move(move_id).await?;
        if record.step != MoveStep::Releasing {
            return Ok(());
        }
        record.reason = Some(protocol::MOVE_COMMIT_UNANSWERED.to_owned());
        record.updated_at = timestamp_now();
        self.commit_move_step(None, &record).await
    }

    /// Whether the move `move_id` was asked to end what the agent left
    /// running.
    ///
    /// # Errors
    ///
    /// Returns the store error.
    pub(crate) async fn ends_background(&self, move_id: &str) -> Result<bool, ProtocolError> {
        Ok(self
            .load_move(move_id)
            .await?
            .request
            .is_some_and(|request| request.on_background == BackgroundPolicy::End))
    }

    /// Marks the move `move_id` as carried out by a driver until the returned
    /// value is dropped.
    pub(crate) fn drive_move(&self, move_id: &str) -> DrivenMove {
        self.driven().insert(move_id.to_owned());
        DrivenMove {
            registry: self.clone(),
            move_id: move_id.to_owned(),
        }
    }

    /// [`Self::drive_move`] unless the move is carried out already.
    pub(super) fn try_drive_move(&self, move_id: &str) -> Option<DrivenMove> {
        self.driven()
            .insert(move_id.to_owned())
            .then(|| DrivenMove {
                registry: self.clone(),
                move_id: move_id.to_owned(),
            })
    }

    pub(super) fn is_move_driven(&self, move_id: &str) -> bool {
        self.driven().contains(move_id)
    }

    /// Resolves once no driver carries the move `move_id`.
    #[cfg(test)]
    pub(crate) async fn wait_for_driver(&self, move_id: &str) {
        while self.is_move_driven(move_id) {
            tokio::task::yield_now().await;
        }
    }

    fn driven(&self) -> std::sync::MutexGuard<'_, std::collections::HashSet<String>> {
        self.inner
            .moves_driven
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Runs the driver of a move as a task of the registry, which shutdown
    /// aborts: every step it took is persisted.
    pub(crate) fn spawn_move(
        &self,
        driver: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        drop(self.spawn_background("session_move", driver));
    }
}

/// A move while its driver carries it out.
#[derive(Debug)]
pub(crate) struct DrivenMove {
    registry: SessionRegistry,
    move_id: String,
}

impl Drop for DrivenMove {
    fn drop(&mut self) {
        self.registry.driven().remove(&self.move_id);
        // What the driver left unfinished is the settlement's.
        self.registry.inner.move_written.notify_one();
    }
}
