//! The worker's hook socket: what it admits and how its path is claimed.

use std::path::Path;

use pohunek_session_worker::{Server, ServerArgs, WorkerConfig};
use pohunek_worker_protocol::{
    ControlMessage, ControlRequest, DaemonId, RequestId, RequestKind, CURRENT_VERSION,
    MAX_CONTROL_LINE_BYTES,
};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use super::{
    hook_trace_path, start_worker, DaemonStub, HELD_SESSION_SCRIPT, SESSION_ID, WORKER_ID,
};

/// Writes `bytes` to `socket` and returns what the worker answered before it
/// closed the connection.
async fn answer_to(socket: &Path, bytes: &[u8]) -> Vec<u8> {
    let mut stream = UnixStream::connect(socket).await.expect("connect");
    // The worker may refuse and close while the bytes are still written.
    let _ = stream.write_all(bytes).await;
    let _ = stream.shutdown().await;
    let mut answer = Vec::new();
    match stream.read_to_end(&mut answer).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
        Err(error) => panic!("read the worker's answer: {error}"),
    }
    answer
}

fn line(value: &Value) -> Vec<u8> {
    let mut encoded = serde_json::to_vec(value).expect("encode");
    encoded.push(b'\n');
    encoded
}

#[tokio::test(flavor = "multi_thread")]
async fn the_hook_socket_takes_hook_reports_and_nothing_else() {
    let root = crate::test_support::scoped_dir("ph-hook-socket-");
    let announced = root.join("announced");
    let script = format!(
        "printf '%s' \"$POHUNEK_WORKER_SOCKET_PATH\" > {0}.part && mv {0}.part {0}; {HELD_SESSION_SCRIPT}",
        announced.display()
    );
    let (worker, task, control) =
        start_worker(&root, &script, protocol::PROTOCOL_VERSION.get()).await;
    let hook = pohunek_platform::paths::worker_hook_socket(&control);
    let announced = pohunek_test_support::wait::wait_until("the child's socket path", || async {
        std::fs::read_to_string(&announced).ok()
    })
    .await;
    assert_eq!(
        Path::new(&announced),
        hook,
        "the child's hooks are pointed at the hook socket"
    );

    let negotiate = serde_json::to_value(ControlMessage::Request(ControlRequest {
        request_id: RequestId::new("hook-negotiate").expect("request id"),
        kind: RequestKind::Negotiate {
            daemon_instance_id: DaemonId::new("daemon-intruder").expect("daemon id"),
            minimum_version: CURRENT_VERSION,
            maximum_version: CURRENT_VERSION,
        },
    }))
    .expect("encode negotiate");
    let mut oversized = vec![b'{'; MAX_CONTROL_LINE_BYTES + 1];
    oversized.push(b'\n');
    for (case, bytes) in [
        ("a control request", line(&negotiate)),
        ("a data stream", vec![0, 0, 0, 1]),
        ("malformed JSON", b"{not json\n".to_vec()),
        ("an oversized line", oversized),
        ("nothing", Vec::new()),
    ] {
        assert_eq!(answer_to(&hook, &bytes).await, b"", "{case} gets no answer");
    }

    let report = json!({
        "type": "identity_release",
        "runtime_id": "another-runtime",
        "provider": "claude",
        "pid": std::process::id(),
        "start_identity": 1,
        "sequence": 1,
    });
    let refusal: Value = serde_json::from_slice(&answer_to(&hook, &line(&report)).await)
        .expect("a hook report is answered");
    assert_eq!(refusal["ok"], json!(false), "admission applies: {refusal}");
    assert_eq!(
        answer_to(&control, &line(&report)).await,
        b"",
        "the control socket takes no hook report"
    );
    worker.inspect().await.expect("the worker keeps serving");

    drop(worker);
    task.abort();
    assert!(task.await.expect_err("aborted worker").is_cancelled());
    assert!(!control.exists(), "the control socket is removed");
    assert!(!hook.exists(), "the hook socket is removed");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_replaces_a_dead_hook_socket_and_refuses_a_live_one() {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};

    let root = crate::test_support::scoped_dir("ph-hook-stale-");
    let control = root.join("socket/worker.sock");
    let hook = pohunek_platform::paths::worker_hook_socket(&control);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(hook.parent().expect("hook directory"))
        .expect("create the socket directories");
    let holder = std::os::unix::net::UnixListener::bind(&hook).expect("hold the hook socket");
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o600))
        .expect("private hook socket");
    let args = ServerArgs {
        session_id: SESSION_ID.to_owned(),
        worker_id: WORKER_ID.to_owned(),
        generation: "abcd2345".to_owned(),
        socket_path: control.clone(),
        journal_path: root.join("journal/worker.json"),
        daemon_socket_path: root.join("daemon.sock"),
        hook_trace_path: hook_trace_path(&root),
        config: WorkerConfig::new(),
    };

    Server::bind(args.clone())
        .await
        .expect_err("a live listener keeps its path");
    assert!(!control.exists(), "a failed start publishes no socket");

    drop(holder);
    let server = Server::bind(args).await.expect("a dead socket is replaced");
    assert_eq!(server.hook_socket_path(), hook);
}

#[tokio::test(flavor = "multi_thread")]
async fn worker_rejects_a_notification_claim_from_outside_the_session() {
    let root = crate::test_support::scoped_dir("ph-notify-spoof-");
    let notifications = crate::test_support::scoped_dir("ph-notify-spoof-data-");
    let daemon = DaemonStub::spawn(&root, &notifications);
    let (worker, task, socket) =
        start_worker(&root, "sleep 30", protocol::PROTOCOL_VERSION.get()).await;
    let instance = worker
        .worker_instance_id()
        .await
        .expect("worker instance")
        .to_string();

    let claim = json!({
        "type": "notification_create",
        "runtime_id": instance,
        "provider": "claude",
        "pid": std::process::id(),
        "start_identity": 1,
        "sequence": 1,
        "params": {"title": "spoofed"},
    });
    let mut stream = UnixStream::connect(pohunek_platform::paths::worker_hook_socket(&socket))
        .await
        .expect("connect worker");
    stream
        .write_all(format!("{claim}\n").as_bytes())
        .await
        .expect("send claim");
    let mut reply = String::new();
    BufReader::new(stream)
        .read_line(&mut reply)
        .await
        .expect("worker reply");
    let reply: Value = serde_json::from_str(&reply).expect("reply is JSON");

    assert_eq!(reply["ok"], json!(false));
    assert!(daemon.request_lines().is_empty(), "nothing is forwarded");
    drop(worker);
    task.abort();
}
