//! Remote attach liveness (#2539).
//!
//! The built CLI attaches over the overlay transport (a fake `netbird` plus a
//! `connect()` interposer that sends the overlay address to a loopback fixture
//! daemon), so the attach stream is a real TCP connection:
//!
//! - a stream the peer resets instead of closing reconnects instead of ending
//!   the attach with an I/O error (row 4);
//! - a reattached stream that delivered output earns a fresh reconnect budget,
//!   so a second outage later in the same attach reconnects again (row 19);
//! - the liveness keys are validated and `T = 0` disables the detection
//!   (row 16);
//! - a peer that keeps advertising a zero window is not torn down (row 10) and
//!   a peer that stops answering without closing is detected by the kernel
//!   keepalive and reconnected (row 3, in a network namespace);
//! - a path that delivers the repaint and dies at once reconnects at most
//!   eight times in a row, and a stream that outlived the recovery bound
//!   clears that cap (rows 20 and 22);
//! - a reset of the local Unix socket ends the attach with the I/O error it
//!   always reported, because the classification covers the overlay transport
//!   only (row 21, no `--host`).
//!
//! The module is Linux-only. Every overlay row reaches the fixture through an
//! `LD_PRELOAD` interposer whose dial times out with `host_unreachable` on
//! macOS, and the keepalive, zero-window and reset rows assert Linux socket
//! behaviour, so the module is gated as a whole instead of row by row. The
//! Linux-only `host_pin_attach.rs` is gated for the same reason; the portable
//! part of this change (the config rules and the probe count) is covered by the
//! unit tests in `commands/attach.rs`.

#![cfg(target_os = "linux")]

use std::ffi::OsString;
use std::fs;
use std::io::{BufRead as _, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Condvar;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use pohunek_test_support::env::TestEnv;
use pohunek_test_support::wait::poll_until;
use pohunek_test_support::wait::HANG_GUARD;
use protocol::{Request, Response, PROTOCOL_VERSION};
use serde_json::{json, Value};

#[path = "support/connect_redirect.rs"]
mod connect_redirect;
#[path = "support/pin_overlay.rs"]
mod pin_overlay;

/// Session the CLI attaches to.
const SESSION_ID: &str = "s-liveness-1";

/// Stream id the fixture daemon hands out for every attach.
const STREAM_ID: &str = "liveness-stream";

/// Overlay peer name the fake `netbird` resolves.
const PEER_NAME: &str = "peer-liveness.netbird.test";

/// Overlay address of that peer, redirected to loopback by the interposer.
const PEER_IP: &str = "100.64.0.31";

/// One line every raw attach stream writes before it does anything else, so
/// the scenario can wait for the client to show session output.
const LINE: &[u8] = b"attach-liveness-line\n";

/// Mode of the runtime and state directories the client expects private.
const PRIVATE_DIR_MODE: u32 = 0o700;

/// Mode of the client's config directory.
const CONFIG_DIR_MODE: u32 = 0o700;

/// Reconnect window of every scenario: long, so a scenario can only end
/// through a decision and never through expiry.
const RECONNECT_WINDOW_SECONDS: &str = "60";

/// Delay between two reconnect attempts.
const RECONNECT_INTERVAL_SECONDS: &str = "0.05";

/// How long a [`StreamStep::Hold`] stream stays open before it resets.
///
/// Longer than the liveness timeout of every scenario, so the stream outlived
/// the recovery bound with a second to spare.
const HOLD_STREAM_MILLIS: u64 = 4000;

/// Liveness interval of every scenario: short, so the kernel keepalive fires
/// within a test run.
const LIVENESS_INTERVAL_SECONDS: &str = "1";

/// Liveness timeout of every scenario: three intervals, so two probes go
/// unanswered before the socket fails.
const LIVENESS_TIMEOUT_SECONDS: &str = "3";

/// How long the attach client gets to show its first session byte.
///
/// Derived from the hang guard rather than written as a literal: a client that
/// cannot reach the fixture inside its private network namespace has a broken
/// prerequisite, so the scenario reports that (with the client's own output)
/// well before the generic guard would fire.
const FIRST_OUTPUT_WITHIN: Duration = Duration::from_secs(HANG_GUARD.as_secs() / 4);

/// Bytes pasted into a stream that reads none of them: more than the sockets
/// between the client and the peer hold, so bytes stay unacknowledged in the
/// kernel's send buffer after the client has read its own input queue away.
const UNREAD_PASTE_BYTES: usize = 256 * 1024;

/// Line the holding stream sends once it read a paste to its end.
const DRAINED_LINE: &[u8] = b"paste-drained\n";

/// Receive buffer of the fixture's accepted sockets in the zero-window row:
/// small enough that the peer's window closes while the client still writes.
const NARROW_RECEIVE_BUFFER_BYTES: i32 = 2048;

/// Environment variable that marks the inner run of a network-namespace row.
///
/// It is set on the inner command line itself, so it reaches the child even
/// through `sudo`, which resets the environment by default.
const NETNS_ENV: &str = "POHUNEK_TEST_ATTACH_LIVENESS_NETNS";

/// How the fixture's raw attach streams behave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Behaviour {
    /// Writes [`LINE`], then resets the connection (`SO_LINGER` 0) instead of
    /// closing it with a FIN, as a resumed half-open connection answers. The
    /// session reports `stopped` once the second stream opened.
    ResetAfterOutput,
    /// Writes [`LINE`] and closes, for every stream; the session reports
    /// `stopped` once `streams` streams opened.
    CloseEachStream { streams: u32 },
    /// Writes [`LINE`], then holds the connection open and silent. The session
    /// reports `stopped` once the second stream opened.
    Silent,
    /// Writes [`LINE`], then resets the connection for every stream it serves.
    /// The session reports `running` forever, so an attach that reset its
    /// budget on every delivered stream could reconnect without end.
    ResetForever,
    /// Writes [`LINE`], then closes once the client has written bytes this end
    /// never reads, which a Unix socket reports to the reader as a reset.
    ResetUnread,
    /// Serves one scripted stream per [`StreamStep`] and reports the session
    /// `stopped` once the script is used up, so the attach can only end through
    /// a decision of its own.
    Scripted { steps: &'static [StreamStep] },
    /// Writes nothing, reads none of the client's input and keeps the
    /// connection open. Once the scenario opens the drain gate the stream reads
    /// the input to its end, reports how many bytes it took and closes; the
    /// session then reports `stopped`.
    HoldInput,
}

/// One raw stream of a [`Behaviour::Scripted`] scene.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamStep {
    /// Writes [`LINE`] and resets at once: a reattach that only carried the
    /// daemon's repaint before the path failed again.
    Flap,
    /// Writes [`LINE`], stays open for [`HOLD_STREAM_MILLIS`] and then resets:
    /// a stream that outlived the recovery bound.
    Hold,
}

