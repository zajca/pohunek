//! Binary-level scenarios for the attach reconnect loop of `pohunek attach`.
//!
//! The built CLI runs on a PTY against a scripted fixture daemon. Each scenario
//! scripts one raw attach stream per attach (framed or raw, with the frames it
//! writes), records every `session.attach` request the client sends, and
//! asserts only what is observable at that boundary: the attach request the
//! next stream presents (resume point, ownership), the bytes the terminal
//! receives, and the requests the client does or does not send.
//!
//! - a framed `Exit` settles a running menu Kill like an end of stream
//!   (review finding 6 of #2617);
//! - a new runtime identity or a `Gap` clears the remembered output offset, so
//!   the next attach presents no resume point (finding 7, LOW 17);
//! - `--take` rides on the first attach only (LOW 16);
//! - a terminal shorter than the menu drops the resume point, and the mode
//!   cleanup the kept terminal owes survives that reset (LOW 12, R21);
//! - a resumed reconnect presents the applied offset and keeps the terminal
//!   modes between the streams (R19, partly: the overlay restore, the grid
//!   against `session.screen` and the absence of repaint bytes are not
//!   asserted);
//! - a repaint after a `Gap` on a stream that already wrote bytes is preceded
//!   by the mode cleanup, also on a stream whose terminal was not kept
//!   (#2728 D1);
//! - the cleanup of such a repaint joins the buffer of an open menu and reaches
//!   the terminal only when the menu closes (#2728 D1, menu path);
//! - a daemon that answers no framing keeps the attach on the raw stream, and a
//!   resumed attach that turns raw resets the terminal modes before its first
//!   byte (R23, LOW 13).

#![cfg(unix)]

use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use pohunek_test_support::env::TestEnv;
use pohunek_test_support::wait::{poll_until, HANG_GUARD};
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use protocol::{ErrorClass, ProtocolError, Request, Response, PROTOCOL_VERSION};
use serde_json::{json, Value};

/// Session the CLI attaches to.
const SESSION_ID: &str = "s-attach-reconnect-loop";

/// Prefix of the stream ids the fixture hands out; the attach number follows.
const STREAM_PREFIX: &str = "reconnect-loop-stream-";

/// Rows of a terminal tall enough for the attach menu.
const TALL_ROWS: u16 = 24;

/// Rows of a terminal shorter than the attach menu floor
/// (`MIN_ROWS_FOR_MENU` in `crates/cli/src/commands/attach.rs`).
const SHORT_ROWS: u16 = 3;

/// Terminal width of every scenario.
const TERMINAL_COLS: u16 = 80;

/// Byte that opens the attach menu (Ctrl-\).
const MENU_KEY: u8 = 0x1c;

/// Legacy up arrow: a dialog key that repaints the menu.
const MENU_UP: &[u8] = b"\x1b[A";

/// Legacy down arrow: a dialog key that repaints the menu.
const MENU_DOWN: &[u8] = b"\x1b[B";

/// Legacy escape: closes the open menu.
const MENU_CLOSE: &[u8] = b"\x1b";

/// Mode of the runtime and state directories the client expects private.
const PRIVATE_DIR_MODE: u32 = 0o700;

/// Mode of the client's config directory.
const CONFIG_DIR_MODE: u32 = 0o700;

/// The selective mode reset the client writes when it gives up a terminal it
/// kept (`ATTACH_TERMINAL_MODE_CLEANUP` in
/// `crates/cli/src/commands/attach.rs`).
const MODE_CLEANUP: &[u8] = concat!(
    "\x1b[?1000l",
    "\x1b[?1001l",
    "\x1b[?1002l",
    "\x1b[?1003l",
    "\x1b[?1004l",
    "\x1b[?1005l",
    "\x1b[?1006l",
    "\x1b[?1015l",
    "\x1b[?1016l",
    "\x1b[?2004l",
    "\x1b[?2026l",
    "\x1b[?1049l",
    "\x1b[?1047l",
    "\x1b[?47l",
    "\x1b[?1l",
    "\x1b>",
    "\x1b[?6l",
    "\x1b[?7h",
    "\x1b[r",
    "\x1b[0m",
    "\x1b[?25h",
)
.as_bytes();

/// How a scripted stream is delivered.
#[derive(Debug, Clone)]
struct StreamScript {
    /// Whether the attach result echoes `stream_format: framed`.
    framed: bool,
    /// The attach request is refused with `session_not_running` instead.
    refused: bool,
    /// Bytes written when the stream connection arrives.
    head: Vec<u8>,
    /// Keep the connection open until the scenario releases it.
    hold: bool,
    /// Bytes written when a held stream is released.
    tail: Vec<u8>,
}

impl StreamScript {
    /// A framed stream that writes `frames` and closes.
    fn framed(frames: Vec<Vec<u8>>) -> Self {
        Self {
            framed: true,
            refused: false,
            head: frames.into_iter().flatten().collect(),
            hold: false,
            tail: Vec::new(),
        }
    }

    /// A raw stream that writes `bytes` and closes.
    fn raw(bytes: &[u8]) -> Self {
        Self {
            framed: false,
            refused: false,
            head: bytes.to_vec(),
            hold: false,
            tail: Vec::new(),
        }
    }

    /// An attach the daemon refuses because the session stopped meanwhile.
    fn refused() -> Self {
        Self {
            framed: true,
            refused: true,
            head: Vec::new(),
            hold: false,
            tail: Vec::new(),
        }
    }

    /// Holds the stream open after its frames; `tail` is written on release.
    fn held(mut self, tail: Vec<Vec<u8>>) -> Self {
        self.hold = true;
        self.tail = tail.into_iter().flatten().collect();
        self
    }
}

/// Frame builders for the fixture's framed streams.
mod frames {
    /// The runtime frame of worker life `worker` at generation `generation`.
    pub(super) fn runtime(worker: &str, generation: u64) -> Vec<u8> {
        protocol::AttachStreamFrame::metadata(protocol::AttachStreamFrameKind::Runtime {
            runtime: protocol::SessionRuntimeIdentity::new(
                worker,
                protocol::RuntimeGeneration::new(generation),
            )
            .expect("runtime identity"),
        })
        .expect("runtime frame")
        .encode()
        .expect("encode the runtime frame")
    }

    /// An output frame whose first payload byte is at `offset`.
    pub(super) fn output(offset: u64, payload: &[u8]) -> Vec<u8> {
        protocol::AttachStreamFrame::with_payload(
            protocol::AttachStreamFrameKind::Output {
                offset: protocol::OutputOffset::new(offset),
            },
            payload,
        )
        .expect("output frame")
        .encode()
        .expect("encode the output frame")
    }

