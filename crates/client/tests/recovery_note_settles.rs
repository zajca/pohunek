//! The crash-recovery note as [`Client::recover_sessions`] orders it (`#424`
//! row N12).
//!
//! Recovery runs one member at a time, and after a member recovers the loop
//! waits until that member's note left `pending` before it starts the next
//! one. The fixture daemon records every request it serves, so the scenarios
//! below pin the ordering — a note typed by two relaunches at once would show
//! as a second `session.resume` before the first listing settled — and the
//! caller's per-call opt-out, which settles the note before it is written and
//! therefore costs no listing at all.

// Rust guideline compliant 2026-12-11

#![cfg(unix)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use pohunek_client::protocol::{
    self, Request, Response, SessionId, SessionResumeParams, PROTOCOL_VERSION,
};
use pohunek_client::{Client, ClientOptions, OriginSource};
use pohunek_test_support::env::TestEnv;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

/// One request the fixture daemon served, in arrival order.
#[derive(Debug, Clone)]
struct Served {
    /// The method the request named.
    method: String,
    /// The session the request targeted: the resumed id of a `session.resume`,
    /// the filtered id of a `session.list`.
    target: String,
    /// The parameters the client sent.
    params: Value,
}

/// Requests the fixture daemon served, in arrival order.
type ServedLog = Arc<Mutex<Vec<Served>>>;

/// How many times the fixture daemon listed each session, so its note can read
/// `pending` once and settle after the next read.
type ListReads = Arc<Mutex<HashMap<String, usize>>>;

/// Options that send no request origin, so a test result never depends on the
/// `POHUNEK_*` variables of the developer's own session.
fn no_origin_options() -> ClientOptions {
    ClientOptions::default().with_origin_source(OriginSource::Omitted)
}

/// The summary of `id` as a daemon answers it, carrying `note` as its
/// crash-recovery note state.
fn session_info(id: &str, note: &str) -> Value {
    json!({
        "id": id,
        "agent": "work",
        "agent_base": "claude",
        "capabilities": {"fork": false, "resume": true},
        "cwd": "/project/root",
        "pid": 42424,
        "state": "running",
        "state_source": "process",
        "cols": 80,
        "rows": 24,
        "created_at": "2026-11-01T00:00:00Z",
        "updated_at": "2026-11-01T00:00:01Z",
        "recovery_note": note,
    })
}

/// The state a resume answers with, and the state the listing after it reads.
#[derive(Debug, Clone, Copy)]
struct NoteStates {
    /// The state of the resumed session the `session.resume` result carries.
    resumed: &'static str,
    /// The state the first listing of that session carries.
    first_list: &'static str,
}

/// The session a `session.resume` request names.
fn resumed_id(params: &Value) -> String {
    serde_json::from_value::<SessionResumeParams>(params.clone())
        .expect("valid resume parameters")
        .session_id()
        .0
        .clone()
}

/// The session a `session.list` request filters on.
fn listed_id(params: &Value) -> String {
    params
        .get("filters")
        .and_then(Value::as_array)
        .and_then(|filters| filters.first())
        .and_then(|filter| filter.get("value"))
        .and_then(Value::as_str)
        .expect("the listing filters on one session id")
        .to_owned()
}

/// How a served request is reported by [`ServedLog`].
fn served_from(method: &str, params: &Value) -> Served {
    let target = if method == protocol::method::SESSION_RESUME {
        resumed_id(params)
    } else {
        listed_id(params)
    };
    Served {
        method: method.to_owned(),
        target,
        params: params.clone(),
    }
}

