//! Re-exports shared process observation contracts.

// Rust guideline compliant 2026-09-28

#[doc(inline)]
pub use pohunek_platform::process::{
    Error, ExitWatch, HostInspector, OwnershipMarkers, Pid, ProcessFact, ProcessIdentity,
    ProcessInspector, ProcessMatchers, StartIdentity,
};

#[cfg(any(test, feature = "test-util"))]
pub(crate) mod readable_host;

#[cfg(test)]
pub(crate) mod scoped_host;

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
