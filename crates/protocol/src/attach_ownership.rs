//! Attach ownership wire shapes: who owns a session's attach, and how another
//! attached client asks to become the owner.

use serde::{Deserialize, Serialize};

use crate::SessionId;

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

/// Payload for `attach_ownership`.
///
/// Published when the owner role of a session moves between clients that are
/// already connected: an in-place claim, a displacement by a `take`, a restored
/// displaced owner, or a promotion after the owner's grace lapsed. The view is
/// the same shape `session.inspect` reports, so a live client finds its own
/// entry by its attach `stream_id` and follows its role without reconnecting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AttachOwnershipEvent.ts"))]
pub struct AttachOwnershipEvent {
    /// Session whose attach roles moved.
    pub session_id: SessionId,
    /// Every client attached to the session after the change, owner included.
    pub ownership: SessionAttachOwnership,
}

/// Parameters for `session.claim_ownership`.
///
/// A client whose attach stream is connected as a viewer asks the daemon to
/// make that stream the owner, so its input and its terminal geometry drive the
/// PTY without tearing the stream down and attaching again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "SessionClaimOwnershipParams.ts")
)]
pub struct SessionClaimOwnershipParams {
    /// Active attach stream that should become the owner.
    pub stream_id: String,
}

/// Result returned by `session.claim_ownership`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "SessionClaimOwnershipResult.ts")
)]
pub struct SessionClaimOwnershipResult {
    /// Whether `stream_id` owns the session after the claim.
    ///
    /// A stream that is not an active attach of any session reports `false`,
    /// shaped exactly like a refused claim on purpose: the answer never tells a
    /// caller whether a stream id it guessed exists.
    pub is_owner: bool,
}

// Rust guideline compliant 2026-12-14
