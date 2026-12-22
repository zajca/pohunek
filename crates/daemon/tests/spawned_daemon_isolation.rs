//! A spawned test daemon's removal is decided by its own fixture.
//!
//! The daemon's `session.remove` sweep refuses while a same-user process whose
//! environment it cannot read is present. Another test's non-dumpable fixture
//! process is such a process, so before the test-host view of the spawned
//! daemon this test's removal failed with `runtime_supervision_ambiguous`
//! whenever a parallel test left one behind (#2592).
//!
//! The first scenario starts the real daemon with the test-host view and
//! removes a session beside another fixture's unreadable holder; the second is
//! the positive control: the same removal without the view refuses and names
//! the holder. The production daemon keeps the fail-closed view.

// Rust guideline compliant 2026-10-14

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::Duration;

use pohunek_client::ClientError;
use pohunek_platform::process::{Error as ProcessError, HostInspector, ProcessInspector as _};
use pohunek_test_support::env::TestEnv;
use pohunek_test_support::host_lock::{HostLock, UNREADABLE_HOLDERS};
use pohunek_test_support::spawned_daemon::use_test_host_view_tokio;
use pohunek_test_support::wait::wait_until;
use pohunek_test_support::{bin_exe, worker_binary};
use protocol::SessionNewParams;
use tokio::io::AsyncReadExt as _;
use tokio::net::UnixStream;

/// Filter word that marks a launch of this binary as the unreadable holder.
const HOLDER_MARKER: &str = "spawned-daemon-unreadable-holder";

/// Pause between the holder's checks of its barrier.
const HOLDER_POLL: Duration = Duration::from_millis(10);

/// The escaped holder: run by a scenario, never on its own.
///
/// Started with [`HOLDER_MARKER`], the barrier directory and the ready file as
/// its last arguments, it clears its dumpable flag so same-user readers cannot
/// read its environment, publishes its PID, and runs while the barrier exists.
#[test]
#[ignore = "fixture process image of the spawned-daemon isolation scenarios"]
fn unreadable_holder() {
    let args: Vec<String> = std::env::args().collect();
    if !args.iter().any(|argument| argument == HOLDER_MARKER) {
        return;
    }
    let [.., barrier, ready] = args.as_slice() else {
        panic!("the holder needs its barrier and ready paths");
    };
    nix::sys::prctl::set_dumpable(false).expect("clear the dumpable flag");
    std::fs::write(ready, std::process::id().to_string()).expect("publish the holder PID");
    while Path::new(barrier).is_dir() {
        // timing-allowed: #2592 the holder's own liveness poll; the barrier ends it
        std::thread::sleep(HOLDER_POLL);
    }
}

/// A non-dumpable process of another test fixture, ended when dropped.
struct Holder {
    child: Child,
    barrier: PathBuf,
    pid: u32,
}

impl Holder {
    /// Starts the holder below `root` and waits until the kernel hides its markers.
    async fn start(root: &Path) -> Self {
        let barrier = root.join("holder-barrier");
        std::fs::create_dir(&barrier).expect("holder barrier");
        let ready = root.join("holder-ready");
        let image = std::env::current_exe().expect("path of the running test binary");
        let [exact, holder_test] =
            pohunek_test_support::exact_test_filter(module_path!(), "unreadable_holder");
        let child = std::process::Command::new(image)
            .args([exact, holder_test])
            .arg("--ignored")
            .arg(HOLDER_MARKER)
            .arg(&barrier)
            .arg(&ready)
            .current_dir(root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the unreadable holder");
        let pid = wait_until("the holder to hide its markers", || async {
            let published = std::fs::read_to_string(&ready)
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok())?;
            matches!(
                HostInspector::new().ownership_markers(published),
                Err(ProcessError::PermissionDenied { .. } | ProcessError::Unobservable { .. })
            )
            .then_some(published)
        })
        .await;
        Self {
            child,
            barrier,
            pid,
        }
    }

    /// Whether the holder still runs.
    fn is_alive(&self) -> bool {
        matches!(
            HostInspector::new().is_running(
                HostInspector::new()
                    .identity(self.pid)
                    .expect("inspect the holder")
                    .expect("the holder is alive")
            ),
            Ok(true)
        )
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.barrier);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The daemon's private XDG directories, below a test environment's root.
struct Layout {
    runtime: PathBuf,
    state_home: PathBuf,
    data_home: PathBuf,
}

impl Layout {
    fn new(env: &TestEnv) -> Self {
        let runtime = env.root().join("r");
        let state_home = env.root().join("s");
        let data_home = env.root().join("d");
        for directory in [&runtime, &state_home, &data_home] {
            std::fs::create_dir_all(directory).expect("create a daemon directory");
        }
        Self {
            runtime,
            state_home,
            data_home,
        }
    }

