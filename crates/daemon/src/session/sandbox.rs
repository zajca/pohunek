//! What the daemon decides about sandboxed sessions.
//!
//! A request for a sandbox never ends in an agent on the host: what the daemon
//! cannot run in a sandbox it refuses.

// Rust guideline compliant 2026-12-22

use std::sync::{Arc, OnceLock};

use protocol::{ErrorClass, ProtocolError, SessionNewParams, SESSION_NEW_SANDBOX_UNSUPPORTED_CODE};

use super::SessionRegistry;
use crate::sandbox_host::SandboxHost;

/// The sandbox of this daemon's host, when it runs sandboxed sessions.
pub(super) type Slot = OnceLock<Arc<SandboxHost>>;

impl SessionRegistry {
    /// The sandbox of this host, or `None` for a daemon that runs none.
    pub(crate) fn sandbox_host(&self) -> Option<Arc<SandboxHost>> {
        self.inner.sandbox.get().cloned()
    }

    /// Lets this registry set up and report the sandbox of `config`.
    ///
    /// Only a test build has this: neither a setting nor the environment turns
    /// sandboxed sessions on in a release.
    #[cfg(feature = "test-util")]
    pub fn enable_sandbox(&self, config: crate::sandbox_host::SandboxHostConfig) {
        // The first configuration stays.
        let _ = self.inner.sandbox.set(Arc::new(SandboxHost::new(config)));
    }
}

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
