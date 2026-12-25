//! Sandboxed sessions on the wire.
//!
//! A sandboxed session runs its program in a virtual machine with no network
//! card and no shared folder. Nothing here carries a credential: the record
//! names the machine, the base of the work and what has come out of it.

// Rust guideline compliant 2026-12-22

use crate::sandbox_login::SandboxLoginUse;
use crate::SessionId;
use serde::{Deserialize, Serialize};

/// Most folders a [`SandboxResult`] names as left out; the guest decides how
/// many there are, and the record stays small.
pub const MAX_SANDBOX_LEFT_OUT: usize = 64;
/// Longest folder name or failure text a [`SandboxResult`] keeps, in bytes.
pub const MAX_SANDBOX_TEXT_BYTES: usize = 256;

/// What runs the machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxProvider.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SandboxProvider {
    /// A Firecracker virtual machine.
    Firecracker,
    /// A value from a newer daemon.
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(SandboxProvider);

/// The kind of isolation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxKind.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SandboxKind {
    /// A virtual machine with its own kernel.
    Vm,
    /// A value from a newer daemon.
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(SandboxKind);

/// What the guest reaches on the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxNetwork.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SandboxNetwork {
    /// The public internet; this computer and private networks are closed.
    Public,
    /// Only the names the owner listed.
    List,
    /// A value from a newer daemon.
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(SandboxNetwork);

/// How the daemon knows that a report comes from this session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxAttestation.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SandboxAttestation {
    /// The worker vouches for the channel to the machine it started, not for
    /// a process inside it.
    Channel,
    /// A value from a newer daemon.
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(SandboxAttestation);

/// What became of the working tree's snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxSnapshotState.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SandboxSnapshotState {
    /// Nothing was uncommitted or untracked.
    Clean,
    /// The uncommitted and untracked files are in the snapshot commit.
    Taken,
    /// The snapshot failed: such files may exist only on the session's disk.
    Failed,
    /// A value from a newer daemon.
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(SandboxSnapshotState);

/// Work that has come out of a sandbox and lies in the daemon's repository of
/// the session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxResult.ts"))]
pub struct SandboxResult {
    /// The commit the guest's `HEAD` named.
    pub commit: String,
    /// Why the commits of the last export did not come out, with control
    /// characters quoted. [`Self::commit`] and [`Self::snapshot`] are then
    /// those of an earlier export, or the base commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub commits_failure: Option<String>,
    /// What became of the working tree's snapshot.
    pub snapshot_state: SandboxSnapshotState,
    /// A commit holding the working tree with its uncommitted and untracked
    /// files, present when the state is [`SandboxSnapshotState::Taken`], or
    /// an earlier one of the same commit when the last one failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub snapshot: Option<String>,
    /// Why the snapshot failed, with control characters quoted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub snapshot_failure: Option<String>,
    /// When what is kept was exported (RFC 3339).
    pub exported_at: String,
    /// Folders whose work did not come out, with control characters quoted: a
    /// repository of its own that holds some, a submodule's folder with files
    /// and no repository, a linked worktree of any of these with changes, by
    /// its absolute path when it lies outside, a repository under
    /// `.git/modules` or a worktree's `modules` with commits of its own, or one
    /// the export did not look at, which the entry says, as it says of a
    /// worktree that went with the machine's memory. At most
    /// [`MAX_SANDBOX_LEFT_OUT`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<Vec<String>>"))]
    pub left_out: Vec<String>,
    /// How many left-out folders [`Self::left_out`] does not name.
    #[serde(default, skip_serializing_if = "is_zero")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<u32>"))]
    pub left_out_omitted: u32,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "the signature serde's skip_serializing_if calls"
)]
fn is_zero(count: &u32) -> bool {
    *count == 0
}

/// The result `sandbox take` last wrote to the owner's repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxTaken.ts"))]
pub struct SandboxTaken {
    /// The guest commit that was taken.
    pub commit: String,
    /// The snapshot whose uncommitted changes were taken with it; absent when
    /// they were left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub snapshot: Option<String>,
}

/// A destination the network of a sandbox refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxRefusedConnection.ts"))]
pub struct SandboxRefusedConnection {
    /// The name or address the guest asked for. It is the guest's text: quote
    /// it wherever it is shown.
    pub host: String,
    /// The port, when a connection was asked for rather than a name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub port: Option<u16>,
    /// Why it was refused.
    pub reason: String,
}

/// The sandbox a session runs in, for its whole life.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionSandbox.ts"))]
pub struct SessionSandbox {
    /// What runs the machine.
    pub provider: SandboxProvider,
    /// The kind of isolation.
    pub kind: SandboxKind,
    /// What the guest reaches.
    pub network: SandboxNetwork,
    /// How its reports are attested.
    pub attestation: SandboxAttestation,
    /// Name of the stored login the session uses, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub login: Option<String>,
    /// What the login of the session has served, if it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub login_use: Option<SandboxLoginUse>,
    /// SHA-256 of the root image the session was created with.
    pub image: String,
    /// The commit the guest's clone started from.
    pub base_commit: String,
    /// The branch the guest works on, which `sandbox take` writes by default.
    pub branch: String,
    /// What has come out so far.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub result: Option<SandboxResult>,
    /// Whether [`Self::result`] holds everything the session's disk had when
    /// its last run ended. False while a run is live and after one that ended
    /// without a complete export, when the disk may hold newer work.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<bool>"))]
    pub fully_exported: bool,
    /// Whether the export the last run ended with was complete but for linked
    /// worktrees that went with the machine's memory, so no later run finds
    /// more. False, like [`Self::fully_exported`], while a run is live and
    /// after one without a complete export.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<bool>"))]
    pub only_memory_left: bool,
    /// What the last `sandbox take` wrote to the owner's repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub taken: Option<SandboxTaken>,
    /// The last connections the network refused since the session's last
    /// launch, the newest last. Only `session.inspect` responses carry it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(
        feature = "ts",
        ts(optional, as = "Option<Vec<SandboxRefusedConnection>>")
    )]
    pub refused: Vec<SandboxRefusedConnection>,
}

/// Parameters of `session.remove_discarding_work`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "SessionRemoveDiscardingWorkParams.ts")
)]
#[serde(deny_unknown_fields)]
pub struct SessionRemoveDiscardingWorkParams {
    /// The session to remove.
    pub session_id: SessionId,
    /// Accept unreadable processes as `session.remove_accepting_unconfirmed`
    /// does.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub accept_unconfirmed_cleanup: bool,
}