impl Behaviour {
    /// The state the fixture reports once `opened` raw streams were served.
    fn state_after(self, opened: u32) -> &'static str {
        let stopped = match self {
            // The session never ends here, so only the budget can end the attach.
            Self::ResetForever => false,
            Self::ResetAfterOutput | Self::Silent => opened >= 2,
            Self::CloseEachStream { streams } => opened >= streams,
            Self::ResetUnread | Self::HoldInput => opened >= 1,
            Self::Scripted { steps } => {
                usize::try_from(opened).unwrap_or(usize::MAX) >= steps.len()
            }
        };
        if stopped {
            "stopped"
        } else {
            "running"
        }
    }
}

/// What every connection of the fixture shares.
#[derive(Clone)]
struct FixtureContext {
    behaviour: Behaviour,
    streams: Arc<AtomicU32>,
    /// Bytes the holding stream had queued unread when it stopped waiting for
    /// the client, `None` until then.
    queued: Arc<Mutex<Option<u64>>>,
    drained: Arc<Mutex<Option<u64>>>,
    drain_gate: Arc<(Mutex<bool>, Condvar)>,
}

/// The fixture daemon: control requests and raw attach streams on one port.
struct Fixture {
    /// Loopback port of the remote fixture, `0` when it serves a Unix socket.
    port: u16,
    context: FixtureContext,
}

/// A stream the fixture serves, on either transport the attach client uses.
trait FixtureStream: Read + Write + AsFd + Send + 'static {
    /// Makes the close of this stream abrupt for the reader.
    ///
    /// An overlay TCP peer resets the connection instead of closing it, as a
    /// resumed half-open connection answers. A local Unix socket needs no
    /// option: the kernel reports `ECONNRESET` to a reader whose bytes the
    /// closer never read.
    fn close_abruptly(&self);
}

impl FixtureStream for TcpStream {
    fn close_abruptly(&self) {
        socket2::SockRef::from(self)
            .set_linger(Some(Duration::ZERO))
            .expect("set the linger time");
    }
}

impl FixtureStream for UnixStream {
    fn close_abruptly(&self) {}
}

impl Fixture {
    /// Serves `behaviour` on a fresh loopback port.
    fn start(behaviour: Behaviour, receive_buffer_bytes: Option<i32>) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind the fixture");
        let port = listener.local_addr().expect("fixture address").port();
        if let Some(bytes) = receive_buffer_bytes {
            // Set on the listener and inherited by every accepted socket, so
            // the peer's window closes early in the zero-window row.
            socket2::SockRef::from(&listener)
                .set_recv_buffer_size(usize::try_from(bytes).expect("positive size"))
                .expect("shrink the fixture receive buffer");
        }
        let context = FixtureContext::new(behaviour);
        let shared = context.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else {
                    return;
                };
                let context = shared.clone();
                thread::spawn(move || serve_connection(stream, &context));
            }
        });
        Self { port, context }
    }

    /// Serves `behaviour` on the local daemon socket at `socket`.
    fn start_local(socket: &Path, behaviour: Behaviour) -> Self {
        let listener = UnixListener::bind(socket).expect("bind the fixture daemon socket");
        let context = FixtureContext::new(behaviour);
        let shared = context.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else {
                    return;
                };
                let context = shared.clone();
                thread::spawn(move || serve_connection(stream, &context));
            }
        });
        Self { port: 0, context }
    }

    fn streams(&self) -> u32 {
        self.context.streams.load(Ordering::SeqCst)
    }

    fn queued(&self) -> Option<u64> {
        *self.context.queued.lock().expect("queued bytes")
    }

    fn drained(&self) -> Option<u64> {
        *self.context.drained.lock().expect("drained bytes")
    }

    /// Lets the holding stream read its input to its end.
    fn open_drain_gate(&self) {
        let (open, wake) = &*self.context.drain_gate;
        *open.lock().expect("drain gate") = true;
        wake.notify_all();
    }
}

impl FixtureContext {
    fn new(behaviour: Behaviour) -> Self {
        Self {
            behaviour,
            streams: Arc::new(AtomicU32::new(0)),
            queued: Arc::new(Mutex::new(None)),
            drained: Arc::new(Mutex::new(None)),
            drain_gate: Arc::new((Mutex::new(false), Condvar::new())),
        }
    }
}

/// A hermetic home, the fake overlay and the fixture daemon.
struct Scene {
    env: TestEnv,
    path: OsString,
    library: PathBuf,
    capture: PathBuf,
    port: u16,
    /// Whether the fixture serves the local Unix socket instead of the overlay
    /// transport.
    local: bool,
    fixture: Fixture,
}

