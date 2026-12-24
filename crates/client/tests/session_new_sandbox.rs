//! `Client::session_new` with `sandbox` against a fixture daemon.
//!
//! An older daemon drops the field and starts the agent on the host, so the
//! client sends it only to a daemon that advertises
//! `session_new_sandbox_supported`.

// Rust guideline compliant 2026-12-22

#![cfg(unix)]

use std::sync::{Arc, Mutex};

use pohunek_client::protocol::{self, Request, Response, SessionNewParams, PROTOCOL_VERSION};
use pohunek_client::{Client, ClientError, ClientOptions, OriginSource};
use pohunek_test_support::env::TestEnv;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

/// Method and params of every request the fixture daemon served.
type Served = Arc<Mutex<Vec<(String, Value)>>>;

fn spawn_daemon(env: &TestEnv, supported: bool) -> (std::path::PathBuf, Served) {
    let socket = env
        .socket_path("daemon.sock")
        .expect("socket path fits the sun_path limit");
    let listener = UnixListener::bind(&socket).expect("bind fixture daemon");
    let served: Served = Arc::default();
    let record = Arc::clone(&served);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _address)) = listener.accept().await else {
                return;
            };
            let record = Arc::clone(&record);
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let request: Request = serde_json::from_str(&line).expect("parse a request");
                    record
                        .lock()
                        .expect("served requests")
                        .push((request.method().to_owned(), request.params().clone()));
                    let result = match request.method() {
                        protocol::method::DAEMON_HEALTH => json!({
                            "status": "ok",
                            "daemon_version": "fixture",
                            "protocol_version": PROTOCOL_VERSION.get()
                        }),
                        protocol::method::HOST_INSPECT => json!({
                            "daemon_version": "fixture",
                            "protocol_version": PROTOCOL_VERSION.get(),
                            "supported_agents": ["shell"],
                            "runtimes": [],
                            "git_available": true,
                                    "worktree_supported": true,
                                    "terminal_read_supported": true,
                                    "output_read_supported": true,
                                    "session_wait_supported": true,
                            "session_new_sandbox_supported": supported
                        }),
                        protocol::method::SESSION_NEW => json!({
                            "id": "s-sandbox-1",
                            "agent": "shell",
                            "agent_base": "shell",
                            "capabilities": {"fork": false, "resume": false},
                            "cwd": "/project/root",
                            "pid": 42424,
                            "state": "running",
                            "state_source": "process",
                            "cols": 80,
                            "rows": 24,
                            "created_at": "2026-12-22T00:00:00Z",
                            "updated_at": "2026-12-22T00:00:01Z"
                        }),
                        other => panic!("the client sent an unexpected request: {other}"),
                    };
                    let response = Response::ok(PROTOCOL_VERSION, request.id(), result)
                        .expect("valid fixture response");
                    let mut encoded = serde_json::to_vec(&response).expect("serialize response");
                    encoded.push(b'\n');
                    if write.write_all(&encoded).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (socket, served)
}

async fn create(supported: bool) -> (Result<(), ClientError>, Vec<(String, Value)>) {
    let env = TestEnv::new().expect("create the hermetic test environment");
    let (socket, served) = spawn_daemon(&env, supported);
    let mut client = Client::connect_local_with_options(
        &socket,
        ClientOptions::default().with_origin_source(OriginSource::Omitted),
    )
    .await
    .expect("connect fixture daemon");
    client.handshake().await.expect("negotiate protocol");
    let mut params: SessionNewParams =
        serde_json::from_value(json!({"agent": "shell", "cols": 80, "rows": 24}))
            .expect("valid creation parameters");
    params.sandbox = true;
    let created = client.session_new(params).await.map(drop);
    let served = served.lock().expect("served requests").clone();
    (created, served)
}

#[tokio::test]
async fn a_daemon_that_cannot_sandbox_never_receives_the_request() {
    let (created, served) = create(false).await;

    let Err(ClientError::Protocol(refusal)) = created else {
        panic!("expected a protocol refusal, got {created:?}");
    };
    assert_eq!(refusal.code, "session_new_sandbox_unsupported");
    assert!(
        served
            .iter()
            .all(|(method, _)| method != protocol::method::SESSION_NEW),
        "{served:?}"
    );
}

#[tokio::test]
async fn a_daemon_that_can_sandbox_receives_the_switch() {
    let (created, served) = create(true).await;

    created.expect("a daemon with the flag answers");
    let sent = served
        .iter()
        .find(|(method, _)| method == protocol::method::SESSION_NEW)
        .expect("session.new reached the daemon");
    assert_eq!(sent.1["sandbox"], json!(true));
}
