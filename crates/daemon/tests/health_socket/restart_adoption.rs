//! Restart scenarios that adopt the worker controller lease a stopping daemon
//! hands over.
//!
//! `pohunekd` stops its drivers, then its registry, and then hands the controller
//! lease of every live worker back, so a daemon that starts over the same worker
//! home adopts those workers at once instead of retrying `ControllerBusy` for its
//! whole `worker_connect_deadline` (#2675). Both scenarios below stop the first
//! daemon through the same `DaemonShutdown::run` the production stop path runs,
//! keep the stopped registry alive while the next daemon starts, so only the
//! handoff frees the worker, and bound that startup: a daemon that has to wait
//! out the previous lease fails them instead of passing later.

// Rust guideline compliant 2026-12-13

use super::*;

/// Bound on a restarted daemon's startup when it takes over a handed-off
/// worker.
///
/// Far below the connect deadline the scenario allows, so a daemon that has to
/// wait for the previous controller lease to lapse fails the restart instead of
/// only taking longer; a handed-off worker is adopted in well under a second
/// (#2675). Measured at 47-60 ms over 16 sightings under the CI profile's
/// test-thread count, which leaves the bound about eighty times the observed
/// cost and keeps it under half the 10 s `worker_connect_deadline` a restart
/// without the release has to wait out, so a load spike cannot turn a missing
/// release into a pass.
const RESTART_ADOPTION_BOUND: Duration = Duration::from_secs(5);

/// A restart after the dialog was answered but before the prompt box
/// rendered drops the deferred text like any pending prompt and keeps the
/// running record: the restarted daemon holds no prompt text.
#[expect(
    clippy::too_many_lines,
    reason = "the restart scenario owns both daemons and their shutdown inline"
)]
#[tokio::test]
async fn claude_kept_session_restart_after_answer_drops_the_deferred_prompt() {
    let socket = temp_socket("claude-keep-answered-restart");
    let agents_dir = socket.dir.join("agents");
    std::fs::create_dir(&agents_dir).expect("create isolated agent profiles");
    let log = socket.dir.join("stub.log");
    let gate = socket.dir.join("gate");
    let script = socket.dir.join("claude-keep-answered-restart.py");
    write_claude_trust_stub_no_box(&script, &log, &gate);
    write_claude_profile(&agents_dir, "claudekeepansweredrestart", &script);
    let config = || SessionRegistryConfig {
        agents_dir: Some(agents_dir.clone()),
        store_path: Some(socket.dir.join("metadata.jsonl")),
        host_state_dir: Some(socket.dir.join("host-state")),
        initial_input_startup_grace: CODEX_POPUP_GRACE,
        #[cfg(feature = "test-util")]
        detection_startup_grace: Some(std::time::Duration::ZERO),
        ..support::hermetic_registry_config()
    };
    // One supervisor owns the worker across the restart, as the production
    // supervisor outlives a daemon process: the stopping daemon hands the
    // worker controller lease to the next one, which adopts the still-live
    // worker instead of waiting out its connect deadline (#2675).
    let supervisor = Arc::new(SubprocessWorkerLauncher::new());
    let worker_home_guard = pohunek_test_support::tempdir_with_prefix("pw-kar-")
        .expect("create the restart worker home");
    let worker_home = worker_home_guard.path().to_path_buf();
    let mut first_config = config();
    let first_hold = arm_readiness_deadline_hold(&mut first_config);
    let first = serve_official_runtimes_over(
        &socket,
        "0.0.0",
        first_config,
        support::hermetic_environment_source(),
        true,
        &worker_home,
        None,
        &supervisor,
    )
    .await;
    let mut subscriber = connect(&socket).await;
    let subscribe_req = Request::make(
        "subscribe-claude-keep-answered-restart",
        method::SUBSCRIBE,
        Value::Null,
    );
    assert!(exchange(&mut subscriber, &subscribe_req).await.is_ok());
    let mut control = connect(&socket).await;
    let mut params = session_params(&socket);
    "claudekeepansweredrestart".clone_into(&mut params.agent);
    params.input = Some("hello Claude".to_owned());
    let create =
        tokio::spawn(async move { create_session_with_params(&mut control, params).await });
    let published = wait_for_any_agent_state_event(
        &mut subscriber,
        AgentActivity::Blocked,
        StateSource::Screen,
    )
    .await;
    assert_eq!(published.payload()["activity"], Value::from("blocked"));
    // The verdict landed with no deadline running; release the hold so the
    // held grace keeps the session while the dialog holds the screen.
    first_hold.release();
    let created: SessionNewResult = serde_json::from_value(ok_payload(
        tokio::time::timeout(HANG_GUARD, create)
            .await
            .expect("the kept create answers before the hang guard")
            .expect("create task joins"),
    ))
    .expect("kept claude session info");
    assert_eq!(
        created
            .session
            .initial_input
            .as_ref()
            .map(|initial| initial.state),
        Some(protocol::SessionInitialInputState::Pending)
    );
    std::fs::write(&gate, b"go").expect("open the gate");
    read_file_until(&log, b"gate").await;
    drop(subscriber);
    let ServedRegistry {
        registry: first_registry,
        shutdown: first_shutdown,
        handle: first_handle,
        ..
    } = first;
    let _ = first_shutdown.send(());
    let _ = first_handle.await;
    // The production stop path: `pohunekd` stops its drivers, then its
    // registry (the runtime watchers end with it), and then hands the worker
    // controller lease back, so no watcher outlives it to re-acquire the lease
    // once the next daemon opens the same store and worker home (#2675).
    let report = pohunek_daemon::shutdown::DaemonShutdown::default()
        .run(&first_registry)
        .await;
    assert!(
        report.is_quiescent(),
        "the stopping daemon stopped its tasks: {report:?}"
    );
    assert_eq!(
        report.released_controllers, 1,
        "the stopping daemon released the worker controller lease: {report:?}"
    );
    // The stopped registry stays alive, as a daemon that still answers reads
    // while it drains does: its worker handles would otherwise close the
    // control connection and release the lease on their own, a way out the
    // production stop path cannot rely on. Only the release above frees the
    // worker for the next daemon, and the bound below measures that.
    // The restart adopts the handed-off worker, which is the only path that
    // records the deferred drop asserted below; a daemon that had to wait out
    // the old lease would time out here instead of passing later (#2675).
    // timing-allowed: #2675 the bound only fails a restart that has to wait out the previous controller lease; a handed-off worker is adopted at once.
    let second = tokio::time::timeout(
        RESTART_ADOPTION_BOUND,
        serve_official_runtimes_over(
            &socket,
            "0.0.0",
            config(),
            support::hermetic_environment_source(),
            false,
            &worker_home,
            None,
            &supervisor,
        ),
    )
    .await
    .expect("the restarted daemon adopts the handed-off worker instead of waiting out its connect deadline");
    drop(first_registry);
    let mut control = connect(&socket).await;
    let shown = inspect_session(&mut control, &created.session.id).await;
    assert_eq!(
        shown
            .initial_input
            .as_ref()
            .map(|initial| (initial.state, initial.reason)),
        Some((
            protocol::SessionInitialInputState::Dropped,
            Some(protocol::SessionInitialInputDrop::DaemonRestart)
        )),
        "restart records the discard reason: {shown:?}"
    );
    assert_eq!(
        shown.state,
        SessionState::Running,
        "the session runs on without its deferred prompt: {shown:?}"
    );
    let steps = String::from_utf8(std::fs::read(&log).expect("read the stub log"))
        .expect("the stub log is text");
    assert!(
        !steps.contains("hello Claude"),
        "the dropped prompt never reaches the agent: {steps:?}"
    );

    drop(control);
    let ServedRegistry {
        registry: second_registry,
        shutdown: second_shutdown,
        handle: second_handle,
        ..
    } = second;
    let _ = second_shutdown.send(());
    let _ = second_handle.await;
    drop(second_registry);
}

