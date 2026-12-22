//! What the source of a move still has to hear from its target.

// Rust guideline compliant 2026-06-26

use pohunek_service_config::MoveLimits;
use protocol::{HostRef, MoveStep, ProtocolError, SessionId};

use super::{timestamp_now, SessionRegistry};
use crate::store::MoveRole;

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
}
