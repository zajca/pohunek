//! Custody of a session record: which host owns it, at which epoch.

// Rust guideline compliant 2026-06-26

use protocol::{CustodyState, HostRef};
use serde::{Deserialize, Serialize};

/// The custody a session record carries. A record without it is owned by this
/// host at epoch 0.
///
/// A state this build does not know fails the decode of the whole line, so the
/// session is not loaded: nothing can start it, and the line stays in the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Custody {
    /// Ownership epoch: grows at each commit of a move and each take-back.
    pub epoch: u64,
    /// What this host may do with its copy.
    pub state: CustodyState,
    /// The latest move of the session on this host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub move_id: Option<String>,
    /// The other host of that move.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<HostRef>,
    /// When the state was entered (RFC 3339).
    pub since: String,
    /// The copy here may hold work the owner of the session does not have: it
    /// owned the session when a claim took that from it, and nothing showed
    /// that the other host started from all of it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub may_hold_newer_work: bool,
}
