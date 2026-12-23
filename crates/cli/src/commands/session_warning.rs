//! How a session warning is named in the CLI's text output.

// Rust guideline compliant 2026-12-23

use protocol::SessionWarningKind;

pub(crate) fn warning_kind_label(kind: SessionWarningKind) -> &'static str {
    match kind {
        SessionWarningKind::Fetch => "fetch",
        SessionWarningKind::BaseBranchFallback => "base_branch_fallback",
        SessionWarningKind::SetupScript => "setup_script",
        SessionWarningKind::Hook => "hook",
        SessionWarningKind::NativeRecovery => "native_recovery",
        SessionWarningKind::BranchAheadOfRemote => "branch_ahead_of_remote",
        SessionWarningKind::RuntimeVersionUntested => "runtime_version_untested",
        SessionWarningKind::UncommittedOutside => "uncommitted_outside",
        SessionWarningKind::SandboxToolLeftOut => "sandbox_tool_left_out",
        SessionWarningKind::SandboxStartsAtRoot => "sandbox_starts_at_root",
        SessionWarningKind::Unknown => "unknown",
    }
}
