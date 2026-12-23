//! What the daemon decides about sandboxed sessions.
//!
//! A request for a sandbox never ends in an agent on the host: what the daemon
//! cannot run in a sandbox it refuses.

// Rust guideline compliant 2026-12-22

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use pohunek_worker_protocol::SANDBOX_STOP_GRACE;

use protocol::{
    ErrorClass, ProtocolError, SessionId, SessionNewParams, SANDBOX_UNAVAILABLE_CODE,
    SESSION_NEW_SANDBOX_UNSUPPORTED_CODE,
};

use super::{SessionRegistry, SessionRegistryConfig};
use crate::sandbox_host::SandboxHost;

/// The sandbox of this daemon's host, when it runs sandboxed sessions.
pub(super) type Slot = OnceLock<Arc<SandboxHost>>;

impl SessionRegistryConfig {
    /// The stop grace of a generation: a sandboxed one is given at least the
    /// time its machine needs to end with its disk synced.
    pub(super) fn stop_grace_of(&self, sandboxed: bool) -> Duration {
        if sandboxed {
            self.stop_grace.max(SANDBOX_STOP_GRACE)
        } else {
            self.stop_grace
        }
    }

    /// Longest the daemon waits for a worker to answer a stop.
    ///
    /// A worker's stop waits one grace for the process group after `SIGTERM`
    /// and, up to the kill reap deadline, for the root after `SIGKILL`. Its
    /// marker sweep then waits a grace after `SIGTERM`, a grace after
    /// `SIGKILL` and up to a grace re-reading unreadable markers, before the
    /// terminal-commit wait. A worker silent past all of them and the headroom
    /// is frozen; the bound is deliberately generous because only a frozen
    /// worker ever reaches it.
    pub(crate) fn worker_stop_bound(&self, sandboxed: bool) -> Duration {
        let grace = self.stop_grace_of(sandboxed);
        grace
            .saturating_mul(4)
            .saturating_add(self.kill_reap_deadline.max(grace))
            .saturating_add(self.terminal_commit_wait)
            .saturating_add(self.worker_stop_headroom)
    }
}

impl SessionRegistry {
    /// Refuses to resume a session that has a sandbox: a resume cannot put it
    /// there, and a sandboxed session never runs on the host.
    ///
    /// # Errors
    ///
    /// Returns `sandbox_unavailable` for such a session, and when the record
    /// of an unregistered one cannot be read.
    pub(super) async fn refuse_sandboxed_resume(
        &self,
        id: &SessionId,
    ) -> Result<(), ProtocolError> {
        let sandboxed = match (self.registered_with_sandbox(id).await, &self.inner.store) {
            (Some(sandboxed), _) => sandboxed,
            (None, None) => false,
            (None, Some(store)) => store
                .load_sessions()
                .map_err(|error| {
                    unavailable(format!("the record of the session cannot be read: {error}"))
                })?
                .iter()
                .any(|record| record.session_id == id.0 && record.info.sandbox.is_some()),
        };
        if sandboxed {
            return Err(not_startable());
        }
        Ok(())
    }

    /// Refuses a launch on the host of a registered session that has a sandbox.
    ///
    /// The launch of a new session asks this before the session is registered,
    /// so it reads memory only.
    ///
    /// # Errors
    ///
    /// Returns `sandbox_unavailable` for such a session.
    pub(super) async fn refuse_host_launch(&self, id: &SessionId) -> Result<(), ProtocolError> {
        if self.registered_with_sandbox(id).await == Some(true) {
            return Err(not_startable());
        }
        Ok(())
    }

    /// Whether the registered session `id` has a sandbox.
    async fn registered_with_sandbox(&self, id: &SessionId) -> Option<bool> {
        let sessions = self.inner.sessions.read().await;
        sessions.get(id).map(|entry| entry.info.sandbox.is_some())
    }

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
/// sandbox of a daemon that runs none.
pub(super) fn admit(params: &SessionNewParams, sandboxes: bool) -> Result<(), ProtocolError> {
    if params.sandbox && !sandboxes {
        return Err(ProtocolError::new(
            ErrorClass::Daemon,
            SESSION_NEW_SANDBOX_UNSUPPORTED_CODE,
            "sandboxed sessions are not available in this release",
            Some("start the session without a sandbox".to_owned()),
        ));
    }
    Ok(())
}

fn not_startable() -> ProtocolError {
    unavailable("this daemon cannot start a session in its sandbox".to_owned())
}

fn unavailable(message: String) -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Daemon,
        SANDBOX_UNAVAILABLE_CODE,
        message,
        Some("start a new session without a sandbox".to_owned()),
    )
}

#[cfg(test)]
#[path = "sandbox_tests.rs"]
mod tests;
