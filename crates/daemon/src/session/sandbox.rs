//! What the daemon decides about sandboxed sessions.
//!
//! A request for a sandbox never ends in an agent on the host: what the daemon
//! cannot run in a sandbox it refuses.

// Rust guideline compliant 2026-12-22

use protocol::{ErrorClass, ProtocolError, SessionNewParams, SESSION_NEW_SANDBOX_UNSUPPORTED_CODE};

/// Admits a `session.new` before anything is created for it.
///
/// # Errors
///
/// Returns `session_new_sandbox_unsupported` for a request that asks for a
/// sandbox.
pub(super) fn admit(params: &SessionNewParams) -> Result<(), ProtocolError> {
    if params.sandbox {
        return Err(ProtocolError::new(
            ErrorClass::Daemon,
            SESSION_NEW_SANDBOX_UNSUPPORTED_CODE,
            "sandboxed sessions are not available in this release",
            Some("start the session without a sandbox".to_owned()),
        ));
    }
    Ok(())
}
