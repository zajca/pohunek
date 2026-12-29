use std::collections::BTreeMap;

use pohunek_session_worker::{Server, ServerArgs, WorkerConfig};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;

use super::*;

/// An answer of an unexpected kind to a forwarded identity request is a
/// lost answer; a rejection the worker states is not.
#[test]
fn a_forwarded_request_answered_with_another_kind_is_a_lost_answer() {
    assert!(matches!(
        forwarded_response_error::<()>(ResponseKind::TerminalAcknowledged),
        Err(WorkerError::AnswerLost(_))
    ));
    assert!(matches!(
        forwarded_response_error::<()>(ResponseKind::Error {
            error: pohunek_worker_protocol::ControlError {
                code: pohunek_worker_protocol::ControlCode::IdentityMismatch,
                message: "no".to_owned(),
                retryable: false,
            },
        }),
        Err(WorkerError::Rejected { .. })
    ));
}

/// A private root for one test, removed when dropped.
fn test_root(name: &str) -> crate::test_support::ScopedDir {
    crate::test_support::scoped_dir(&format!("ph-{name}-"))
}

fn observation_initialize(root: &Path, output_bytes: usize) -> Initialize {
    Initialize {
        session_id: SessionId::new("s-9001").expect("session id"),
        daemon_instance_id: Some(DaemonId::new("daemon-e2e").expect("daemon id")),
        transaction_id: TransactionId::new("transaction-e2e").expect("transaction id"),
        expected_worker_id: WorkerId::new("worker-e2e").expect("worker id"),
        launch: pohunek_worker_protocol::LaunchIdentity {
            agent: "test".to_owned(),
            agent_base: "test".to_owned(),
            reference_kind: None,
        },
        executable: PathBuf::from("/bin/sh"),
        arguments: vec![
            "-c".to_owned(),
            format!("/usr/bin/head -c {output_bytes} /dev/zero; sleep 1"),
        ],
        cwd: root.to_path_buf(),
        dimensions: Dimensions::new(80, 24).expect("dimensions"),
        environment: pohunek_worker_protocol::SecretEnv::new(BTreeMap::new())
            .expect("valid environment"),
        base_environment: crate::runtime::environment::base_environment(
            pohunek_worker_protocol::DEFAULT_ENVIRONMENT_ALLOWLIST,
            &crate::test_support::thread_environment_source(),
        )
        .expect("base environment"),
        limits: pohunek_worker_protocol::InitializeLimits::new(
            u64::try_from(output_bytes).expect("history fits u64"),
            1_048_576,
            1_024,
            10_000,
        )
        .expect("initialize limits"),
        stop_policy: pohunek_worker_protocol::StopPolicy::new(
            u64::try_from(
                crate::session::SessionRegistryConfig::default()
                    .stop_grace
                    .as_millis(),
            )
            .expect("stop grace fits u64"),
        )
        .expect("stop policy"),
        input_policy: pohunek_worker_protocol::InputPolicy::new(
            u64::try_from(
                crate::session::SessionRegistryConfig::default()
                    .input_write_stall_timeout
                    .as_millis(),
            )
            .expect("input stall bound fits u64"),
        )
        .expect("input policy"),
        hook_protocol_version: pohunek_worker_protocol::CURRENT_VERSION,
        public_protocol_version: protocol::PROTOCOL_VERSION.get(),
        hook_schema: None,
        answers_program_status_probe: false,
        probe_foreground_programs: Vec::new(),
        placement_check_interval_ms: None,
        placement_owned_helpers: Vec::new(),
        handshake_file: None,
        sandbox: None,
    }
}

async fn write_observation_fixture(
    stream: &mut UnixStream,
    stream_id: &StreamId,
    worker_instance_id: &WorkerInstanceId,
    payloads: &[&[u8]],
) {
    let byte_count = payloads.iter().map(|payload| payload.len()).sum::<usize>();
    let next_offset = u64::try_from(byte_count).expect("fixture length fits u64");
    let start = DataFrame::new(
        FrameHeader {
            version: pohunek_worker_protocol::CURRENT_VERSION,
            stream_id: stream_id.clone(),
            worker_instance_id: worker_instance_id.clone(),
            kind: FrameKind::ObservationStart {
                history_start_offset: 0,
                start_offset: 0,
                next_offset,
                runtime_end_offset: next_offset,
                gap: None,
                has_more: false,
                timed_out: false,
            },
        },
        Vec::new(),
    )
    .expect("observation metadata");
    write_frame(stream, &start).await.expect("write metadata");
    let mut offset = 0_u64;
    for payload in payloads {
        let frame = DataFrame::new(
            FrameHeader {
                version: pohunek_worker_protocol::CURRENT_VERSION,
                stream_id: stream_id.clone(),
                worker_instance_id: worker_instance_id.clone(),
                kind: FrameKind::Replay { offset },
            },
            payload.to_vec(),
        )
        .expect("observation payload");
        write_frame(stream, &frame).await.expect("write payload");
        offset += u64::try_from(payload.len()).expect("payload fits u64");
    }
    let close = DataFrame::new(
        FrameHeader {
            version: pohunek_worker_protocol::CURRENT_VERSION,
            stream_id: stream_id.clone(),
            worker_instance_id: worker_instance_id.clone(),
            kind: FrameKind::Close {
                reason: pohunek_worker_protocol::CloseReason::ObservationComplete,
            },
        },
        Vec::new(),
    )
    .expect("observation close");
    write_frame(stream, &close).await.expect("write close");
}

/// Answers one fake worker's negotiation and controller acquisition.
///
/// Returns once the daemon-side handshake is complete, leaving the
/// scripted halves ready for per-test request and response steps.
async fn negotiate_and_acquire(
    reader: &mut ControlReader<OwnedReadHalf>,
    writer: &mut ControlWriter<OwnedWriteHalf>,
    session_id: &SessionId,
    worker_id: &WorkerId,
    worker_instance_id: Option<&WorkerInstanceId>,
    challenge: &pohunek_worker_protocol::LeaseChallenge,
) {
    let request = read_control_request(reader, "negotiation").await;
    assert!(matches!(request.kind, RequestKind::Negotiate { .. }));
    write_response(
        writer,
        request.request_id,
        ResponseKind::Negotiated {
            selected_version: pohunek_worker_protocol::CURRENT_VERSION,
            supported_range: pohunek_worker_protocol::SUPPORTED_RANGE,
            session_id: session_id.clone(),
            worker_id: worker_id.clone(),
            worker_instance_id: worker_instance_id.cloned(),
            worker_process: pohunek_worker_protocol::ProcessIdentity {
                pid: std::process::id(),
                start_identity: 1,
            },
            phase: pohunek_worker_protocol::RuntimePhase::Running,
            capabilities: vec![Capability::ControlPlaneObservation],
            challenge: challenge.clone(),
        },
    )
    .await;

    let request = read_control_request(reader, "controller acquisition").await;
    assert!(matches!(
        request.kind,
        RequestKind::AcquireController { .. }
    ));
    write_response(
        writer,
        request.request_id,
        ResponseKind::ControllerAcquired {
            lease_id: LeaseId::new("lease-scripted").expect("lease id"),
            capabilities: vec![Capability::ControlPlaneObservation],
        },
    )
    .await;
}