impl Scene {
    /// Builds the scene with the attach settings the scenario needs.
    fn new(behaviour: Behaviour, attach_conf: &str, receive_buffer_bytes: Option<i32>) -> Self {
        let env = TestEnv::new().expect("create the hermetic test environment");
        let root = env.root().to_path_buf();
        for directory in ["run/pohunek", "state/pohunek", "home"] {
            fs::create_dir_all(root.join(directory)).expect("create the test directory");
        }
        for directory in ["run/pohunek", "state/pohunek"] {
            fs::set_permissions(
                root.join(directory),
                fs::Permissions::from_mode(PRIVATE_DIR_MODE),
            )
            .expect("make the directory owner-private");
        }
        let config_dir = env.config_home().join("pohunek");
        fs::create_dir_all(&config_dir).expect("create the config directory");
        fs::set_permissions(&config_dir, fs::Permissions::from_mode(CONFIG_DIR_MODE))
            .expect("make the config directory owner-private");
        fs::write(config_dir.join("attach.conf"), attach_conf).expect("write attach.conf");
        let (library, capture) = connect_redirect::build(&root);
        let status = pin_overlay::status(
            None,
            &[pin_overlay::Peer::new(PEER_NAME, PEER_IP, "key-liveness")],
        );
        let path = pin_overlay::install(&root.join("bin"), &capture, &status, &status);
        let fixture = Fixture::start(behaviour, receive_buffer_bytes);
        Self {
            env,
            path,
            library,
            capture,
            port: fixture.port,
            local: false,
            fixture,
        }
    }

    /// Builds the scene with the fixture serving the local daemon socket.
    ///
    /// The client attaches as it does on the host it runs on: no overlay peer,
    /// no `--host`, and the stream is the local Unix socket.
    fn local(behaviour: Behaviour, attach_conf: &str) -> Self {
        let env = TestEnv::new().expect("create the hermetic test environment");
        let root = env.root().to_path_buf();
        for directory in ["run/pohunek", "state/pohunek", "home"] {
            fs::create_dir_all(root.join(directory)).expect("create the test directory");
        }
        for directory in ["run/pohunek", "state/pohunek"] {
            fs::set_permissions(
                root.join(directory),
                fs::Permissions::from_mode(PRIVATE_DIR_MODE),
            )
            .expect("make the directory owner-private");
        }
        let config_dir = env.config_home().join("pohunek");
        fs::create_dir_all(&config_dir).expect("create the config directory");
        fs::set_permissions(&config_dir, fs::Permissions::from_mode(CONFIG_DIR_MODE))
            .expect("make the config directory owner-private");
        fs::write(config_dir.join("attach.conf"), attach_conf).expect("write attach.conf");
        let fixture = Fixture::start_local(&root.join("run/pohunek/daemon.sock"), behaviour);
        Self {
            env,
            path: std::env::var_os("PATH").unwrap_or_default(),
            library: PathBuf::new(),
            capture: PathBuf::new(),
            port: fixture.port,
            local: true,
            fixture,
        }
    }

    /// The attach settings of a scenario with the liveness bounds.
    fn liveness_conf() -> String {
        format!(
            "attach_reconnect_seconds = {RECONNECT_WINDOW_SECONDS}\n\
             attach_reconnect_interval_seconds = {RECONNECT_INTERVAL_SECONDS}\n\
             attach_reconnect_max_attempts = 3\n\
             attach_liveness_interval_seconds = {LIVENESS_INTERVAL_SECONDS}\n\
             attach_liveness_timeout_seconds = {LIVENESS_TIMEOUT_SECONDS}\n"
        )
    }

    fn command(&self) -> std::process::Command {
        let mut command = self.env.command(pohunek_test_support::bin_exe("pohunek"));
        command.env("PATH", &self.path);
        if self.local {
            command.args(["attach", SESSION_ID]);
        } else {
            command
                .env("LD_PRELOAD", &self.library)
                .env("POHUNEK_TEST_CONNECT_CAPTURE", &self.capture)
                .env("POHUNEK_TEST_CONNECT_REDIRECT_PORT", self.port.to_string())
                .args(["--host", PEER_NAME, "attach", SESSION_ID]);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }
}

/// Kills the CLI if the scenario fails before it exits.
struct CliProcess(Child);

impl Drop for CliProcess {
    fn drop(&mut self) {
        let _killed = self.0.kill();
        let _reaped = self.0.wait();
    }
}

/// The running attach client and what it wrote so far.
struct Cli {
    process: CliProcess,
    stdin: Option<std::process::ChildStdin>,
    stdout: Arc<Mutex<Vec<u8>>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    /// Readers of the client's pipes, joined once it exited so `wait` never
    /// reads a buffer the client has not finished filling.
    readers: Vec<thread::JoinHandle<()>>,
}

impl Cli {
    /// Starts the built CLI against the scene's fixture daemon.
    fn start(scene: &Scene) -> Self {
        let mut command = scene.command();
        let mut child = command.spawn().expect("spawn pohunek attach");
        let stdin = child.stdin.take().expect("piped stdin");
        let (stdout, stdout_reader) =
            read_in_background(child.stdout.take().expect("piped stdout"));
        let (stderr, stderr_reader) =
            read_in_background(child.stderr.take().expect("piped stderr"));
        Self {
            process: CliProcess(child),
            stdin: Some(stdin),
            stdout,
            stderr,
            readers: vec![stdout_reader, stderr_reader],
        }
    }

    /// Takes the client's stdin, so a scenario thread can type into it.
    fn take_stdin(&mut self) -> std::process::ChildStdin {
        self.stdin.take().expect("the client's stdin is taken once")
    }

    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.stderr.lock().expect("stderr")).into_owned()
    }

    /// Everything the client wrote to its stdout so far, as text.
    fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout.lock().expect("stdout")).into_owned()
    }

    /// The client's exit status, `None` while it runs.
    fn exit_status(&mut self) -> Option<std::process::ExitStatus> {
        self.process.0.try_wait().expect("poll the attach client")
    }

    /// Whether the client still runs, which the Linux kernel rows poll.
    fn is_running(&mut self) -> bool {
        self.process
            .0
            .try_wait()
            .expect("poll the attach client")
            .is_none()
    }

    /// Waits for the client to exit on its own and returns its status and the
    /// errors it printed.
    fn wait(&mut self) -> (bool, String) {
        let status = poll_until("the attach client to end", || {
            self.process.0.try_wait().expect("poll the attach client")
        });
        // The client's pipes close with it, so the readers end here and the
        // buffers are complete before the scenario looks at them.
        for reader in self.readers.drain(..) {
            reader.join().expect("the reader of the client's output");
        }
        let errors = self.stderr();
        (status.success(), errors)
    }
}

