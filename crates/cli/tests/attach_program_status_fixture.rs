//! Program-status scenarios of `pohunek attach` against a fixture daemon
//! (issue #2625).
//!
//! The fixture answers the attach's control requests and pushes the events
//! a scenario scripts to its subscribers, so the order of an inspect, a
//! subscribe and an event is a pure function of the requests the client has
//! sent: the subscribe-before-inspect contract, the stale-event filter, the
//! subagent child records and a reconnectable stream loss are driven without
//! any timing. The real attach client runs on a pseudo terminal and the
//! expected record bytes are built here from the protocol text.

#![cfg(unix)]

// Rust guideline compliant 2026-12-01

use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;

use base64::Engine as _;
use pohunek_test_support::env::TestEnv;
use pohunek_test_support::wait::poll_until;
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use protocol::{Request, Response, PROTOCOL_VERSION};
use serde_json::{json, Value};

/// Session the client attaches to.
const SESSION_ID: &str = "s-attach-program-status";
/// Stream id the fixture hands out for every attach.
const STREAM_ID: &str = "attach-program-status-stream";
/// Runtime id the fixture reports; it fits the worker identifier grammar.
const RUNTIME_ID: &str = "runtime-fixture-1";
/// Activity epoch of every cursor the fixture reports.
const EPOCH: &str = "fixture-epoch-1";
/// Text the fixture writes on every attach stream it opens.
const SCREEN_MARKER: &str = "fixture-screen";
/// Terminal rows of the client's pseudo terminal.
const TERMINAL_ROWS: u16 = 24;
/// Terminal columns of the client's pseudo terminal.
const TERMINAL_COLS: u16 = 80;
/// Mode of the directories the client expects to be owner-private.
const PRIVATE_DIR_MODE: u32 = 0o700;
/// Detach shortcut byte of the attach client.
const DETACH_BYTE: u8 = 0x1d;
/// `attach.conf` of every scenario: a long reconnect window, so a reconnect
/// scenario ends only through a decision.
const ATTACH_CONF: &str = "attach_reconnect_seconds = 600\n\
                           attach_reconnect_interval_seconds = 0.1\n\
                           attach_reconnect_max_attempts = 3\n";
/// The opener of a program-status report.
const REPORT_OPEN: &[u8] = b"\x1b]7501;";
/// The string terminator of a program-status report.
const REPORT_ST: &[u8] = b"\x1b\\";

/// What the fixture daemon knows and records.
#[derive(Default)]
struct State {
    /// Control methods served, in arrival order.
    methods: Vec<String>,
    /// Subscriber connections, in subscribe order.
    subscribers: Vec<UnixStream>,
    /// Raw attach streams still open, in attach order.
    streams: Vec<UnixStream>,
    /// Raw attach streams opened so far.
    opened_streams: usize,
    /// The session every `session.inspect` answers.
    session: Value,
    /// Events pushed to the registered subscribers right after the first
    /// `session.inspect` answered while a subscriber is registered.
    after_inspect: Vec<Value>,
    /// Events written to the next subscriber right after its ack.
    after_subscribe: Vec<Value>,
}

/// The fixture daemon, shared with its connection threads.
#[derive(Clone, Default)]
struct Fixture(Arc<Mutex<State>>);

impl Fixture {
    fn with<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        f(&mut self.0.lock().expect("fixture lock"))
    }

    fn count(&self, method: &str) -> usize {
        self.with(|state| state.methods.iter().filter(|m| *m == method).count())
    }

    /// Pushes `event` to every registered subscriber.
    fn publish(&self, event: &Value) {
        self.with(|state| publish_to(&state.subscribers, event));
    }

    /// Writes `bytes` as session output on the newest open attach stream.
    fn output(&self, bytes: &[u8]) {
        self.with(|state| {
            let mut stream = state.streams.last().expect("an open attach stream");
            stream.write_all(bytes).expect("write session output");
        });
    }
}

/// A `subscription_lagged` event: the daemon dropped session events for this
/// subscriber.
fn subscription_lagged() -> Value {
    json!({
        "v": PROTOCOL_VERSION.get(),
        "event": "subscription_lagged",
        "channel": "session",
        "skipped": 3,
    })
}