/// Reads one control request, panicking with `what` when the scripted
/// peer sees anything else.
async fn read_control_request(
    reader: &mut ControlReader<OwnedReadHalf>,
    what: &str,
) -> ControlRequest {
    let message = reader
        .read::<ControlMessage>()
        .await
        .expect("read control message")
        .unwrap_or_else(|| panic!("control connection closed before {what}"));
    let ControlMessage::Request(request) = message else {
        panic!("expected a control request for {what}");
    };
    request
}

/// Writes and flushes one response for `request_id`.
async fn write_response(
    writer: &mut ControlWriter<OwnedWriteHalf>,
    request_id: RequestId,
    kind: ResponseKind,
) {
    writer
        .write(&ControlMessage::Response(ControlResponse {
            request_id,
            kind,
        }))
        .await
        .expect("write control response");
    writer.flush().await.expect("flush control response");
}

/// Writes the terminal-snapshot response for `request_id`.
async fn write_terminal_snapshot(
    writer: &mut ControlWriter<OwnedWriteHalf>,
    request_id: &RequestId,
    worker_instance_id: &WorkerInstanceId,
) {
    write_response(
        writer,
        request_id.clone(),
        ResponseKind::TerminalSnapshot {
            worker_instance_id: worker_instance_id.clone(),
            snapshot: Box::new(pohunek_worker_protocol::TerminalSnapshot {
                watermark: 0,
                dimensions: Dimensions::new(80, 24).expect("dimensions"),
                cursor: pohunek_worker_protocol::Cursor {
                    column: 0,
                    row: 0,
                    visible: true,
                },
                alternate_screen: false,
                model: None,
                format_version: None,
                title: None,
                progress: None,
                visible_lines: Vec::new(),
                links: Vec::new(),
            }),
        },
    )
    .await;
}

#[test]
fn previous_negotiation_preserves_established_capabilities() {
    let requested = requested_capabilities(
        pohunek_worker_protocol::PREVIOUS_VERSION,
        &[
            Capability::AttachSnapshot,
            Capability::AtomicReplay,
            Capability::ControlPlaneObservation,
        ],
    );

    assert_eq!(
        requested,
        vec![
            Capability::AtomicReplay,
            Capability::AttachSnapshot,
            Capability::ControlPlaneObservation,
        ]
    );
}

#[test]
fn subagent_observation_requires_its_protocol_version() {
    let current = requested_capabilities(
        pohunek_worker_protocol::SUBAGENT_OBSERVATION_VERSION,
        &[Capability::SubagentObservation],
    );
    let previous = requested_capabilities(
        pohunek_worker_protocol::CONTROL_PLANE_OBSERVATION_VERSION,
        &[Capability::SubagentObservation],
    );

    assert_eq!(current, vec![Capability::SubagentObservation]);
    assert!(previous.is_empty());
}

#[tokio::test]
async fn a_request_dropped_after_sending_does_not_poison_the_next_response() {
    const SESSION_ID: &str = "s-9001";
    let root = test_root("abandoned-request");
    let socket_path = root.join("socket/worker.sock");
    let server = Server::bind(ServerArgs {
        session_id: SESSION_ID.to_owned(),
        worker_id: "worker-e2e".to_owned(),
        generation: "abcd2345".to_owned(),
        socket_path: socket_path.clone(),
        journal_path: root.join("journal/worker.json"),
        daemon_socket_path: root.join("daemon.sock"),
        hook_trace_path: root.join(pohunek_platform::logging::config::HOOK_TRACE_FILE_NAME),
        config: WorkerConfig::new(),
    })
    .await
    .expect("bind real worker");
    let server_task = tokio::spawn(server.serve());
    let worker = Worker::connect(&socket_path, SESSION_ID, "daemon-abandoned")
        .await
        .expect("control handshake");
    worker
        .initialize(observation_initialize(&root, 1_024))
        .await
        .expect("initialize runtime");

    // The current-thread runtime cannot run the worker during this single
    // poll, so the request is sent and its response is still pending when
    // the caller is dropped, as when a watcher loses a cancellation race.
    let dropped = futures::FutureExt::now_or_never(worker.inspect());
    assert!(
        dropped.is_none(),
        "the request must still await its response: {dropped:?}"
    );
    assert!(
        matches!(
            worker.inner.lock().await.stream_state,
            StreamState::Unread(_)
        ),
        "the unread response must stay marked for the next drain"
    );

    let snapshot = worker
        .inspect()
        .await
        .expect("the next request receives its own response");
    assert_eq!(snapshot.worker_id.as_str(), "worker-e2e");
    assert!(matches!(
        worker.inner.lock().await.stream_state,
        StreamState::Ready
    ));

    server_task.abort();
}

/// Size of the `initialize` argument that forces a partial send in the
/// interrupted-write test. It exceeds the combined default Unix-socket
/// send and receive buffers on the supported test platforms (about
/// 400 KiB on Linux, far less on macOS), so the write blocks with part of
/// the frame already in the stream. It stays below
/// `MAX_CONTROL_LINE_BYTES` so a complete frame would still be readable.
const PARTIAL_SEND_ARGUMENT_BYTES: usize = 900_000;

#[tokio::test]
async fn a_caller_dropped_mid_write_marks_the_connection_torn() {
    let root = test_root("torn-write");
    std::fs::create_dir_all(&root).expect("create test root");
    let socket_path = root.join("worker.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind fake worker");
    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept control");
        let (read_half, write_half) = stream.into_split();
        let mut reader = ControlReader::new(read_half);
        let mut writer = ControlWriter::new(write_half);
        let session_id = SessionId::new("session-torn").expect("session id");
        let worker_id = WorkerId::new("worker-torn").expect("worker id");
        let worker_instance_id = WorkerInstanceId::new("runtime-torn").expect("runtime id");
        let challenge =
            pohunek_worker_protocol::LeaseChallenge::new("challenge-torn").expect("challenge");
        // The peer answers the handshake and then never reads: the
        // oversized request below cannot drain, so its write stays partial
        // when the caller is dropped.
        negotiate_and_acquire(
            &mut reader,
            &mut writer,
            &session_id,
            &worker_id,
            Some(&worker_instance_id),
            &challenge,
        )
        .await;
        // Park holding the socket so the oversized write stays blocked.
        futures::future::pending::<()>().await;
    });

    let worker = Worker::connect(&socket_path, "session-torn", "daemon-torn")
        .await
        .expect("connect fake worker");
    let mut initialize = observation_initialize(&root, 1_024);
    initialize.arguments = vec!["x".repeat(PARTIAL_SEND_ARGUMENT_BYTES)];

    // The single poll arms the send guard, writes the request until the
    // socket buffers are full, and then drops the future mid-write.
    let dropped = futures::FutureExt::now_or_never(worker.initialize(initialize));
    assert!(
        dropped.is_none(),
        "the oversized request must still be mid-write: {dropped:?}"
    );
    assert_eq!(
        worker.inner.lock().await.send_state.load(Ordering::Acquire),
        SEND_INTERRUPTED,
        "the dropped send must be flagged"
    );

    // An input write must not be framed over the partial request either.
    let reserved = worker.reserve_write(Vec::new()).await;
    assert!(
        matches!(reserved, Err(WorkerError::TornStream)),
        "input write reserved over a torn stream"
    );
    assert_eq!(
        worker.input_writes_in_flight(),
        0,
        "a torn stream holds no input"
    );

    let error = tokio::time::timeout(Duration::from_secs(5), worker.inspect())
        .await
        .expect("the follow-up exchange terminates without peer I/O")
        .expect_err("a torn stream must refuse further exchanges");
    assert!(matches!(error, WorkerError::TornStream), "{error:?}");
    assert!(matches!(
        worker.inner.lock().await.stream_state,
        StreamState::Torn
    ));

    server_task.abort();
}

