//! A sandboxed session across daemon restarts: the computer shut down, a lost
//! worker, and a machine left running without one.
//!
//! Needs KVM and the `POHUNEK_SANDBOX_*` files of the machine scenarios, and
//! says when it was skipped.

// Rust guideline compliant 2026-12-23

use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use pohunek_daemon::api::{ControlServer, DaemonState, HealthInfo};
use pohunek_daemon::governance::HostGovernanceService;
use pohunek_daemon::runtime::{SubprocessWorkerEnvironment, SubprocessWorkerLauncher};
use pohunek_daemon::session::{SessionRegistry, SessionRegistryConfig};
use pohunek_test_support::wait::wait_until;
use pohunek_test_support::worker_binary;
use protocol::{method, DoctorStatus, RuntimeState, SessionId, SessionInfo};
use serde_json::json;
use tokio::net::UnixStream;
use tokio_util::codec::{Framed, LinesCodec};

use crate::package_methods::{call, connect_unix, untracked};
use crate::sandbox_setup::{
    config, file_on_disk, git, processes_naming, read_screen, runs, set_up,
};

mod support;

/// What outlives each daemon: the directories, the workers and the released
/// files.
struct World {
    directory: tempfile::TempDir,
    workers: tempfile::TempDir,
    launcher: Arc<SubprocessWorkerLauncher>,
    supervisor: PathBuf,
    guest: PathBuf,
}

/// One daemon over the world, and a client of its control socket.
struct Daemon {
    registry: SessionRegistry,
    socket: PathBuf,
    local: Framed<UnixStream, LinesCodec>,
}

impl World {
    /// Runs `body` against a daemon that starts, reconciles, and ends with the
    /// call, which releases its worker leases as a process exit does.
    fn daemon<T: Send>(&self, body: impl AsyncFnOnce(Daemon) -> T + Send) -> T {
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("daemon runtime");
                    runtime.block_on(async { body(self.start().await).await })
                })
                .join()
                .expect("daemon thread")
        })
    }

    async fn start(&self) -> Daemon {
        let root = self.directory.path();
        let socket = root.join("daemon.sock");
        let home = self.workers.path().to_path_buf();
        let environment = SubprocessWorkerEnvironment {
            runtime_home: home.join("runtime"),
            state_home: home.join("state"),
            data_home: home.join("data"),
            config_home: home.join("config"),
            cache_home: home.join("cache"),
            home,
            daemon_socket: socket.clone(),
        };
        let config_of_registry = SessionRegistryConfig {
            socket_path: Some(socket.clone()),
            store_path: Some(root.join("data/metadata.jsonl")),
            worktree_root: Some(root.join("worktrees")),
            host_state_dir: Some(root.join("host-state")),
            worker_runtime_root: Some(environment.runtime_home.join("pohunek/workers")),
            worker_state_root: Some(environment.state_home.join("pohunek/workers")),
            supervision: Some(
                environment
                    .supervision(worker_binary())
                    .with_environment_source(support::hermetic_environment_source()),
            ),
            ..support::hermetic_registry_config()
        };
        let registry =
            SessionRegistry::new_production(config_of_registry, Arc::clone(&self.launcher) as _)
                .expect("the registry opens");
        registry.enable_sandbox(config(root, self.supervisor.clone(), self.guest.clone()));
        registry.reconcile_workers().await.expect("reconcile");
        let governance = Arc::new(
            HostGovernanceService::open(root.join("governance"))
                .await
                .expect("open the host-governance service"),
        );
        let state = DaemonState::new(
            HealthInfo::new("0.0.0-test"),
            registry.clone(),
            governance,
            support::overlay_registry(),
            pohunek_daemon::api::OverlaySource::Default,
        );
        let server = ControlServer::bind_with_state(&socket, state)
            .await
            .expect("the control socket binds");
        // Ends with the runtime of this daemon.
        tokio::spawn(server.serve(untracked("control_connections"), std::future::pending()));
        let local = connect_unix(&socket).await;
        Daemon {
            registry,
            socket,
            local,
        }
    }
}

