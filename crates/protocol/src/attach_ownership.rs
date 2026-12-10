//! Attach ownership view of a `session.inspect` response.

use serde::{Deserialize, Serialize};

/// Attach ownership view attached to a `session.inspect` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionAttachOwnership.ts"))]
pub struct SessionAttachOwnership {
    /// Current owner, when the session has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub owner: Option<SessionAttachClient>,
    /// Every client currently attached, owner included. Each entry carries its
    /// attach `stream_id`, so a client finds its own entry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clients: Vec<SessionAttachClient>,
}

/// One client attached to a session, as reported by `session.inspect`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionAttachClient.ts"))]
pub struct SessionAttachClient {
    /// Self-declared label from `session.attach`, when provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub client_label: Option<String>,
    /// Wall-clock milliseconds since the Unix epoch when the client attached.
    pub since_ms: u64,
    /// Whether this client is the session's current owner.
    pub owner: bool,
    /// Whether the client's stream is still connected. The owner stays listed,
    /// with `connected = false`, for the grace period after it disconnects.
    pub connected: bool,
    /// Attach stream id of this client: the `stream_id` its `session.attach`
    /// returned. Set on `clients` entries only; the `owner` entry can name a
    /// minted token that has not redeemed yet, and that id must not be exposed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub stream_id: Option<String>,
}