/// Reads `reader` to its end into a shared buffer.
///
/// The handle is returned so a scenario that waits for the client to exit can
/// join the reader before it reads the buffer.
fn read_in_background(
    mut reader: impl Read + Send + 'static,
) -> (Arc<Mutex<Vec<u8>>>, thread::JoinHandle<()>) {
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&buffer);
    let reader = thread::spawn(move || {
        let mut chunk = [0_u8; 8192];
        while let Ok(read) = reader.read(&mut chunk) {
            if read == 0 {
                return;
            }
            sink.lock().expect("output buffer").extend(&chunk[..read]);
        }
    });
    (buffer, reader)
}

/// Waits until the accumulated output holds `needle`.
fn wait_for_output(what: &str, output: &Arc<Mutex<Vec<u8>>>, needle: &str) {
    poll_until(what, || output_holds(output, needle).then_some(()));
}

/// Whether the accumulated output holds `needle`.
fn output_holds(output: &Arc<Mutex<Vec<u8>>>, needle: &str) -> bool {
    output
        .lock()
        .expect("output buffer")
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

/// Waits for the client's first session byte, bounded and diagnosable.
///
/// The first byte travels through the overlay interposer, the fixture daemon
/// and the attach handshake. A client that cannot get it inside the private
/// network namespace therefore has a broken prerequisite, not a slow host, so
/// the wait has its own ceiling and names what did not happen together with the
/// client's own output instead of letting the generic hang guard fire.
fn wait_for_first_output(cli: &mut Cli, what: &str, needle: &str) {
    let ceiling = FIRST_OUTPUT_WITHIN;
    let start = std::time::Instant::now();
    poll_until(what, || {
        if output_holds(&cli.stdout, needle) {
            return Some(());
        }
        if let Some(status) = cli.exit_status() {
            panic!(
                "{what}: the attach client ended ({status}) before it showed {needle:?}; \
                 stderr: {}\nstdout: {}",
                cli.stderr(),
                cli.stdout_text(),
            );
        }
        assert!(
            start.elapsed() < ceiling,
            "{what}: after {ceiling:?} the attach client showed no {needle:?} and kept running; \
             stderr: {}\nstdout: {}",
            cli.stderr(),
            cli.stdout_text(),
        );
        None
    });
}

/// The `session.inspect` answer of the fixture.
fn served_session_state(behaviour: Behaviour, opened: u32) -> Value {
    json!({
        "id": SESSION_ID,
        "agent": "codex",
        "agent_base": "codex",
        "capabilities": {"fork": false, "resume": true},
        "cwd": "/workspace/pohunek",
        "pid": 42424,
        "state": behaviour.state_after(opened),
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

/// Serves one accepted connection: the raw attach stream, or control requests.
fn serve_connection<S: FixtureStream>(stream: S, context: &FixtureContext) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let first: Value = serde_json::from_str(line.trim_end()).expect("parse a fixture line");
        if first.get("attach").and_then(Value::as_str) == Some(STREAM_ID) {
            context.streams.fetch_add(1, Ordering::SeqCst);
            serve_attach_stream(reader, context);
            return;
        }
        let request: Request = serde_json::from_value(first).expect("parse a request");
        let opened = context.streams.load(Ordering::SeqCst);
        let result = match request.method() {
            protocol::method::DAEMON_HEALTH => json!({
                "status": "ok",
                "daemon_version": "fixture",
                "protocol_version": PROTOCOL_VERSION.get()
            }),
            protocol::method::SESSION_ATTACH => json!({ "stream_id": STREAM_ID }),
            protocol::method::SESSION_DETACH => json!({ "detached": true, "error": null }),
            protocol::method::SESSION_INSPECT => served_session_state(context.behaviour, opened),
            other => panic!("the attach client sent an unexpected request: {other}"),
        };
        let response =
            Response::ok(PROTOCOL_VERSION, request.id(), result).expect("valid fixture response");
        if writeln!(
            reader.get_mut(),
            "{}",
            serde_json::to_string(&response).expect("serialize the response")
        )
        .is_err()
        {
            return;
        }
    }
}

/// Serves one raw attach stream the way the scene's behaviour says.
fn serve_attach_stream<S: FixtureStream>(reader: BufReader<S>, context: &FixtureContext) {
    let mut stream = reader.into_inner();
    match context.behaviour {
        Behaviour::ResetAfterOutput | Behaviour::ResetForever => {
            write_line(&mut stream);
            // A reset, not a FIN: the client's pending read fails with
            // `ECONNRESET`, as it does after a resumed half-open connection.
            stream.close_abruptly();
        }
        Behaviour::ResetUnread => {
            write_line(&mut stream);
            // Waits until this end holds input it never reads, then closes:
            // the reader's next read fails with `ECONNRESET` on a Unix socket.
            poll_until("the client's input to reach the never-reading peer", || {
                let queued = usize::try_from(
                    rustix::io::ioctl_fionread(&stream).expect("count the queued bytes"),
                )
                .expect("queued byte count");
                (queued > 0).then_some(())
            });
            stream.close_abruptly();
        }
        Behaviour::CloseEachStream { .. } => write_line(&mut stream),
        Behaviour::Scripted { steps } => {
            let served = usize::try_from(context.streams.load(Ordering::SeqCst).saturating_sub(1))
                .unwrap_or(usize::MAX);
            let step = steps.get(served).copied().unwrap_or(StreamStep::Flap);
            write_line(&mut stream);
            if step == StreamStep::Hold {
                // The hold exists to outlast the recovery bound, which is the
                // behaviour under test.
                // timing-allowed: #2539 the hold must outlast the recovery bound
                thread::sleep(Duration::from_millis(HOLD_STREAM_MILLIS));
            }
            stream.close_abruptly();
        }
        Behaviour::Silent => {
            write_line(&mut stream);
            // Holds the connection open and answers nothing, like an overlay
            // path that stopped forwarding.
            thread::park();
        }
        Behaviour::HoldInput => {
            // Waits until this end holds input it never reads. Its receive
            // buffer is a few kilobytes, so a non-empty queue means the window
            // is closed and the bytes the client keeps writing stay
            // unacknowledged.
            let queued = poll_until("the peer receive buffer to fill", || {
                let queued = usize::try_from(
                    rustix::io::ioctl_fionread(&stream).expect("count the queued bytes"),
                )
                .expect("queued byte count");
                (queued > 0).then_some(queued)
            });
            *context.queued.lock().expect("queued bytes") =
                Some(u64::try_from(queued).expect("bytes"));
            let (open, wake) = &*context.drain_gate;
            let mut open = open.lock().expect("drain gate");
            while !*open {
                open = wake.wait(open).expect("drain gate");
            }
            drop(open);
            let mut taken: u64 = 0;
            let mut chunk = [0_u8; 4096];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => taken += u64::try_from(read).expect("read count"),
                }
            }
            *context.drained.lock().expect("drained bytes") = Some(taken);
            let _written = stream.write_all(DRAINED_LINE);
        }
    }
}

