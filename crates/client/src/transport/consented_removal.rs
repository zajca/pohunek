//! The removals that carry a consent of the operator.

// Rust guideline compliant 2026-12-23

use protocol::{SessionRemoveParams, SessionRemoveResult};
use serde_json::Value;

use super::{Client, ClientError, SESSION_REMOVE_REQUEST_BUDGET_MS};

/// Whether `name` removes one session, which a generic call routes here.
pub(super) fn is_removal(name: &str) -> bool {
    [
        protocol::method::SESSION_REMOVE,
        protocol::method::SESSION_REMOVE_ACCEPTING_UNCONFIRMED,
        protocol::method::SESSION_REMOVE_DISCARDING_WORK,
    ]
    .contains(&name)
}

impl Client {
    /// Runs the removal `name` with the budget of a removal.
    pub(super) async fn route_removal(
        &mut self,
        name: &str,
        params: Value,
    ) -> Result<Value, ClientError> {
        let result = if name == protocol::method::SESSION_REMOVE_DISCARDING_WORK {
            self.session_remove_discarding_work(serde_json::from_value(params)?)
                .await?
        } else {
            let params = serde_json::from_value::<SessionRemoveParams>(params)?;
            if name == protocol::method::SESSION_REMOVE {
                self.session_remove(params).await?
            } else {
                self.session_remove_accepting_unconfirmed(params).await?
            }
        };
        Ok(serde_json::to_value(result)?)
    }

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
