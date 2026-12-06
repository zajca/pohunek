//! A spawned daemon is ready while a test holds the unreadable-holder lock.
//!
//! A `test-util` daemon on the real host takes the host lock shared on a
//! background thread and waits for it only before reading another process's
//! ownership markers. The daemon here is not marked as started by the holder,
//! so its shared acquisition really waits behind this test's exclusive hold.
//! The test is in the `unreadable-holders` group because it holds the lock
//! exclusively.

// Rust guideline compliant 2026-12-05

use std::process::Stdio;
use std::time::Duration;

use pohunek_test_support::env::TestEnv;
use pohunek_test_support::host_lock::{HostLock, UNREADABLE_HOLDERS};
use pohunek_test_support::{bin_exe, worker_binary};
use tokio::net::UnixStream;

/// Readiness budget; a daemon that waited for the lock would need one hang guard.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY_INTERVAL: Duration = Duration::from_millis(10);

#[tokio::test]
async fn an_unmarked_daemon_is_ready_while_the_host_lock_is_held_exclusively() {
    let _held = HostLock::acquire(UNREADABLE_HOLDERS, "host_lock_readiness scenario");
    let env = TestEnv::new().expect("create short test environment");
    let runtime = env.root().join("r");
    let socket = runtime.join("pohunek/daemon.sock");
    let mut child = env
        .tokio_command(bin_exe("pohunekd"))
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("XDG_STATE_HOME", env.state_home())
        .env("XDG_DATA_HOME", env.root().join("d"))
        .env("SHELL", "/bin/sh")
        .env("POHUNEK_WORKER_LAUNCHER", "subprocess")
        .env("POHUNEK_WORKER_BIN", worker_binary())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn pohunekd");

    tokio::time::timeout(STARTUP_TIMEOUT, async {
        loop {
            assert!(
                child.try_wait().expect("inspect daemon").is_none(),
                "daemon exited before readiness"
            );
            if UnixStream::connect(&socket).await.is_ok() {
                return;
            }
            tokio::time::sleep(RETRY_INTERVAL).await;
        }
    })
    .await
    .expect("an unmarked daemon is ready while a test holds the host lock exclusively");
    child.kill().await.expect("stop the daemon");
    let _ = child.wait().await;
}
