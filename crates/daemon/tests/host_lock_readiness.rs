//! A spawned daemon is ready while a test holds the unreadable-holder lock.
//!
//! A `test-util` daemon on the real host takes the host lock shared on a
//! background thread and waits for it only before reading another process's
//! ownership markers. The daemon here is not marked as started by the holder,
//! so its shared acquisition really waits behind this test's exclusive hold.
//! The readiness wait is the shared hang guard: the holder is never released, so
//! a daemon that waited for the lock would reach the guard instead of becoming
//! ready. The test is in the `unreadable-holders` group because it holds the
//! lock exclusively.

// Rust guideline compliant 2026-12-05

use std::os::unix::net::UnixStream;
use std::process::{Child, Stdio};

use pohunek_test_support::env::TestEnv;
use pohunek_test_support::host_lock::{HostLock, UNREADABLE_HOLDERS};
use pohunek_test_support::wait::poll_until;
use pohunek_test_support::{bin_exe, worker_binary};

/// Kills and reaps the daemon on every exit path, including a panic in the poll.
///
/// The exclusive holder is released while this guard still owns the child, so a
/// daemon that outlived the test could take the shared lock afterwards and stall
/// every later holder in the group. `std::process::Child` kills nothing on drop.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn an_unmarked_daemon_is_ready_while_the_host_lock_is_held_exclusively() {
    let _held = HostLock::acquire(UNREADABLE_HOLDERS, "host_lock_readiness scenario");
    let env = TestEnv::new().expect("create short test environment");
    let runtime = env.root().join("r");
    let socket = runtime.join("pohunek/daemon.sock");
    // `env.command` keeps the scrubbed environment and the fixture cwd, so the
    // daemon neither reads the developer's config homes nor escapes the root the
    // owner reaper sweeps.
    let mut command = env.command(bin_exe("pohunekd"));
    command
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("XDG_STATE_HOME", env.state_home())
        .env("XDG_DATA_HOME", env.root().join("d"))
        .env("SHELL", "/bin/sh")
        .env("POHUNEK_WORKER_LAUNCHER", "subprocess")
        .env("POHUNEK_WORKER_BIN", worker_binary())
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    let mut child = KillOnDrop(command.spawn().expect("spawn pohunekd"));

    let ready = poll_until(
        "the unmarked daemon to become ready behind the host lock",
        || {
            assert!(
                child.0.try_wait().expect("inspect daemon").is_none(),
                "daemon exited before readiness"
            );
            UnixStream::connect(&socket).ok()
        },
    );
    drop(ready);
}
