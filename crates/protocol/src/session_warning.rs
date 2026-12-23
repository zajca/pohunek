//! Non-fatal warnings of a session.

use serde::{Deserialize, Serialize};

/// The kind of a non-fatal session warning.
///
/// The worktree variants mirror a Kandev worktree warning field (see
/// `docs/architecture.md` "Projects and Worktree Isolation"): none of them aborts session
/// creation — the worktree is kept, the warning is surfaced, and the user
/// decides whether to intervene.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionWarningKind.ts"))]
#[serde(rename_all = "snake_case")]
pub enum SessionWarningKind {
    /// A `git fetch` from the configured remote failed; the worktree was bound
    /// from the local base ref instead, which may be out of date.
    Fetch,
    /// The requested base branch was not used: it did not exist and the
    /// worktree was bound from the repository's default branch, or the
    /// session's branch already existed locally at another commit and was
    /// checked out as it is. The `message` says which.
    BaseBranchFallback,
    /// The repository setup script failed; the worktree was kept without it.
    SetupScript,
    /// A lifecycle hook (worktree pre/post-create or -remove, or a session-level
    /// hook) failed, timed out, or could not be run, or the managed hook assets
    /// of the session's agent are installed but outdated (the `message` then
    /// names the `pohunek integration install` command). Non-fatal: the session
    /// proceeds and the worktree is kept. The failing event name + reason ride in
    /// the warning's `message`/`detail`, not the kind (a **unit** variant, so the
    /// enum stays `Copy` and serializes to the bare string `"hook"`).
    /// `session.list` also uses it, without storing it, for a session launched
    /// from a package digest that a recorded catalog revoked: the `detail`
    /// then starts with `package_revoked digest=`.
    Hook,
    /// The session's stored native recovery record could not be completed
    /// after an upgrade, so it cannot resume natively. The session
    /// stays listed; start a new session and resume the native conversation
    /// from the reference in the warning's `detail`.
    NativeRecovery,
    /// A `remote` worktree session started at the local head of a branch that
    /// is ahead of `origin/<branch>`, so commits not on the remote are in the
    /// worktree. The `detail` names both heads.
    BranchAheadOfRemote,
    /// The launched runtime release is newer than its package declares but
    /// forward-compatible (at or beyond `below`, in the same major as
    /// `min`), so it launches untested (#2917). The `message` names the
    /// probed release and the declared `[min, below)` range.
    RuntimeVersionUntested,
    /// The checkout of a sandboxed session holds uncommitted files, which are
    /// not inside the sandbox.
    UncommittedOutside,
    /// A tool folder of the host, or a part of one, is not inside the sandbox.
    SandboxToolLeftOut,
    /// A session that had to be sandboxed started at the root of its checkout,
    /// not in the directory below it that the request named.
    SandboxStartsAtRoot,
    /// A kind this build does not know, sent by a newer daemon. Decoding a
    /// [`SessionInfo`] drops warnings of this kind, and serializing it fails,
    /// so it never reaches a display or a re-emitted document.
    #[serde(other, skip_serializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

/// A non-fatal warning surfaced for a session.
///
/// Carries a machine-readable [`kind`](Self::kind), a human-readable summary,
/// and optional raw detail (e.g. trimmed git output) for debugging. Never
/// contains secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionWarning.ts"))]
pub struct SessionWarning {
    /// Machine-readable warning kind.
    pub kind: SessionWarningKind,
    /// Human-readable summary of what happened and what was done instead.
    pub message: String,
    /// Optional longer detail (e.g. trimmed git stderr) for diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub detail: Option<String>,
}
