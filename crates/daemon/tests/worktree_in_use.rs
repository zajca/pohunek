//! Integration scenarios for live-session worktree-in-use checks (#2927) over
//! the real daemon control socket and subprocess session workers.

// Rust guideline compliant 2026-06-26

#[path = "../src/procwatch/readable_host.rs"]
mod readable_host;
mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use protocol::{
    method, ProjectRemoveParams, ProjectRemoveResult, Request, Response, RuntimeRef, SessionId,
    SessionInfo, SessionInputParams, SessionInputResult, SessionNewParams, SessionStopResult,
    WorktreeRemoveParams, WorktreeRemoveResult,
};
use serde_json::Value;
use tokio::net::UnixStream;
use tokio::sync::oneshot;
use tokio_util::codec::{Framed, LinesCodec};

use pohunek_daemon::api::{ControlServer, DaemonState, HealthInfo};
use pohunek_daemon::governance::HostGovernanceService;
use pohunek_daemon::runtime::SubprocessWorkerLauncher;
use pohunek_daemon::session::{SessionRegistry, SessionRegistryConfig, ShellCommand};
use pohunek_test_support::env::TestEnv;
use pohunek_test_support::wait::{wait_until, HANG_GUARD};
use pohunek_test_support::workers::WorkerGuard;
use pohunek_test_support::{tempdir_with_prefix, worker_binary};

const CONTROL_TIMEOUT: Duration = HANG_GUARD;

struct Harness {
    _root: tempfile::TempDir,
    _worker_home: tempfile::TempDir,
    _worker_guard: WorkerGuard,
    shutdown: oneshot::Sender<()>,
    server: tokio::task::JoinHandle<()>,
    control: Framed<UnixStream, LinesCodec>,
    registry: SessionRegistry,
}

impl Harness {
    async fn start(prefix: &str) -> Self {
        let root = tempdir_with_prefix(prefix).expect("create fixture root");
        let worker_home = tempdir_with_prefix("pw-wt-").expect("create worker home");
        let socket = root.path().join("daemon.sock");
        let worker_guard = WorkerGuard::watch(&socket);
        let worker_env = pohunek_daemon::runtime::SubprocessWorkerEnvironment {
            runtime_home: worker_home.path().join("runtime"),
            state_home: worker_home.path().join("state"),
            data_home: worker_home.path().join("data"),
            config_home: worker_home.path().join("config"),
            cache_home: worker_home.path().join("cache"),
            home: worker_home.path().to_path_buf(),
            daemon_socket: socket.clone(),
        };
        let config = SessionRegistryConfig {
            shell_command: ShellCommand::new("/bin/sh", std::iter::empty::<&str>()),
            worktree_root: Some(root.path().join("worktrees")),
            store_path: Some(root.path().join("store/metadata.jsonl")),
            socket_path: Some(socket.clone()),
            worker_runtime_root: Some(worker_env.runtime_home.join("pohunek/workers")),
            worker_state_root: Some(worker_env.state_home.join("pohunek/workers")),
            supervision: Some(
                worker_env
                    .supervision(worker_binary())
                    .with_environment_source(support::hermetic_environment_source()),
            ),
            ..SessionRegistryConfig::default()
        };
        let registry = SessionRegistry::new_with_launcher_and_inspector(
            config,
            Arc::new(SubprocessWorkerLauncher::new()),
            Arc::new(readable_host::ReadableHost::new()),
        );
        let governance = Arc::new(
            HostGovernanceService::open(root.path().join("state"))
                .await
                .expect("open isolated host-governance service"),
        );
        let state = DaemonState::new(
            HealthInfo::new("0.0.0"),
            registry.clone(),
            governance,
            support::overlay_registry(),
            pohunek_daemon::api::OverlaySource::Default,
        );
        let server = ControlServer::bind_with_state(&socket, state)
            .await
            .expect("bind control socket");
        let (shutdown, rx) = oneshot::channel();
        let handle = tokio::spawn(async move {
            server
                .serve(
                    pohunek_daemon::api::ConnectionTasks::new(
                        "control_connections",
                        &tokio_util::sync::CancellationToken::new(),
                    ),
                    async move {
                        let _ = rx.await;
                    },
                )
                .await;
        });
        let stream = tokio::time::timeout(CONTROL_TIMEOUT, UnixStream::connect(&socket))
            .await
            .expect("connect within HANG_GUARD")
            .expect("connect to control socket");
        let control = Framed::new(stream, LinesCodec::new());
        Self {
            _root: root,
            _worker_home: worker_home,
            _worker_guard: worker_guard,
            shutdown,
            server: handle,
            control,
            registry,
        }
    }

