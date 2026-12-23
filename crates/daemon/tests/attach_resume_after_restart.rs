//! A framed attach resume across a daemon restart (#2536 R3r).
//!
//! The durable worker and its output ring outlive the daemon, so a resume
//! point minted before the restart still names the live worker life afterwards:
//! the restarted daemon keeps the attach framed and the worker replays from
//! the ring instead of repainting a snapshot.

// Rust guideline compliant 2026-11-30

#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use pohunek_daemon::procwatch::HostInspector;
use pohunek_daemon::runtime::{
    DataStream, EnvironmentSource, SubprocessWorkerEnvironment, SubprocessWorkerLauncher,
};
use pohunek_daemon::session::{
    RedeemedRuntime, SessionRegistry, SessionRegistryConfig, ShellCommand,
};
use pohunek_test_support::env::TestEnv;
use pohunek_test_support::process_env::ProcessEnv;
use pohunek_test_support::wait::HANG_GUARD;
use pohunek_test_support::worker_binary;
use pohunek_worker_protocol::{
    read_frame, write_frame, DataFrame, FrameHeader, FrameKind, WriteId,
};
use protocol::{
    AttachResumePoint, AttachStreamFormat, OutputOffset, RuntimeState, SessionAttachParams,
    SessionId, SessionNewParams, ENV_DAEMON_ID, ENV_SESSION_ID,
};

/// Terminal size the session starts with.
const INITIAL_SIZE: (u16, u16) = (80, 24);

/// Marker printed before the daemon restart.
const BEFORE_MARK: &[u8] = b"BEFORE-MARK";

/// Marker printed while only the restarted daemon is serving.
const AFTER_MARK: &[u8] = b"AFTER-RESTART-MARK";

/// Bound on one worker frame arriving: an incidental wait, so it derives from
/// the shared hang guard instead of racing the host with a test-local budget.
const FRAME_TIMEOUT: Duration = HANG_GUARD;

/// One worker data frame the test observed, reduced to what the assertions
/// need: the offset of a replay or live-output frame, whether the frame was a
/// terminal snapshot, and its payload.
struct Seen {
    replay: Option<u64>,
    output: Option<u64>,
    snapshot: bool,
    payload: Vec<u8>,
}

/// A registry over the scenario's env, with its workers owned by `launcher`
/// so they outlive the registry while the launcher is kept.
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

