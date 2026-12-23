//! The calls of a move between hosts that may outlast an ordinary request.
//!
//! Each runs on a dedicated connection whose response budget covers what the
//! daemon does before it answers; an explicit request timeout overrides it.

// Rust guideline compliant 2026-12-23

use std::time::Duration;

use protocol::{
    method, SessionMoveParams, SessionMoveResult, SessionTakeBackParams, SessionTakeBackResult,
    SessionTakeOverParams, SessionTakeOverResult,
};

use crate::budgets::{
    SESSION_MOVE_REQUEST_BUDGET_MS, SESSION_TAKE_BACK_REQUEST_BUDGET_MS,
    SESSION_TAKE_OVER_REQUEST_BUDGET_MS,
};
use crate::{Client, ClientError};

/// How an elapsed deadline of a call that changes nothing is reported.
const UNCHANGED: fn(Option<String>, Duration) -> ClientError =
    |host, timeout| ClientError::RequestTimeout { host, timeout };

impl Client {
    /// Move a session to another host, or, with `plan_only`, answer what a move
    /// would meet.
    ///
    /// An elapsed deadline of a move returns
    /// [`ClientError::SessionMoveOutcomeUnknown`]: it may still start.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the transport fails or the daemon refuses.
    pub async fn session_move(
        &mut self,
        params: SessionMoveParams,
    ) -> Result<SessionMoveResult, ClientError> {
        let unanswered: fn(Option<String>, Duration) -> ClientError = if params.plan_only {
            UNCHANGED
        } else {
            |host, timeout| ClientError::SessionMoveOutcomeUnknown { host, timeout }
        };
        self.call_lifecycle::<method::SessionMove>(
            params,
            SESSION_MOVE_REQUEST_BUDGET_MS,
            unanswered,
        )
        .await
    }

    /// Own a moved session on this host again.
    ///
    /// An elapsed deadline returns
    /// [`ClientError::SessionTakeBackOutcomeUnknown`]: it may still complete.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the transport fails or the daemon refuses.
    pub async fn session_take_back(
        &mut self,
        params: SessionTakeBackParams,
    ) -> Result<SessionTakeBackResult, ClientError> {
        self.call_lifecycle::<method::SessionTakeBack>(
            params,
            SESSION_TAKE_BACK_REQUEST_BUDGET_MS,
            |host, timeout| ClientError::SessionTakeBackOutcomeUnknown { host, timeout },
        )
        .await
    }

    /// Start a session here from what its host sent ahead, or, without
    /// `confirm`, answer what that would start from.
    ///
    /// Runs on a dedicated connection whose response budget is that of a
    /// creation; an explicit request timeout overrides it. An elapsed deadline
    /// of a confirmed take-over returns
    /// [`ClientError::SessionTakeOverOutcomeUnknown`]: the session may still be
    /// starting.
    pub async fn session_take_over(
        &mut self,
        params: SessionTakeOverParams,
    ) -> Result<SessionTakeOverResult, ClientError> {
        let unanswered: fn(Option<String>, Duration) -> ClientError = if params.confirm {
            |host, timeout| ClientError::SessionTakeOverOutcomeUnknown { host, timeout }
        } else {
            UNCHANGED
        };
        self.call_lifecycle::<method::SessionTakeOver>(
            params,
            SESSION_TAKE_OVER_REQUEST_BUDGET_MS,
            unanswered,
        )
        .await
    }
}