    async fn exchange(&mut self, id: &str, method_name: &'static str, params: Value) -> Response {
        let req = Request::new(id, method_name, params).expect("valid request");
        let line = serde_json::to_string(&req).expect("serialize request");
        tokio::time::timeout(CONTROL_TIMEOUT, self.control.send(line))
            .await
            .expect("send within HANG_GUARD")
            .expect("send request");
        let reply = tokio::time::timeout(CONTROL_TIMEOUT, self.control.next())
            .await
            .expect("reply within HANG_GUARD")
            .expect("socket open")
            .expect("read line");
        serde_json::from_str(&reply).expect("decode response")
    }

    async fn create_session(&mut self, params: SessionNewParams) -> SessionInfo {
        let resp = self
            .exchange(
                "session-new",
                method::SESSION_NEW,
                serde_json::to_value(params).expect("serialize session.new"),
            )
            .await;
        let payload = ok_payload(resp);
        serde_json::from_value(payload).expect("decode SessionInfo")
    }

    async fn inspect(&mut self, id: &SessionId) -> SessionInfo {
        let resp = self
            .exchange(
                "session-inspect",
                method::SESSION_INSPECT,
                serde_json::to_value(id).expect("serialize SessionId"),
            )
            .await;
        let payload = ok_payload(resp);
        serde_json::from_value(payload).expect("decode SessionInfo")
    }

    async fn send_input(&mut self, id: &SessionId, text: String) {
        let resp = self
            .exchange(
                "session-input",
                method::SESSION_INPUT,
                serde_json::to_value(SessionInputParams {
                    session_id: id.clone(),
                    text,
                    wait: None,
                })
                .expect("serialize session.input"),
            )
            .await;
        let result: SessionInputResult =
            serde_json::from_value(ok_payload(resp)).expect("decode SessionInputResult");
        assert!(result.accepted, "input was accepted");
    }

    async fn stop(&mut self, id: &SessionId) {
        let resp = self
            .exchange(
                "session-stop",
                method::SESSION_STOP,
                serde_json::to_value(id).expect("serialize SessionId"),
            )
            .await;
        let result: SessionStopResult =
            serde_json::from_value(ok_payload(resp)).expect("decode SessionStopResult");
        assert!(result.stopped, "session stopped");
    }

    async fn remove_worktree(&mut self, path: &Path) -> Response {
        self.exchange(
            "worktree-remove",
            method::WORKTREE_REMOVE,
            serde_json::to_value(WorktreeRemoveParams {
                path: path.to_path_buf(),
            })
            .expect("serialize worktree.remove"),
        )
        .await
    }

    async fn prune_project(&mut self, project_id: &str) -> ProjectRemoveResult {
        let resp = self
            .exchange(
                "project-remove",
                method::PROJECT_REMOVE,
                serde_json::to_value(ProjectRemoveParams {
                    reference: project_id.to_owned(),
                    prune_worktrees: true,
                })
                .expect("serialize project.remove"),
            )
            .await;
        serde_json::from_value(ok_payload(resp)).expect("decode ProjectRemoveResult")
    }