fn publish_to(subscribers: &[UnixStream], event: &Value) {
    let mut line = serde_json::to_vec(event).expect("serialize the event");
    line.push(b'\n');
    for mut subscriber in subscribers {
        // A closed subscriber belongs to an ended stream: skip it.
        let _closed = subscriber.write_all(&line);
    }
}

/// The session the fixture reports, with its activity cursor at `revision`.
fn session(activity: &str, revision: u64) -> Value {
    json!({
        "id": SESSION_ID,
        "name": "program-status-session",
        "agent": "shell",
        "agent_base": "shell",
        "capabilities": {"fork": false, "resume": true},
        "cwd": "/workspace/pohunek",
        "project_label": "pohunek",
        "pid": 42424,
        "state": "running",
        "state_source": "process",
        "activity": activity,
        "activity_source": "process",
        "activity_epoch": EPOCH,
        "activity_revision": revision.to_string(),
        "cols": TERMINAL_COLS,
        "rows": TERMINAL_ROWS,
        "created_at": "2026-12-01T00:00:00Z",
        "updated_at": "2026-12-01T00:01:00Z",
        "runtime": {
            "state": "live",
            "runtime_generation": "3",
            "worker_id": "worker-fixture-1",
            "worker_instance_id": RUNTIME_ID
        }
    })
}

/// A `session_updated` event with `activity`: like the daemon's, its session
/// carries no activity cursor (only `session.inspect` and `session.list` do).
fn session_updated(activity: &str) -> Value {
    session_updated_with_runtime(activity, "live")
}

/// A `session_updated` event whose runtime is in `runtime_state`.
fn session_updated_with_runtime(activity: &str, runtime_state: &str) -> Value {
    let mut published = session(activity, 0);
    published["runtime"]["state"] = json!(runtime_state);
    let fields = published.as_object_mut().expect("the session is an object");
    fields.remove("activity_epoch");
    fields.remove("activity_revision");
    json!({
        "v": PROTOCOL_VERSION.get(),
        "event": "session_updated",
        "session": published,
    })
}

/// An `agent_state` event of the fixture's runtime at `revision`.
fn agent_state(activity: &str, blocked_kind: Option<&str>, revision: u64) -> Value {
    let mut event = json!({
        "v": PROTOCOL_VERSION.get(),
        "event": "agent_state",
        "session_id": SESSION_ID,
        "activity": activity,
        "source": "process",
        "runtime": {"worker_instance_id": RUNTIME_ID, "runtime_generation": "3"},
        "activity_epoch": EPOCH,
        "revision": revision.to_string(),
    });
    if let Some(kind) = blocked_kind {
        event["blocked_kind"] = json!(kind);
    }
    event
}

/// A `subagent_state` event for one provider subagent.
fn subagent_state(id: &str, lifecycle: &str, agent_type: Option<&str>, revision: u64) -> Value {
    let mut subagent = json!({
        "id": id,
        "provider": "claude",
        "lifecycle": lifecycle,
        "revision": revision.to_string(),
        "started_at_ms": 1,
        "updated_at_ms": 2,
    });
    if lifecycle == "running" {
        subagent["activity"] = json!("working");
    }
    if let Some(agent_type) = agent_type {
        subagent["agent_type"] = json!(agent_type);
    }
    json!({
        "v": PROTOCOL_VERSION.get(),
        "event": "subagent_state",
        "session_id": SESSION_ID,
        "subagent": subagent,
    })
}

/// The exact root record bytes for `body` (`state=...` with its pairs).
fn root(body: &str) -> Vec<u8> {
    let mut out = REPORT_OPEN.to_vec();
    out.extend_from_slice(body.as_bytes());
    out.extend_from_slice(REPORT_ST);
    out
}

/// The root record of `state` with the identity pairs.
fn root_state(state: &str) -> Vec<u8> {
    root(&format!("state={state}:app=pohunek:runtime={RUNTIME_ID}"))
}

/// The root record of a blocked state with `kind`.
fn root_blocked(kind: &str) -> Vec<u8> {
    root(&format!(
        "state=blocked:kind={kind}:app=pohunek:runtime={RUNTIME_ID}"
    ))
}