#[tokio::test]
async fn a_failed_input_reservation_leaves_no_input_hold() {
    let root = test_root("hold-balance");
    std::fs::create_dir_all(&root).expect("create test root");
    let socket_path = root.join("worker.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind fake worker");
    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept control");
        let (read_half, write_half) = stream.into_split();
        let mut reader = ControlReader::new(read_half);
        let mut writer = ControlWriter::new(write_half);
        let session_id = SessionId::new("session-hold").expect("session id");
        let worker_id = WorkerId::new("worker-hold").expect("worker id");
        let worker_instance_id = WorkerInstanceId::new("runtime-hold").expect("runtime id");
        let challenge =
            pohunek_worker_protocol::LeaseChallenge::new("challenge-hold").expect("challenge");
        negotiate_and_acquire(
            &mut reader,
            &mut writer,
            &session_id,
            &worker_id,
            Some(&worker_instance_id),
            &challenge,
        )
        .await;
        futures::future::pending::<()>().await;
    });
    let worker = Worker::connect(&socket_path, "session-hold", "daemon-hold")
        .await
        .expect("connect fake worker");

    // An empty plan fails framing after the connection is locked.
    let empty = worker.reserve_write(Vec::new()).await;
    assert!(matches!(empty, Err(WorkerError::Protocol(_))), "{empty:?}");
    assert_eq!(
        worker.input_writes_in_flight(),
        0,
        "an invalid plan holds no input"
    );

    // An exhausted write sequence fails before the plan is built.
    worker.inner.lock().await.next_write_sequence = u64::MAX;
    let exhausted = worker.reserve_write(Vec::new()).await;
    assert!(
        matches!(exhausted, Err(WorkerError::Protocol(_))),
        "{exhausted:?}"
    );
    assert_eq!(
        worker.input_writes_in_flight(),
        0,
        "an exhausted sequence holds no input"
    );
    worker.inner.lock().await.next_write_sequence = 1;

    let reserved = worker
        .reserve_write(scripted_fragments())
        .await
        .expect("a valid plan reserves");
    assert_eq!(
        worker.input_writes_in_flight(),
        1,
        "a reservation is one hold"
    );
    drop(reserved);
    assert_eq!(
        worker.input_writes_in_flight(),
        0,
        "a dropped reservation releases its hold"
    );

    server_task.abort();
}

#[tokio::test]
async fn a_caller_dropped_mid_drain_keeps_the_stale_response_marked() {
    let root = test_root("torn-drain");
    std::fs::create_dir_all(&root).expect("create test root");
    let socket_path = root.join("worker.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind fake worker");
    let (request_seen_tx, request_seen_rx) = tokio::sync::oneshot::channel();
    let (respond_tx, respond_rx) = tokio::sync::oneshot::channel();
    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept control");
        let (read_half, write_half) = stream.into_split();
        let mut reader = ControlReader::new(read_half);
        let mut writer = ControlWriter::new(write_half);
        let session_id = SessionId::new("session-drain").expect("session id");
        let worker_id = WorkerId::new("worker-drain").expect("worker id");
        let worker_instance_id = WorkerInstanceId::new("runtime-drain").expect("runtime id");
        let challenge =
            pohunek_worker_protocol::LeaseChallenge::new("challenge-drain").expect("challenge");
        negotiate_and_acquire(
            &mut reader,
            &mut writer,
            &session_id,
            &worker_id,
            Some(&worker_instance_id),
            &challenge,
        )
        .await;

        let request = read_control_request(&mut reader, "snapshot request").await;
        assert!(matches!(request.kind, RequestKind::TerminalSnapshot { .. }));
        request_seen_tx.send(()).expect("signal request");
        respond_rx.await.expect("allow delayed response");
        write_terminal_snapshot(&mut writer, &request.request_id, &worker_instance_id).await;

        let request = read_control_request(&mut reader, "second snapshot request").await;
        assert!(matches!(request.kind, RequestKind::TerminalSnapshot { .. }));
        write_terminal_snapshot(&mut writer, &request.request_id, &worker_instance_id).await;
    });

    let worker = Worker::connect(&socket_path, "session-drain", "daemon-drain")
        .await
        .expect("connect fake worker");

    // The first caller is dropped after its request was fully sent, so
    // its response is marked as unread.
    let first = tokio::spawn({
        let worker = worker.clone();
        async move { worker.terminal_snapshot().await }
    });
    request_seen_rx
        .await
        .expect("the first request reached the peer");
    first.abort();
    let _ = first.await;
    assert!(matches!(
        worker.inner.lock().await.stream_state,
        StreamState::Unread(_)
    ));

    // The next caller starts the drain but is dropped while the peer has
    // not answered yet; the marker must survive that drop too.
    let second = futures::FutureExt::now_or_never(worker.terminal_snapshot());
    assert!(
        second.is_none(),
        "the drain must still await the stale response: {second:?}"
    );
    assert!(
        matches!(
            worker.inner.lock().await.stream_state,
            StreamState::Unread(_)
        ),
        "a caller dropped mid-drain must leave the response marked"
    );

    respond_tx.send(()).expect("release the stale response");
    let snapshot = tokio::time::timeout(Duration::from_secs(5), worker.terminal_snapshot())
        .await
        .expect("next request deadline")
        .expect("the next request drains the stale response first");
    assert_eq!(snapshot.watermark, 0);
    assert!(matches!(
        worker.inner.lock().await.stream_state,
        StreamState::Ready
    ));

    server_task.await.expect("fake worker task");
}

/// Accepts one daemon connection and completes the scripted handshake
/// for a worker whose identifiers all end in `name`.
async fn accept_scripted(
    listener: &tokio::net::UnixListener,
    name: &str,
) -> (
    ControlReader<OwnedReadHalf>,
    ControlWriter<OwnedWriteHalf>,
    WorkerInstanceId,
) {
    let (stream, _) = listener.accept().await.expect("accept control");
    let (read_half, write_half) = stream.into_split();
    let mut reader = ControlReader::new(read_half);
    let mut writer = ControlWriter::new(write_half);
    let worker_instance_id = WorkerInstanceId::new(format!("runtime-{name}")).expect("runtime id");
    negotiate_and_acquire(
        &mut reader,
        &mut writer,
        &SessionId::new(format!("session-{name}")).expect("session id"),
        &WorkerId::new(format!("worker-{name}")).expect("worker id"),
        Some(&worker_instance_id),
        &pohunek_worker_protocol::LeaseChallenge::new(format!("challenge-{name}"))
            .expect("challenge"),
    )
    .await;
    (reader, writer, worker_instance_id)
}