    async fn move_session_cwd_outside(&mut self, id: &SessionId, outside: &Path) {
        let canonical_outside = std::fs::canonicalize(outside).expect("canonical outside dir");
        let cmd = format!(
            "cd '{}' && printf '\\033]7;file://{}\\007'\n",
            canonical_outside.display(),
            canonical_outside.display(),
        );
        self.send_input(id, cmd).await;
        let registry = self.registry.clone();
        let target_id = id.clone();
        wait_until("session cwd moves outside worktree", || {
            let registry = registry.clone();
            let target_id = target_id.clone();
            let canonical_outside = canonical_outside.clone();
            async move {
                let info = registry.inspect(&target_id).await.expect("inspect session");
                (info.cwd == canonical_outside && info.worktree_path.is_none()).then_some(())
            }
        })
        .await;
    }

    async fn shutdown(self) {
        let _ = self.shutdown.send(());
        let _ = self.server.await;
        assert!(self.registry.shutdown().await.is_quiescent());
    }
}

fn ok_payload(response: Response) -> Value {
    match response.into_result() {
        Ok(value) => value,
        Err(err) => panic!("expected ok response, got error: {err:?}"),
    }
}

fn err_code(response: Response) -> String {
    match response.into_result() {
        Ok(value) => panic!("expected error response, got ok: {value}"),
        Err(err) => err.code,
    }
}