/// The exact child record bytes of `record_id` for `body`.
fn child(record_id: &str, body: &str) -> Vec<u8> {
    root(&format!("id={record_id}:{body}"))
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Every whole program-status report of `transcript`, in order.
fn reports(transcript: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut rest = transcript;
    while let Some(start) = find(rest, REPORT_OPEN) {
        let Some(len) = find(&rest[start..], REPORT_ST) else {
            break;
        };
        let end = start + len + REPORT_ST.len();
        out.push(rest[start..end].to_vec());
        rest = &rest[end..];
    }
    out
}

/// Readable form of a report list for assertion messages.
fn shown(reports: &[Vec<u8>]) -> Vec<String> {
    reports
        .iter()
        .map(|report| String::from_utf8_lossy(report).escape_debug().to_string())
        .collect()
}

/// One attach client against the fixture, on its own pseudo terminal.
struct Client {
    seen: Arc<Mutex<Vec<u8>>>,
    reader: Option<thread::JoinHandle<()>>,
    writer: Box<dyn std::io::Write + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    _env: TestEnv,
}

impl Drop for Client {
    fn drop(&mut self) {
        let _killed = self.child.kill();
        let _reaped = self.child.wait();
    }
}

impl Client {
    fn snapshot(&self) -> Vec<u8> {
        self.seen.lock().expect("transcript lock").clone()
    }

    fn reports(&self) -> Vec<Vec<u8>> {
        reports(&self.snapshot())
    }

    /// Waits until the transcript holds `needle`.
    fn read_until(&self, what: &str, needle: &[u8]) {
        poll_until(what, || find(&self.snapshot(), needle).map(|_| ()));
    }

    /// Types the detach shortcut and returns the ended transcript.
    fn detach(mut self) -> Vec<u8> {
        self.writer
            .write_all(&[DETACH_BYTE])
            .expect("type the detach shortcut");
        self.writer.flush().expect("flush the detach shortcut");
        let status = poll_until("the client to exit", || {
            self.child.try_wait().expect("poll the attach client")
        });
        assert!(status.success(), "the client exits cleanly: {status:?}");
        if let Some(reader) = self.reader.take() {
            reader.join().expect("join the pty reader");
        }
        self.snapshot()
    }
}

/// Starts the fixture with `state` and a real `pohunek attach` against it.
fn start(state: State) -> (Fixture, Client) {
    let env = TestEnv::new().expect("create the hermetic test environment");
    let root_dir = env.root().to_path_buf();
    for directory in ["run/pohunek", "state/pohunek"] {
        fs::create_dir_all(root_dir.join(directory)).expect("create the test directory");
        fs::set_permissions(
            root_dir.join(directory),
            fs::Permissions::from_mode(PRIVATE_DIR_MODE),
        )
        .expect("make the directory owner-private");
    }
    let config_dir = env.config_home().join("pohunek");
    fs::create_dir_all(&config_dir).expect("create the config directory");
    fs::set_permissions(&config_dir, fs::Permissions::from_mode(PRIVATE_DIR_MODE))
        .expect("make the config directory owner-private");
    fs::write(config_dir.join("attach.conf"), ATTACH_CONF).expect("write attach.conf");

    let fixture = Fixture(Arc::new(Mutex::new(state)));
    serve(&root_dir.join("run/pohunek/daemon.sock"), &fixture);

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: TERMINAL_ROWS,
            cols: TERMINAL_COLS,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open a pty");
    let std_command = env.command(pohunek_test_support::bin_exe("pohunek"));
    let mut command = CommandBuilder::new(std_command.get_program());
    command.env_clear();
    for (name, value) in std_command.get_envs() {
        if let Some(value) = value {
            command.env(name, value);
        }
    }
    command.args(["attach", SESSION_ID]);
    command.cwd(env.cwd());
    let child = pair.slave.spawn_command(command).expect("start the attach");
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().expect("pty reader");
    let writer = pair.master.take_writer().expect("pty writer");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let reader = thread::spawn(move || {
        let mut chunk = [0_u8; 4096];
        // The read fails with EIO once the client has closed the terminal.
        while let Ok(read) = reader.read(&mut chunk) {
            if read == 0 {
                break;
            }
            sink.lock()
                .expect("transcript lock")
                .extend_from_slice(&chunk[..read]);
        }
    });
    let client = Client {
        seen,
        reader: Some(reader),
        writer,
        child,
        _env: env,
    };
    (fixture, client)
}

/// Binds the fixture socket and serves it on a thread; returns once bound.
fn serve(socket: &Path, fixture: &Fixture) {
    let listener = UnixListener::bind(socket).expect("bind the fixture daemon");
    let fixture = fixture.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let fixture = fixture.clone();
            thread::spawn(move || serve_connection(stream, &fixture));
        }
    });
}

