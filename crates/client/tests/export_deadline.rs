//! How long `session.diff` and `sandbox.take` wait: both may wait for an export
//! of a sandbox, a diff only where its session has one, and a deadline the
//! caller chose holds for both. Virtual time makes the deadline the only thing
//! that moves.

// Rust guideline compliant 2026-12-23

#![cfg(unix)]

use std::time::Duration;

use pohunek_client::protocol::{
    self, ProtocolError, Request, Response, SandboxTakeParams, SessionDiffParams, SessionId,
    PROTOCOL_VERSION,
};
use pohunek_client::{
    Client, ClientError, ClientOptions, OriginSource, DEFAULT_REQUEST_TIMEOUT,
    SANDBOX_TAKE_REQUEST_BUDGET_MS,
};
use pohunek_test_support::env::TestEnv;
use pohunek_test_support::time::{AutoAdvanceInhibitor, TIMER_TICK};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::mpsc;

/// A deadline a caller chooses, shorter than the default one.
// timing-allowed: #2626 the chosen deadline is the policy under test on the paused clock
const CHOSEN: Duration = Duration::from_millis(3_000);

/// What the transport of a dedicated connection adds to a budget at most.
// timing-allowed: #2626 the response budget is the policy under test on the paused clock
const HEADROOM: Duration = Duration::from_mins(1);

fn session(sandboxed: bool) -> Value {
    let mut session = json!({
        "id": "s-1",
        "agent": "shell",
        "agent_base": "shell",
        "capabilities": {"fork": false, "resume": false},
        "cwd": "/project",
        "pid": 42424,
        "state": "running",
        "state_source": "process",
        "cols": 80,
        "rows": 24,
        "created_at": "2026-12-22T00:00:00Z",
        "updated_at": "2026-12-22T00:00:01Z"
    });
    if sandboxed {
        session["sandbox"] = json!({
            "provider": "firecracker",
            "kind": "vm",
            "network": "public",
            "attestation": "channel",
            "image": "image",
            "base_commit": "base",
            "branch": "sandbox/one"
        });
    }
    session
}

/// A daemon that says what the session is and never answers a diff or a take;
/// each of those is announced on the returned channel.
fn silent_daemon(env: &TestEnv, sandboxed: bool) -> (std::path::PathBuf, mpsc::Receiver<String>) {
    let socket = env
        .socket_path("daemon.sock")
        .expect("socket path fits the sun_path limit");
    let listener = UnixListener::bind(&socket).expect("bind fixture daemon");
    let (asked, received) = mpsc::channel(4);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _address)) = listener.accept().await else {
                return;
            };
            let asked = asked.clone();
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let request: Request = serde_json::from_str(&line).expect("parse a request");
                    let result = match request.method() {
                        protocol::method::DAEMON_HEALTH => json!({
                            "status": "ok",
                            "daemon_version": "fixture",
                            "protocol_version": PROTOCOL_VERSION.get()
                        }),
                        protocol::method::SESSION_INSPECT => session(sandboxed),
                        other => {
                            let _ = asked.send(other.to_owned()).await;
                            continue;
                        }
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
    (socket, received)
}

#[derive(Clone, Copy, Debug)]
enum Call {
    Diff,
    Take,
}

/// Makes `call` and lets the clock run: it is still waiting just before
/// `waits` and has given up within the headroom after it.
async fn gives_up_after(call: Call, sandboxed: bool, chosen: Option<Duration>, waits: Duration) {
    let env = TestEnv::new().expect("create the hermetic test environment");
    let (socket, mut asked) = silent_daemon(&env, sandboxed);
    let mut options = ClientOptions::default().with_origin_source(OriginSource::Omitted);
    if let Some(chosen) = chosen {
        options = options.with_request_timeout(chosen);
    }
    let mut client = Client::connect_local_with_options(&socket, options)
        .await
        .expect("connect fixture daemon");
    client.handshake().await.expect("negotiate protocol");

    let request = tokio::spawn(async move {
        let session_id = SessionId("s-1".to_owned());
        match call {
            Call::Diff => {
                let params: SessionDiffParams =
                    serde_json::from_value(json!({"session_id": session_id})).expect("params");
                client
                    .call::<protocol::method::SessionDiff>(params)
                    .await
                    .map(drop)
            }
            Call::Take => {
                let params: SandboxTakeParams =
                    serde_json::from_value(json!({"session_id": session_id})).expect("params");
                client
                    .call::<protocol::method::SandboxTake>(params)
                    .await
                    .map(drop)
            }
        }
    });
    asked.recv().await.expect("the request reaches the daemon");

    tokio::time::advance(waits.checked_sub(TIMER_TICK).expect("a budget")).await;
    tokio::task::yield_now().await;
    assert!(
        !request.is_finished(),
        "{call:?} sandboxed={sandboxed}: gave up before {waits:?}"
    );
    tokio::time::advance(HEADROOM).await;
    let error = request
        .await
        .expect("the request task ends")
        .expect_err("the daemon never answers");
    assert!(
        matches!(error, ClientError::RequestTimeout { timeout, .. }
            if timeout >= waits && timeout < waits + HEADROOM),
        "{call:?} sandboxed={sandboxed}: {error:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn only_what_waits_for_an_export_gets_the_long_deadline() {
    let _inhibitor = AutoAdvanceInhibitor::new();
    let budget = Duration::from_millis(u64::from(SANDBOX_TAKE_REQUEST_BUDGET_MS));
    gives_up_after(Call::Diff, false, None, DEFAULT_REQUEST_TIMEOUT).await;
    gives_up_after(Call::Diff, true, None, budget).await;
    gives_up_after(Call::Take, true, None, budget).await;
    gives_up_after(Call::Diff, true, Some(CHOSEN), CHOSEN).await;
    gives_up_after(Call::Take, true, Some(CHOSEN), CHOSEN).await;
}

/// A daemon on a remote host that answers the question about the session with
/// an error does not take the diff with it.
#[tokio::test]
async fn a_diff_goes_on_when_a_remote_daemon_refuses_to_describe_the_session() {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind the fixture daemon");
    let address = listener.local_addr().expect("fixture address");
    tokio::spawn(async move {
        loop {
            let Ok((stream, _address)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let request: Request = serde_json::from_str(&line).expect("parse a request");
                    let response = match request.method() {
                        protocol::method::SESSION_INSPECT => Response::err(
                            PROTOCOL_VERSION,
                            request.id(),
                            ProtocolError::bad_request("this daemon does not say"),
                        ),
                        protocol::method::SESSION_DIFF => Response::ok(
                            PROTOCOL_VERSION,
                            request.id(),
                            json!({"diff": "changed", "base": "base", "truncated": false}),
                        ),
                        _ => Response::ok(
                            PROTOCOL_VERSION,
                            request.id(),
                            json!({
                                "status": "ok",
                                "daemon_version": "fixture",
                                "protocol_version": PROTOCOL_VERSION.get()
                            }),
                        ),
                    }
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
    let options = ClientOptions::default().with_origin_source(OriginSource::Omitted);
    let mut client = Client::connect_trusted_tcp_addr_with_options("peer", address, options)
        .await
        .expect("connect fixture daemon");
    let params: SessionDiffParams =
        serde_json::from_value(json!({"session_id": "s-1"})).expect("params");

    let diff = client
        .call::<protocol::method::SessionDiff>(params)
        .await
        .expect("the diff is asked for all the same");

    assert_eq!(diff.diff, "changed");
}
