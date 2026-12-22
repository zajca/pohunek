//! A session that survived a daemon restart can still spawn a child.
//!
//! The daemon half of a spawn's origin markers names the instance that
//! started the caller, and a session outlives that instance: the worker keeps
//! the launch id in its environment and its root process markers record it.
//! Comparing the claim with the instance answering the request therefore
//! refused every child of every surviving session after a restart.
//!
//! The scenario is the real one. The first registry starts a worker, the
//! second registry - standing in for the restarted daemon process, over the
//! same store and the same worker runtime root - adopts that worker, and
//! `session.new` arrives from the surviving session's tree carrying the launch
//! instance in its markers.

use std::collections::BTreeMap;
use std::sync::Arc;

use pohunek_test_support::env::TestEnv;
use pohunek_test_support::process_env::ProcessEnv;
use pohunek_test_support::wait::HANG_GUARD;
use pohunek_test_support::worker_binary;
use protocol::{
    method, Request, Response, SessionId, SessionNewParams, ENV_DAEMON_ID, ENV_SESSION_ID,
};
use serde_json::{json, Value};

use super::{handle_request, DaemonState, HealthInfo};
use crate::procwatch::{HostInspector, ProcessInspector};
use crate::runtime::{EnvironmentSource, SubprocessWorkerEnvironment, SubprocessWorkerLauncher};
use crate::session::rights::CallerClass;
use crate::session::{ControlPeer, SessionRegistry, SessionRegistryConfig, ShellCommand};

/// Terminal size the scenario's sessions start with.
const SIZE: (u16, u16) = (80, 24);

/// The profile both sessions run: a bare runtime name with no profile file,
/// so the caller's rights impose no spawn list.
const AGENT: &str = "shell";

/// A registry over the scenario's environment and store, with its workers
/// owned by `launcher` so a worker outlives the registry that started it.
fn registry(env: &TestEnv, launcher: Arc<SubprocessWorkerLauncher>) -> SessionRegistry {
    let worker_environment = SubprocessWorkerEnvironment {
        runtime_home: env.runtime_dir().to_path_buf(),
        state_home: env.state_home().to_path_buf(),
        data_home: env.data_home().to_path_buf(),
        config_home: env.config_home().to_path_buf(),
        cache_home: env.cache_home().to_path_buf(),
        home: env.home().to_path_buf(),
        daemon_socket: env.root().join("daemon.sock"),
    };
    let config = SessionRegistryConfig {
        shell_command: ShellCommand::new("/bin/sh", std::iter::empty::<&str>()),
        store_path: Some(env.state_home().join("metadata.jsonl")),
        worker_runtime_root: Some(worker_environment.runtime_home.join("pohunek/workers")),
        worker_state_root: Some(worker_environment.state_home.join("pohunek/workers")),
        supervision: Some(
            worker_environment
                .supervision(worker_binary())
                .with_environment_source(EnvironmentSource::fixed(env.environment().clone())),
        ),
        ..SessionRegistryConfig::default()
    };
    SessionRegistry::new_with_launcher_and_inspector(
        config,
        launcher,
        Arc::new(HostInspector::new()),
    )
}

/// Creates one session on `registry`, with no ambient session markers leaking
/// into its worker.
async fn create(registry: &SessionRegistry, env: &TestEnv, name: &str) -> SessionId {
    let mut process_env = ProcessEnv::lock();
    process_env.remove(ENV_DAEMON_ID).remove(ENV_SESSION_ID);
    let created = registry
        .create(SessionNewParams {
            client_request_id: None,
            name: Some(name.to_owned()),
            agent: AGENT.to_owned(),
            cwd: Some(env.cwd().to_path_buf()),
            cols: SIZE.0,
            rows: SIZE.1,
            project: None,
            repo: None,
            branch: None,
            base_branch: None,
            input: None,
            extended_input_ready_wait: None,
            branch_source: None,
            on_diverged: None,
            input_ack_timeout_ms: None,
            metadata: BTreeMap::new(),
            secret_env: protocol::SessionSecretEnv::default(),
            context_package_digest: None,
            fetch_ref: None,
            agent_options: BTreeMap::new(),
            skip_repo_hooks: false,
            sandbox: false,
        })
        .await
        .expect("create the session");
    created.id
}