fn write_line(mut stream: &UnixStream, value: &impl serde::Serialize) {
    let mut line = serde_json::to_vec(value).expect("serialize a fixture line");
    line.push(b'\n');
    // The client may close a connection at any time; the scenario's own
    // assertions report what it saw.
    let _closed = stream.write_all(&line);
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "the connection thread owns its stream"
)]
fn serve_connection(stream: UnixStream, fixture: &Fixture) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone the stream"));
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let Ok(first) = serde_json::from_str::<Value>(line.trim_end()) else {
            return;
        };
        if first.get("attach").and_then(Value::as_str) == Some(STREAM_ID) {
            let _closed = (&stream).write_all(SCREEN_MARKER.as_bytes());
            fixture.with(|state| {
                state.opened_streams += 1;
                state.streams.push(stream);
            });
            return;
        }
        let request: Request = serde_json::from_value(first).expect("parse a request");
        let method = request.method().to_owned();
        let result = match method.as_str() {
            protocol::method::DAEMON_HEALTH => json!({
                "status": "ok",
                "daemon_version": "fixture",
                "protocol_version": PROTOCOL_VERSION.get()
            }),
            protocol::method::SESSION_ATTACH => json!({ "stream_id": STREAM_ID }),
            protocol::method::SESSION_DETACH => json!({ "detached": true, "error": null }),
            protocol::method::SESSION_INSPECT => fixture.with(|state| state.session.clone()),
            protocol::method::SUBSCRIBE => json!({ "subscribed": true }),
            _ => json!({}),
        };
        let response =
            Response::ok(PROTOCOL_VERSION, request.id(), result).expect("valid fixture response");
        fixture.with(|state| {
            state.methods.push(method.clone());
            write_line(&stream, &response);
            match method.as_str() {
                protocol::method::SESSION_INSPECT if !state.subscribers.is_empty() => {
                    for event in std::mem::take(&mut state.after_inspect) {
                        publish_to(&state.subscribers, &event);
                    }
                }
                // The daemon ends the attach stream once it detached it.
                protocol::method::SESSION_DETACH => {
                    for attached in state.streams.drain(..) {
                        let _shut = attached.shutdown(std::net::Shutdown::Both);
                    }
                }
                protocol::method::SUBSCRIBE => {
                    let subscriber = stream.try_clone().expect("clone the subscriber");
                    for event in std::mem::take(&mut state.after_subscribe) {
                        write_line(&subscriber, &event);
                    }
                    state.subscribers.push(subscriber);
                }
                _ => {}
            }
        });
        if method == protocol::method::SUBSCRIBE {
            // The subscription lives until the client closes it.
            let _ended = reader.read_line(&mut String::new());
            return;
        }
    }
}

/// Waits until the client subscribed and inspected the session.
fn wait_seeded(fixture: &Fixture) {
    poll_until("the client to subscribe and inspect", || {
        (fixture.count(protocol::method::SUBSCRIBE) >= 1
            && fixture.count(protocol::method::SESSION_INSPECT) >= 1)
            .then_some(())
    });
}