fn init_git_repo() -> TestEnv {
    let env = TestEnv::new().expect("create repository environment");
    let git = |args: &[&str]| {
        let out = env
            .git_command()
            .args(args)
            .output()
            .expect("run git in repository");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["-c", "init.defaultBranch=main", "init", "-q"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    git(&["config", "commit.gpgsign", "false"]);
    std::fs::write(env.cwd().join("README.md"), "init\n").expect("write README");
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);
    pohunek_test_support::git::pin_hooks(env.cwd());
    env
}

fn shell_new_params(
    cwd: Option<PathBuf>,
    repo: Option<PathBuf>,
    branch: Option<&str>,
) -> SessionNewParams {
    SessionNewParams {
        agent: RuntimeRef::shell().to_string(),
        cwd,
        repo,
        branch: branch.map(ToOwned::to_owned),
        cols: 80,
        rows: 24,
        ..SessionNewParams::default()
    }
}

#[tokio::test]
async fn r1_owner_that_changed_dir_out_keeps_its_worktree() {
    let repo = init_git_repo();
    let outside = tempdir_with_prefix("wt-out-").expect("create outside dir");
    let mut harness = Harness::start("wt-in-use-r1-").await;

    let session = harness
        .create_session(shell_new_params(
            None,
            Some(repo.cwd().to_path_buf()),
            Some("feat/cd-out"),
        ))
        .await;
    let worktree = session.worktree_path.clone().expect("owned worktree path");
    let project_id = session.project_id.clone().expect("project id");

    harness
        .move_session_cwd_outside(&session.id, outside.path())
        .await;

    let refused = err_code(harness.remove_worktree(&worktree).await);
    assert_eq!(refused, "worktree_in_use");
    assert!(worktree.exists(), "worktree stays on disk");

    let pruned = harness.prune_project(&project_id).await;
    assert!(
        !pruned.removed,
        "project record stays while worktree is in use"
    );
    assert_eq!(pruned.pruned_worktrees, 0);
    assert_eq!(pruned.skipped_worktrees, vec![session.id.0.clone()]);
    assert!(worktree.exists(), "pruned worktree stays on disk");

    harness.stop(&session.id).await;
    let removed: WorktreeRemoveResult =
        serde_json::from_value(ok_payload(harness.remove_worktree(&worktree).await))
            .expect("decode WorktreeRemoveResult");
    assert!(removed.removed);
    assert!(!worktree.exists(), "stopped session's worktree is removed");

    harness.shutdown().await;
}

#[tokio::test]
async fn r2_live_session_launched_with_cwd_inside_worktree_keeps_it() {
    let repo = init_git_repo();
    let mut harness = Harness::start("wt-in-use-r2-").await;

    let owner = harness
        .create_session(shell_new_params(
            None,
            Some(repo.cwd().to_path_buf()),
            Some("feat/cwd-visitor"),
        ))
        .await;
    let worktree = owner.worktree_path.clone().expect("owned worktree path");
    let project_id = owner.project_id.clone().expect("project id");
    harness.stop(&owner.id).await;

    let visitor = harness
        .create_session(shell_new_params(Some(worktree.clone()), None, None))
        .await;
    let inspected = harness.inspect(&visitor.id).await;
    assert_eq!(inspected.worktree_path, None);

    let refused = err_code(harness.remove_worktree(&worktree).await);
    assert_eq!(refused, "worktree_in_use");
    assert!(worktree.exists(), "worktree stays on disk");

    let pruned = harness.prune_project(&project_id).await;
    assert!(
        !pruned.removed,
        "project record stays while visitor is live"
    );
    assert_eq!(pruned.pruned_worktrees, 0);
    assert_eq!(pruned.skipped_worktrees, vec![visitor.id.0.clone()]);
    assert!(worktree.exists(), "pruned worktree stays on disk");

    harness.stop(&visitor.id).await;
    let removed: WorktreeRemoveResult =
        serde_json::from_value(ok_payload(harness.remove_worktree(&worktree).await))
            .expect("decode WorktreeRemoveResult");
    assert!(removed.removed);
    assert!(
        !worktree.exists(),
        "worktree is removed after visitor stops"
    );

    harness.shutdown().await;
}

#[tokio::test]
async fn r3_symlink_subdir_launch_dir_retention_and_sibling_prefix_boundary() {
    let repo = init_git_repo();
    let outside = tempdir_with_prefix("wt-r3-out-").expect("create outside dir");
    let alias_root = tempdir_with_prefix("wt-r3-alias-").expect("create alias root");
    let mut harness = Harness::start("wt-in-use-r3-").await;

    let owner = harness
        .create_session(shell_new_params(
            None,
            Some(repo.cwd().to_path_buf()),
            Some("feat/boundary"),
        ))
        .await;
    let worktree = owner.worktree_path.clone().expect("owned worktree path");
    harness.stop(&owner.id).await;

    let subdir = worktree.join("sub");
    std::fs::create_dir_all(&subdir).expect("create subdir inside worktree");
    let alias = alias_root.path().join("link-to-sub");
    std::os::unix::fs::symlink(&subdir, &alias).expect("symlink to worktree subdir");
    let sibling = PathBuf::from(format!("{}-sibling", worktree.display()));
    std::fs::create_dir_all(&sibling).expect("create sibling dir sharing string prefix");

    let sub_visitor = harness
        .create_session(shell_new_params(Some(alias), None, None))
        .await;
    assert_eq!(
        err_code(harness.remove_worktree(&worktree).await),
        "worktree_in_use",
        "symlink to subdirectory inside worktree blocks removal"
    );

    // Leaving the worktree clears cwd/worktree_path, but launch dir remains inside.
    harness
        .move_session_cwd_outside(&sub_visitor.id, outside.path())
        .await;
    assert_eq!(
        err_code(harness.remove_worktree(&worktree).await),
        "worktree_in_use",
        "launch directory inside worktree keeps it pinned after cwd leaves"
    );
    harness.stop(&sub_visitor.id).await;

    // A live session in `<worktree>-sibling` shares a string prefix, not a path component.
    let sibling_visitor = harness
        .create_session(shell_new_params(Some(sibling.clone()), None, None))
        .await;
    let removed: WorktreeRemoveResult =
        serde_json::from_value(ok_payload(harness.remove_worktree(&worktree).await))
            .expect("decode WorktreeRemoveResult");
    assert!(removed.removed);
    assert!(
        !worktree.exists(),
        "worktree removed despite sibling-prefix session"
    );
    assert!(sibling.exists(), "sibling directory is untouched");
    harness.stop(&sibling_visitor.id).await;

    harness.shutdown().await;
}