fn write_line(stream: &mut impl Write) {
    stream
        .write_all(LINE)
        .expect("write the fixture line to the stream");
}

#[test]
fn a_reset_stream_reconnects_instead_of_ending_the_attach() {
    let scene = Scene::new(Behaviour::ResetAfterOutput, &Scene::liveness_conf(), None);
    let mut cli = Cli::start(&scene);
    wait_for_output(
        "the attach client to show the first stream's output",
        &cli.stdout,
        "attach-liveness-line",
    );
    // The peer resets the stream instead of closing it: the attach reports the
    // loss, reconnects, serves a second stream, and ends through the session
    // the fixture reports as stopped.
    let (success, errors) = cli.wait();
    assert!(
        success,
        "a reset stream reconnects instead of ending the attach: {errors:?}"
    );
    assert!(
        errors.contains("was reset"),
        "the attach reports the reset it reconnected from: {errors:?}"
    );
    assert!(
        !errors.contains("stopped responding"),
        "a reset is not reported as a silent loss: {errors:?}"
    );
    assert_eq!(
        scene.fixture.streams(),
        2,
        "the attach reattached once: {errors:?}"
    );
    assert!(
        !errors.contains("giving up"),
        "the reattach stayed inside the budget: {errors:?}"
    );
}

#[test]
fn a_reattached_stream_earns_a_fresh_reconnect_budget() {
    // One attempt per outage: the second outage can only reconnect when the
    // budget of the first one was reset by the reattached stream's output.
    let scene = Scene::new(
        Behaviour::CloseEachStream { streams: 3 },
        &format!(
            "attach_reconnect_seconds = {RECONNECT_WINDOW_SECONDS}\n\
             attach_reconnect_interval_seconds = {RECONNECT_INTERVAL_SECONDS}\n\
             attach_reconnect_max_attempts = 1\n\
             attach_liveness_interval_seconds = {LIVENESS_INTERVAL_SECONDS}\n\
             attach_liveness_timeout_seconds = {LIVENESS_TIMEOUT_SECONDS}\n"
        ),
        None,
    );
    let mut cli = Cli::start(&scene);
    let (success, errors) = cli.wait();
    assert!(
        success,
        "the attach ends on the stopped session: {errors:?}"
    );
    assert_eq!(
        scene.fixture.streams(),
        3,
        "each outage got its own attempt: {errors:?}"
    );
    assert!(
        !errors.contains("giving up"),
        "the second outage did not run out of attempts: {errors:?}"
    );
}

#[test]
fn attach_liveness_config_is_validated_and_zero_disables_it() {
    // `T = 0` is accepted and the attach runs as it did before liveness.
    let disabled = Scene::new(
        Behaviour::CloseEachStream { streams: 1 },
        &format!(
            "attach_reconnect_seconds = {RECONNECT_WINDOW_SECONDS}\n\
             attach_reconnect_interval_seconds = {RECONNECT_INTERVAL_SECONDS}\n\
             attach_reconnect_max_attempts = 3\n\
             attach_liveness_interval_seconds = 0\n\
             attach_liveness_timeout_seconds = 0\n"
        ),
        None,
    );
    let mut cli = Cli::start(&disabled);
    let (success, errors) = cli.wait();
    assert!(
        success,
        "a disabled liveness leaves the attach working: {errors:?}"
    );
    assert_eq!(
        disabled.fixture.streams(),
        1,
        "the attach ran one stream: {errors:?}"
    );

    // A timeout under two intervals is refused before the first connection.
    let invalid = Scene::new(
        Behaviour::CloseEachStream { streams: 1 },
        "attach_liveness_interval_seconds = 10\n\
         attach_liveness_timeout_seconds = 15\n",
        None,
    );
    let mut cli = Cli::start(&invalid);
    let (success, errors) = cli.wait();
    assert!(
        !success,
        "an invalid liveness pair ends the attach with an error: {errors:?}"
    );
    assert!(
        errors.contains("must be at least twice attach_liveness_interval_seconds"),
        "the refusal names the rule: {errors:?}"
    );
    assert_eq!(
        invalid.fixture.streams(),
        0,
        "an invalid liveness pair never attaches: {errors:?}"
    );

    // A fractional value would be truncated to whole seconds before it reaches
    // the kernel, where a zero idle time is refused: the attach refuses the
    // file instead.
    let fractional = Scene::new(
        Behaviour::CloseEachStream { streams: 1 },
        "attach_liveness_interval_seconds = 0.5\n\
         attach_liveness_timeout_seconds = 30\n",
        None,
    );
    let mut cli = Cli::start(&fractional);
    let (success, errors) = cli.wait();
    assert!(
        !success,
        "a fractional liveness interval ends the attach with an error: {errors:?}"
    );
    assert!(
        errors.contains("must be a whole number of seconds"),
        "the refusal names the rule: {errors:?}"
    );
    assert_eq!(
        fractional.fixture.streams(),
        0,
        "a fractional liveness interval never attaches: {errors:?}"
    );
}