/// A transition the daemon publishes right after the status inspect reaches
/// the client: it subscribes before it inspects, so the event is never lost
/// and the terminal never keeps showing the inspected state.
#[test]
fn a_transition_right_after_the_status_inspect_reaches_the_terminal() {
    let (fixture, client) = start(State {
        session: session("working", 1),
        after_inspect: vec![agent_state("blocked", None, 2)],
        ..State::default()
    });
    wait_seeded(&fixture);
    client.read_until("the working record", &root_state("working"));

    // A later transition the client receives in either order: everything
    // before it has been read once its record arrives.
    fixture.publish(&agent_state("blocked", Some("question"), 3));
    client.read_until("the blocked question record", &root_blocked("question"));
    let got = client.reports();
    assert!(
        got.iter().any(|report| *report == root_state("blocked")),
        "the transition after the inspect reached the terminal: {:?}",
        shown(&got)
    );
    let ended = client.detach();
    assert_eq!(
        reports(&ended).last(),
        Some(&root("state=clear")),
        "{:?}",
        shown(&reports(&ended))
    );
}

/// An `agent_state` event the subscription buffered before the inspect
/// answered is older than the inspected state and changes nothing.
#[test]
fn a_buffered_event_older_than_the_inspect_changes_nothing() {
    let (fixture, client) = start(State {
        session: session("working", 2),
        after_subscribe: vec![agent_state("idle", None, 1)],
        ..State::default()
    });
    wait_seeded(&fixture);
    client.read_until("the working record", &root_state("working"));
    fixture.publish(&agent_state("blocked", Some("question"), 3));
    client.read_until("the blocked question record", &root_blocked("question"));
    assert_eq!(
        shown(&client.reports()),
        shown(&[root_state("working"), root_blocked("question")]),
        "the stale idle event wrote no record"
    );
    client.detach();
}

/// A `session_updated` event the subscription buffered before the inspect
/// carries an older activity and, like every session event, no cursor to
/// order it by: the record keeps the inspected state, which only an ordered
/// `agent_state` moves.
#[test]
fn a_buffered_session_update_older_than_the_inspect_keeps_the_record() {
    let (fixture, client) = start(State {
        session: session("blocked", 2),
        after_subscribe: vec![session_updated("working"), agent_state("blocked", None, 2)],
        ..State::default()
    });
    wait_seeded(&fixture);
    client.read_until("the blocked record", &root_state("blocked"));
    fixture.publish(&agent_state("blocked", Some("question"), 3));
    client.read_until("the blocked question record", &root_blocked("question"));
    assert_eq!(
        shown(&client.reports()),
        shown(&[root_state("blocked"), root_blocked("question")]),
        "the older session update wrote no record"
    );
    client.detach();
}

/// A runtime that is not live reports its activity through a session event
/// alone (no `agent_state` follows), so that activity reaches the record.
#[test]
fn a_reconnecting_runtime_reports_its_activity_through_the_session_event() {
    let (fixture, client) = start(State {
        session: session("working", 1),
        ..State::default()
    });
    wait_seeded(&fixture);
    client.read_until("the working record", &root_state("working"));
    fixture.publish(&session_updated_with_runtime("blocked", "reconnecting"));
    client.read_until("the blocked record", &root_state("blocked"));
    assert_eq!(
        shown(&client.reports()),
        shown(&[root_state("working"), root_state("blocked")])
    );
    client.detach();
}

/// Provider subagents become child records below the root: ids the protocol
/// refuses are sanitised (refused bytes to `-`, truncated to 32 bytes), an
/// id with no acceptable byte is never reported, the provider type is the
/// base64 `title`, and a cancelled subagent's record is cleared.
#[test]
fn subagents_become_sanitised_child_records() {
    let (fixture, client) = start(State {
        session: session("working", 1),
        ..State::default()
    });
    wait_seeded(&fixture);
    client.read_until("the working record", &root_state("working"));

    let long_id = "a".repeat(40);
    for event in [
        subagent_state("task:1;x", "running", Some("explorer"), 1),
        subagent_state(&long_id, "completed", None, 1),
        subagent_state(";;;:::", "running", None, 1),
        subagent_state("task:1;x", "cancelled", Some("explorer"), 2),
    ] {
        fixture.publish(&event);
    }
    // A root transition after the subagent events: once its record arrives,
    // every earlier event has been read.
    fixture.publish(&agent_state("blocked", Some("question"), 2));
    client.read_until("the blocked question record", &root_blocked("question"));

    let title = base64::engine::general_purpose::STANDARD.encode("explorer");
    // Without an agent type the provider names the child.
    let provider = base64::engine::general_purpose::STANDARD.encode("claude");
    let truncated = format!("sub/{}", "a".repeat(32));
    let expected = [
        root_state("working"),
        child(
            "sub/task-1-x",
            &format!("state=working:app=pohunek:runtime={RUNTIME_ID}:title={title}"),
        ),
        child(
            &truncated,
            &format!("state=done:app=pohunek:runtime={RUNTIME_ID}:title={provider}"),
        ),
        child("sub/task-1-x", "state=clear"),
        root_blocked("question"),
    ];
    assert_eq!(shown(&client.reports()), shown(&expected));
    client.detach();
}