    /// A complete snapshot frame whose repaint payload is `payload`.
    pub(super) fn snapshot(watermark: u64, payload: &[u8]) -> Vec<u8> {
        repaint(watermark, None, payload)
    }

    /// One fragment of a repaint payload of `total` bytes, the first of which
    /// sits at `offset` within the repaint.
    pub(super) fn snapshot_fragment(
        watermark: u64,
        offset: u64,
        total: u64,
        payload: &[u8],
    ) -> Vec<u8> {
        repaint(
            watermark,
            Some(protocol::AttachRepaintFragment {
                offset,
                total_bytes: total,
            }),
            payload,
        )
    }

    /// A snapshot frame carrying `payload` as `fragment` of one repaint.
    fn repaint(
        watermark: u64,
        fragment: Option<protocol::AttachRepaintFragment>,
        payload: &[u8],
    ) -> Vec<u8> {
        let snapshot = protocol::AttachSnapshot {
            watermark: protocol::OutputOffset::new(watermark),
            dimensions: protocol::TerminalDimensions::new(80, 24).expect("dimensions"),
            cursor: protocol::TerminalCursor {
                row: 0,
                col: 0,
                visible: true,
            },
            alternate_screen: false,
            model: None,
            format_version: None,
            title: None,
            progress: None,
            visible_lines: Vec::new(),
        };
        protocol::AttachStreamFrame::with_payload(
            protocol::AttachStreamFrameKind::Snapshot {
                snapshot: Box::new(snapshot),
                fragment,
            },
            payload,
        )
        .expect("snapshot frame")
        .encode()
        .expect("encode the snapshot frame")
    }

    /// A gap frame: the range `start..end` is no longer retained.
    pub(super) fn gap(start: u64, end: u64) -> Vec<u8> {
        protocol::AttachStreamFrame::metadata(protocol::AttachStreamFrameKind::Gap {
            missing_start: protocol::OutputOffset::new(start),
            missing_end: protocol::OutputOffset::new(end),
            watermark: protocol::OutputOffset::new(end),
        })
        .expect("gap frame")
        .encode()
        .expect("encode the gap frame")
    }

    /// The frame that ends a runtime's output.
    pub(super) fn exit() -> Vec<u8> {
        protocol::AttachStreamFrame::metadata(protocol::AttachStreamFrameKind::Exit)
            .expect("exit frame")
            .encode()
            .expect("encode the exit frame")
    }
}

/// What the fixture daemon shares between its connection threads.
#[derive(Default)]
struct Fixture {
    scripts: Vec<StreamScript>,
    /// Params of every `session.attach` request, in arrival order.
    attaches: Mutex<Vec<Value>>,
    /// Every request method, in arrival order.
    methods: Mutex<Vec<String>>,
    /// Held stream connections by attach number.
    held: Mutex<Vec<Option<UnixStream>>>,
    /// The client sent `session.detach` after an end of stream.
    detached: Mutex<bool>,
    /// Gate a `session.stop` reply waits behind, when the scenario holds it.
    stop_gate: Mutex<StopGate>,
    stop_gate_open: Condvar,
}

/// State of the `session.stop` reply gate.
#[derive(Default)]
struct StopGate {
    /// Hold the reply until the scenario opens the gate.
    closed: bool,
    /// The stop was answered, so the session reports `stopped`.
    answered: bool,
}

impl Fixture {
    fn methods(&self) -> Vec<String> {
        self.methods.lock().expect("methods lock").clone()
    }

    fn attaches(&self) -> Vec<Value> {
        self.attaches.lock().expect("attaches lock").clone()
    }

    fn record_method(&self, method: &str) {
        self.methods
            .lock()
            .expect("methods lock")
            .push(method.to_owned());
    }

    /// The state `session.inspect` reports: the session is running while an
    /// attach script is left, and stopped once every script was used and the
    /// client reported the end of the last stream.
    fn session_state(&self) -> &'static str {
        let served = self.attaches.lock().expect("attaches lock").len();
        let answered = self.stop_gate.lock().expect("stop gate lock").answered;
        let detached = *self.detached.lock().expect("detached lock");
        if answered || (detached && served >= self.scripts.len()) {
            "stopped"
        } else {
            "running"
        }
    }
}

/// Kills the CLI if the scenario fails before it exits.
struct CliProcess(Box<dyn portable_pty::Child + Send + Sync>);

impl Drop for CliProcess {
    fn drop(&mut self) {
        let _killed = self.0.kill();
        let _reaped = self.0.wait();
    }
}

/// What a finished scenario leaves to assert on.
struct Outcome {
    success: bool,
    output: Vec<u8>,
    attaches: Vec<Value>,
    methods: Vec<String>,
}