#[test]
fn a_stream_that_delivers_output_and_dies_never_reconnects_forever() {
    // The daemon answers every reattach with a repaint, so a path that
    // delivers it and dies at once would reset the budget on every stream and
    // never reach the attempt cap. The reset cap keeps the attach finite.
    let scene = Scene::new(
        Behaviour::ResetForever,
        &format!(
            "attach_reconnect_seconds = {RECONNECT_WINDOW_SECONDS}\n\
             attach_reconnect_interval_seconds = {RECONNECT_INTERVAL_SECONDS}\n\
             attach_reconnect_max_attempts = 1\n\
             attach_liveness_interval_seconds = {LIVENESS_INTERVAL_SECONDS}\n\
             attach_liveness_timeout_seconds = {LIVENESS_TIMEOUT_SECONDS}\n"
        ),
        None,
    );
    let mut cli = Cli::start(&scene);
    let (success, errors) = cli.wait();
    assert!(
        success,
        "the attach ends instead of reconnecting without end: {errors:?}"
    );
    assert!(
        errors.contains("giving up"),
        "the attach reports the exhausted budget: {errors:?}"
    );
    // One stream for the first attach and one per fresh budget: the cap allows
    // eight resets, and the ninth stream's outage finds the attempt spent.
    assert_eq!(
        scene.fixture.streams(),
        9,
        "the resets of the budget are capped: {errors:?}"
    );
}

#[test]
fn a_long_lived_stream_clears_the_consecutive_reset_cap() {
    // The cap counts consecutive short-lived reattaches. Nine of them spend it,
    // so on the old lifetime-wide counter the outage after them ended the
    // attach. A stream that outlives the recovery bound proves the path
    // forwards traffic again and clears the count, so the attach reconnects
    // after it and only the stopped session ends it.
    static PLAN: [StreamStep; 12] = [
        StreamStep::Flap,
        StreamStep::Flap,
        StreamStep::Flap,
        StreamStep::Flap,
        StreamStep::Flap,
        StreamStep::Flap,
        StreamStep::Flap,
        StreamStep::Flap,
        StreamStep::Flap,
        StreamStep::Hold,
        StreamStep::Flap,
        StreamStep::Hold,
    ];
    let scene = Scene::new(
        Behaviour::Scripted { steps: &PLAN },
        // The detection is on, so the liveness timeout is the recovery bound and
        // a Hold stream outlives it by a second. Every budget keeps the wide
        // window of the other scenarios: a flap, its backoff and its probe run
        // on whatever the host gives them, and nothing here may depend on that.
        // Two attempts per outage: nine flaps then leave one attempt of the
        // spent budget, which a cleared cap has to grant again.
        &format!(
            "attach_reconnect_seconds = {RECONNECT_WINDOW_SECONDS}\n\
             attach_reconnect_interval_seconds = {RECONNECT_INTERVAL_SECONDS}\n\
             attach_reconnect_max_attempts = 2\n\
             attach_liveness_interval_seconds = {LIVENESS_INTERVAL_SECONDS}\n\
             attach_liveness_timeout_seconds = {LIVENESS_TIMEOUT_SECONDS}\n"
        ),
        None,
    );
    let mut cli = Cli::start(&scene);
    let (success, errors) = cli.wait();
    assert!(
        success,
        "the attach ends on the stopped session: {errors:?}"
    );
    assert!(
        !errors.contains("giving up"),
        "the long-lived stream cleared the consecutive reset cap: {errors:?}"
    );
    assert_eq!(
        scene.fixture.streams(),
        12,
        "the outage after the cap was reached still reconnected: {errors:?}"
    );
}

#[test]
fn a_local_reset_ends_the_attach_instead_of_reconnecting() {
    // Row 15: the local Unix socket has no keepalive and no liveness loss. A
    // reset there is the failure of the daemon it talks to, so the attach
    // reports the I/O error and ends as it always did.
    let scene = Scene::local(Behaviour::ResetUnread, &Scene::liveness_conf());
    let mut cli = Cli::start(&scene);
    wait_for_output(
        "the attach client to show the first stream's output",
        &cli.stdout,
        "attach-liveness-line",
    );
    // Typing gives the stream bytes it holds unread; the fixture's close then
    // reaches the client as `ECONNRESET`.
    let mut stdin = cli.take_stdin();
    stdin.write_all(b"x").expect("type into the attach");
    let (success, errors) = cli.wait();
    assert!(
        !success,
        "a reset local stream ends the attach with an error: {errors:?}"
    );
    assert!(
        errors.contains("Connection reset by peer"),
        "the attach reports the reset it received: {errors:?}"
    );
    assert!(
        !errors.contains("was reset"),
        "the local stream is not classified as a lost path: {errors:?}"
    );
    assert_eq!(
        scene.fixture.streams(),
        1,
        "the local attach never reconnected: {errors:?}"
    );
    drop(stdin);
}