/// One input fragment, so a reserved plan is non-empty.
fn scripted_fragments() -> Vec<InputFragment> {
    vec![InputFragment {
        bytes: pohunek_worker_protocol::SecretBytes::new(b"x".to_vec()),
        delay_after_ms: 0,
    }]
}

/// Time the caller below keeps waiting on a half-delivered response
/// before it gives up, as a daemon-side deadline would. It only has to
/// let the local socket deliver the first half; a longer value makes the
/// test slower, never less strict.
const PARTIAL_RESPONSE_WAIT: Duration = Duration::from_millis(200);

#[tokio::test]
async fn a_caller_dropped_mid_response_line_leaves_the_connection_usable() {
    let root = test_root("partial-response");
    std::fs::create_dir_all(&root).expect("create test root");
    let socket_path = root.join("worker.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind fake worker");
    let (half_sent_tx, half_sent_rx) = tokio::sync::oneshot::channel();
    let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
    let server_task = tokio::spawn(async move {
        let (mut reader, writer, worker_instance_id) = accept_scripted(&listener, "partial").await;
        let mut writer = writer.into_inner();

        let request = read_control_request(&mut reader, "snapshot request").await;
        assert!(matches!(request.kind, RequestKind::TerminalSnapshot { .. }));
        // The first response arrives in two writes separated by the
        // caller's drop, so the drop lands in the middle of one line.
        let mut line = serde_json::to_vec(&ControlMessage::Response(ControlResponse {
            request_id: request.request_id,
            kind: ResponseKind::TerminalSnapshot {
                worker_instance_id: worker_instance_id.clone(),
                snapshot: Box::new(pohunek_worker_protocol::TerminalSnapshot {
                    watermark: 0,
                    dimensions: Dimensions::new(80, 24).expect("dimensions"),
                    cursor: pohunek_worker_protocol::Cursor {
                        column: 0,
                        row: 0,
                        visible: true,
                    },
                    alternate_screen: false,
                    model: None,
                    format_version: None,
                    title: None,
                    progress: None,
                    visible_lines: Vec::new(),
                    links: Vec::new(),
                }),
            },
        }))
        .expect("encode response");
        line.push(b'\n');
        let (head, tail) = line.split_at(line.len() / 2);
        tokio::io::AsyncWriteExt::write_all(&mut writer, head)
            .await
            .expect("write first half");
        half_sent_tx.send(()).expect("signal first half");
        dropped_rx.await.expect("caller dropped");
        tokio::io::AsyncWriteExt::write_all(&mut writer, tail)
            .await
            .expect("write second half");

        let mut writer = ControlWriter::new(writer);
        let request = read_control_request(&mut reader, "second snapshot request").await;
        assert!(matches!(request.kind, RequestKind::TerminalSnapshot { .. }));
        write_terminal_snapshot(&mut writer, &request.request_id, &worker_instance_id).await;
    });

    let worker = Worker::connect(&socket_path, "session-partial", "daemon-partial")
        .await
        .expect("connect fake worker");
    // Boxed so that dropping it really drops the caller and its lock.
    let mut first = Box::pin(worker.terminal_snapshot());
    tokio::select! {
        result = &mut first => panic!("a half-delivered response completed: {result:?}"),
        sent = half_sent_rx => sent.expect("first half written"),
    }
    let timed_out = tokio::time::timeout(PARTIAL_RESPONSE_WAIT, &mut first).await;
    assert!(
        timed_out.is_err(),
        "a half line must not complete: {timed_out:?}"
    );
    drop(first);
    assert!(
        matches!(
            worker.inner.lock().await.stream_state,
            StreamState::Unread(_)
        ),
        "a caller dropped mid-line must leave its response marked"
    );
    dropped_tx.send(()).expect("release the second half");

    let snapshot = tokio::time::timeout(Duration::from_secs(5), worker.terminal_snapshot())
        .await
        .expect("next request deadline")
        .expect("the next request resumes the interrupted line and then succeeds");
    assert_eq!(snapshot.watermark, 0);
    assert!(matches!(
        worker.inner.lock().await.stream_state,
        StreamState::Ready
    ));

    server_task.await.expect("fake worker task");
}

#[tokio::test]
async fn an_input_write_dropped_before_its_ack_is_drained_by_the_next_request() {
    let root = test_root("abandoned-ack");
    std::fs::create_dir_all(&root).expect("create test root");
    let socket_path = root.join("worker.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind fake worker");
    let (request_seen_tx, request_seen_rx) = tokio::sync::oneshot::channel();
    let (respond_tx, respond_rx) = tokio::sync::oneshot::channel();
    let server_task = tokio::spawn(async move {
        let (mut reader, mut writer, worker_instance_id) = accept_scripted(&listener, "ack").await;

        let request = read_control_request(&mut reader, "write plan").await;
        let RequestKind::WritePlan { plan, .. } = request.kind else {
            panic!("expected a write plan");
        };
        request_seen_tx.send(()).expect("signal write plan");
        respond_rx.await.expect("allow the late acknowledgement");
        write_response(
            &mut writer,
            request.request_id,
            ResponseKind::WriteCompleted {
                acknowledgement: pohunek_worker_protocol::WriteAck {
                    write_id: plan.write_id().clone(),
                    bytes_written: 1,
                    submit_mark_ns: None,
                },
            },
        )
        .await;

        let request = read_control_request(&mut reader, "snapshot request").await;
        assert!(matches!(request.kind, RequestKind::TerminalSnapshot { .. }));
        write_terminal_snapshot(&mut writer, &request.request_id, &worker_instance_id).await;
    });

    let worker = Worker::connect(&socket_path, "session-ack", "daemon-ack")
        .await
        .expect("connect fake worker");
    let write = tokio::spawn({
        let worker = worker.clone();
        async move {
            worker
                .reserve_write(scripted_fragments())
                .await?
                .commit(|| {})
                .await
        }
    });
    request_seen_rx
        .await
        .expect("the write plan reached the peer");
    write.abort();
    let _ = write.await;
    assert!(
        matches!(
            worker.inner.lock().await.stream_state,
            StreamState::Unread(_)
        ),
        "an abandoned acknowledgement must stay marked for the next drain"
    );

    respond_tx.send(()).expect("release the acknowledgement");
    let snapshot = tokio::time::timeout(Duration::from_secs(5), worker.terminal_snapshot())
        .await
        .expect("next request deadline")
        .expect("the next request drains the stale acknowledgement first");
    assert_eq!(snapshot.watermark, 0);

    server_task.await.expect("fake worker task");
}