impl Outcome {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.output).into_owned()
    }

    /// Byte offset of the first `needle` in the output.
    fn position(&self, needle: &[u8]) -> Option<usize> {
        find(&self.output, needle)
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// How often `needle` sits in `haystack`.
fn count(haystack: &[u8], needle: &[u8]) -> usize {
    haystack
        .windows(needle.len())
        .filter(|window| *window == needle)
        .count()
}

/// A running attach client with its fixture daemon.
struct Scenario {
    fixture: Arc<Fixture>,
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    output: Arc<Mutex<Vec<u8>>>,
    cli: CliProcess,
    reader: Option<thread::JoinHandle<()>>,
    _env: TestEnv,
}

impl Scenario {
    /// Starts `pohunek attach` (with `--take` when asked) on a PTY of `rows`
    /// rows against a fixture that serves `scripts` in attach order.
    fn start(scripts: Vec<StreamScript>, rows: u16, take: bool) -> Self {
        let env = TestEnv::new().expect("create the hermetic test environment");
        let root = env.root().to_path_buf();
        for directory in ["run/pohunek", "state/pohunek", "home"] {
            fs::create_dir_all(root.join(directory)).expect("create the test directory");
        }
        let config_dir = env.config_home().join("pohunek");
        fs::create_dir_all(&config_dir).expect("create the config directory");
        for directory in ["run/pohunek", "state/pohunek"] {
            fs::set_permissions(
                root.join(directory),
                fs::Permissions::from_mode(PRIVATE_DIR_MODE),
            )
            .expect("make the directory owner-private");
        }
        fs::set_permissions(&config_dir, fs::Permissions::from_mode(CONFIG_DIR_MODE))
            .expect("make the config directory owner-private");
        // A long window keeps every scenario from ending through expiry; the
        // short interval only paces the probes between attempts.
        fs::write(
            config_dir.join("attach.conf"),
            "attach_reconnect_seconds = 600\n\
             attach_reconnect_interval_seconds = 0.05\n\
             attach_reconnect_max_attempts = 8\n",
        )
        .expect("write the attach reconnect settings");
        let socket = root.join("run/pohunek/daemon.sock");

        let held = scripts.iter().map(|_| None).collect();
        let fixture = Arc::new(Fixture {
            scripts,
            held: Mutex::new(held),
            ..Fixture::default()
        });
        serve_fixture_daemon(&socket, &fixture);

        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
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
        for argument in std_command.get_args() {
            command.arg(argument);
        }
        command.arg("attach");
        if take {
            command.arg("--take");
        }
        command.arg(SESSION_ID);
        command.cwd(env.cwd());
        let child = pair.slave.spawn_command(command).expect("start the attach");
        drop(pair.slave);
        let cli = CliProcess(child);
        let mut reader = pair.master.try_clone_reader().expect("pty reader");
        let writer = pair.master.take_writer().expect("pty writer");
        let output = Arc::new(Mutex::new(Vec::new()));
        let output_writer = Arc::clone(&output);
        let reader = thread::spawn(move || {
            let mut buffer = [0_u8; 4096];
            while let Ok(read) = reader.read(&mut buffer) {
                if read == 0 {
                    break;
                }
                output_writer
                    .lock()
                    .expect("output lock")
                    .extend_from_slice(&buffer[..read]);
            }
        });
        Self {
            fixture,
            master: pair.master,
            writer,
            output,
            cli,
            reader: Some(reader),
            _env: env,
        }
    }

    /// Waits until the terminal output holds `marker`.
    fn wait_for_output(&self, marker: &[u8], what: &str) {
        poll_until(what, || {
            find(&self.output.lock().expect("output lock"), marker).map(|_| ())
        });
    }

    /// Waits until the fixture received a request of `method`.
    fn wait_for_method(&self, method: &str, what: &str) {
        poll_until(what, || {
            self.fixture
                .methods()
                .iter()
                .any(|seen| seen == method)
                .then_some(())
        });
    }

    /// Waits until the held stream of attach `number` is open on the fixture.
    fn wait_for_held(&self, number: usize) {
        poll_until("the fixture to hold the stream", || {
            self.fixture
                .held
                .lock()
                .expect("held lock")
                .get(number)
                .and_then(|held| held.as_ref().map(|_| ()))
        });
    }

    /// Writes the tail of held stream `number` and closes it.
    fn release(&self, number: usize) {
        self.wait_for_held(number);
        let stream = self.fixture.held.lock().expect("held lock")[number]
            .take()
            .expect("the held stream is open");
        let tail = self.fixture.scripts[number].tail.clone();
        (&stream).write_all(&tail).expect("write the stream tail");
        stream
            .shutdown(std::net::Shutdown::Both)
            .expect("close the held stream");
    }

    /// Resizes the terminal the client runs on.
    fn resize(&self, rows: u16) {
        self.master
            .resize(PtySize {
                rows,
                cols: TERMINAL_COLS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("resize the pty");
    }

    /// Types `bytes` as one terminal read.
    fn type_bytes(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).expect("type into the pty");
        self.writer.flush().expect("flush the typed bytes");
    }

    /// A copy of the bytes the terminal has received so far.
    fn taken(&self) -> Vec<u8> {
        self.output.lock().expect("output lock").clone()
    }

    /// Writes `frames` into the still-held stream of attach `number`.
    fn write_held(&self, number: usize, frames: Vec<Vec<u8>>) {
        self.wait_for_held(number);
        let bytes: Vec<u8> = frames.into_iter().flatten().collect();
        let held = self.fixture.held.lock().expect("held lock");
        let stream = held[number].as_ref().expect("the held stream is open");
        (&*stream)
            .write_all(&bytes)
            .expect("write into the held stream");
    }

    /// Types a dialog key until a painted frame carries `marker`. The modal
    /// paints the bytes it buffered, so the marker in a frame means the modal
    /// consumed them; alternating arrows keep every press repainting.
    fn paint_until(&mut self, marker: &[u8], what: &str) {
        let mut presses = 0;
        poll_until(what, || {
            self.type_bytes(if presses % 2 == 0 { MENU_DOWN } else { MENU_UP });
            presses += 1;
            find(&self.taken(), marker).map(|_| ())
        });
    }

    /// Waits until the closed menu replayed what it buffered.
    ///
    /// The replay carries the mode cleanup that belongs in front of a gap
    /// repaint, and the dialog held none: the cleanup reaches the terminal
    /// only when the close replays the buffer. Waiting for it therefore pins
    /// the replay itself, while counting the payload would also answer for a
    /// repaint an arrow key painted again in the meantime.
    fn wait_for_replay(&self) {
        poll_until("the menu close to replay its buffer", || {
            find(&self.taken(), MODE_CLEANUP).map(|_| ())
        });
    }

    /// Holds the `session.stop` reply until [`Self::open_stop_gate`].
    fn close_stop_gate(&self) {
        self.fixture
            .stop_gate
            .lock()
            .expect("stop gate lock")
            .closed = true;
    }

    fn open_stop_gate(&self) {
        self.fixture
            .stop_gate
            .lock()
            .expect("stop gate lock")
            .closed = false;
        self.fixture.stop_gate_open.notify_all();
    }

    /// Waits for the client to exit and returns what the scenario recorded.
    fn finish(mut self) -> Outcome {
        let status = poll_until("the attach client to exit", || {
            self.cli.0.try_wait().expect("poll the attach client")
        });
        if let Some(reader) = self.reader.take() {
            reader.join().expect("join the pty reader");
        }
        Outcome {
            success: status.success(),
            output: self.output.lock().expect("output lock").clone(),
            attaches: self.fixture.attaches(),
            methods: self.fixture.methods(),
        }
    }
}

/// Starts the fixture listener and returns once it owns the socket path.
fn serve_fixture_daemon(socket: &Path, fixture: &Arc<Fixture>) {
    let listener = UnixListener::bind(socket).expect("bind the fixture daemon");
    let fixture = Arc::clone(fixture);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let fixture = Arc::clone(&fixture);
            thread::spawn(move || serve_connection(stream, &fixture));
        }
    });
}