/// A stream loss the client can recover from writes no `error` record; after
/// the reattach the records follow the session again, and the restated
/// state of the new stream writes nothing.
#[test]
fn a_reconnectable_stream_loss_writes_no_error_record() {
    let (fixture, client) = start(State {
        session: session("working", 1),
        ..State::default()
    });
    wait_seeded(&fixture);
    client.read_until("the working record", &root_state("working"));
    poll_until("the first attach stream", || {
        fixture.with(|state| (!state.streams.is_empty()).then_some(()))
    });

    // The daemon drops the stream while the session keeps running.
    fixture.with(|state| {
        let _shut = state.streams[0].shutdown(std::net::Shutdown::Both);
    });
    poll_until("the client to reattach and subscribe again", || {
        fixture
            .with(|state| state.opened_streams >= 2)
            .then_some(())
            .filter(|()| fixture.count(protocol::method::SUBSCRIBE) >= 2)
    });
    fixture.publish(&agent_state("blocked", Some("question"), 2));
    client.read_until("the blocked question record", &root_blocked("question"));

    // Every record up to the post-reattach transition: the loss wrote no
    // `error`, and the new stream's restated `working` wrote nothing. The
    // client is ended by its guard; the detach path is covered elsewhere.
    assert_eq!(
        shown(&client.reports()),
        shown(&[root_state("working"), root_blocked("question")]),
        "no error record and no restated record across the reattach"
    );
}

/// The daemon dropped events for this subscriber while the session turned
/// blocked: the client re-inspects on `subscription_lagged` and the record
/// follows the inspected state.
#[test]
fn a_lagged_subscription_re_inspects_the_session() {
    let (fixture, client) = start(State {
        session: session("working", 1),
        ..State::default()
    });
    wait_seeded(&fixture);
    client.read_until("the working record", &root_state("working"));

    // The transition happened, but its event was among the dropped ones.
    fixture.with(|state| state.session = session("blocked", 2));
    fixture.publish(&subscription_lagged());
    client.read_until("the blocked record", &root_state("blocked"));
    assert_eq!(
        shown(&client.reports()),
        shown(&[root_state("working"), root_state("blocked")])
    );
    client.detach();
}

/// A CSI sequence the session output leaves open while the state goes
/// `working -> blocked -> working`: the records wait, the newest pending body
/// equals the one already written, and nothing is written when the sequence
/// closes.
#[test]
fn a_held_record_back_at_the_written_state_is_not_written_again() {
    let (fixture, client) = start(State {
        session: session("working", 1),
        ..State::default()
    });
    wait_seeded(&fixture);
    client.read_until("the working record", &root_state("working"));

    let open = b"\x1b[1;2;3;4;5;";
    fixture.output(open);
    client.read_until("the open sequence to reach the client", open);
    fixture.publish(&agent_state("blocked", None, 2));
    fixture.publish(&agent_state("working", None, 3));
    // The client reads its subscription in order: once it re-inspects on the
    // lag event, both transitions before it have been handled.
    let inspects = fixture.count(protocol::method::SESSION_INSPECT);
    fixture.with(|state| state.session = session("working", 3));
    fixture.publish(&subscription_lagged());
    poll_until("the client to handle the transitions", || {
        (fixture.count(protocol::method::SESSION_INSPECT) > inspects).then_some(())
    });

    fixture.output(b"m sequence-closed");
    client.read_until("the closed sequence", b"sequence-closed");
    assert_eq!(
        shown(&client.reports()),
        shown(&[root_state("working")]),
        "no record repeats the written one"
    );
    client.detach();
}
