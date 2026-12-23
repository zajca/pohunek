//! What a create says when it fails or warns.

// Rust guideline compliant 2026-12-23

use protocol::{ProtocolError, SessionId, SessionInfo, SessionWarning};

use crate::worktree::{note_backup, HookStderrTail};

/// `err` plus the backup ref of a `branch_source: remote` reset, when the request
/// made one: the failed create leaves the branch at the remote head, so the old
/// head is reachable only through that ref.
pub(super) fn note_kept_backup(
    err: ProtocolError,
    branch: Option<&str>,
    source: Option<&protocol::WorktreeSource>,
) -> ProtocolError {
    match (
        branch,
        source.and_then(|source| source.backup_ref.as_deref()),
    ) {
        (Some(branch), Some(backup)) => note_backup(err, branch, backup),
        _ => err,
    }
}

/// Extends a failed create's error `msg` with the compensation it left
/// pending for the supervision retry.
pub(super) fn unfinished_compensation_message(msg: &str, id: &SessionId) -> String {
    format!(
        "{msg}; session {} keeps its create record until its worktree is removed, \
         and stays listed as create_compensation_pending while the daemon retries the removal",
        id.0
    )
}

/// The one warning a launch on a forward-compatible untested release
/// carries (#2917): the probed release is newer than the declared range, so
/// it launches untested. `None` for an in-range release or no probe.
pub(super) fn untested_version_warning(
    program: Option<&crate::agent::ValidatedLaunchProgram>,
) -> Option<SessionWarning> {
    let program = program?;
    let (min, below) = program.untested_range()?;
    let version = program.version()?;
    Some(SessionWarning {
        kind: protocol::SessionWarningKind::RuntimeVersionUntested,
        message: format!(
            "runtime version {version} is newer than the declared range [{min}, {below}) and launches untested"
        ),
        detail: None,
    })
}

/// Appends each failing create hook's stderr tail to its `hook` warning in the
/// `session.new` result.
///
/// `info` is the caller's copy: the stored session, `session.list`, and the logs
/// keep the warning without the tail, which bounds what every listing carries.
pub(super) fn with_hook_stderr_tails(
    mut info: SessionInfo,
    tails: Vec<HookStderrTail>,
) -> SessionInfo {
    for tail in tails {
        let Some(warning) = info.warnings.get_mut(tail.warning) else {
            continue;
        };
        if warning.kind != protocol::SessionWarningKind::Hook {
            continue;
        }
        let detail = warning.detail.get_or_insert_with(String::new);
        detail.push_str("; stderr tail:\n");
        detail.push_str(&tail.text);
    }
    info
}