/// Serves one connection: a control connection (newline JSON requests) or a
/// raw attach stream (opened by the `attach` prelude line).
fn serve_connection(stream: UnixStream, fixture: &Fixture) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone the stream"));
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).expect("read a fixture line") == 0 {
            return;
        }
        let first: Value = serde_json::from_str(line.trim_end()).expect("parse a fixture line");
        if let Some(stream_id) = first.get("attach").and_then(Value::as_str) {
            serve_stream(stream, stream_id, fixture);
            return;
        }
        let request: Request = serde_json::from_value(first).expect("parse a request");
        fixture.record_method(request.method());
        if request.method() == protocol::method::SESSION_STOP {
            // The reply waits behind the gate while the scenario holds it.
            let mut gate = fixture.stop_gate.lock().expect("stop gate lock");
            while gate.closed {
                let (next, timeout) = fixture
                    .stop_gate_open
                    .wait_timeout(gate, HANG_GUARD)
                    .expect("wait on the stop gate");
                gate = next;
                assert!(!timeout.timed_out(), "the stop gate was never opened");
            }
            gate.answered = true;
        }
        let response = respond(&request, fixture);
        // A client that already left (status connections close with the
        // attach) leaves nobody to answer.
        if writeln!(
            reader.get_mut(),
            "{}",
            serde_json::to_string(&response).expect("serialize the response")
        )
        .is_err()
        {
            return;
        }
        if request.method() == protocol::method::SUBSCRIBE {
            // The subscription stays open until the client closes it.
            let _ = reader.read_line(&mut String::new());
            return;
        }
    }
}

/// Writes the scripted bytes of the attach the prelude names.
fn serve_stream(stream: UnixStream, stream_id: &str, fixture: &Fixture) {
    let number: usize = stream_id
        .strip_prefix(STREAM_PREFIX)
        .and_then(|number| number.parse().ok())
        .expect("a stream id the fixture handed out");
    let script = &fixture.scripts[number];
    (&stream)
        .write_all(&script.head)
        .expect("write the stream head");
    if script.hold {
        fixture.held.lock().expect("held lock")[number] = Some(stream);
    } else {
        stream
            .shutdown(std::net::Shutdown::Both)
            .expect("close the stream");
    }
}

fn respond(request: &Request, fixture: &Fixture) -> Response {
    match request.method() {
        protocol::method::DAEMON_HEALTH => Response::ok(
            PROTOCOL_VERSION,
            request.id(),
            json!({
                "status": "ok",
                "daemon_version": "fixture",
                "protocol_version": PROTOCOL_VERSION.get()
            }),
        ),
        protocol::method::SESSION_ATTACH => {
            let mut attaches = fixture.attaches.lock().expect("attaches lock");
            let number = attaches.len();
            attaches.push(request.params().clone());
            let script = fixture
                .scripts
                .get(number)
                .expect("an attach the script has");
            if script.refused {
                return Response::err(
                    PROTOCOL_VERSION,
                    request.id(),
                    ProtocolError::new(
                        ErrorClass::Runtime,
                        "session_not_running",
                        format!("session is not running: {SESSION_ID}"),
                        None,
                    ),
                )
                .expect("valid fixture response");
            }
            let mut result = json!({
                "stream_id": format!("{STREAM_PREFIX}{number}"),
                "is_owner": true
            });
            if script.framed {
                result["stream_format"] = json!("framed");
            }
            Response::ok(PROTOCOL_VERSION, request.id(), result)
        }
        protocol::method::SESSION_DETACH => {
            *fixture.detached.lock().expect("detached lock") = true;
            Response::ok(
                PROTOCOL_VERSION,
                request.id(),
                json!({ "detached": true, "error": null }),
            )
        }
        protocol::method::SESSION_INSPECT => Response::ok(
            PROTOCOL_VERSION,
            request.id(),
            session(fixture.session_state()),
        ),
        protocol::method::SESSION_STOP => {
            Response::ok(PROTOCOL_VERSION, request.id(), json!({ "stopped": true }))
        }
        protocol::method::SUBSCRIBE => Response::ok(
            PROTOCOL_VERSION,
            request.id(),
            json!({ "subscribed": true }),
        ),
        // Terminal resize and the like: acknowledged, and recorded by method.
        _ => Response::ok(PROTOCOL_VERSION, request.id(), json!({})),
    }
    .expect("valid fixture response")
}

/// The session the fixture reports in `state`.
fn session(state: &str) -> Value {
    json!({
        "id": SESSION_ID,
        "name": "reconnect-loop-session",
        "agent": "shell",
        "agent_base": "shell",
        "capabilities": {"fork": false, "resume": true},
        "cwd": "/workspace/pohunek",
        "project_label": "pohunek",
        "pid": 42424,
        "state": state,
        "state_source": "process",
        "cols": 80,
        "rows": 24,
        "created_at": "2026-07-08T00:00:00Z",
        "updated_at": "2026-07-08T00:01:00Z",
        "runtime": {
            "state": "live",
            "runtime_generation": "3",
            "worker_id": "worker-fixture-1",
            "worker_instance_id": "runtime-fixture-1"
        }
    })
}

/// The `resume` member of an attach request, when the client sent one.
fn resume_of(attach: &Value) -> Option<&Value> {
    attach.get("resume")
}

/// A resumed reconnect presents the identity and offset of what the first
/// stream applied and keeps the terminal modes across the gap. (R19, partly)
#[test]
fn a_dropped_framed_attach_resumes_with_the_applied_offset() {
    let scenario = Scenario::start(
        vec![
            StreamScript::framed(vec![
                frames::runtime("worker-a", 3),
                frames::output(10, b"FIRST"),
            ]),
            StreamScript::framed(vec![
                frames::runtime("worker-a", 3),
                frames::output(15, b"SECOND"),
            ]),
        ],
        TALL_ROWS,
        false,
    );
    let outcome = scenario.finish();

    assert!(
        outcome.success,
        "the attach ends cleanly: {}",
        outcome.text()
    );
    assert_eq!(outcome.attaches.len(), 2, "{:?}", outcome.attaches);
    assert_eq!(
        resume_of(&outcome.attaches[0]),
        None,
        "a first attach has no resume point"
    );
    let resume = resume_of(&outcome.attaches[1]).expect("the reattach presents a resume point");
    assert_eq!(resume["worker_instance_id"], "worker-a");
    assert_eq!(resume["after_offset"], "15");
    let first = outcome
        .position(b"FIRST")
        .expect("the first stream's bytes");
    let second = outcome
        .position(b"SECOND")
        .expect("the resumed stream's bytes");
    assert!(
        find(&outcome.output[first..second], MODE_CLEANUP).is_none(),
        "no mode cleanup between the streams of a resumed reconnect: {}",
        outcome.text()
    );
}