#[test]
fn a_peer_that_stops_reading_is_never_torn_down() {
    let scene = Scene::new(
        Behaviour::HoldInput,
        &Scene::liveness_conf(),
        Some(NARROW_RECEIVE_BUFFER_BYTES),
    );
    let mut cli = Cli::start(&scene);
    poll_until("the raw attach stream to open", || {
        (scene.fixture.streams() >= 1).then_some(())
    });

    // The paste is far more than the peer's receive buffer holds, so the client
    // keeps writing into a closed window and its bytes stay unacknowledged.
    let paste = Arc::new(vec![b'x'; UNREAD_PASTE_BYTES]);
    let writer = Arc::clone(&paste);
    let (pasted, paste_done) = std::sync::mpsc::channel();
    let stdin = cli.take_stdin();
    let pasting = thread::spawn(move || {
        let mut stdin = stdin;
        let _written = stdin.write_all(&writer);
        let _sent = pasted.send(());
        stdin
    });
    let queued = poll_until("the peer's receive window to close", || {
        scene.fixture.queued()
    });
    assert!(
        queued > 0,
        "the peer holds input it never read, so the client's writes stay unacknowledged"
    );

    // Longer than the liveness timeout: a detection that also counted a peer
    // which only advertises a zero window would tear the attach down here.
    // timing-allowed: #2539 the kernel keepalive timeout is the behaviour under test
    thread::sleep(Duration::from_secs(7));
    assert!(
        cli.is_running(),
        "a peer that reads nothing is not a lost peer: {}",
        cli.stderr()
    );
    assert!(
        !cli.stderr().contains("stopped responding"),
        "no liveness loss is reported for a closed receive window: {}",
        cli.stderr()
    );

    // The peer reads now: every pasted byte arrives on the same stream, which a
    // torn-down attach could not do.
    scene.fixture.open_drain_gate();
    paste_done
        .recv_timeout(HANG_GUARD)
        .expect("the client forwards the paste once the peer reads");
    drop(pasting.join().expect("paste thread"));
    let drained = poll_until("the fixture to read the paste to its end", || {
        scene.fixture.drained()
    });
    assert_eq!(
        drained,
        u64::try_from(UNREAD_PASTE_BYTES).expect("paste size"),
        "the whole paste reached the first stream"
    );
    assert_eq!(
        scene.fixture.streams(),
        1,
        "the attach never reconnected: {}",
        cli.stderr()
    );
    wait_for_output(
        "the client to show what the peer sent after the stall",
        &cli.stdout,
        "paste-drained",
    );
}

#[test]
fn a_silently_lost_peer_fails_the_kernel_keepalive_and_reconnects() {
    if std::env::var_os(NETNS_ENV).is_none() {
        run_in_network_namespace(
            module_path!(),
            "a_silently_lost_peer_fails_the_kernel_keepalive_and_reconnects",
        );
        return;
    }
    // Inside the namespace: the fixture daemon and the client share loopback,
    // which the scenario takes down packet by packet below.
    assert_namespace_tools();
    set_loopback_up();
    let scene = Scene::new(Behaviour::Silent, &Scene::liveness_conf(), None);
    let mut cli = Cli::start(&scene);
    wait_for_first_output(
        &mut cli,
        "the attach client to show the first stream's output",
        "attach-liveness-line",
    );
    drop_packets_to(scene.fixture.port);

    // The kernel keepalive of the stream socket runs out, which the client
    // reports as a peer that stopped responding, and the attach then
    // reconnects instead of ending. The message names the classification the
    // kernel error produced (`stopped responding` is `ETIMEDOUT`); the row
    // asserts that and the reattach rather than a wall-clock bound, because a
    // duration assertion would race the host.
    wait_for_output(
        "the attach to report the silent loss",
        &cli.stderr,
        "stopped responding",
    );
    restore_packets();
    poll_until("the attach to reattach", || {
        (scene.fixture.streams() >= 2).then_some(())
    });
    assert!(
        cli.is_running(),
        "the attach keeps running through the reconnect: {}",
        cli.stderr()
    );
    let errors = cli.stderr();
    assert!(
        !errors.contains("giving up") && !errors.contains("window expired"),
        "the reconnect stayed inside the budget: {errors:?}"
    );
}

