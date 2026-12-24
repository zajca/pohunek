//! Ownership of a session across hosts.
//!
//! A session has one owning host. The ownership epoch grows by one at each
//! commit of a move and at each take-back, and the custody state says what the
//! host that holds a record may do with its copy.

// Rust guideline compliant 2026-06-26

use serde::{Deserialize, Serialize};

use crate::{MoveFinding, SessionId, SessionInfo};

/// What a host may do with its copy of a session.
///
/// Only [`Self::Owner`] may start the session or give it input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "CustodyState.ts"))]
pub enum CustodyState {
    /// This host owns the session.
    Owner,
    /// A move is running and nothing that could start the target was sent.
    Fenced,
    /// A commit may have been sent; the outcome is unknown.
    Releasing,
    /// The target confirmed that it owns the session.
    Away,
    /// Another host holds a higher epoch; this copy is stopped.
    Superseded,
    /// Two hosts claim the same epoch; a person decides.
    Conflict,
    /// A state a newer daemon reports. It permits nothing.
    #[serde(rename = "unknown", skip_deserializing)]
    Unknown,
}

crate::tolerant_enum!(CustodyState);

/// What there is to tell a person about a session another host has a part in.
/// One value for each sentence the command line prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "MoveSituation.ts"))]
pub enum MoveSituation {
    /// The session asked to move and the owner has not approved it.
    AwaitingApproval,
    /// A move to the other host waits for the end of the turn.
    MovesAfterTurn,
    /// A move is running and the session is paused here.
    Moving,
    /// The other host has not answered the move yet.
    AwaitingTarget,
    /// The session runs on the other host.
    MovedAway,
    /// The session runs on the other host from an older state; newer work is
    /// only here.
    NewerWorkHere,
    /// The session runs here from an older state; the other host has newer
    /// work.
    NewerWorkOnPeer,
    /// Two hosts claim the session; a person decides.
    TwoHosts,
    /// A situation a newer daemon reports.
    #[serde(rename = "unknown", skip_deserializing)]
    Unknown,
}

crate::tolerant_enum!(MoveSituation);

/// Persisted step of one move, on the source or on the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "MoveStep.ts"))]
pub enum MoveStep {
    /// Source: the owner is asked to approve.
    Requested,
    /// Source: waiting for the agent's turn to end.
    Waiting,
    /// Source: input is refused.
    Fenced,
    /// Source: the agent is being stopped.
    Stopping,
    /// Source: the data to send is fixed.
    Captured,
    /// Source and target: the target has verified the data.
    Staged,
    /// Source: the commit is being sent.
    Releasing,
    /// Source: the target owns the session.
    Away,
    /// Source: the move ended and this host still owns the session.
    RolledBack,
    /// Source: a person took the session back.
    TakenBack,
    /// Target: data is arriving.
    Staging,
    /// Target: this host owns the session.
    Committed,
    /// Target: the launch is under way.
    Starting,
    /// Target: the agent runs.
    Running,
    /// Target: the agent runs and its first screen asks something.
    NeedsAttention,
    /// Target: the agent did not start; this host owns the session.
    StartFailed,
    /// Target: this move will never commit here.
    Revoked,
    /// A step a newer daemon reports.
    #[serde(rename = "unknown", skip_deserializing)]
    Unknown,
}

crate::tolerant_enum!(MoveStep);

/// A host taking part in a move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "HostRef.ts"))]
pub struct HostRef {
    /// Stable id the host reports about itself.
    pub host_id: String,
    /// Overlay the host is reached over.
    pub overlay: String,
    /// The overlay's identity of the host.
    pub peer_id: String,
    /// Display name.
    pub label: String,
}

