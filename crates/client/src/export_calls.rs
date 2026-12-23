//! Calls that wait longer than an ordinary one: the response deadline of a
//! request with a budget, and `sandbox.take` and `session.diff`, which may
//! wait for an export of a sandbox.

// Rust guideline compliant 2026-12-23

use std::time::Duration;

use protocol::{Method, SandboxTakeParams, SessionDiffParams, SessionId};

use crate::transport::{dedicated_request_timeout, CallGate};
use crate::{Client, ClientError, ClientOptions, DEFAULT_REQUEST_TIMEOUT};

/// Response budget of `sandbox.take`, and of `session.diff` of a sandboxed
/// session: both take in an export of up to hundreds of megabytes.
pub const SANDBOX_TAKE_REQUEST_BUDGET_MS: u32 = 15 * 60 * 1_000;

/// Response timeout of a lifecycle request whose daemon work is bounded by
/// `budget_ms`; an explicit or nondefault `request_timeout` wins.
pub(crate) fn lifecycle_request_timeout(options: ClientOptions, budget_ms: u32) -> Duration {
    if options.request_timeout_explicit || options.request_timeout != DEFAULT_REQUEST_TIMEOUT {
        options.request_timeout
    } else {
        dedicated_request_timeout(options.request_timeout, budget_ms)
    }
}

impl Client {
    /// The gate of a generic call: a take, and the diff of a sandboxed session,
    /// go on a connection that waits for an export.
    pub(crate) async fn route<M>(
        &mut self,
        params: M::Params,
    ) -> Result<CallGate<M::Params>, ClientError>
    where
        M: Method,
    {
        if M::NAME == protocol::method::SANDBOX_TAKE {
            let params =
                serde_json::from_value::<SandboxTakeParams>(serde_json::to_value(params)?)?;
            let result = self
                .call_with_export::<protocol::method::SandboxTake>(params)
                .await?;
            return Ok(CallGate::Routed(serde_json::to_value(result)?));
        }
        if M::NAME != protocol::method::SESSION_DIFF {
            return self.call_gated::<M>(M::NAME, params).await;
        }
        if !self.deadline_is_chosen() {
            let diff = serde_json::from_value::<SessionDiffParams>(serde_json::to_value(&params)?)?;
            if self.is_sandboxed(diff.session_id.clone()).await? {
                let result = self
                    .call_with_export::<protocol::method::SessionDiff>(diff)
                    .await?;
                return Ok(CallGate::Routed(serde_json::to_value(result)?));
            }
        }
        Ok(CallGate::Unclaimed(params))
    }

    /// Whether the caller set the response deadline itself; it then holds for
    /// every method.
    fn deadline_is_chosen(&self) -> bool {
        self.options.request_timeout_explicit
            || self.options.request_timeout != DEFAULT_REQUEST_TIMEOUT
    }

    /// Whether the daemon says session `id` runs in a sandbox. A refusal to say
    /// so is left to the request that follows.
    async fn is_sandboxed(&mut self, id: SessionId) -> Result<bool, ClientError> {
        match self
            .call_direct::<protocol::method::SessionInspect>(id)
            .await
        {
            Ok(session) => Ok(session.sandbox.is_some()),
            Err(ClientError::Protocol(_) | ClientError::RemoteProtocol { .. }) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Runs a request that waits for an export on a dedicated connection with
    /// [`SANDBOX_TAKE_REQUEST_BUDGET_MS`]; a chosen deadline wins.
    async fn call_with_export<M>(&mut self, params: M::Params) -> Result<M::Output, ClientError>
    where
        M: Method,
    {
        let timeout = lifecycle_request_timeout(self.options, SANDBOX_TAKE_REQUEST_BUDGET_MS);
        let mut client = self
            .connect_dedicated(self.options.with_request_timeout(timeout))
            .await?;
        client.call_direct::<M>(params).await
    }
}