/// Runs this test binary's `leaf` scenario in a private network namespace.
///
/// The row needs a namespace of its own to drop its fixture's packets. The
/// unprivileged route (`unshare -rn`) creates a **user and network namespace**:
/// the inner run owns the network namespace, so it holds `CAP_NET_ADMIN` in it,
/// which `ip` and `nft` need, and the mapped uid keeps the run's own filesystem
/// identity, so the fixture directories and the `TMPDIR` base the hermetic
/// environment is created in stay writable. Ubuntu 24.04 and later, including the
/// 26.04 CI runner, refuse unprivileged user namespaces through `AppArmor`, which
/// fails the call with `write failed /proc/self/uid_map: Operation not permitted`;
/// `kernel.apparmor_restrict_unprivileged_userns` has to be `0` for the route to
/// work, and both workflows that run this shard lift it for their ephemeral
/// runner before the shard runs.
///
/// The fallback is `sudo -n unshare -n`, a network namespace owned by the initial
/// user namespace with the scenario running as real root: the fixture, its
/// directories and the client's layout belong to root rather than to the user who
/// started the run. That is nothing a developer host exercises, so a CI run never
/// takes it: a workflow that forgets the sysctl step has to fail here instead of
/// passing on the weaker route.
///
/// Neither route working is a hard failure: the scenario needs a namespace of its
/// own to drop its fixture's packets, so it refuses to skip silently, and the
/// message names both commands and the sysctl. The inner run receives the
/// environment it needs on its own command line (`env`), because `sudo` resets the
/// environment: the namespace marker, the temporary directory the fixtures are
/// created in, the attach binary Cargo points the tests at, and, when the harness
/// sets it, the daemon binary.
fn run_in_network_namespace(module: &str, leaf: &str) {
    use std::process::Command as _Command;
    let exe = std::env::current_exe().expect("path of the running test binary");
    let [exact, filter] = pohunek_test_support::exact_test_filter(module, leaf);
    let path = std::env::var_os("PATH").unwrap_or_default();
    let unprivileged = _Command::new("unshare")
        .args(["-r", "-n", "true"])
        .status()
        .is_ok_and(|status| status.success());
    let mut command = if unprivileged {
        let mut command = _Command::new("unshare");
        command.args(["-r", "-n"]);
        command
    } else {
        // A CI run must not take the root route: both workflows that run this
        // shard lift the AppArmor restriction so the unprivileged route works,
        // and a workflow that loses that step has to fail here instead of
        // running a scenario nothing else validates.
        assert!(
            std::env::var("GITHUB_ACTIONS").as_deref() != Ok("true"),
            "the attach liveness kernel scenario needs the unprivileged user and network \
             namespace, and `unshare -rn` fails on this CI runner. The workflows that run this \
             shard lift `kernel.apparmor_restrict_unprivileged_userns` before it, so either the \
             step is missing or it did not take effect. Refusing the `sudo -n unshare -n` \
             fallback: it runs the scenario as real root, a route no developer host and no other \
             CI job exercises"
        );
        let escalated = _Command::new("sudo")
            .args(["-n", "unshare", "-n", "true"])
            .status()
            .is_ok_and(|status| status.success());
        assert!(
            escalated,
            "the attach liveness kernel scenario needs a private network namespace: neither \
             `unshare -rn` (unprivileged user namespaces) nor `sudo -n unshare -n` works on this \
             host, and the scenario refuses to skip. The unprivileged route is the one a developer \
             host runs: `AppArmor` refuses it with `write failed /proc/self/uid_map: Operation not \
             permitted` until `sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0` allows \
             it, and Ubuntu 24.04 and later, including the 26.04 CI runner, default to the \
             restriction; the escalated route needs passwordless sudo"
        );
        let mut command = _Command::new("sudo");
        command.args(["-n", "unshare", "-n"]);
        command
    };
    // Both branches hand the environment over through `env`, because `sudo`
    // resets it by default: the marker, the temporary directory the inner run
    // creates its fixtures in and the binaries the harness points the tests at
    // must not depend on inheritance.
    command.arg("env");
    command.arg(format!("{NETNS_ENV}=1"));
    for (name, value) in inherited_for_namespace() {
        let mut pair = OsString::from(format!("{name}="));
        pair.push(&value);
        command.arg(pair);
    }
    let output = command
        .arg(&exe)
        .arg(&exact)
        .arg(&filter)
        .args(["--nocapture", "--test-threads=1"])
        .env("PATH", path)
        .output()
        .expect("start the network-namespace scenario");
    assert!(
        output.status.success(),
        "the network-namespace scenario failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Environment of this run that the inner network-namespace run needs.
///
/// `bin_exe` of the test support reads `CARGO_BIN_EXE_pohunek` when the fixture
/// spawns the client, so the value has to reach the inner run explicitly; the
/// daemon binary is handed over the same way when the harness sets it. `sudo`
/// drops all of them. Each name is spelled at its own lookup, so the repository's
/// affected-CI guard sees which binary the scenario may run.
fn inherited_for_namespace() -> Vec<(String, OsString)> {
    let mut inherited = Vec::new();
    for (name, value) in [
        ("TMPDIR", std::env::var_os("TMPDIR")),
        (
            "CARGO_BIN_EXE_pohunek",
            std::env::var_os("CARGO_BIN_EXE_pohunek"),
        ),
        ("POHUNEK_WORKER_BIN", std::env::var_os("POHUNEK_WORKER_BIN")),
    ] {
        if let Some(value) = value {
            inherited.push((name.to_owned(), value));
        }
    }
    inherited
}

/// Asserts the tools the network-namespace rows drive, each with the step it
/// serves.
///
/// Every one of them is a prerequisite of the scenario rather than of the
/// behaviour under test, so a missing tool must name itself here instead of
/// surfacing later as a wait that times out.
fn assert_namespace_tools() {
    use std::process::Command as _Command;
    assert!(
        tool_on_path("ip"),
        "the attach liveness kernel scenario needs iproute2 (`ip`) on PATH to raise loopback \
         inside its network namespace; it is not installed"
    );
    assert!(
        tool_on_path("nft"),
        "the attach liveness kernel scenario needs nftables (`nft`) on PATH to drop and restore \
         the fixture's packets inside its network namespace; it is not installed"
    );
    // The rules need `CAP_NET_ADMIN` in this network namespace: the unprivileged
    // route holds it through the user namespace it owns, the escalated fallback
    // as real root.
    let listed = _Command::new("nft")
        .arg("list")
        .arg("ruleset")
        .output()
        .expect("run `nft list ruleset` to check the namespace capability");
    assert!(
        listed.status.success(),
        "the attach liveness kernel scenario has no CAP_NET_ADMIN in its network namespace, so \
         it cannot drop the fixture's packets: `nft list ruleset` failed: {}",
        String::from_utf8_lossy(&listed.stderr)
    );
}

/// Whether `tool` is an executable file in a `PATH` directory.
fn tool_on_path(tool: &str) -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = path.to_string_lossy();
    path.split(':').any(|directory| {
        let candidate = Path::new(directory).join(tool);
        candidate.is_file()
            && fs::metadata(&candidate)
                .is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
    })
}

/// Brings loopback up inside the private network namespace of the row.
fn set_loopback_up() {
    use std::process::Command as _Command;
    let output = _Command::new("ip")
        .args(["link", "set", "lo", "up"])
        .output()
        .expect("run `ip link set lo up`; the attach liveness kernel scenario needs iproute2");
    assert!(
        output.status.success(),
        "bringing loopback up inside the network namespace failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Drops every packet of the fixture's port in both directions.
///
/// The peer's kernel acknowledges nothing, which is what a vanished overlay
/// peer looks like: neither a reset nor a FIN arrives.
fn drop_packets_to(port: u16) {
    let port = port.to_string();
    nft(&["add", "table", "inet", "attach-liveness"]);
    nft(&[
        "add",
        "chain",
        "inet",
        "attach-liveness",
        "out",
        "{ type filter hook output priority 0 ; }",
    ]);
    nft(&[
        "add",
        "chain",
        "inet",
        "attach-liveness",
        "in",
        "{ type filter hook input priority 0 ; }",
    ]);
    nft(&[
        "add",
        "rule",
        "inet",
        "attach-liveness",
        "out",
        "tcp",
        "dport",
        &port,
        "drop",
    ]);
    nft(&[
        "add",
        "rule",
        "inet",
        "attach-liveness",
        "in",
        "tcp",
        "sport",
        &port,
        "drop",
    ]);
}

/// Lets the fixture's port carry packets again.
fn restore_packets() {
    nft(&["flush", "table", "inet", "attach-liveness"]);
}

/// Runs one `nft` command and fails loudly when the tool is missing.
fn nft(args: &[&str]) {
    use std::process::Command as _Command;
    let output = _Command::new("nft")
        .args(args)
        .output()
        .expect("run `nft`; the attach liveness kernel scenario needs the nftables userland");
    assert!(
        output.status.success(),
        "nft {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