    fn socket(&self) -> PathBuf {
        self.runtime.join("pohunek/daemon.sock")
    }
}

/// Starts the real daemon over `layout`; `test_host_view` selects the daemon's
/// test-only process view.
fn daemon_command(env: &TestEnv, layout: &Layout, test_host_view: bool) -> tokio::process::Command {
    let mut command = env.tokio_command(bin_exe("pohunekd"));
    command
        .env("XDG_RUNTIME_DIR", &layout.runtime)
        .env("XDG_STATE_HOME", &layout.state_home)
        .env("XDG_DATA_HOME", &layout.data_home)
        .env("SHELL", "/bin/sh")
        .env("POHUNEK_WORKER_LAUNCHER", "subprocess")
        .env("POHUNEK_WORKER_BIN", worker_binary())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // The caller holds the host lock exclusively while this daemon runs.
    pohunek_test_support::spawned_daemon::daemon_under_held_host_lock_tokio(&mut command);
    if test_host_view {
        use_test_host_view_tokio(&mut command);
    }
    command
}

async fn wait_until_ready(child: &mut tokio::process::Child, socket: &Path) {
    let connected = wait_until("the daemon control socket accepts connections", || async {
        UnixStream::connect(socket).await.ok()
    });
    tokio::select! {
        _stream = connected => {}
        status = child.wait() => panic!("daemon exited before readiness: {status:?}"),
    }
}

fn shell_session(cwd: &Path) -> SessionNewParams {
    SessionNewParams {
        client_request_id: None,
        name: None,
        agent: "shell".to_owned(),
        cwd: Some(cwd.to_path_buf()),
        cols: 80,
        rows: 24,
        project: None,
        repo: None,
        branch: None,
        base_branch: None,
        input: None,
        extended_input_ready_wait: None,
        branch_source: None,
        on_diverged: None,
        input_ack_timeout_ms: None,
        metadata: std::collections::BTreeMap::new(),
        secret_env: protocol::SessionSecretEnv::default(),
        context_package_digest: None,
        fetch_ref: None,
        agent_options: std::collections::BTreeMap::new(),
        skip_repo_hooks: false,
        sandbox: false,
    }
}

/// Stops the daemon and reports its stderr, which names a startup refusal.
async fn stop_daemon(mut daemon: tokio::process::Child) -> String {
    let _ = daemon.start_kill();
    let mut stderr = String::new();
    if let Some(mut pipe) = daemon.stderr.take() {
        let _ = pipe.read_to_string(&mut stderr).await;
    }
    let _ = daemon.wait().await;
    stderr
}

/// The test-host view decides the removal, so another fixture's unreadable
/// holder neither refuses it nor gets signalled.
#[tokio::test]
async fn a_spawned_daemon_removal_ignores_another_tests_unreadable_holder() {
    // The holder is a long-lived non-dumpable process: it must not overlap a
    // test of the group, whose sweep would count it.
    let _host_lock = HostLock::acquire(
        UNREADABLE_HOLDERS,
        "a_spawned_daemon_removal_ignores_another_tests_unreadable_holder",
    );
    let holder_env = TestEnv::new().expect("create the holder's environment");
    let daemon_env = TestEnv::new().expect("create the daemon's environment");
    let layout = Layout::new(&daemon_env);
    let mut daemon = daemon_command(&daemon_env, &layout, true)
        .spawn()
        .expect("spawn the scoped daemon");
    wait_until_ready(&mut daemon, &layout.socket()).await;
    let mut client = pohunek_client::Client::connect_local(&layout.socket())
        .await
        .expect("connect to the daemon");
    let session = client
        .session_new(shell_session(daemon_env.root()))
        .await
        .expect("create a session");
    // The holder starts after the session's worker, whose start identity is
    // what an unscoped sweep uses to dismiss a foreign process; only the
    // test-host view can dismiss this one.
    let holder = Holder::start(holder_env.root()).await;

    client
        .session_remove(session.session.id)
        .await
        .expect("the removal is decided by the test-host view");
    assert!(holder.is_alive(), "the removal signalled the holder");
    drop(client);
    let stderr = stop_daemon(daemon).await;
    assert!(
        stderr.contains("observing the host through the test-host process view"),
        "the daemon selected the test-host view: {stderr}"
    );
}

/// Positive control: without the test-host view the same removal refuses and
/// names the unreadable holder, which is the production behaviour.
#[tokio::test]
async fn an_unscoped_spawned_daemon_removal_refuses_beside_another_tests_holder() {
    let _host_lock = HostLock::acquire(
        UNREADABLE_HOLDERS,
        "an_unscoped_spawned_daemon_removal_refuses_beside_another_tests_holder",
    );
    let holder_env = TestEnv::new().expect("create the holder's environment");
    let daemon_env = TestEnv::new().expect("create the daemon's environment");
    let layout = Layout::new(&daemon_env);
    let mut daemon = daemon_command(&daemon_env, &layout, false)
        .spawn()
        .expect("spawn the unscoped daemon");
    wait_until_ready(&mut daemon, &layout.socket()).await;
    let mut client = pohunek_client::Client::connect_local(&layout.socket())
        .await
        .expect("connect to the daemon");
    let session = client
        .session_new(shell_session(daemon_env.root()))
        .await
        .expect("create a session");
    let holder = Holder::start(holder_env.root()).await;

    let refused = client
        .session_remove(session.session.id.clone())
        .await
        .expect_err("the live unreadable holder keeps the removal unconfirmed");
    let ClientError::Protocol(error) = refused else {
        panic!("the refusal is a daemon error: {refused:?}");
    };
    assert_eq!(error.code, "runtime_supervision_ambiguous", "{error:?}");
    assert!(
        error.msg.contains(&format!("pid {}", holder.pid)),
        "the refusal names the holder: {}",
        error.msg
    );
    assert!(
        holder.is_alive(),
        "the refused removal signalled the holder"
    );
    // The refused removal keeps the session listed; accept the unconfirmed
    // cleanup so the fixture ends without a leaked worker.
    client
        .session_remove_accepting_unconfirmed(session.session.id)
        .await
        .expect("the accepting removal releases the session");
    drop(client);
    let _stderr = stop_daemon(daemon).await;
}