/// A resumed reconnect prints no retry line to the tty. (R19)
#[test]
fn a_resumed_reconnect_prints_no_retry_line() {
    let scenario = Scenario::start(
        vec![
            StreamScript::framed(vec![
                frames::runtime("worker-a", 3),
                frames::output(10, b"FIRST"),
            ]),
            StreamScript::framed(vec![
                frames::runtime("worker-a", 3),
                frames::output(15, b"SECOND"),
            ]),
        ],
        TALL_ROWS,
        false,
    );
    let outcome = scenario.finish();

    assert!(
        outcome.success,
        "the attach ends cleanly: {}",
        outcome.text()
    );
    assert!(
        !outcome.text().contains("retrying session"),
        "a resumed reconnect prints no retry line: {}",
        outcome.text()
    );
}

/// The retry line follows the memory each stream leaves: the reconnect after
/// a resumed stream that ended on a gap has no resume point to present, so
/// that one reconnect prints the line and the resumed one before it does not.
#[test]
fn a_later_reconnect_after_a_gap_prints_the_retry_line_once() {
    let scenario = Scenario::start(
        vec![
            StreamScript::framed(vec![
                frames::runtime("worker-a", 3),
                frames::output(10, b"FIRST"),
            ]),
            StreamScript::framed(vec![frames::runtime("worker-a", 3), frames::gap(15, 90)]),
            StreamScript::framed(vec![
                frames::runtime("worker-a", 3),
                frames::output(100, b"THIRD"),
            ]),
        ],
        TALL_ROWS,
        false,
    );
    let outcome = scenario.finish();

    assert!(
        outcome.success,
        "the attach ends cleanly: {}",
        outcome.text()
    );
    assert_eq!(outcome.attaches.len(), 3, "{:?}", outcome.attaches);
    assert!(
        resume_of(&outcome.attaches[1]).is_some(),
        "the reconnect after the first stream resumes: {:?}",
        outcome.attaches[1]
    );
    assert_eq!(
        resume_of(&outcome.attaches[2]),
        None,
        "the gap leaves no resume point: {:?}",
        outcome.attaches[2]
    );
    assert_eq!(
        outcome.text().matches("retrying session").count(),
        1,
        "only the reconnect that starts from a snapshot prints the line: {}",
        outcome.text()
    );
    let first = outcome
        .position(b"FIRST")
        .expect("the first stream's bytes");
    let line = outcome
        .position(b"retrying session")
        .expect("the retry line");
    let third = outcome
        .position(b"THIRD")
        .expect("the third stream's bytes");
    assert!(
        first < line && line < third,
        "the line sits between the second and third streams: {}",
        outcome.text()
    );
}

/// A runtime frame naming a different worker life makes the remembered offset
/// foreign: a stream that carries only the new identity leaves no resume
/// point for the attach after it. (finding 7)
#[test]
fn a_new_runtime_identity_clears_the_remembered_offset() {
    let scenario = Scenario::start(
        vec![
            StreamScript::framed(vec![
                frames::runtime("worker-a", 3),
                frames::output(0, b"LIFE-A"),
            ]),
            StreamScript::framed(vec![frames::runtime("worker-b", 1)]),
            StreamScript::framed(vec![frames::runtime("worker-b", 1)]),
        ],
        TALL_ROWS,
        false,
    );
    let outcome = scenario.finish();

    assert!(
        outcome.success,
        "the attach ends cleanly: {}",
        outcome.text()
    );
    assert_eq!(outcome.attaches.len(), 3, "{:?}", outcome.attaches);
    let second = resume_of(&outcome.attaches[1]).expect("the second attach resumes life A");
    assert_eq!(second["worker_instance_id"], "worker-a");
    assert_eq!(
        resume_of(&outcome.attaches[2]),
        None,
        "life B applied nothing, so no offset of life A is presented: {:?}",
        outcome.attaches[2]
    );
}

/// A `Gap` means bytes below it were never applied: the attach after it
/// presents no resume point. (finding 7, LOW 17)
#[test]
fn a_gap_clears_the_remembered_offset() {
    let scenario = Scenario::start(
        vec![
            StreamScript::framed(vec![
                frames::runtime("worker-a", 3),
                frames::output(0, b"BEFORE-GAP"),
            ])
            .held(vec![frames::gap(10, 90)]),
            StreamScript::framed(vec![frames::runtime("worker-a", 3)]),
        ],
        TALL_ROWS,
        false,
    );
    // The output is applied before the gap arrives, in a read of its own.
    scenario.wait_for_output(b"BEFORE-GAP", "the output before the gap on the terminal");
    scenario.release(0);
    let outcome = scenario.finish();

    assert!(
        outcome.success,
        "the attach ends cleanly: {}",
        outcome.text()
    );
    assert_eq!(outcome.attaches.len(), 2, "{:?}", outcome.attaches);
    assert_eq!(
        resume_of(&outcome.attaches[1]),
        None,
        "the offset recorded before the gap is dropped: {:?}",
        outcome.attaches[1]
    );
}

/// `--take` claims the role on the attach the user started, never on an
/// automatic reconnect. (LOW 16)
#[test]
fn take_rides_on_the_first_attach_only() {
    let scenario = Scenario::start(
        vec![
            StreamScript::framed(vec![
                frames::runtime("worker-a", 3),
                frames::output(0, b"TAKEN"),
            ]),
            StreamScript::framed(vec![frames::runtime("worker-a", 3)]),
        ],
        TALL_ROWS,
        true,
    );
    let outcome = scenario.finish();

    assert!(
        outcome.success,
        "the attach ends cleanly: {}",
        outcome.text()
    );
    assert_eq!(outcome.attaches.len(), 2, "{:?}", outcome.attaches);
    assert_eq!(outcome.attaches[0]["ownership"], "take");
    assert_eq!(
        outcome.attaches[1].get("ownership"),
        None,
        "a reconnect never takes the role again: {:?}",
        outcome.attaches[1]
    );
}

