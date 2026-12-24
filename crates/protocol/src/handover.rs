//! Session moves between hosts: the allow-list and the peer methods.
//!
//! `move.*` methods manage who this host may move sessions to and accept them
//! from. `handover.*` methods are what one daemon asks of another over an
//! overlay; a daemon serves them to hosts on its allow-list only.

// Rust guideline compliant 2026-06-26

use serde::{Deserialize, Serialize};

use crate::{HostRef, LaunchBinding, RepoHookKind, SessionId};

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
    /// Whether a lid-close helper may move sessions there. It is stored for
    /// that helper; the daemon does nothing on it.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub on_lid_close: bool,
    /// Repositories of `projects` whose sessions are sent there after each
    /// finished turn, ahead of a move. A repository is prepared for one host.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<String>>", optional))]
    pub prepare: Vec<String>,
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
    /// Whether a lid-close helper may move sessions there; stored for it.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub on_lid_close: bool,
    /// Repositories of `projects` whose sessions are sent there after each
    /// finished turn, ahead of a move. A repository is prepared for one host.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<String>>", optional))]
    pub prepare: Vec<String>,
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
    /// The source has recorded that the move committed, so the target may
    /// drop its record of the move once it is old enough.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub received: bool,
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
    /// The checkpoint of the receiver the caller took the session over from,
    /// when no move of the receiver connects the two.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub checkpoint_id: Option<String>,
    /// The caller removed the copy that held work newer than what the
    /// receiver was started from.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub newer_work_dropped: bool,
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
    /// The receiver keeps work that is newer than what the caller took the
    /// session over from.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub newer_work: bool,
}

/// Who asked for a move.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "MoveRequestedBy.ts"))]
#[serde(rename_all = "snake_case")]
pub enum MoveRequestedBy {
    /// The owner, who can attach and answer a question the agent asks.
    Owner,
    /// The session itself.
    Session,
    /// A closing lid.
    Lid,
}

/// Parameters of `handover.open`: one part a move is about to send. The part
/// named `manifest` comes first; every other part is one it names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "HandoverOpenParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct HandoverOpenParams {
    /// The move.
    pub move_id: String,
    /// The session it moves.
    pub session_id: SessionId,
    /// Stable id of the calling host.
    pub source_host_id: String,
    /// Who asked for the move.
    pub requested_by: MoveRequestedBy,
    /// Ownership epoch the commit would establish.
    pub epoch_to: u64,
    /// `manifest`, `bundle` or `conversation-<index>`.
    pub part: String,
    /// Size of the whole part in bytes.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub size: u64,
    /// SHA-256 of the whole part, lower-case hex.
    pub sha256: String,
    /// Send the part from its start, whatever is already there.
    #[serde(default)]
    pub restart: bool,
}

/// Result of `handover.open`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "HandoverOpenResult.ts"))]
pub struct HandoverOpenResult {
    /// One-use id of the stream that carries the rest of the part; absent for a
    /// part that is already complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_id: Option<String>,
    /// Bytes of the part the target holds; the stream starts after them.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub received: u64,
    /// SHA-256 of those bytes, for the source to compare before it resumes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Whether the part is complete and verified.
    pub complete: bool,
}

/// Parameters of `handover.prepare`: one part of a capture sent ahead of any
/// move. The part named `manifest` comes first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "HandoverPrepareParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct HandoverPrepareParams {
    /// The checkpoint the part belongs to.
    pub checkpoint_id: String,
    /// The session it captures.
    pub session_id: SessionId,
    /// Stable id of the calling host.
    pub source_host_id: String,
    /// Ownership epoch of the calling host.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub epoch: u64,
    /// `manifest`, `bundle` or `conversation-<index>`.
    pub part: String,
    /// Size of the whole part in bytes.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub size: u64,
    /// SHA-256 of the whole part, lower-case hex.
    pub sha256: String,
    /// Send the part from its start, whatever is already there.
    #[serde(default)]
    pub restart: bool,
}

/// Parameters of `handover.prepare_complete`: the checkpoint whose parts all
/// arrived.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "HandoverPrepareCompleteParams.ts")
)]
#[serde(deny_unknown_fields)]
pub struct HandoverPrepareCompleteParams {
    /// The checkpoint.
    pub checkpoint_id: String,
    /// The session it captures.
    pub session_id: SessionId,
    /// Stable id of the calling host.
    pub source_host_id: String,
    /// SHA-256 of its manifest.
    pub manifest_digest: String,
}

/// Result of `handover.prepare_complete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "HandoverPrepareCompleteResult.ts")
)]
pub struct HandoverPrepareCompleteResult {
    /// The commit this host keeps, which a later capture may link to.
    pub prepared_commit: String,
}

/// Parameters of `handover.prepare_drop`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "HandoverPrepareDropParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct HandoverPrepareDropParams {
    /// The session.
    pub session_id: SessionId,
    /// Stable id of the calling host.
    pub source_host_id: String,
}

/// A take-over of the caller's session its target has not been able to tell
/// yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "HandoverTakenOver.ts"))]
pub struct HandoverTakenOver {
    /// Id of the move that connects the two hosts from now on.
    pub move_id: String,
    /// The checkpoint the session was taken over from.
    pub checkpoint_id: String,
    /// The epoch the answering host owns the session at.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub epoch: u64,
}

