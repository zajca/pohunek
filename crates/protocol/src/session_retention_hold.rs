//! Why a retention sweep keeps a session it selected.

// Rust guideline compliant 2026-12-23

use serde::{Deserialize, Serialize};

/// Why a retention sweep refused a session whose age already matched the policy.
///
/// A sweep is unattended, so it removes a pohunek-owned worktree only when it
/// can prove the checkout holds nothing that removal would destroy. Every hold
/// below keeps the session and its worktree until an operator removes them
/// deliberately with `session rm`, which refuses only a sandbox holding work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionRetentionHold.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SessionRetentionHold {
    /// The owned worktree has uncommitted changes to tracked files.
    WorktreeUncommitted,
    /// The owned worktree has untracked files.
    WorktreeUntracked,
    /// The owned worktree's commits are contained in no other branch, remote
    /// branch or tag.
    WorktreeUnpushed,
    /// The owned worktree's state could not be determined, so the sweep fails
    /// closed and keeps it.
    WorktreeUnknown,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    /// The session's sandbox holds work that was not taken out of it.
    SandboxWork,
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(SessionRetentionHold);

impl SessionRetentionHold {
    /// Returns the stable wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WorktreeUncommitted => "worktree_uncommitted",
            Self::WorktreeUntracked => "worktree_untracked",
            Self::WorktreeUnpushed => "worktree_unpushed",
            Self::WorktreeUnknown => "worktree_unknown",
            Self::SandboxWork => "sandbox_work",
            Self::Unknown => "unknown",
        }
    }
}