/// Custody of a session as clients see it.
///
/// A session without this key is owned by the answering host and never moved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionCustody.ts"))]
pub struct SessionCustody {
    /// What the answering host may do with its copy.
    pub state: CustodyState,
    /// Ownership epoch; of two hosts that report one session, the higher wins.
    pub epoch: u64,
    /// The other host of the latest move.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub peer: Option<HostRef>,
    /// Step of the latest move on this host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub move_step: Option<MoveStep>,
    /// Since when the session is in this state on the answering host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub since: Option<String>,
    /// Why the latest move stands where it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub reason: Option<String>,
    /// The other host holds work of this session that is newer than what the
    /// answering host started it from.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub newer_work_on_peer: bool,
    /// The answering host does not own the session, and its copy may hold work
    /// the owner does not have: removing it needs that said.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub newer_work_here: bool,
    /// What a person is told about this; absent when the session is simply
    /// here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub situation: Option<MoveSituation>,
}

/// What the answering host has sent ahead of a move of a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionPreparation.ts"))]
pub struct SessionPreparation {
    /// The host it was sent to.
    pub peer: HostRef,
    /// The state that host holds: when it was captured. Absent while it holds
    /// none yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub prepared_at: Option<String>,
    /// Why nothing more is sent: `limit` when a limit of one of the hosts is
    /// reached, else the code of what keeps the content from moving, such as
    /// `detached_head`. The next turn tries again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub paused: Option<String>,
    /// The untracked files of that state whose name is that of a credential.
    /// They travel with the session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<String>>", optional))]
    pub credential_files: Vec<String>,
}

/// [`SessionCustody::reason`] of a releasing move whose commit got no answer:
/// the source asks the target until it knows who owns the session.
pub const MOVE_COMMIT_UNANSWERED: &str = "commit_unanswered";

/// [`SessionCustody::reason`] of a session taken back after its archived
/// conversation had expired: it is owned here again and cannot be resumed.
pub const MOVE_CONVERSATION_EXPIRED: &str = "conversation_expired";

/// Why a superseded copy asks for a person: it holds work that is newer than
/// what the other host took the session over from.
pub const MOVE_NEWER_WORK_HERE: &str = "newer_work_here";

/// [`SessionCustody::reason`] of a superseded copy that held newer work and was
/// removed: the other host is told that the work is gone.
pub const MOVE_NEWER_WORK_DROPPED: &str = "newer_work_dropped";

/// Why a session that was brought here was not started: another host claims it.
pub const MOVE_CLAIMED_ELSEWHERE: &str = "claimed_elsewhere";

/// Parameters of `session.take_back`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionTakeBackParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct SessionTakeBackParams {
    /// Session whose ownership returns to this host.
    pub session_id: SessionId,
    /// The caller accepts that the other copy may still run until it learns of
    /// the take-back, and that work done there is not included.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub confirm: bool,
}

/// Result of `session.take_back`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionTakeBackResult.ts"))]
pub struct SessionTakeBackResult {
    /// The session as this host owns it.
    pub session: SessionInfo,
}

/// Parameters of `session.remove` and `session.remove_accepting_unconfirmed`.
///
/// A bare session id is the shape every daemon of the protocol window
/// understands. The object form adds what a person has to agree to, which it
/// always states: another object is refused, not read as a removal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionRemoveParams.ts"))]
#[serde(untagged)]
pub enum SessionRemoveParams {
    /// The session to remove; a removal that would lose work nothing else has
    /// is refused.
    Id(SessionId),
    /// The session to remove, with the caller's acknowledgement.
    Options {
        /// The session to remove.
        session_id: SessionId,
        /// The caller accepts that newer work only this copy of a moved
        /// session holds is lost.
        lose_newer_work: bool,
    },
}

impl SessionRemoveParams {
    /// The removal of `session_id` that acknowledges the loss of newer work.
    #[must_use]
    pub fn losing_newer_work(session_id: SessionId) -> Self {
        Self::Options {
            session_id,
            lose_newer_work: true,
        }
    }

    /// The session and whether the loss of newer work is acknowledged.
    #[must_use]
    pub fn into_parts(self) -> (SessionId, bool) {
        match self {
            Self::Id(session_id) => (session_id, false),
            Self::Options {
                session_id,
                lose_newer_work,
            } => (session_id, lose_newer_work),
        }
    }
}