/// A terminal that shrank below the menu floor during the outage presents no
/// resume point and gets the retry line, while a tall one resumes. (R21)
#[test]
fn a_small_terminal_reattaches_with_a_snapshot() {
    let scenario = Scenario::start(
        vec![
            StreamScript::framed(vec![
                frames::runtime("worker-a", 3),
                frames::output(0, b"BEFORE-SHRINK"),
            ])
            .held(Vec::new()),
            StreamScript::framed(vec![frames::runtime("worker-a", 3)]),
        ],
        TALL_ROWS,
        false,
    );
    scenario.wait_for_output(b"BEFORE-SHRINK", "the first stream's bytes on the terminal");
    scenario.resize(SHORT_ROWS);
    scenario.release(0);
    let outcome = scenario.finish();

    assert!(
        outcome.success,
        "the attach ends cleanly: {}",
        outcome.text()
    );
    assert_eq!(outcome.attaches.len(), 2, "{:?}", outcome.attaches);
    assert_eq!(
        resume_of(&outcome.attaches[1]),
        None,
        "a terminal too short for the menu is not tracked across the reconnect: {:?}",
        outcome.attaches[1]
    );
    assert!(
        outcome.text().contains("retrying session"),
        "the snapshot reconnect prints its retry line: {}",
        outcome.text()
    );
}

/// The mode cleanup a kept terminal owes is written exactly once when the
/// attach ends, even though the small-terminal reset dropped the resume
/// memory in between. (LOW 12)
#[test]
fn the_cleanup_debt_survives_the_small_terminal_reset() {
    let scenario = Scenario::start(
        vec![
            StreamScript::framed(vec![
                frames::runtime("worker-a", 3),
                frames::output(0, b"KEPT-TERMINAL"),
            ])
            .held(Vec::new()),
            StreamScript::refused(),
        ],
        TALL_ROWS,
        false,
    );
    scenario.wait_for_output(b"KEPT-TERMINAL", "the first stream's bytes on the terminal");
    scenario.resize(SHORT_ROWS);
    scenario.release(0);
    let outcome = scenario.finish();

    assert!(
        outcome.success,
        "the attach ends cleanly: {}",
        outcome.text()
    );
    let kept = outcome
        .position(b"KEPT-TERMINAL")
        .expect("the kept terminal's bytes");
    let tail = &outcome.output[kept..];
    let count = tail
        .windows(MODE_CLEANUP.len())
        .filter(|window| *window == MODE_CLEANUP)
        .count();
    assert_eq!(
        count,
        1,
        "the shell gets the mode cleanup exactly once: {}",
        outcome.text()
    );
}

/// A terminal the previous stream kept is reset before the snapshot repaint of
/// an attach that presents no resume point: the repaint never switches mouse,
/// focus or the alternate screen off, so a mode the old stream set would
/// otherwise stay on. (#2715)
#[test]
fn a_small_terminal_reattach_resets_the_kept_modes_before_the_repaint() {
    let scenario = Scenario::start(
        vec![
            StreamScript::framed(vec![
                frames::runtime("worker-a", 3),
                frames::output(0, b"\x1b[?1000hBEFORE-SHRINK"),
            ])
            .held(Vec::new()),
            StreamScript::framed(vec![
                frames::runtime("worker-a", 3),
                frames::snapshot(100, b"\x1b[2J\x1b[HREPAINT"),
            ]),
        ],
        TALL_ROWS,
        false,
    );
    scenario.wait_for_output(b"BEFORE-SHRINK", "the first stream's bytes on the terminal");
    scenario.resize(SHORT_ROWS);
    scenario.release(0);
    let outcome = scenario.finish();

    assert!(
        outcome.success,
        "the attach ends cleanly: {}",
        outcome.text()
    );
    assert_eq!(
        resume_of(&outcome.attaches[1]),
        None,
        "the small terminal presents no resume point: {:?}",
        outcome.attaches[1]
    );
    let first = outcome
        .position(b"BEFORE-SHRINK")
        .expect("the first stream's bytes");
    let repaint = outcome.position(b"REPAINT").expect("the repaint bytes");
    assert!(
        find(&outcome.output[first..repaint], MODE_CLEANUP).is_some(),
        "the kept terminal's modes are reset before the repaint: {}",
        outcome.text()
    );
}

/// A `Gap` dropped the output that turned a mode off, so the repaint after it
/// would leave that mode on: the mode cleanup precedes the repaint, also on a
/// stream whose terminal was not kept, while a stream that wrote no byte yet
/// keeps the terminal's modes as they are. (#2728 D1)
#[test]
fn a_gap_repaint_on_a_stream_that_wrote_output_resets_the_modes_first() {
    let scenario = Scenario::start(
        vec![
            StreamScript::framed(vec![
                frames::runtime("worker-a", 3),
                frames::output(0, b"\x1b[?1000hLIVE"),
            ])
            .held(vec![
                frames::gap(13, 90),
                frames::snapshot(100, b"\x1b[2J\x1b[HREPAINT"),
            ]),
            StreamScript::framed(vec![frames::runtime("worker-b", 1)]),
        ],
        TALL_ROWS,
        false,
    );
    scenario.wait_for_output(b"LIVE", "the first stream's bytes on the terminal");
    scenario.release(0);
    let outcome = scenario.finish();

    assert!(
        outcome.success,
        "the attach ends cleanly: {}",
        outcome.text()
    );
    assert_eq!(
        resume_of(&outcome.attaches[0]),
        None,
        "the stream starts without a resume point, so the terminal was not kept"
    );
    let live = outcome.position(b"LIVE").expect("the live output");
    let repaint = outcome.position(b"REPAINT").expect("the repaint bytes");
    assert!(
        find(&outcome.output[..live], MODE_CLEANUP).is_none(),
        "a stream that wrote no byte yet keeps the terminal's modes: {}",
        outcome.text()
    );
    let resets = outcome.output[live..repaint]
        .windows(MODE_CLEANUP.len())
        .filter(|window| *window == MODE_CLEANUP)
        .count();
    assert_eq!(
        resets,
        1,
        "the gap repaint is preceded by one mode cleanup: {}",
        outcome.text()
    );
}