/// Starts a fixture daemon on a fresh socket that resumes every session with
/// `states.resumed` and lists it with `states.first_list` before it settles to
/// `prefilled`.
fn spawn_daemon(env: &TestEnv, states: NoteStates) -> (PathBuf, ServedLog) {
    let socket = env
        .socket_path("daemon.sock")
        .expect("socket path fits the sun_path limit");
    let listener = UnixListener::bind(&socket).expect("bind fixture daemon");
    let served: ServedLog = Arc::default();
    let reads: ListReads = Arc::default();
    let record = Arc::clone(&served);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _address)) = listener.accept().await else {
                return;
            };
            let record = Arc::clone(&record);
            let reads = Arc::clone(&reads);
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
                        protocol::method::SESSION_RESUME => {
                            let id = resumed_id(request.params());
                            json!({"session": session_info(&id, states.resumed)})
                        }
                        protocol::method::SESSION_LIST => {
                            let id = listed_id(request.params());
                            let mut reads = reads.lock().expect("listed sessions");
                            let seen = reads.entry(id.clone()).or_insert(0);
                            let note = if *seen == 0 {
                                states.first_list
                            } else {
                                "prefilled"
                            };
                            *seen += 1;
                            json!([session_info(&id, note)])
                        }
                        other => panic!("the client sent an unexpected request: {other}"),
                    };
                    if request.method() != protocol::method::DAEMON_HEALTH {
                        record
                            .lock()
                            .expect("served requests")
                            .push(served_from(request.method(), request.params()));
                    }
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

async fn connect(socket: &Path) -> Client {
    let mut client = Client::connect_local_with_options(socket, no_origin_options())
        .await
        .expect("connect fixture daemon");
    client.handshake().await.expect("negotiate protocol");
    client
}

fn ids(names: &[&str]) -> Vec<SessionId> {
    names
        .iter()
        .map(|name| SessionId((*name).to_owned()))
        .collect()
}

/// The position of the first `method` request that targeted `target`.
fn position(served: &[Served], method: &str, target: &str) -> Option<usize> {
    served
        .iter()
        .position(|entry| entry.method == method && entry.target == target)
}

#[tokio::test]
async fn the_next_resume_waits_until_the_previous_note_settles() {
    let env = TestEnv::new().expect("create the hermetic test environment");
    let (socket, served) = spawn_daemon(
        &env,
        NoteStates {
            resumed: "pending",
            first_list: "pending",
        },
    );
    let mut client = connect(&socket).await;

    let recovered = client
        .recover_sessions(&ids(&["s-a", "s-b"]), false, None, |_member| {})
        .await;

    assert!(
        recovered
            .iter()
            .all(|member| member.outcome.as_str() == "recovered"),
        "both members recovered: {recovered:?}",
    );
    let served = served.lock().expect("served requests").clone();
    let first_resume = position(&served, protocol::method::SESSION_RESUME, "s-a")
        .expect("the first member was resumed");
    let first_settled = position(&served, protocol::method::SESSION_LIST, "s-a")
        .expect("the loop listed the session to read its note");
    let second_resume = position(&served, protocol::method::SESSION_RESUME, "s-b")
        .expect("the second member was resumed");
    assert!(
        first_resume < first_settled && first_settled < second_resume,
        "the second resume starts only after the first note left `pending`: {served:?}",
    );
}

#[tokio::test]
async fn a_caller_opt_out_is_sent_and_a_settled_note_costs_no_read() {
    let env = TestEnv::new().expect("create the hermetic test environment");
    let (socket, served) = spawn_daemon(
        &env,
        NoteStates {
            resumed: "disabled",
            first_list: "disabled",
        },
    );
    let mut client = connect(&socket).await;

    let recovered = client
        .recover_sessions(&ids(&["s-a"]), false, Some(false), |_member| {})
        .await;

    assert_eq!(recovered[0].outcome.as_str(), "recovered");
    let served = served.lock().expect("served requests");
    let resume = served
        .iter()
        .find(|entry| entry.method == protocol::method::SESSION_RESUME)
        .expect("the member was resumed");
    assert_eq!(
        resume.params["recovery_note"],
        json!(false),
        "the caller's opt-out reaches the daemon: {}",
        resume.params
    );
    assert!(
        !served
            .iter()
            .any(|entry| entry.method == protocol::method::SESSION_LIST),
        "a note that never turned pending costs no listing: {served:?}",
    );
}
