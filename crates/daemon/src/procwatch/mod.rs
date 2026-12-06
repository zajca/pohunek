//! Re-exports shared process observation contracts.

// Rust guideline compliant 2026-09-28

#[doc(inline)]
pub use pohunek_platform::process::{
    Error, ExitWatch, HostInspector, OwnershipMarkers, Pid, ProcessFact, ProcessIdentity,
    ProcessInspector, ProcessMatchers, StartIdentity,
};

#[cfg(any(test, feature = "test-util"))]
pub(crate) mod readable_host;

#[cfg(feature = "test-util")]
mod lock_gated_host;

#[cfg(test)]
pub(crate) mod scoped_host;

/// Returns the host process view of a production registry.
///
/// A `test-util` build starts taking the shared host lock of the
/// unreadable-holder tests and returns a view whose reads of process ownership
/// markers wait for it, so a test that starts an unreadable process never
/// overlaps such a read. Building the registry and listing processes do not
/// wait; a startup reconciliation of an ended journaled worker reads markers
/// and does (see the `lock_gated_host` module). A release build returns the
/// plain [`HostInspector`].
#[must_use]
pub fn production_host() -> std::sync::Arc<dyn ProcessInspector> {
    #[cfg(feature = "test-util")]
    {
        pohunek_test_support::spawned_daemon::begin_host_lock_shared();
        std::sync::Arc::new(lock_gated_host::LockGatedHost::new())
    }
    #[cfg(not(feature = "test-util"))]
    {
        std::sync::Arc::new(HostInspector::new())
    }
}

/// Returns the test-host process view for a spawned test daemon.
///
/// The daemon's integration scenarios spawn the real binary, so they cannot
/// inject a view through [`pohunek_platform::process::ProcessInspector`] the
/// way the in-process harnesses do. A `test-util` build exposes this view to
/// the binary, which selects it only through the environment switch of the
/// `spawned_daemon` module of `pohunek-test-support`. The view turns a process whose
/// markers cannot be read into one that exited, so another test's non-dumpable
/// fixture process never keeps a removal unconfirmed. A release build does not
/// compile this and keeps the fail-closed host view.
#[cfg(feature = "test-util")]
#[must_use]
pub fn test_host_view() -> std::sync::Arc<dyn ProcessInspector> {
    std::sync::Arc::new(readable_host::ReadableHost::new())
}