#[tokio::test]
async fn a_failed_input_ack_read_marks_the_connection_torn() {
    let root = test_root("failed-ack");
    std::fs::create_dir_all(&root).expect("create test root");
    let socket_path = root.join("worker.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind fake worker");
    let server_task = tokio::spawn(async move {
        let (mut reader, writer, _worker_instance_id) = accept_scripted(&listener, "failed").await;
        let mut writer = writer.into_inner();
        let request = read_control_request(&mut reader, "write plan").await;
        assert!(matches!(request.kind, RequestKind::WritePlan { .. }));
        tokio::io::AsyncWriteExt::write_all(&mut writer, b"not a control message\n")
            .await
            .expect("write malformed acknowledgement");
        // Park holding the socket: a request sent over the unproven
        // framing would hang instead of being answered.
        futures::future::pending::<()>().await;
    });

    let worker = Worker::connect(&socket_path, "session-failed", "daemon-failed")
        .await
        .expect("connect fake worker");
    let error = worker
        .reserve_write(scripted_fragments())
        .await
        .expect("reserve input write")
        .commit(|| {})
        .await
        .expect_err("a malformed acknowledgement must fail the write");
    assert!(matches!(error, WorkerError::Protocol(_)), "{error:?}");
    assert!(matches!(
        worker.inner.lock().await.stream_state,
        StreamState::Torn
    ));

    let error = tokio::time::timeout(Duration::from_secs(5), worker.terminal_snapshot())
        .await
        .expect("the follow-up exchange terminates without peer I/O")
        .expect_err("a torn stream must refuse further exchanges");
    assert!(matches!(error, WorkerError::TornStream), "{error:?}");
    let reserved = worker.reserve_write(scripted_fragments()).await;
    assert!(matches!(reserved, Err(WorkerError::TornStream)));

    server_task.abort();
}

#[tokio::test]
async fn real_worker_observation_handshake_streams_exact_public_limit_in_multiple_frames() {
    const SESSION_ID: &str = "s-9001";
    let root = test_root("observation-e2e");
    let socket_path = root.join("socket/worker.sock");
    let output_bytes = protocol::MAX_SESSION_OUTPUT_BYTES;
    let server = Server::bind(ServerArgs {
        session_id: SESSION_ID.to_owned(),
        worker_id: "worker-e2e".to_owned(),
        generation: "abcd2345".to_owned(),
        socket_path: socket_path.clone(),
        journal_path: root.join("journal/worker.json"),
        daemon_socket_path: root.join("daemon.sock"),
        hook_trace_path: root.join(pohunek_platform::logging::config::HOOK_TRACE_FILE_NAME),
        config: WorkerConfig {
            data_payload_bytes: 1_024,
            ..WorkerConfig::new()
        },
    })
    .await
    .expect("bind real worker");
    let server_task = tokio::spawn(server.serve());
    let worker = Worker::connect(&socket_path, SESSION_ID, "daemon-e2e")
        .await
        .expect("control handshake");
    let worker_instance_id = worker
        .initialize(observation_initialize(&root, output_bytes))
        .await
        .expect("initialize runtime");

    pohunek_test_support::wait::wait_until("runtime output completion", || async {
        let snapshot = worker.inspect().await.expect("inspect runtime");
        (snapshot.phase == pohunek_worker_protocol::RuntimePhase::Exited
            && snapshot.next_offset == u64::try_from(output_bytes).expect("output limit fits u64"))
        .then_some(())
    })
    .await;

    let observed = worker
        .read_output(
            Some(0),
            u32::try_from(output_bytes).expect("public limit fits u32"),
            Duration::ZERO,
        )
        .await
        .expect("dedicated observation stream");
    assert_eq!(observed.worker_instance_id, worker_instance_id);
    assert_eq!(observed.data.expose().len(), output_bytes);
    assert_eq!(observed.start_offset, 0);
    assert_eq!(
        observed.next_offset,
        u64::try_from(output_bytes).expect("output limit fits u64")
    );
    assert!(!observed.has_more);
    assert!(!observed.timed_out);

    worker
        .release_controller()
        .await
        .expect("release controller");
    server_task.abort();
}

/// A real worker whose runtime wrote `output_bytes` and exited, with one
/// detector stream opened before any output was read.
struct ExitedWorker {
    worker: Worker,
    stream: DataStream,
    server: tokio::task::JoinHandle<Result<(), pohunek_session_worker::WorkerError>>,
    _root: crate::test_support::ScopedDir,
}

async fn exited_worker(
    name: &str,
    output_bytes: usize,
    post_exit_drain_timeout: Duration,
    open_stream: bool,
) -> ExitedWorker {
    const SESSION_ID: &str = "s-9001";
    let root = test_root(name);
    let socket_path = root.join("socket/worker.sock");
    let server = Server::bind(ServerArgs {
        session_id: SESSION_ID.to_owned(),
        worker_id: "worker-e2e".to_owned(),
        generation: "abcd2345".to_owned(),
        socket_path: socket_path.clone(),
        journal_path: root.join("journal/worker.json"),
        daemon_socket_path: root.join("daemon.sock"),
        hook_trace_path: root.join(pohunek_platform::logging::config::HOOK_TRACE_FILE_NAME),
        config: WorkerConfig {
            data_payload_bytes: 1_024,
            post_exit_drain_timeout,
            ..WorkerConfig::new()
        },
    })
    .await
    .expect("bind real worker");
    let server = tokio::spawn(server.serve());
    let worker = Worker::connect(&socket_path, SESSION_ID, "daemon-e2e")
        .await
        .expect("control handshake");
    worker
        .initialize(observation_initialize(&root, output_bytes))
        .await
        .expect("initialize runtime");
    let stream = worker
        .open_data(
            StreamId::new("drain-stream").expect("stream id"),
            StreamMode::Detector,
            Some(0),
        )
        .await
        .expect("open the output stream");
    let stream = if open_stream {
        stream
    } else {
        drop(stream);
        worker
            .open_data(
                StreamId::new("drain-unused").expect("stream id"),
                StreamMode::Detector,
                Some(0),
            )
            .await
            .expect("reopen")
    };
    pohunek_test_support::wait::wait_until("the runtime to exit", || async {
        let snapshot = worker.inspect().await.expect("inspect runtime");
        assert!(snapshot.drains_streams_on_terminal_ack);
        (snapshot.phase == pohunek_worker_protocol::RuntimePhase::Exited).then_some(())
    })
    .await;
    ExitedWorker {
        worker,
        stream,
        server,
        _root: root,
    }
}

/// Reads a stream to its close frame and returns the output byte count.
async fn read_to_close(stream: &mut WorkerStream) -> usize {
    let mut bytes = 0;
    loop {
        let frame = read_frame(stream)
            .await
            .expect("read a frame")
            .expect("the stream closes with a frame");
        let (header, payload) = frame.into_parts();
        match header.kind {
            FrameKind::Output { .. } | FrameKind::Replay { .. } => bytes += payload.len(),
            FrameKind::Close {
                reason: pohunek_worker_protocol::CloseReason::RuntimeExited,
            } => return bytes,
            FrameKind::Close { reason } => panic!("unexpected close {reason:?}"),
            _ => {}
        }
    }
}

