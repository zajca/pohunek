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

/// Environment variable overriding the core version a `test-util` daemon
/// matches index entries against.
///
/// The single definition lives in `protocol` as
/// [`ENV_TEST_CORE_VERSION`](protocol::ENV_TEST_CORE_VERSION),
/// because the daemon, the CLI and the test harnesses all depend on it
/// already; this name is kept for callers that already spell it here. Only
/// a build with the `test-util` feature reads it; a release daemon neither
/// reads nor accepts it. The value must be a semantic version
/// (`major.minor.patch`); the daemon fails closed at startup on any other
/// value so a misspelled override cannot silently act as the real host.
pub const TEST_CORE_VERSION_VARIABLE: &str = protocol::ENV_TEST_CORE_VERSION;

/// Environment variable that tells a spawned daemon its starting test already
/// holds the host lock exclusively.
///
/// A `test-util` daemon whose registry observes the real process table takes
/// the lock shared for its lifetime, so it never overlaps a test that starts an
/// unreadable process. A harness that spawns a daemon calls
/// [`daemon_under_held_host_lock`]; without it a daemon started by the
/// exclusive holder would wait for its own parent.
pub const HOST_LOCK_HELD_VARIABLE: &str = "POHUNEK_TEST_HOST_LOCK_HELD";

/// File in a daemon's runtime directory that tells it its starting test holds
/// the host lock exclusively.
pub const HOST_LOCK_HELD_FILE: &str = "test-host-lock-held";

/// Marks a daemon that a service manager starts, when this process holds the
/// host lock exclusively.
///
/// The manager gives the job only the bootstrap environment, which rejects
/// [`HOST_LOCK_HELD_VARIABLE`], so the marker is a file in the job's
/// `XDG_RUNTIME_DIR`.
///
/// # Panics
///
/// When the marker cannot be written, since the daemon would then wait for
/// its own parent.
pub fn held_host_lock_job_environment(environment: &std::collections::BTreeMap<String, String>) {
    if !crate::host_lock::holds_exclusive() {
        return;
    }
    let runtime = environment
        .get("XDG_RUNTIME_DIR")
        .expect("a daemon job needs XDG_RUNTIME_DIR for the host lock marker");
    std::fs::write(std::path::Path::new(runtime).join(HOST_LOCK_HELD_FILE), "")
        .expect("write the host lock marker");
}

fn lock_held_by_parent() -> bool {
    std::env::var_os(HOST_LOCK_HELD_VARIABLE).is_some()
        || std::env::var_os("XDG_RUNTIME_DIR").is_some_and(|runtime| {
            std::path::Path::new(&runtime)
                .join(HOST_LOCK_HELD_FILE)
                .exists()
        })
}

/// Marks a spawned daemon as started by the exclusive holder of the host lock,
/// when this process is one.
pub fn daemon_under_held_host_lock(command: &mut std::process::Command) {
    if crate::host_lock::holds_exclusive() {
        command.env(HOST_LOCK_HELD_VARIABLE, "1");
    }
}

/// [`daemon_under_held_host_lock`] for a `tokio` command.
pub fn daemon_under_held_host_lock_tokio(command: &mut tokio::process::Command) {
    if crate::host_lock::holds_exclusive() {
        command.env(HOST_LOCK_HELD_VARIABLE, "1");
    }
}

/// Holds the shared host lock for the rest of the process.
///
/// A registry on the real process table sweeps every same-user process, so a
/// test that starts an unreadable process (an exclusive holder of the lock)
/// must not run beside it. A process whose environment sets
/// [`HOST_LOCK_HELD_VARIABLE`] was started by a test that already holds the
/// lock exclusively and takes nothing.
///
/// Blocks until the lock is held, which takes as long as an exclusive holder
/// keeps it; a caller on a startup path uses [`begin_host_lock_shared`] and
/// leaves the wait to the first sweep.
pub fn hold_host_lock_shared() {
    use crate::host_lock::{HostLock, UNREADABLE_HOLDERS};

    static HELD: std::sync::OnceLock<Option<HostLock>> = std::sync::OnceLock::new();
    HELD.get_or_init(|| {
        (!lock_held_by_parent())
            .then(|| HostLock::acquire_shared(UNREADABLE_HOLDERS, "a registry on the real host"))
    });
}

/// Starts taking the shared host lock on a background thread and returns at
/// once, so a daemon's readiness never waits for an exclusive holder.
///
/// A sweep of the real process table calls [`hold_host_lock_shared`] first,
/// which waits for that thread to finish.
pub fn begin_host_lock_shared() {
    std::thread::Builder::new()
        .name("host-lock-shared".to_owned())
        .spawn(hold_host_lock_shared)
        .expect("spawn the shared host lock thread");
}

/// Makes a spawned test daemon observe the host through the test-host view.
pub fn use_test_host_view(command: &mut std::process::Command) {
    command.env(TEST_HOST_VIEW_VARIABLE, TEST_HOST_VIEW_READABLE);
}

/// Makes a spawned test daemon observe the host through the test-host view.
pub fn use_test_host_view_tokio(command: &mut tokio::process::Command) {
    command.env(TEST_HOST_VIEW_VARIABLE, TEST_HOST_VIEW_READABLE);
}

/// Makes a spawned test daemon match index entries as core version `version`
/// (a semantic version such as `0.44.3`), so a scenario can drive the
/// listing and install selection of a host newer or older than this build.
pub fn use_test_core_version_tokio(command: &mut tokio::process::Command, version: &str) {
    command.env(TEST_CORE_VERSION_VARIABLE, version);
}