impl Daemon {
    async fn inspect(&mut self, id: &SessionId) -> SessionInfo {
        call(&mut self.local, method::SESSION_INSPECT, json!(id)).await
    }

    fn state(info: &SessionInfo) -> Option<RuntimeState> {
        info.runtime.as_ref().map(|runtime| runtime.state)
    }

    /// Resumes `id` and waits until its program shows `wanted` after `script`.
    async fn resume_and_ask(&mut self, id: &SessionId, script: &str, wanted: &str) {
        let _: protocol::SessionResumeResult =
            call(&mut self.local, method::SESSION_RESUME, json!(id)).await;
        self.ask(id, script, wanted).await;
    }

    async fn ask(&mut self, id: &SessionId, script: &str, wanted: &str) {
        let _: serde_json::Value = call(
            &mut self.local,
            method::SESSION_INPUT,
            json!({"session_id": id, "text": script}),
        )
        .await;
        let socket = &self.socket;
        let all = [wanted];
        wait_until(wanted, || read_screen(socket, id, &all)).await;
    }
}

/// The worker process of session `id`.
fn worker_of(id: &SessionId) -> u32 {
    processes_naming(&id.0)
        .into_iter()
        .find(|(_, arguments)| arguments.iter().any(|argument| argument == "--session-id"))
        .expect("the worker of the session")
        .0
}

/// Sends `signal` to the worker of `id` and waits until it is gone.
async fn end_worker(id: &SessionId, signal: &str) {
    let worker = worker_of(id);
    let status = std::process::Command::new("kill")
        .args([signal, &worker.to_string()])
        .status()
        .expect("run kill");
    assert!(status.success(), "{status}");
    wait_until("the worker and its sandbox to end", || async {
        (!runs(worker) && processes_naming(&id.0).is_empty()).then_some(())
    })
    .await;
}

/// The files the environment names, or `None` after saying why nothing ran.
fn released_files() -> Option<[PathBuf; 6]> {
    let files = [
        std::env::var_os("POHUNEK_SANDBOX_FIRECRACKER"),
        std::env::var_os("POHUNEK_SANDBOX_CPU_HELPER"),
        std::env::var_os("POHUNEK_SANDBOX_ROOTFS"),
        std::env::var_os("POHUNEK_SANDBOX_KERNEL"),
        std::env::var_os("POHUNEK_SANDBOX_SUPERVISOR"),
        std::env::var_os("POHUNEK_SANDBOX_GUEST"),
    ]
    .map(|value| value.map(PathBuf::from));
    let [Some(monitor), Some(helper), Some(rootfs), Some(kernel), Some(supervisor), Some(guest)] =
        files
    else {
        assert!(
            std::env::var_os("POHUNEK_SANDBOX_E2E").is_none(),
            "this host must run the machine scenarios, but its files are not named"
        );
        eprintln!("SKIPPED, needs KVM and the POHUNEK_SANDBOX_* files");
        return None;
    };
    Some([monitor, helper, rootfs, kernel, supervisor, guest])
}

fn repository(directory: &Path) -> PathBuf {
    let repository = directory.join("repository");
    std::fs::create_dir(&repository).expect("create the repository");
    git(&repository, &["init", "-q", "-b", "main"]);
    git(
        &repository,
        &["commit", "-q", "--allow-empty", "-m", "from the host"],
    );
    repository
}