/// `session.new` with the origin markers a session's own worker environment
/// carries, dispatched as the surviving session's tree would send it.
async fn spawn(
    state: &DaemonState,
    env: &TestEnv,
    origin_session: &str,
    origin_daemon: &str,
) -> Response {
    let params = json!({
        "agent": AGENT,
        "cwd": env.cwd().to_path_buf(),
        "cols": SIZE.0,
        "rows": SIZE.1,
    });
    let request = Request::new("spawn", method::SESSION_NEW, params)
        .expect("valid spawn request")
        .with_origin(
            Some(SessionId(origin_session.to_owned())),
            Some(origin_daemon.to_owned()),
        )
        .expect("valid origin envelope");
    handle_request(&request, state).await
}

/// State over `sessions` whose caller is classified into `session`.
///
/// The classification is the one a control connection from that session's
/// tree gets; the scenario is the origin comparison, not the placement, which
/// `session_tree` tests drive with a parked worker of its own. The peer
/// carries this process's identity and is not re-read against the live
/// process: a freshly captured peer is, and a lane whose kernel does not
/// answer that read would report the caller as unattested instead of reaching
/// the origin check this scenario is about.
fn state_for(sessions: SessionRegistry, session: &SessionId) -> DaemonState {
    let mut state = super::tests::daemon_state(HealthInfo::new("test"), sessions);
    let identity = HostInspector::new()
        .identity(std::process::id())
        .expect("read this process's identity")
        .expect("this process is live");
    state.control_peer = Some(Arc::new(ControlPeer::for_test(identity)));
    state
        .rights_class
        .set(CallerClass::Session(session.clone()))
        .expect("the class is set once");
    state
}

/// A runtime refusal's reason, for assertions that do not quote messages.
fn refusal(response: &Response) -> (String, String) {
    let error = response.result().expect_err("the request is refused");
    (error.code.clone(), error.msg.clone())
}

#[tokio::test]
async fn a_session_that_survived_a_daemon_restart_spawns_a_child() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let env = TestEnv::new().expect("create the test environment");
    let launcher = Arc::new(SubprocessWorkerLauncher::new());

    let first = registry(&env, Arc::clone(&launcher));
    let survivor = create(&first, &env, "survivor").await;
    let launch_instance = first.daemon_instance_id().to_owned();
    // The daemon process ends; its worker keeps serving with the launch
    // instance in its environment and its root process markers.
    first.begin_daemon_shutdown();
    drop(first);

    let second = registry(&env, Arc::clone(&launcher));
    Box::pin(tokio::time::timeout(HANG_GUARD, second.reconcile_workers()))
        .await
        .expect("the restarted daemon reconciles in time")
        .expect("the restarted daemon adopts the surviving worker");
    let restarted_instance = second.daemon_instance_id().to_owned();
    assert_ne!(
        launch_instance, restarted_instance,
        "the restarted daemon is another process instance"
    );

    // Production records the profile rights a session holds when it starts,
    // and the spawn reads that snapshot to decide which profiles it may
    // launch. The scenario seeds it the same way before the request, so a
    // caller whose rights were never registered is a failure here and not a
    // refusal the assertions would read as the guard working.
    assert!(
        second.session_profile_rights(&survivor).await.is_some(),
        "the surviving session holds the profile rights its launch recorded"
    );

    let state = state_for(second.clone(), &survivor);
    let spawned = spawn(&state, &env, &survivor.0, &launch_instance).await;
    let value = spawned
        .result()
        .unwrap_or_else(|error| panic!("a surviving session spawns a child: {error:?}"));
    let child = value["id"].as_str().expect("the child's id");
    assert_eq!(
        value["spawned_by"]["session_id"],
        Value::from(survivor.0.clone()),
        "the child records the surviving session as its parent"
    );
    assert_eq!(
        value["spawned_by"]["daemon_id"],
        Value::from(restarted_instance),
        "the child records the instance that actually started it"
    );

    // The guard keeps its meaning: a claim on another session is refused, and
    // so is a claim on a daemon instance the caller's tree never held.
    let other = create(&second, &env, "outsider").await;
    assert_ne!(other.0, child, "the outsider is a session of its own");
    drop(other);
    let (code, message) = refusal(&spawn(&state, &env, "s-somebody-else", &launch_instance).await);
    assert_eq!(code, "session_right_denied", "{message}");
    assert!(
        message.contains("origin_mismatch"),
        "a claim on another session is an origin mismatch: {message}"
    );
    let (code, message) = refusal(&spawn(&state, &env, &survivor.0, "d-other-instance").await);
    assert_eq!(code, "session_right_denied", "{message}");
    assert!(
        message.contains("origin_mismatch"),
        "a claim on an instance the tree never held is an origin mismatch: {message}"
    );
}
