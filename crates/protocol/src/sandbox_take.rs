//! `sandbox.take`: the only step that writes a sandboxed session's work into
//! the owner's repository.

// Rust guideline compliant 2026-12-23

use serde::{Deserialize, Serialize};

use crate::SessionId;

/// The most names one list of a [`SandboxTakeResult`] carries.
pub const MAX_SANDBOX_TAKE_NAMES: usize = 200;

/// The change holds files that tools run by themselves, and the request does
/// not accept them.
pub const SANDBOX_TAKE_NEEDS_CONFIRMATION_CODE: &str = "sandbox_take_needs_confirmation";
/// The last export of the session was not taken, and no earlier one holds
/// work.
pub const SANDBOX_IMPORT_REFUSED_CODE: &str = "sandbox_import_refused";
/// The branch to write is checked out in a worktree of the host.
pub const SANDBOX_BRANCH_CHECKED_OUT_CODE: &str = "sandbox_branch_checked_out";
/// The branch to write holds commits the session's work does not build on.
pub const SANDBOX_BRANCH_DIVERGED_CODE: &str = "sandbox_branch_diverged";
/// The work or the branch changed after the preview the request confirms.
pub const SANDBOX_RESULT_CHANGED_CODE: &str = "sandbox_result_changed";

/// Parameters of `sandbox.take`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxTakeParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct SandboxTakeParams {
    /// The session whose work is taken.
    pub session_id: SessionId,
    /// The branch to create or fast-forward; absent means the session's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub branch: Option<String>,
    /// Take the uncommitted and untracked files too, as one commit.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub uncommitted: bool,
    /// Take files that tools run by themselves.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub accept_auto_run_files: bool,
    /// Say what a take would do and write nothing to the repository.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub preview: bool,
    /// What a preview showed; the take refuses when it no longer holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub expected: Option<SandboxTakeState>,
}

/// What a take was decided on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxTakeState.ts"))]
#[serde(deny_unknown_fields)]
pub struct SandboxTakeState {
    /// The guest commit that had come out.
    pub commit: String,
    /// The snapshot that had come out, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub snapshot: Option<String>,
    /// The commit the branch named; absent when it did not exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub branch_at: Option<String>,
}

/// What a take did, or would do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxTakeOutcome.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SandboxTakeOutcome {
    /// A preview: there is something to take.
    Preview,
    /// The branch was created.
    Created,
    /// The branch was fast-forwarded.
    FastForwarded,
    /// The branch held the uncommitted files of an earlier take; those were
    /// replaced by the commit now taken.
    Replaced,
    /// The branch already holds the work.
    AlreadyTaken,
    /// There is nothing to take with these parameters.
    Nothing,
    /// A value from a newer daemon.
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(SandboxTakeOutcome);

/// One file name that came from a guest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxName.ts"))]
pub struct SandboxName {
    /// The name with control characters quoted, fit for a terminal.
    pub name: String,
    /// The exact bytes of the name, as hexadecimal digits; empty for a name
    /// that is shown shortened.
    pub bytes: String,
}

/// Names that came from a guest, of which a long list is cut.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxNames.ts"))]
pub struct SandboxNames {
    /// At most [`MAX_SANDBOX_TAKE_NAMES`] of them.
    pub names: Vec<SandboxName>,
    /// How many more there are.
    #[serde(default)]
    pub omitted: u32,
}

impl SandboxNames {
    /// How many names there are, listed or not.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.names.len() as u64 + u64::from(self.omitted)
    }
}

/// Result of `sandbox.take`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxTakeResult.ts"))]
pub struct SandboxTakeResult {
    /// What happened.
    pub outcome: SandboxTakeOutcome,
    /// The branch in question.
    pub branch: String,
    /// What the take was decided on; absent when nothing has come out yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub state: Option<SandboxTakeState>,
    /// The commit the branch names after the take, or would name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub tip: Option<String>,
    /// Commits of the session since the one it started from.
    pub commits: u32,
    /// Files with uncommitted or untracked changes in the snapshot.
    pub uncommitted: SandboxNames,
    /// Files of the commits that tools run by themselves.
    pub auto_run: SandboxNames,
    /// Files of the commits and the snapshot together that tools run by
    /// themselves.
    pub auto_run_uncommitted: SandboxNames,
    /// What did not come out of the sandbox, one sentence each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<String>>", optional))]
    pub notes: Vec<String>,
}

/// `name` with its control characters and whatever is no text quoted: the one
/// form in which a name that came from a guest is shown.
#[must_use]
pub fn quoted_guest_name(name: &[u8]) -> String {
    String::from_utf8_lossy(name).escape_debug().to_string()
}