#[tokio::test]
async fn an_acknowledgement_waits_for_a_slow_stream_to_receive_the_whole_output() {
    const OUTPUT: usize = 1_048_576;
    let mut fixture = exited_worker("ack-drain", OUTPUT, Duration::from_secs(30), true).await;

    let worker = fixture.worker.clone();
    let mut acknowledged = tokio::spawn(async move { worker.acknowledge_terminal().await });
    assert!(
        tokio::time::timeout(Duration::from_millis(500), &mut acknowledged)
            .await
            .is_err(),
        "the acknowledgement waits while the stream still has output to deliver"
    );
    assert!(!fixture.server.is_finished(), "the worker keeps serving");

    let received = read_to_close(&mut fixture.stream.stream).await;
    assert_eq!(received, OUTPUT, "the client receives every output byte");
    tokio::time::timeout(Duration::from_secs(10), acknowledged)
        .await
        .expect("the acknowledgement finishes once the stream drained")
        .expect("task")
        .expect("acknowledged");
    tokio::time::timeout(Duration::from_secs(10), fixture.server)
        .await
        .expect("the worker exits after the acknowledgement")
        .expect("server task")
        .expect("serve");
}

#[tokio::test]
async fn an_acknowledgement_waits_for_an_observation_in_flight() {
    const OUTPUT: usize = 1_048_576;
    let fixture = exited_worker("ack-observation", OUTPUT, Duration::from_secs(30), false).await;
    let mut stream = fixture.stream;
    assert_eq!(read_to_close(&mut stream.stream).await, OUTPUT);
    drop(stream);

    let open = fixture
        .worker
        .open_observation(
            Some(0),
            u32::try_from(OUTPUT).expect("output fits u32"),
            Duration::ZERO,
        )
        .await
        .expect("open the observation");
    let socket_path = fixture.worker.socket_path().to_path_buf();
    let mut observation = connect_observation_stream(&WorkerDialer::Unix, &socket_path, &open)
        .await
        .expect("connect the observation");

    let worker = fixture.worker.clone();
    let mut acknowledged = tokio::spawn(async move { worker.acknowledge_terminal().await });
    assert!(
        tokio::time::timeout(Duration::from_millis(500), &mut acknowledged)
            .await
            .is_err(),
        "the acknowledgement waits while the observation still has output to send"
    );
    assert!(!fixture.server.is_finished(), "the worker keeps serving");

    let observed = collect_observation_frames(
        &mut observation,
        open.version,
        open.stream_id,
        open.worker_instance_id,
        open.max_bytes,
    )
    .await
    .expect("the observation completes");
    assert_eq!(observed.data.expose().len(), OUTPUT);
    tokio::time::timeout(pohunek_test_support::wait::HANG_GUARD, acknowledged)
        .await
        .expect("the acknowledgement finishes once the observation drained")
        .expect("task")
        .expect("acknowledged");
    tokio::time::timeout(Duration::from_secs(10), fixture.server)
        .await
        .expect("the worker exits")
        .expect("server task")
        .expect("serve");
}

#[tokio::test]
async fn an_acknowledgement_gives_up_on_a_stream_that_never_reads() {
    const OUTPUT: usize = 1_048_576;
    const BOUND: Duration = Duration::from_millis(600);
    let fixture = exited_worker("ack-bound", OUTPUT, BOUND, true).await;

    tokio::time::timeout(
        pohunek_test_support::wait::HANG_GUARD,
        fixture.worker.acknowledge_terminal(),
    )
    .await
    .expect("the acknowledgement ends at the bound")
    .expect("acknowledged");
    tokio::time::timeout(Duration::from_secs(10), fixture.server)
        .await
        .expect("the worker exits at the bound")
        .expect("server task")
        .expect("serve");
    drop(fixture.stream);
}

#[tokio::test]
async fn an_acknowledgement_without_an_open_stream_completes() {
    let fixture = exited_worker("ack-idle", 1_024, Duration::from_secs(30), false).await;
    let mut stream = fixture.stream;
    assert_eq!(read_to_close(&mut stream.stream).await, 1_024);
    drop(stream);

    tokio::time::timeout(
        pohunek_test_support::wait::HANG_GUARD,
        fixture.worker.acknowledge_terminal(),
    )
    .await
    .expect("the acknowledgement answers")
    .expect("acknowledged");
    tokio::time::timeout(Duration::from_secs(10), fixture.server)
        .await
        .expect("the worker exits")
        .expect("server task")
        .expect("serve");
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "the scripted peer keeps the cancellation and response ordering visible end to end"
)]
async fn cancelled_observation_control_exchange_does_not_desynchronize_next_request() {
    let root = test_root("observation-cancel");
    std::fs::create_dir_all(&root).expect("create test root");
    let socket_path = root.join("worker.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind fake worker");
    let (request_seen_tx, request_seen_rx) = tokio::sync::oneshot::channel();
    let (respond_tx, respond_rx) = tokio::sync::oneshot::channel();
    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept control");
        let (read_half, write_half) = stream.into_split();
        let mut reader = ControlReader::new(read_half);
        let mut writer = ControlWriter::new(write_half);
        let session_id = SessionId::new("session-cancel").expect("session id");
        let worker_id = WorkerId::new("worker-cancel").expect("worker id");
        let worker_instance_id = WorkerInstanceId::new("runtime-cancel").expect("runtime id");
        let challenge =
            pohunek_worker_protocol::LeaseChallenge::new("challenge-cancel").expect("challenge");

        let request = reader
            .read::<ControlMessage>()
            .await
            .expect("read negotiation")
            .expect("negotiation");
        let ControlMessage::Request(request) = request else {
            panic!("control request");
        };
        assert!(matches!(request.kind, RequestKind::Negotiate { .. }));
        writer
            .write(&ControlMessage::Response(ControlResponse {
                request_id: request.request_id,
                kind: ResponseKind::Negotiated {
                    selected_version: pohunek_worker_protocol::CURRENT_VERSION,
                    supported_range: pohunek_worker_protocol::SUPPORTED_RANGE,
                    session_id: session_id.clone(),
                    worker_id: worker_id.clone(),
                    worker_instance_id: Some(worker_instance_id.clone()),
                    worker_process: pohunek_worker_protocol::ProcessIdentity {
                        pid: std::process::id(),
                        start_identity: 1,
                    },
                    phase: pohunek_worker_protocol::RuntimePhase::Running,
                    capabilities: vec![Capability::ControlPlaneObservation],
                    challenge: challenge.clone(),
                },
            }))
            .await
            .expect("write negotiation");
        writer.flush().await.expect("flush negotiation");

        let request = reader
            .read::<ControlMessage>()
            .await
            .expect("read acquire")
            .expect("acquire");
        let ControlMessage::Request(request) = request else {
            panic!("control request");
        };
        assert!(matches!(
            request.kind,
            RequestKind::AcquireController { .. }
        ));
        writer
            .write(&ControlMessage::Response(ControlResponse {
                request_id: request.request_id,
                kind: ResponseKind::ControllerAcquired {
                    lease_id: LeaseId::new("lease-cancel").expect("lease id"),
                    capabilities: vec![Capability::ControlPlaneObservation],
                },
            }))
            .await
            .expect("write acquire");
        writer.flush().await.expect("flush acquire");

        let request = reader
            .read::<ControlMessage>()
            .await
            .expect("read output request")
            .expect("output request");
        let ControlMessage::Request(request) = request else {
            panic!("control request");
        };
        assert!(matches!(request.kind, RequestKind::ReadOutput { .. }));
        request_seen_tx.send(()).expect("signal request");
        respond_rx.await.expect("allow delayed response");
        writer
            .write(&ControlMessage::Response(ControlResponse {
                request_id: request.request_id,
                kind: ResponseKind::OutputReadOpened {
                    token: pohunek_worker_protocol::DataToken::new("unused-cancel-token")
                        .expect("token"),
                    expires_at_ms: 10_000,
                },
            }))
            .await
            .expect("write delayed response");
        writer.flush().await.expect("flush delayed response");

        let request = reader
            .read::<ControlMessage>()
            .await
            .expect("read snapshot request")
            .expect("snapshot request");
        let ControlMessage::Request(request) = request else {
            panic!("control request");
        };
        assert!(matches!(request.kind, RequestKind::TerminalSnapshot { .. }));
        writer
            .write(&ControlMessage::Response(ControlResponse {
                request_id: request.request_id,
                kind: ResponseKind::TerminalSnapshot {
                    worker_instance_id,
                    snapshot: Box::new(pohunek_worker_protocol::TerminalSnapshot {
                        watermark: 0,
                        dimensions: Dimensions::new(80, 24).expect("dimensions"),
                        cursor: pohunek_worker_protocol::Cursor {
                            column: 0,
                            row: 0,
                            visible: true,
                        },
                        alternate_screen: false,
                        model: None,
                        format_version: None,
                        title: None,
                        progress: None,
                        visible_lines: Vec::new(),
                        links: Vec::new(),
                    }),
                },
            }))
            .await
            .expect("write snapshot");
        writer.flush().await.expect("flush snapshot");
    });

    let worker = Worker::connect(&socket_path, "session-cancel", "daemon-cancel")
        .await
        .expect("connect fake worker");
    let cancelled_worker = worker.clone();
    let read_task = tokio::spawn(async move {
        cancelled_worker
            .read_output(Some(0), 64, Duration::from_secs(1))
            .await
    });
    request_seen_rx.await.expect("output request reached peer");
    read_task.abort();
    let _ = read_task.await;
    respond_tx.send(()).expect("release response");

    let snapshot = tokio::time::timeout(Duration::from_secs(1), worker.terminal_snapshot())
        .await
        .expect("next request deadline")
        .expect("next request remains synchronized");
    assert_eq!(snapshot.watermark, 0);
    server_task.await.expect("fake worker task");
}