/// A daemon restart while a kept create holds its prompt in
/// memory drops the deferred text (it was never persisted) and records
/// `dropped(daemon_restart)`; the session runs on without it.
#[expect(
    clippy::too_many_lines,
    reason = "the restart scenario owns both daemons and their shutdown inline"
)]
#[tokio::test]
async fn claude_kept_session_restart_drops_the_deferred_prompt() {
    let socket = temp_socket("claude-keep-restart");
    let agents_dir = socket.dir.join("agents");
    std::fs::create_dir(&agents_dir).expect("create isolated agent profiles");
    let log = socket.dir.join("stub.log");
    let gate = socket.dir.join("gate");
    let script = socket.dir.join("claude-keep-restart.py");
    write_claude_trust_stub(&script, &log, &gate);
    write_claude_profile(&agents_dir, "claudekeeprestart", &script);
    let config = || SessionRegistryConfig {
        agents_dir: Some(agents_dir.clone()),
        store_path: Some(socket.dir.join("metadata.jsonl")),
        host_state_dir: Some(socket.dir.join("host-state")),
        initial_input_startup_grace: CODEX_POPUP_GRACE,
        #[cfg(feature = "test-util")]
        detection_startup_grace: Some(std::time::Duration::ZERO),
        ..support::hermetic_registry_config()
    };
    // A caller-owned worker home: it survives the restart below so the new
    // daemon discovers the live worker instead of losing the session. One
    // supervisor owns that worker across both daemons, as the production
    // supervisor outlives a daemon process: the stopping daemon hands the
    // worker controller lease to the next one (#2675).
    let supervisor = Arc::new(SubprocessWorkerLauncher::new());
    let worker_home_guard = pohunek_test_support::tempdir_with_prefix("pw-kr-")
        .expect("create the restart worker home");
    let worker_home = worker_home_guard.path().to_path_buf();
    let mut first_config = config();
    let first_hold = arm_readiness_deadline_hold(&mut first_config);
    let first = serve_official_runtimes_over(
        &socket,
        "0.0.0",
        first_config,
        support::hermetic_environment_source(),
        true,
        &worker_home,
        None,
        &supervisor,
    )
    .await;
    let mut subscriber = connect(&socket).await;
    let subscribe_req = Request::make(
        "subscribe-claude-keep-restart",
        method::SUBSCRIBE,
        Value::Null,
    );
    assert!(exchange(&mut subscriber, &subscribe_req).await.is_ok());
    let mut control = connect(&socket).await;
    let mut params = session_params(&socket);
    "claudekeeprestart".clone_into(&mut params.agent);
    params.input = Some("hello Claude".to_owned());
    let create =
        tokio::spawn(async move { create_session_with_params(&mut control, params).await });
    let published = wait_for_any_agent_state_event(
        &mut subscriber,
        AgentActivity::Blocked,
        StateSource::Screen,
    )
    .await;
    assert_eq!(published.payload()["activity"], Value::from("blocked"));
    // The verdict landed with no deadline running; release the hold so the
    // held grace expires while the dialog still holds the screen, and the
    // call returns the kept session instead of `session_input_not_ready`.
    first_hold.release();
    let created: SessionNewResult = serde_json::from_value(ok_payload(
        tokio::time::timeout(HANG_GUARD, create)
            .await
            .expect("the kept create answers before the hang guard")
            .expect("create task joins"),
    ))
    .expect("kept claude session info");
    assert_eq!(
        created
            .session
            .initial_input
            .as_ref()
            .map(|initial| initial.state),
        Some(protocol::SessionInitialInputState::Pending),
        "the kept session reports a pending initial_input: {created:?}"
    );
    // The keep persists the deferred marker before `session.new` returns,
    // but assert the durable line carries it: the restart must adopt the
    // deferred marker, never a still-delivering one.
    wait_until("the deferred marker to reach the durable store", || {
        let path = socket.dir.join("metadata.jsonl");
        let id = created.session.id.0.clone();
        async move {
            let text = std::fs::read_to_string(&path).expect("read the durable store");
            text.lines()
                .any(|line| line.contains(&id) && line.contains("initial_input_deferred"))
                .then_some(())
        }
    })
    .await;
    // The registry stays caller-owned while the server task only serves
    // it, so the restart below stops the serving registry the way `pohunekd`
    // does (stopping its runtime watchers and releasing the controller lease)
    // before the new daemon reconciles.
    drop(subscriber);
    let ServedRegistry {
        registry: first_registry,
        shutdown: first_shutdown,
        handle: first_handle,
        ..
    } = first;
    let _ = first_shutdown.send(());
    let _ = first_handle.await;
    // The production stop path: `pohunekd` stops its drivers, then its
    // registry (the runtime watchers end with it), and then hands the worker
    // controller lease back, so no watcher outlives it to re-acquire the lease
    // once the next daemon opens the same store and worker home (#2675).
    let report = pohunek_daemon::shutdown::DaemonShutdown::default()
        .run(&first_registry)
        .await;
    assert!(
        report.is_quiescent(),
        "the stopping daemon stopped its tasks: {report:?}"
    );
    assert_eq!(
        report.released_controllers, 1,
        "the stopping daemon released the worker controller lease: {report:?}"
    );
    // The stopped registry stays alive, as a daemon that still answers reads
    // while it drains does: its worker handles would otherwise close the
    // control connection and release the lease on their own, a way out the
    // production stop path cannot rely on. Only the release above frees the
    // worker for the next daemon, and the bound below measures that.
    // The restart adopts the handed-off worker, which is the only path that
    // records the deferred drop asserted below; a daemon that had to wait out
    // the old lease would time out here instead of passing later (#2675).
    // timing-allowed: #2675 the bound only fails a restart that has to wait out the previous controller lease; a handed-off worker is adopted at once.
    let second = tokio::time::timeout(
        RESTART_ADOPTION_BOUND,
        serve_official_runtimes_over(
            &socket,
            "0.0.0",
            config(),
            support::hermetic_environment_source(),
            false,
            &worker_home,
            None,
            &supervisor,
        ),
    )
    .await
    .expect("the restarted daemon adopts the handed-off worker instead of waiting out its connect deadline");
    drop(first_registry);
    let mut control = connect(&socket).await;
    let shown = inspect_session(&mut control, &created.session.id).await;
    assert_eq!(
        shown
            .initial_input
            .as_ref()
            .map(|initial| (initial.state, initial.reason)),
        Some((
            protocol::SessionInitialInputState::Dropped,
            Some(protocol::SessionInitialInputDrop::DaemonRestart)
        )),
        "restart records the discard reason: {shown:?}"
    );
    assert_eq!(
        shown.state,
        SessionState::Running,
        "the session runs on without its deferred prompt: {shown:?}"
    );

    let steps = String::from_utf8(std::fs::read(&log).expect("read the stub log"))
        .expect("the stub log is text");
    assert!(
        !steps.contains("hello Claude"),
        "the dropped prompt never reaches the agent: {steps:?}"
    );

    drop(control);
    let ServedRegistry {
        registry: second_registry,
        shutdown: second_shutdown,
        handle: second_handle,
        ..
    } = second;
    let _ = second_shutdown.send(());
    let _ = second_handle.await;
    drop(second_registry);
}