/// The cleanup of a gap repaint sits in front of its first fragment only: a
/// reset between the fragments would switch off the modes the first one set.
/// (#2728 D1)
#[test]
fn a_gap_repaint_split_over_fragments_resets_the_modes_once() {
    let scenario = Scenario::start(
        vec![
            StreamScript::framed(vec![
                frames::runtime("worker-a", 3),
                frames::output(0, b"\x1b[?1000hSPLIT-ME"),
            ])
            .held(vec![
                frames::gap(15, 90),
                frames::snapshot_fragment(100, 0, 20, b"FIRST-HALF"),
                frames::snapshot_fragment(100, 10, 20, b"SECOND-HLF"),
            ]),
            StreamScript::framed(vec![frames::runtime("worker-b", 1)]),
        ],
        TALL_ROWS,
        false,
    );
    scenario.wait_for_output(b"SPLIT-ME", "the first stream's bytes on the terminal");
    scenario.release(0);
    let outcome = scenario.finish();

    assert!(
        outcome.success,
        "the attach ends cleanly: {}",
        outcome.text()
    );
    let live = outcome.position(b"SPLIT-ME").expect("the live output");
    let first = outcome.position(b"FIRST-HALF").expect("the first fragment");
    let repaint = outcome
        .position(b"SECOND-HLF")
        .expect("the last repaint fragment");
    let resets = outcome.output[live..repaint]
        .windows(MODE_CLEANUP.len())
        .filter(|window| *window == MODE_CLEANUP)
        .count();
    assert_eq!(
        resets,
        1,
        "one cleanup in front of the first fragment: {}",
        outcome.text()
    );
    assert!(
        find(&outcome.output[live..first], MODE_CLEANUP).is_some(),
        "the cleanup precedes the first fragment: {}",
        outcome.text()
    );
}

/// An open menu paints its own screen and buffers the stream it shadows, so the
/// cleanup of a gap repaint waits for the close instead of landing on the
/// terminal under the dialog. (#2728 D1, menu path)
#[test]
fn a_gap_repaint_under_the_open_menu_keeps_the_cleanup_for_the_close() {
    let mut scenario = Scenario::start(
        vec![StreamScript::framed(vec![
            frames::runtime("worker-a", 3),
            frames::output(0, b"\x1b[?1000h\x1b[?1004hMENU-LIVE"),
        ])
        .held(Vec::new())],
        TALL_ROWS,
        false,
    );
    scenario.wait_for_output(b"MENU-LIVE", "the first stream's bytes on the terminal");
    scenario.type_bytes(&[MENU_KEY]);
    scenario.wait_for_output(b"Kill session", "the attach menu");

    // The repaint arrives while the dialog is up, after a `Gap` dropped the
    // output that had set the modes the terminal still carries.
    scenario.write_held(
        0,
        vec![frames::gap(33, 90), frames::snapshot(100, b"MODAL-REPAINT")],
    );
    scenario.paint_until(b"MODAL-REPAINT", "the dialog to paint the buffered repaint");
    let before = scenario.taken();
    assert!(
        find(&before, MODE_CLEANUP).is_none(),
        "the cleanup waits for the close instead of landing under the dialog: {}",
        String::from_utf8_lossy(&before)
    );

    // Closing the menu replays the buffer, the cleanup ahead of the payload.
    scenario.type_bytes(MENU_CLOSE);
    scenario.wait_for_replay();
    // The runtime ends here, so the attach hands the terminal on and owes the
    // exit a cleanup of its own; it lands after the replay.
    scenario.write_held(0, vec![frames::exit()]);
    let outcome = scenario.finish();

    assert!(
        outcome.success,
        "the attach ends cleanly: {}",
        outcome.text()
    );
    // The first cleanup belongs to the replay: the dialog held none, and the
    // cleanup the attach owes the exit lands after the payload.
    let cleanup = find(&outcome.output, MODE_CLEANUP).expect("the mode cleanup");
    assert!(
        outcome.output[cleanup + MODE_CLEANUP.len()..].starts_with(b"MODAL-REPAINT"),
        "the cleanup precedes the repaint it replays: {}",
        outcome.text()
    );
}

/// A gap repaint that arrives in two fragments under the open menu keeps the
/// buffered reset and both fragments: the close replays the whole screen the
/// repaint built, not just the fragment that arrived last. (D1, menu path)
#[test]
fn a_gap_repaint_split_under_the_open_menu_keeps_both_fragments() {
    let mut scenario = Scenario::start(
        vec![StreamScript::framed(vec![
            frames::runtime("worker-a", 3),
            frames::output(0, b"\x1b[?1000h\x1b[?1004hMENU-LIVE"),
        ])
        .held(Vec::new())],
        TALL_ROWS,
        false,
    );
    scenario.wait_for_output(b"MENU-LIVE", "the first stream's bytes on the terminal");
    scenario.type_bytes(&[MENU_KEY]);
    scenario.wait_for_output(b"Kill session", "the attach menu");

    // The repaint arrives in two fragments while the dialog is up: the first
    // half is already buffered when the continuation fragment lands.
    scenario.write_held(
        0,
        vec![
            frames::gap(33, 90),
            frames::snapshot_fragment(100, 0, 20, b"FIRST-HALF"),
            frames::snapshot_fragment(100, 10, 20, b"SECOND-HLF"),
        ],
    );
    scenario.paint_until(b"SECOND-HLF", "the dialog to paint the buffered repaint");
    let before = scenario.taken();
    assert!(
        find(&before, MODE_CLEANUP).is_none(),
        "the cleanup waits for the close instead of landing under the dialog: {}",
        String::from_utf8_lossy(&before)
    );

    scenario.type_bytes(MENU_CLOSE);
    scenario.wait_for_replay();
    // The runtime ends here, so the attach hands the terminal on and owes the
    // exit a cleanup of its own; it lands after the replay.
    scenario.write_held(0, vec![frames::exit()]);
    let outcome = scenario.finish();

    assert!(
        outcome.success,
        "the attach ends cleanly: {}",
        outcome.text()
    );
    // The first cleanup is the replayed reset, and the close replays both
    // fragments behind it instead of dropping the one an earlier continuation
    // fragment had already buffered.
    let cleanup = find(&outcome.output, MODE_CLEANUP).expect("the mode cleanup");
    assert!(
        outcome.output[cleanup + MODE_CLEANUP.len()..].starts_with(b"FIRST-HALFSECOND-HLF"),
        "the cleanup precedes both fragments it replays: {}",
        outcome.text()
    );
}