#[tokio::test]
async fn observation_client_reassembles_multiple_frames() {
    let (mut client, mut worker) = UnixStream::pair().expect("socket pair");
    let stream_id = StreamId::new("observation-client").expect("stream id");
    let worker_instance_id = WorkerInstanceId::new("runtime-client").expect("runtime id");
    write_observation_fixture(
        &mut worker,
        &stream_id,
        &worker_instance_id,
        &[&b"first"[..], &b"-second"[..]],
    )
    .await;

    let output = collect_observation_frames(
        &mut client,
        pohunek_worker_protocol::CURRENT_VERSION,
        stream_id,
        worker_instance_id,
        64,
    )
    .await
    .expect("collect output");
    assert_eq!(output.data.expose(), b"first-second");
    assert_eq!(output.next_offset, 12);
}

#[tokio::test]
async fn observation_client_rejects_runtime_mismatch_without_payload_leak() {
    let (mut client, mut worker) = UnixStream::pair().expect("socket pair");
    let stream_id = StreamId::new("observation-client").expect("stream id");
    let expected_runtime = WorkerInstanceId::new("runtime-expected").expect("runtime id");
    let wrong_runtime = WorkerInstanceId::new("runtime-wrong").expect("runtime id");
    write_observation_fixture(&mut worker, &stream_id, &wrong_runtime, &[&b"secret"[..]]).await;

    let error = collect_observation_frames(
        &mut client,
        pohunek_worker_protocol::CURRENT_VERSION,
        stream_id,
        expected_runtime,
        64,
    )
    .await
    .expect_err("runtime mismatch");
    assert!(matches!(error, WorkerError::ResponseMismatch));
    assert!(!error.to_string().contains("secret"));
}

#[tokio::test]
async fn observation_client_rejects_oversized_declared_span_before_allocation() {
    let (mut client, mut worker) = UnixStream::pair().expect("socket pair");
    let stream_id = StreamId::new("observation-client").expect("stream id");
    let worker_instance_id = WorkerInstanceId::new("runtime-client").expect("runtime id");
    let metadata = DataFrame::new(
        FrameHeader {
            version: pohunek_worker_protocol::CURRENT_VERSION,
            stream_id: stream_id.clone(),
            worker_instance_id: worker_instance_id.clone(),
            kind: FrameKind::ObservationStart {
                history_start_offset: 0,
                start_offset: 0,
                next_offset: u64::MAX,
                runtime_end_offset: u64::MAX,
                gap: None,
                has_more: false,
                timed_out: false,
            },
        },
        Vec::new(),
    )
    .expect("valid malicious metadata");
    write_frame(&mut worker, &metadata)
        .await
        .expect("write metadata");

    let error = collect_observation_frames(
        &mut client,
        pohunek_worker_protocol::CURRENT_VERSION,
        stream_id,
        worker_instance_id,
        1_024,
    )
    .await
    .expect_err("declared span above request must fail");
    assert!(matches!(error, WorkerError::ResponseMismatch));
}

#[tokio::test]
async fn observation_client_rejects_v3_v4_frame_header_mismatch() {
    let (mut client, mut worker) = UnixStream::pair().expect("socket pair");
    let stream_id = StreamId::new("observation-client").expect("stream id");
    let worker_instance_id = WorkerInstanceId::new("runtime-client").expect("runtime id");
    write_observation_fixture(
        &mut worker,
        &stream_id,
        &worker_instance_id,
        &[&b"data"[..]],
    )
    .await;

    let error = collect_observation_frames(
        &mut client,
        pohunek_worker_protocol::PREVIOUS_VERSION,
        stream_id,
        worker_instance_id,
        64,
    )
    .await
    .expect_err("negotiated v3 must reject a v4 frame");
    assert!(matches!(error, WorkerError::ResponseMismatch));
}

