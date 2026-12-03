//! The test-host process view of a spawned `pohunekd`.
//!
//! A spawned test daemon runs the production host view, which refuses a
//! session removal while a same-user process it cannot attribute is present
//! (`runtime_supervision_ambiguous`). Another test's non-dumpable fixture
//! process is such a process, so a test could make another test fail merely by
//! leaving one behind (#2592).
//!
//! A daemon built with the `test-util` feature accepts [`TEST_HOST_VIEW_VARIABLE`]
//! and then observes the host through the test-host view, exactly as the
//! in-process harnesses do: a process whose ownership markers cannot be read
//! counts as one that exited. A test that starts the real binary calls
//! [`use_test_host_view`] or [`use_test_host_view_tokio`] on its command, so
//! its removal is decided by its own fixture instead of the host process table.
//!
//! The release daemon is built without `test-util` (see
//! `crates/daemon/Cargo.toml`), so it neither reads nor accepts the variable and
//! keeps the fail-closed production view. A scenario whose subject *is* an
//! unreadable process must not set it.
//!
//! # Examples
//!
//! ```
//! let mut command = std::process::Command::new("pohunekd");
//! pohunek_test_support::spawned_daemon::use_test_host_view(&mut command);
//! ```

// Rust guideline compliant 2026-06-26

/// Environment variable that selects the daemon's test-host process view.
pub const TEST_HOST_VIEW_VARIABLE: &str = "POHUNEK_TEST_HOST_VIEW";

/// Value of [`TEST_HOST_VIEW_VARIABLE`] that enables the view.
pub const TEST_HOST_VIEW_READABLE: &str = "readable";

/// Makes a spawned test daemon observe the host through the test-host view.
pub fn use_test_host_view(command: &mut std::process::Command) {
    command.env(TEST_HOST_VIEW_VARIABLE, TEST_HOST_VIEW_READABLE);
}

/// Makes a spawned test daemon observe the host through the test-host view.
pub fn use_test_host_view_tokio(command: &mut tokio::process::Command) {
    command.env(TEST_HOST_VIEW_VARIABLE, TEST_HOST_VIEW_READABLE);
}