impl From<SessionId> for SessionRemoveParams {
    fn from(session_id: SessionId) -> Self {
        Self::Id(session_id)
    }
}

/// Result of `session.keep`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionKeepResult.ts"))]
pub struct SessionKeepResult {
    /// The session, no longer saying that another host has newer work.
    pub session: SessionInfo,
}

/// Parameters of `session.take_over`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionTakeOverParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct SessionTakeOverParams {
    /// Session to start here from what its host sent ahead.
    pub session_id: SessionId,
    /// The caller accepts that the other copy may still run and may hold newer
    /// work, which is not included. Without it only the plan is answered.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub confirm: bool,
}

/// Result of `session.take_over`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionTakeOverResult.ts"))]
pub struct SessionTakeOverResult {
    /// The host that owns the session and does not answer.
    pub peer: HostRef,
    /// The session's name there, when it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub name: Option<String>,
    /// When the state this host holds was captured (RFC 3339, that host's
    /// clock).
    pub captured_at: String,
    /// How old that state is by this host's clock, in seconds.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub age_seconds: u64,
    /// The session as this host owns it; absent from a plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub session: Option<SessionInfo>,
}

/// A session another host owns that this host could start from what that host
/// sent ahead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PreparedSession.ts"))]
pub struct PreparedSession {
    /// The session.
    pub session_id: SessionId,
    /// Its name on the host that owns it, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub name: Option<String>,
    /// The host that owns it.
    pub peer: HostRef,
    /// When the state this host holds was captured (RFC 3339, that host's
    /// clock).
    pub captured_at: String,
    /// How old that state is by this host's clock, in seconds.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub age_seconds: u64,
}

/// Result of `session.prepared`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionPreparedResult.ts"))]
pub struct SessionPreparedResult {
    /// What can be taken over here, by session id.
    pub sessions: Vec<PreparedSession>,
}

/// Parameters of `session.move`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionMoveParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct SessionMoveParams {
    /// Session to move.
    pub session_id: SessionId,
    /// Stable id of the target host, one the `send` list of `move.toml` names.
    pub to: String,
    /// Only report what a move would meet; nothing is changed.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub plan_only: bool,
    /// Move although the agent left work running; that work ends with the
    /// stop and is not started again.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub end_background: bool,
    /// Nobody is at a terminal to answer a question of the agent on the
    /// target, so one that may be asked there blocks the move.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub unattended: bool,
}

/// What a move that was asked for waits on before the daemon carries it out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "MoveAwaits.ts"))]
#[serde(rename_all = "snake_case")]
pub enum MoveAwaits {
    /// The owner approves it with the move command.
    Approval,
    /// The end of the agent's turn.
    TurnEnd,
}

/// Parameters of `session.move_cancel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionMoveCancelParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct SessionMoveCancelParams {
    /// Session whose move is withdrawn.
    pub session_id: SessionId,
}

/// Result of `session.move_cancel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionMoveCancelResult.ts"))]
pub struct SessionMoveCancelResult {
    /// The move that was withdrawn.
    pub move_id: String,
}

/// Result of `session.move`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionMoveResult.ts"))]
pub struct SessionMoveResult {
    /// The move that started; absent for a plan. Its progress is the custody
    /// of the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub move_id: Option<String>,
    /// Why the move cannot run; all of them.
    pub blockers: Vec<MoveFinding>,
    /// What will differ on the target.
    pub warnings: Vec<MoveFinding>,
    /// Identity of the session's repository, as the allow-list names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub repository: Option<String>,
    /// Longest wait between two asks of a host that owes an answer about a
    /// move: once it is reachable again, it is asked within this time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional, type = "number"))]
    pub retry_max_ms: Option<u64>,
    /// The caller is the session it names: nothing is asked of it, and the
    /// daemon carries the move out after its turn.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub own_session: bool,
    /// What a requested move waits on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub awaits: Option<MoveAwaits>,
}
