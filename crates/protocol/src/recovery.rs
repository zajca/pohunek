//! Host-wide recovery: loss groups and the read-only recovery preflight.
//!
//! `session.loss_groups` answers which sessions a host lost together and, with
//! `preflight`, what `session.resume` would do for each of them. Nothing here
//! changes a session: recovery itself is the existing `session.resume`, run by
//! the caller once per member.

// Rust guideline compliant 2026-06-26

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::session::SessionId;

/// Most sessions one `session.loss_groups` call may name in `session_ids`.
///
/// A recovery picks its members by hand rarely; 256 covers the largest
/// incident seen on one host while keeping a request and its preflight bounded.
pub const MAX_LOSS_GROUP_SESSIONS: usize = 256;

/// Wire prefix of every loss group id: `lg-` and a ULID.
pub const LOSS_GROUP_ID_PREFIX: &str = "lg-";

/// Parameters for `session.loss_groups`.
///
/// At most one selector may be set. With none, the result covers every lost
/// session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionLossGroupsParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct SessionLossGroupsParams {
    /// Only sessions whose loss was detected at or after this RFC 3339 time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub since: Option<String>,
    /// Only the members of this loss group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub group: Option<String>,
    /// Only these sessions, at most [`MAX_LOSS_GROUP_SESSIONS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub session_ids: Option<Vec<SessionId>>,
    /// Also run the recovery preflight for every selected session and return
    /// one [`RecoveryCandidate`] each. Omitted when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub preflight: bool,
}

/// One set of sessions the host lost together.
///
/// A daemon-start reconcile pass forms one group; live losses detected within
/// the configured window of each other share one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "LossGroup.ts"))]
pub struct LossGroup {
    /// Opaque group id, `lg-` and a ULID.
    pub id: String,
    /// Earliest `loss_detected_at` of any member (RFC 3339).
    pub first_detected_at: String,
    /// Latest `loss_detected_at` of any member (RFC 3339).
    pub last_detected_at: String,
    /// Earliest `exit.ended_at` of any member, when the service manager
    /// recorded one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub earliest_ended_at: Option<String>,
    /// Members per cause: the `exit.cause`, else the `loss_cause`, else the
    /// `loss_reason`.
    pub causes: BTreeMap<String, u32>,
    /// Member sessions in detection order.
    pub members: Vec<SessionId>,
    /// Members whose preflight outcome is `would_recover`; set only when the
    /// call asked for the preflight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub recoverable: Option<u32>,
}

/// What `session.resume` would do for one lost session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "RecoveryOutcome.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum RecoveryOutcome {
    /// Every pre-launch check passed: `session.resume` would relaunch it.
    WouldRecover,
    /// `session.resume` would refuse; `reason` names its error code.
    NotRecoverable,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(RecoveryOutcome);

impl RecoveryOutcome {
    /// Returns the stable wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WouldRecover => "would_recover",
            Self::NotRecoverable => "not_recoverable",
            Self::Unknown => "unknown",
        }
    }
}

/// How to start a fresh session in place of a lost one that cannot resume.
///
/// A hint built from the record, never an action: relaunching creates a new
/// session id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "RecoveryRelaunch.ts"))]
pub struct RecoveryRelaunch {
    /// Agent profile or runtime of the lost session.
    pub agent: String,
    /// Working directory of the lost session.
    pub cwd: PathBuf,
    /// Name of the lost session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub name: Option<String>,
    /// Project the lost session belonged to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub project_id: Option<String>,
    /// Worktree the lost session ran in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub worktree_path: Option<PathBuf>,
}

/// The recovery preflight of one lost session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "RecoveryCandidate.ts"))]
pub struct RecoveryCandidate {
    /// The lost session.
    pub session_id: SessionId,
    /// Name of the session, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub name: Option<String>,
    /// Agent profile or runtime of the session.
    pub agent: String,
    /// Working directory of the session.
    pub cwd: PathBuf,
    /// Group the loss belongs to, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub loss_group: Option<String>,
    /// When the daemon committed the loss (RFC 3339), when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub loss_detected_at: Option<String>,
    /// Human-readable explanation of the loss.
    pub loss_message: String,
    /// What `session.resume` would do.
    pub outcome: RecoveryOutcome,
    /// Error code `session.resume` would return; set only with
    /// `not_recoverable`, or as an advisory with `would_recover` when a check
    /// needs an effect the preflight does not perform.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub reason: Option<String>,
    /// Native conversation id the resume would target, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub native_session_id: Option<String>,
    /// Native conversation transcript path the resume would target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub native_session_path: Option<String>,
    /// When the native conversation was last active (RFC 3339), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub native_last_activity_at: Option<String>,
    /// How to start a fresh session instead; set only with `not_recoverable`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub relaunch: Option<RecoveryRelaunch>,
}

/// Result of `session.loss_groups`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionLossGroupsResult.ts"))]
pub struct SessionLossGroupsResult {
    /// Groups of selected lost sessions, oldest first.
    pub groups: Vec<LossGroup>,
    /// Selected lost sessions without a recorded group, such as a loss
    /// recorded before groups existed.
    pub ungrouped: Vec<SessionId>,
    /// One preflight per selected lost session, in detection order, with the
    /// ungrouped ones last; set only when the call asked for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub members: Option<Vec<RecoveryCandidate>>,
}
