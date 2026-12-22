//! Session moves between hosts: the allow-list and the peer methods.
//!
//! `move.*` methods manage who this host may move sessions to and accept them
//! from. `handover.*` methods are what one daemon asks of another over an
//! overlay; a daemon serves them to hosts on its allow-list only.

// Rust guideline compliant 2026-06-26

use serde::{Deserialize, Serialize};

use crate::{HostRef, SessionId};

/// Another host as the allow-list pins it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "MovePeer.ts"))]
pub struct MovePeer {
    /// Stable id the host reports about itself.
    pub host_id: String,
    /// Overlay the host is reached over.
    pub overlay: String,
    /// The overlay's identity of the host.
    pub peer_id: String,
}

/// Whether a session may request a move of itself to a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionMovePolicy.ts"))]
#[serde(rename_all = "snake_case")]
pub enum SessionMovePolicy {
    /// The owner approves each request.
    #[default]
    Ask,
    /// The request is carried out without approval.
    Allow,
}

/// A host this host may move sessions to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "MoveSendEntry.ts"))]
pub struct MoveSendEntry {
    /// The target host.
    pub peer: MovePeer,
    /// Repository identities whose sessions may move there.
    pub projects: Vec<String>,
    /// What a session's own request to move there takes.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(as = "Option<SessionMovePolicy>", optional))]
    pub session_may_move: SessionMovePolicy,
    /// Whether closing the lid moves sessions there.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub on_lid_close: bool,
}

/// Parameters of `move.allow_target`: the entry the list gets for that peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "MoveAllowTargetParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct MoveAllowTargetParams {
    /// The target host.
    pub peer: MovePeer,
    /// Repository identities whose sessions may move there.
    pub projects: Vec<String>,
    /// What a session's own request to move there takes.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(as = "Option<SessionMovePolicy>", optional))]
    pub session_may_move: SessionMovePolicy,
    /// Whether closing the lid moves sessions there.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub on_lid_close: bool,
}

/// Parameters of `move.allow_source`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "MoveAllowSourceParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct MoveAllowSourceParams {
    /// The source host.
    pub peer: MovePeer,
}

/// The allow-list of this host, the result of every `move.*` method.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "MovePeersResult.ts"))]
pub struct MovePeersResult {
    /// Hosts sessions may move to.
    pub send: Vec<MoveSendEntry>,
    /// Hosts sessions are accepted from.
    pub receive: Vec<MovePeer>,
}

/// The settled answer of a move on its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "HandoverOutcome.ts"))]
#[serde(rename_all = "snake_case")]
pub enum HandoverOutcome {
    /// The target owns the session.
    Committed,
    /// The move will never commit on the target.
    Revoked,
}

/// Parameters of `handover.resolve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "HandoverResolveParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct HandoverResolveParams {
    /// The move asked about.
    pub move_id: String,
    /// The session it moves.
    pub session_id: SessionId,
    /// Stable id of the calling host.
    pub source_host_id: String,
    /// Ownership epoch the commit would establish.
    pub epoch_to: u64,
}

/// Result of `handover.resolve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "HandoverResolveResult.ts"))]
pub struct HandoverResolveResult {
    /// The durable answer; absent when the target could not make it durable
    /// and the source has to ask again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub outcome: Option<HandoverOutcome>,
}

/// Parameters of `handover.supersede`: a claim that `owner` owns the session
/// at `epoch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "HandoverSupersedeParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct HandoverSupersedeParams {
    /// The move that connects the caller with the receiver.
    pub move_id: String,
    /// The session the claim is about.
    pub session_id: SessionId,
    /// Stable id of the calling host.
    pub source_host_id: String,
    /// Ownership epoch claimed.
    pub epoch: u64,
    /// The host that owns the session at that epoch; compared by `host_id`.
    pub owner: HostRef,
}

/// What a claim did to the receiver's copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SupersedeEffect.ts"))]
#[serde(rename_all = "snake_case")]
pub enum SupersedeEffect {
    /// The receiver holds no copy the notice changes.
    Unchanged,
    /// The receiver stopped its copy and keeps the files.
    Superseded,
    /// Both hosts claim the same epoch; a person decides.
    Conflict,
}

/// Result of `handover.supersede`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "HandoverSupersedeResult.ts"))]
pub struct HandoverSupersedeResult {
    /// What the claim did.
    pub effect: SupersedeEffect,
    /// The highest epoch the receiver knows; the caller applies it by the
    /// same rules.
    pub epoch: u64,
    /// The owner at that epoch.
    pub owner: HostRef,
}