/// Result of `handover.prepare_drop`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "HandoverPrepareDropResult.ts"))]
pub struct HandoverPrepareDropResult {
    /// The take-over of the session the caller has not learned of; nothing was
    /// dropped then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub taken_over: Option<HandoverTakenOver>,
    /// Whether this host held anything of the session.
    pub dropped: bool,
}

/// Parameters of `handover.stage` and `handover.commit`: the move whose parts
/// all arrived.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "HandoverStageParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct HandoverStageParams {
    /// The move.
    pub move_id: String,
    /// The session it moves.
    pub session_id: SessionId,
    /// Stable id of the calling host.
    pub source_host_id: String,
    /// SHA-256 of the manifest the move sent.
    pub manifest_digest: String,
}

/// Result of `handover.stage`: the content is imported and the commit may be
/// sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "HandoverStageResult.ts"))]
pub struct HandoverStageResult {
    /// The branch the session gets on the target.
    pub branch: String,
    /// Whether that is a new name.
    pub renamed: bool,
}

/// A line the target answers on a part stream: that it is ready, and then that
/// the part arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "HandoverStreamReply.ts"))]
pub struct HandoverStreamReply {
    /// Bytes of the part the target holds.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub received: u64,
    /// Whether the part is complete and verified.
    pub complete: bool,
}

/// Parameters of `handover.check`: what a move would bring.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "HandoverCheckParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct HandoverCheckParams {
    /// The move asked about.
    pub move_id: String,
    /// The session it would move.
    pub session_id: SessionId,
    /// Stable id of the calling host.
    pub source_host_id: String,
    /// Who asked for the move.
    pub requested_by: MoveRequestedBy,
    /// Ownership epoch the commit would establish.
    pub epoch_to: u64,
    /// Identity of the repository, `host/path`.
    pub repository: String,
    /// Branch of the session's worktree.
    pub branch: String,
    /// Commit the branch is at.
    pub head: String,
    /// Agent profile or runtime name the session runs.
    pub agent: String,
    /// Option choices the session was started with.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    #[cfg_attr(
        feature = "ts",
        ts(optional, as = "Option<std::collections::BTreeMap<String, String>>")
    )]
    pub agent_options: std::collections::BTreeMap<String, String>,
    /// SHA-256 of the launch arguments of the source's profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub launch_args_digest: Option<String>,
    /// Nobody waits to attach to this move, also when the owner asked for it,
    /// as when every session moves at once.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub unattended: bool,
    /// Runtime package the session is bound to.
    pub binding: LaunchBinding,
    /// Release of the agent program, when it is probed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub program_version: Option<String>,
    /// Bytes the move would send.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub size_bytes: u64,
    /// The session skips the in-repo hook layer.
    pub skip_repo_hooks: bool,
    /// The repository hook scripts of the session's worktree.
    pub hook_scripts: Vec<HandoverHookScript>,
    /// The git filter drivers the source applies to files of the worktree.
    /// The target has to configure them too, or a later commit there stores
    /// the files without them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<String>>", optional))]
    pub filters: Vec<String>,
}

/// One repository hook script of a worktree that would move. It carries no
/// permission: the target decides from its own project record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "HandoverHookScript.ts"))]
#[serde(deny_unknown_fields)]
pub struct HandoverHookScript {
    /// The event the script is for.
    pub event: RepoHookKind,
    /// SHA-256 of the script's bytes; absent when the script can never run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub sha256: Option<String>,
}

/// One thing a preflight found. A blocker with a code the reader does not
/// know blocks all the same.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "MoveFinding.ts"))]
pub struct MoveFinding {
    /// Stable code.
    pub code: String,
    /// One line of what is wrong and what to do about it. It may name files
    /// of the worktree, never their content.
    pub detail: String,
    /// The paths or names the finding is about, when it names some. The list
    /// may be shorter than `count`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<String>>", optional))]
    pub names: Vec<String>,
    /// How many things the finding is about, when it counts them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(type = "number", optional))]
    pub count: Option<u64>,
    /// Whether the other host of the move found it, so the text is about that
    /// host.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub on_target: bool,
}

/// Transfer limits of the target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "MoveTargetLimits.ts"))]
pub struct MoveTargetLimits {
    /// Largest part.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub max_part_bytes: u64,
    /// Most bytes one move stages.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub max_move_bytes: u64,
}

/// Result of `handover.check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "HandoverCheckResult.ts"))]
pub struct HandoverCheckResult {
    /// Stable id of the target, which the source compares with its list.
    pub host_id: String,
    /// Why the move cannot run; all of them.
    pub blockers: Vec<MoveFinding>,
    /// What will differ.
    pub warnings: Vec<MoveFinding>,
    /// The target's transfer limits.
    pub limits: MoveTargetLimits,
    /// Commits the target has, so the source can leave them out.
    pub haves: Vec<String>,
    /// Branch the session would be on here, when the repository is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub branch: Option<String>,
    /// The commit this host holds of the session from the caller, which a
    /// capture may link to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub prepared_commit: Option<String>,
}