/// A `Gap` that arrives in the middle of a repaint ends that repaint: the
/// worker abandons the snapshot it was yielding and starts a new one, so the
/// fragment that follows opens a repaint again. Under the open menu the
/// abandoned fragment and its cleanup leave the buffer, and the close replays
/// the replacement repaint alone, behind one cleanup. (#2728 D1, menu path)
#[test]
fn a_gap_mid_repaint_under_the_open_menu_replays_the_replacement_repaint() {
    let mut scenario = Scenario::start(
        vec![StreamScript::framed(vec![
            frames::runtime("worker-a", 3),
            frames::output(0, b"\x1b[?1000h\x1b[?1004hMENU-LIVE"),
        ])
        .held(Vec::new())],
        TALL_ROWS,
        false,
    );
    scenario.wait_for_output(b"MENU-LIVE", "the first stream's bytes on the terminal");
    scenario.type_bytes(&[MENU_KEY]);
    scenario.wait_for_output(b"Kill session", "the attach menu");

    // The first repaint starts, then a gap drops the range it belongs to: the
    // worker starts a new snapshot, whose fragments replace the abandoned one.
    scenario.write_held(
        0,
        vec![
            frames::gap(33, 90),
            frames::snapshot_fragment(100, 0, 20, b"ABANDONED"),
            frames::gap(200, 260),
            frames::snapshot_fragment(300, 0, 20, b"REPLACED-"),
            frames::snapshot_fragment(300, 9, 20, b"REPLACEMENT"),
        ],
    );
    scenario.paint_until(
        b"REPLACEMENT",
        "the dialog to paint the replacement repaint",
    );
    let before = scenario.taken();
    assert!(
        find(&before, MODE_CLEANUP).is_none(),
        "the cleanup waits for the close instead of landing under the dialog: {}",
        String::from_utf8_lossy(&before)
    );

    scenario.type_bytes(MENU_CLOSE);
    scenario.wait_for_replay();
    // The runtime ends here, so the attach hands the terminal on and owes the
    // exit a cleanup of its own; it lands after the replay.
    scenario.write_held(0, vec![frames::exit()]);
    let outcome = scenario.finish();

    assert!(
        outcome.success,
        "the attach ends cleanly: {}",
        outcome.text()
    );
    // The first cleanup is the replayed reset, and the replay carries the
    // replacement repaint alone: the fragment the gap abandoned is gone.
    let cleanup = find(&outcome.output, MODE_CLEANUP).expect("the mode cleanup");
    let replay = &outcome.output[cleanup + MODE_CLEANUP.len()..];
    assert!(
        replay.starts_with(b"REPLACED-REPLACEMENT"),
        "the cleanup precedes the replacement repaint: {}",
        outcome.text()
    );
    assert!(
        find(replay, b"ABANDONED").is_none(),
        "the repaint the gap abandoned does not replay: {}",
        outcome.text()
    );
    assert_eq!(
        count(&outcome.output, MODE_CLEANUP),
        2,
        "the replay carries one cleanup and the exit owes the other: {}",
        outcome.text()
    );
}

/// A daemon that echoes no framing keeps the attach on the raw stream and the
/// reconnect as it always was: no resume point is presented. (R23)
#[test]
fn an_attach_to_a_daemon_without_framing_stays_raw() {
    let scenario = Scenario::start(
        vec![
            StreamScript::raw(b"RAW-ONE\r\n"),
            StreamScript::raw(b"RAW-TWO\r\n"),
        ],
        TALL_ROWS,
        false,
    );
    let outcome = scenario.finish();

    assert!(
        outcome.success,
        "the attach ends cleanly: {}",
        outcome.text()
    );
    assert_eq!(outcome.attaches.len(), 2, "{:?}", outcome.attaches);
    assert_eq!(
        resume_of(&outcome.attaches[1]),
        None,
        "a raw stream records no resume point: {:?}",
        outcome.attaches[1]
    );
    let text = outcome.text();
    let one = text.find("RAW-ONE").expect("the first raw stream's bytes");
    let two = text.find("RAW-TWO").expect("the second raw stream's bytes");
    assert!(one < two, "the streams show in order: {text}");
}

/// A resumed attach whose daemon answers a raw stream (it cannot serve the
/// resume point) resets the terminal modes before its first byte. (LOW 13)
#[test]
fn a_resume_answered_raw_resets_the_modes_before_the_first_byte() {
    let scenario = Scenario::start(
        vec![
            StreamScript::framed(vec![
                frames::runtime("worker-a", 3),
                frames::output(0, b"FRAMED-FIRST"),
            ]),
            StreamScript::raw(b"RAW-RESUMED\r\n"),
        ],
        TALL_ROWS,
        false,
    );
    let outcome = scenario.finish();

    assert!(
        outcome.success,
        "the attach ends cleanly: {}",
        outcome.text()
    );
    assert!(
        resume_of(&outcome.attaches[1]).is_some(),
        "the second attach presents a resume point: {:?}",
        outcome.attaches
    );
    let first = outcome.position(b"FRAMED-FIRST").expect("the framed bytes");
    let raw = outcome.position(b"RAW-RESUMED").expect("the raw bytes");
    let reset = find(&outcome.output[first..raw], MODE_CLEANUP);
    assert!(
        reset.is_some(),
        "the modes are reset before the first raw byte: {}",
        outcome.text()
    );
}

/// A framed `Exit` while a menu Kill is in flight settles like an end of
/// stream: the attach waits for the stop's result and ends as a stopped
/// session instead of treating the close as a loss to reconnect from.
/// (finding 6)
#[test]
fn a_framed_exit_settles_a_running_menu_kill() {
    let mut scenario = Scenario::start(
        vec![StreamScript::framed(vec![
            frames::runtime("worker-a", 3),
            frames::output(0, b"RUNNING"),
        ])
        .held(vec![frames::exit()])],
        TALL_ROWS,
        false,
    );
    scenario.wait_for_output(b"RUNNING", "the session output on the terminal");
    scenario.wait_for_method(protocol::method::SUBSCRIBE, "the status subscription");
    scenario.close_stop_gate();
    scenario.type_bytes(&[MENU_KEY]);
    scenario.wait_for_output(b"Kill session", "the attach menu");
    scenario.type_bytes(b"k");
    scenario.wait_for_output(b"Confirm kill", "the kill confirmation");
    scenario.type_bytes(b"y");
    scenario.wait_for_method(protocol::method::SESSION_STOP, "the stop request");
    scenario.release(0);
    scenario.open_stop_gate();
    let outcome = scenario.finish();

    assert!(
        outcome.success,
        "the attach ends cleanly: {}",
        outcome.text()
    );
    assert_eq!(
        outcome.attaches.len(),
        1,
        "the stopped session is not reattached"
    );
    assert!(
        !outcome
            .methods
            .iter()
            .any(|method| method == protocol::method::SESSION_DETACH),
        "the settled stop never goes through the lost-stream detach: {:?}",
        outcome.methods
    );
}