/// Creates one shell session on `registry`.
async fn create_session(registry: &SessionRegistry, env: &TestEnv) -> SessionId {
    // A test run inside a pohunek session must not stamp the worker with that
    // session's markers.
    let mut process_env = ProcessEnv::lock();
    process_env.remove(ENV_DAEMON_ID).remove(ENV_SESSION_ID);
    let created = registry
        .create(SessionNewParams {
            client_request_id: None,
            name: Some("framed-resume-restart".to_owned()),
            agent: "shell".to_owned(),
            cwd: Some(env.cwd().to_path_buf()),
            cols: INITIAL_SIZE.0,
            rows: INITIAL_SIZE.1,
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

/// Framed attach parameters, optionally carrying a resume point.
fn attach_params(id: &SessionId, resume: Option<AttachResumePoint>) -> SessionAttachParams {
    SessionAttachParams {
        session_id: id.clone(),
        initial_dimensions: None,
        origin_session_id: None,
        origin_daemon_id: None,
        origin_worker_id: None,
        ownership: None,
        client_label: Some("test-framed".to_owned()),
        stream_format: Some(AttachStreamFormat::Framed),
        resume,
    }
}

/// Mints and redeems one framed attach on `registry`, returning the worker
/// data stream backing it.
async fn open_framed_attach(
    registry: &SessionRegistry,
    id: &SessionId,
    resume: Option<AttachResumePoint>,
) -> (bool, bool, DataStream) {
    let minted = registry
        .attach(&attach_params(id, resume))
        .await
        .expect("mint the framed attach");
    assert_eq!(
        minted.stream_format,
        Some(AttachStreamFormat::Framed),
        "the attach is echoed as framed"
    );
    let attach = registry
        .redeem_attach(&minted.stream_id)
        .await
        .expect("redeem the attach");
    let RedeemedRuntime::Worker(data) = attach.runtime;
    (attach.framed, attach.resume_sent, data)
}

/// Writes one raw PTY input chunk to the attach's worker stream.
async fn send_input(data: &mut DataStream, bytes: &[u8]) {
    let write_id = WriteId::new(format!("attach-{}-1", data.stream_id)).expect("write id");
    let frame = DataFrame::new(
        FrameHeader {
            version: data.version,
            stream_id: data.stream_id.clone(),
            worker_instance_id: data.worker_instance_id.clone(),
            kind: FrameKind::Input { write_id },
        },
        bytes.to_vec(),
    )
    .expect("valid input frame");
    write_frame(&mut data.stream, &frame)
        .await
        .expect("input frame written");
}

/// Reads worker frames until one payload contains `marker`.
async fn read_until_marker(data: &mut DataStream, marker: &[u8]) -> Vec<Seen> {
    let mut seen = Vec::new();
    loop {
        let frame = tokio::time::timeout(FRAME_TIMEOUT, read_frame(&mut data.stream))
            .await
            .expect("a frame arrives before the timeout")
            .expect("the frame decodes")
            .expect("the worker stream is open");
        let (header, payload) = frame.into_parts();
        let mut entry = Seen {
            replay: None,
            output: None,
            snapshot: false,
            payload,
        };
        match header.kind {
            FrameKind::Replay { offset } => entry.replay = Some(offset),
            FrameKind::Output { offset } => entry.output = Some(offset),
            FrameKind::TerminalSnapshot { .. } => entry.snapshot = true,
            _ => {}
        }
        let hit = entry
            .payload
            .windows(marker.len())
            .any(|window| window == marker);
        seen.push(entry);
        if hit {
            return seen;
        }
    }
}

/// The offset immediately after the last replayed or live byte of `frames`.
fn last_offset(frames: &[Seen]) -> u64 {
    frames
        .iter()
        .filter_map(|frame| {
            frame.replay.or(frame.output).map(|offset| {
                offset + u64::try_from(frame.payload.len()).expect("payload length fits u64")
            })
        })
        .max()
        .expect("at least one offset frame was read")
}

#[tokio::test]
async fn framed_reattach_after_a_daemon_restart_replays_from_the_ring() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let env = TestEnv::new().expect("create the test environment");
    // One launcher across both daemons keeps the first daemon's worker alive,
    // so the restarted daemon adopts it with its ring and identity intact.
    let launcher = Arc::new(SubprocessWorkerLauncher::new());

    // The first daemon runs on a runtime of its own that ends with it, which
    // releases the worker lease as a daemon process exit does.
    let (created, point) = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("first daemon runtime");
                runtime.block_on(async {
                    let first = registry(&env, Arc::clone(&launcher));
                    let created = create_session(&first, &env).await;
                    let (_framed, _resume_sent, mut data) =
                        open_framed_attach(&first, &created, None).await;
                    send_input(&mut data, b"printf 'BEFORE-MARK\\n'\n").await;
                    let frames = read_until_marker(&mut data, BEFORE_MARK).await;
                    drop(data);
                    let info = first.inspect(&created).await.expect("inspect the session");
                    let runtime_info = info.runtime.expect("the session has a runtime");
                    let point = AttachResumePoint::new(
                        runtime_info
                            .worker_instance_id
                            .clone()
                            .expect("live worker instance id"),
                        runtime_info.runtime_generation,
                        OutputOffset::new(last_offset(&frames)),
                    )
                    .expect("valid resume point");
                    first.begin_daemon_shutdown();
                    (created, point)
                })
            })
            .join()
            .expect("first daemon thread")
    });

    // The restarted daemon adopts the surviving worker under the same
    // identity, so the resume point minted before the restart still names the
    // live worker life.
    let second = registry(&env, launcher);
    second
        .reconcile_workers()
        .await
        .expect("the restarted daemon adopts the worker");
    let adopted = second
        .inspect(&created)
        .await
        .expect("inspect the adopted session");
    assert_eq!(
        adopted.runtime.as_ref().map(|runtime| runtime.state),
        Some(RuntimeState::Live),
        "the restarted daemon adopts the live worker"
    );
    assert_eq!(
        adopted
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.worker_instance_id.clone()),
        Some(point.worker_instance_id().to_owned()),
        "the adopted worker is the one the first daemon started"
    );

    // Produce output while only the restarted daemon serves, through a fresh
    // framed attach.
    let (_framed, _resume_sent, mut outage) = open_framed_attach(&second, &created, None).await;
    send_input(&mut outage, b"printf 'AFTER-RESTART-MARK\\n'\n").await;
    let _ = read_until_marker(&mut outage, AFTER_MARK).await;
    drop(outage);

    // The resume reattach after the restart replays from the ring: no
    // snapshot, and the replay starts exactly at the pre-restart resume point.
    let (framed, resume_sent, mut resume_stream) =
        open_framed_attach(&second, &created, Some(point.clone())).await;
    assert!(framed, "the post-restart resume attach stays framed");
    assert!(
        resume_sent,
        "the pre-restart resume point still matches the live worker life"
    );
    let resume_frames = read_until_marker(&mut resume_stream, AFTER_MARK).await;
    assert!(
        resume_frames.iter().all(|frame| !frame.snapshot),
        "a resume across a daemon restart must not repaint: the ring survived"
    );
    let replay = resume_frames
        .iter()
        .find_map(|frame| frame.replay)
        .expect("the restart reattach replays from the ring");
    assert_eq!(
        replay,
        point.after_offset().get(),
        "the replay starts exactly at the resume point"
    );

    second
        .stop(&created)
        .await
        .expect("stop the adopted session");
}