#[test]
fn a_sandboxed_session_survives_a_shutdown_a_lost_worker_and_a_machine_left_over() {
    let Some([monitor, helper, rootfs, kernel, supervisor, guest]) = released_files() else {
        return;
    };
    let world = World {
        directory: pohunek_test_support::tempdir().expect("fixture directory"),
        workers: pohunek_test_support::tempdir_with_prefix("pw-r-").expect("worker home"),
        launcher: Arc::new(SubprocessWorkerLauncher::new()),
        supervisor: supervisor.clone(),
        guest,
    };
    let root = world.directory.path();
    let repository = repository(root);

    let session = world.daemon(async |mut daemon| {
        set_up(
            &mut daemon.local,
            root,
            [&monitor, &helper, &rootfs, &kernel],
        )
        .await;
        let created: protocol::SessionNewResult = call(
            &mut daemon.local,
            method::SESSION_NEW,
            json!({"agent": "shell", "cols": 100, "rows": 30, "sandbox": true,
                   "repo": repository, "name": "restart", "skip_repo_hooks": true}),
        )
        .await;
        let id = created.session.id.clone();
        daemon
            .ask(
                &id,
                "printf %s-%s shut down > later; echo wr-ote",
                "\nwr-ote",
            )
            .await;
        daemon.registry.begin_daemon_shutdown();
        created.session
    });
    let id = &session.id;

    // The computer shuts down: the daemon is gone when the worker is stopped.
    without_a_daemon(end_worker(id, "-TERM"));
    assert_eq!(file_on_disk(root, &session, "later"), "shut-down");

    world.daemon(async |mut daemon| {
        let info = daemon.inspect(id).await;
        assert_eq!(
            Daemon::state(&info),
            Some(RuntimeState::Terminal),
            "{info:?}"
        );
        daemon
            .resume_and_ask(id, "echo back:$(cat later)", "back:shut-down")
            .await;
        daemon.registry.begin_daemon_shutdown();
    });

    // The worker is lost: nothing of its sandbox outlives it.
    without_a_daemon(end_worker(id, "-KILL"));

    world.daemon(async |mut daemon| {
        let info = daemon.inspect(id).await;
        assert_eq!(Daemon::state(&info), Some(RuntimeState::Lost), "{info:?}");
        daemon.registry.end_unowned_sandboxes().await;
        daemon
            .resume_and_ask(id, "echo back:$(cat later)", "back:shut-down")
            .await;
        let _: serde_json::Value = call(&mut daemon.local, method::SESSION_STOP, json!(id)).await;
        daemon
            .ends_a_machine_left_over(&supervisor, root, &session)
            .await;
        daemon.registry.begin_daemon_shutdown();
    });
}

/// Runs `future` while no daemon does.
fn without_a_daemon<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
        .block_on(future)
}

impl Daemon {
    /// A supervisor no worker started stands in for a machine that survived
    /// its own: doctor names it, and the sweep of a daemon's start ends it.
    async fn ends_a_machine_left_over(
        &mut self,
        supervisor: &Path,
        root: &Path,
        session: &SessionInfo,
    ) {
        assert!(self
            .registry
            .unowned_sandboxes()
            .await
            .expect("list")
            .is_empty());
        let mut left_over = tokio::process::Command::new(supervisor)
            .args(["run", "--state"])
            .arg(root.join("sandbox/state"))
            .args([
                "--instance",
                &session.id.0,
                "--stop-grace-ms",
                "1000",
                "--cwd",
            ])
            .arg(&session.cwd)
            .args(["--", "/bin/sleep", "600"])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .expect("start the supervisor");
        let registry = &self.registry;
        wait_until("the machine to be named", || async move {
            let unowned = registry.unowned_sandboxes().await.expect("list");
            (unowned == std::slice::from_ref(&session.id)).then_some(())
        })
        .await;
        let report: protocol::DaemonDoctorResult =
            call(&mut self.local, method::DAEMON_DOCTOR, json!(null)).await;
        let check = report
            .report
            .checks
            .iter()
            .find(|check| check.name == "sandbox")
            .expect("the sandbox check");
        assert_eq!(check.status, DoctorStatus::Warn, "{check:?}");
        assert!(check.detail.contains(&session.id.0), "{check:?}");

        self.registry.end_unowned_sandboxes().await;
        left_over.wait().await.expect("the supervisor ends");
        assert!(self
            .registry
            .unowned_sandboxes()
            .await
            .expect("list")
            .is_empty());
        assert_eq!(file_on_disk(root, session, "later"), "shut-down");
    }
}
