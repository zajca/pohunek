//! The removals that carry a consent of the operator.

// Rust guideline compliant 2026-12-23

use protocol::{SessionRemoveParams, SessionRemoveResult};

use super::{Client, ClientError, SESSION_REMOVE_REQUEST_BUDGET_MS};

impl Client {
    /// Remove one session, consenting for this call only to accept processes
    /// whose runtime membership cannot be proven.
    ///
    /// The budget is the stop's plus the worktree hooks a removal runs; the
    /// call returns [`ClientError::SessionRemoveOutcomeUnknown`] when the
    /// deadline elapses.
    pub async fn session_remove_accepting_unconfirmed(
        &mut self,
        params: impl Into<SessionRemoveParams>,
    ) -> Result<SessionRemoveResult, ClientError> {
        self.call_lifecycle::<protocol::method::SessionRemoveAcceptingUnconfirmed>(
            params.into(),
            SESSION_REMOVE_REQUEST_BUDGET_MS,
            |host, timeout| ClientError::SessionRemoveOutcomeUnknown { host, timeout },
        )
        .await
    }

    /// [`Self::session_remove`] that also deletes work of the session's sandbox
    /// that was not taken out of it.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::session_remove`].
    pub async fn session_remove_discarding_work(
        &mut self,
        params: protocol::SessionRemoveDiscardingWorkParams,
    ) -> Result<SessionRemoveResult, ClientError> {
        self.call_lifecycle::<protocol::method::SessionRemoveDiscardingWork>(
            params,
            SESSION_REMOVE_REQUEST_BUDGET_MS,
            |host, timeout| ClientError::SessionRemoveOutcomeUnknown { host, timeout },
        )
        .await
    }
}