#[tokio::test]
async fn observation_client_caps_cumulative_replay_before_copying() {
    let (mut client, mut worker) = UnixStream::pair().expect("socket pair");
    let stream_id = StreamId::new("observation-client").expect("stream id");
    let worker_instance_id = WorkerInstanceId::new("runtime-client").expect("runtime id");
    let metadata = DataFrame::new(
        FrameHeader {
            version: pohunek_worker_protocol::CURRENT_VERSION,
            stream_id: stream_id.clone(),
            worker_instance_id: worker_instance_id.clone(),
            kind: FrameKind::ObservationStart {
                history_start_offset: 0,
                start_offset: 0,
                next_offset: 4,
                runtime_end_offset: 4,
                gap: None,
                has_more: false,
                timed_out: false,
            },
        },
        Vec::new(),
    )
    .expect("metadata");
    write_frame(&mut worker, &metadata)
        .await
        .expect("write metadata");
    let oversized = DataFrame::new(
        FrameHeader {
            version: pohunek_worker_protocol::CURRENT_VERSION,
            stream_id: stream_id.clone(),
            worker_instance_id: worker_instance_id.clone(),
            kind: FrameKind::Replay { offset: 0 },
        },
        b"12345".to_vec(),
    )
    .expect("replay frame");
    write_frame(&mut worker, &oversized)
        .await
        .expect("write replay");

    let error = collect_observation_frames(
        &mut client,
        pohunek_worker_protocol::CURRENT_VERSION,
        stream_id,
        worker_instance_id,
        4,
    )
    .await
    .expect_err("cumulative replay above declaration must fail");
    assert!(matches!(error, WorkerError::ResponseMismatch));
}

#[test]
fn attach_snapshot_is_available_to_the_previous_protocol() {
    assert!(supports_attach_snapshot(
        pohunek_worker_protocol::PREVIOUS_VERSION,
        &[Capability::AttachSnapshot],
    ));
    assert!(!supports_attach_snapshot(ATTACH_SNAPSHOT_VERSION, &[]));
    assert!(supports_attach_snapshot(
        ATTACH_SNAPSHOT_VERSION,
        &[Capability::AttachSnapshot],
    ));
}

#[test]
fn v3_attach_keeps_the_snapshot_request() {
    let attach = AttachStart {
        dimensions: None,
        owner: None,
    };
    assert_eq!(
        select_attach_start(
            ATTACH_SNAPSHOT_VERSION,
            &[Capability::AttachSnapshot],
            attach.clone()
        )
        .expect("v3 snapshot capability must be supported"),
        Some(attach),
    );
}

#[test]
fn v3_attach_without_snapshot_capability_is_rejected() {
    let error = select_attach_start(
        ATTACH_SNAPSHOT_VERSION,
        &[],
        AttachStart {
            dimensions: None,
            owner: None,
        },
    )
    .expect_err("v3 workers must not receive a v2 attach frame");
    assert!(matches!(
        error,
        WorkerError::AttachSnapshotUnsupported {
            selected_version: ATTACH_SNAPSHOT_VERSION
        }
    ));
}

#[tokio::test]
async fn attach_ready_reports_authoritative_dimensions() {
    let (mut client, mut worker) = UnixStream::pair().expect("worker stream pair");
    let stream_id = StreamId::new("a-ready").expect("stream id");
    let worker_instance_id = WorkerInstanceId::new("runtime-ready").expect("runtime id");
    let dimensions = Dimensions::new(100, 30).expect("dimensions");
    let frame = DataFrame::new(
        FrameHeader {
            version: pohunek_worker_protocol::CURRENT_VERSION,
            stream_id: stream_id.clone(),
            worker_instance_id: worker_instance_id.clone(),
            kind: FrameKind::AttachReady { dimensions },
        },
        Vec::new(),
    )
    .expect("ready frame");
    write_frame(&mut worker, &frame)
        .await
        .expect("write ready frame");

    assert_eq!(
        read_attach_ready(&mut client, &stream_id, &worker_instance_id)
            .await
            .expect("read ready frame"),
        dimensions
    );
}

#[tokio::test]
async fn attach_ready_surfaces_the_worker_error() {
    let (mut client, mut worker) = UnixStream::pair().expect("worker stream pair");
    let stream_id = StreamId::new("a-error").expect("stream id");
    let worker_instance_id = WorkerInstanceId::new("runtime-error").expect("runtime id");
    let frame = DataFrame::new(
        FrameHeader {
            version: pohunek_worker_protocol::CURRENT_VERSION,
            stream_id: stream_id.clone(),
            worker_instance_id: worker_instance_id.clone(),
            kind: FrameKind::Error {
                error: pohunek_worker_protocol::ControlError {
                    code: ControlCode::InvalidState,
                    message: "runtime exited before attach completed".to_owned(),
                    retryable: false,
                },
            },
        },
        Vec::new(),
    )
    .expect("error frame");
    write_frame(&mut worker, &frame)
        .await
        .expect("write error frame");

    assert!(matches!(
        read_attach_ready(&mut client, &stream_id, &worker_instance_id).await,
        Err(WorkerError::Rejected {
            code: ControlCode::InvalidState,
            retryable: false,
            ..
        })
    ));
}

#[tokio::test(start_paused = true)]
async fn attach_ready_timeout_releases_dimension_order() {
    let (mut client, _worker) = UnixStream::pair().expect("worker stream pair");
    let stream_id = StreamId::new("a-timeout").expect("stream id");
    let worker_instance_id = WorkerInstanceId::new("runtime-timeout").expect("runtime id");
    let order = Arc::new(Mutex::new(()));
    let guard = Arc::clone(&order).lock_owned().await;

    let ready = tokio::spawn(async move {
        read_ordered_attach_ready(&mut client, &stream_id, &worker_instance_id, guard).await
    });
    tokio::task::yield_now().await;
    tokio::time::advance(ATTACH_READY_TIMEOUT).await;

    assert!(matches!(
        ready.await.expect("readiness task joins"),
        Err(WorkerError::AttachReadyTimeout {
            timeout: ATTACH_READY_TIMEOUT
        })
    ));
    assert!(
        order.try_lock().is_ok(),
        "a timeout must release the dimension-order gate"
    );
}

#[tokio::test]
async fn dimension_update_holds_order_until_metadata_commit_finishes() {
    let order = Arc::new(Mutex::new(()));
    let guard = Arc::clone(&order).lock_owned().await;
    let update = DimensionUpdate {
        dimensions: Dimensions::new(100, 30).expect("dimensions"),
        _order: guard,
    };

    assert!(
        order.try_lock().is_err(),
        "a later resize must wait while the registry owns the update"
    );
    drop(update);
    assert!(
        order.try_lock().is_ok(),
        "the ordering gate must reopen after metadata commit"
    );
}

#[test]
fn current_protocol_is_in_supported_range() {
    assert!(SUPPORTED_RANGE.contains(pohunek_worker_protocol::CURRENT_VERSION));
}

#[test]
fn replacement_lease_restarts_input_sequence_in_a_fresh_namespace() {
    let first = LeaseId::new("lease-a").expect("first lease");
    let replacement = LeaseId::new("lease-b").expect("replacement lease");

    assert_eq!(
        input_write_id(&first, 1).expect("first input").as_str(),
        "input-lease-a-1"
    );
    assert_eq!(
        input_write_id(&replacement, 1)
            .expect("replacement input")
            .as_str(),
        "input-lease-b-1"
    );
}
