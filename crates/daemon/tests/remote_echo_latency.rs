//! Measurement scenario: keystroke echo latency on a remote attach under an
//! output flood (issue #2537, D1).
//!
//! The daemon relays attach output and attach keystrokes over ONE TCP
//! connection, and it sets only `TCP_NODELAY` on it, so echo bytes queue
//! behind flood output in the same kernel send buffer. This scenario measures
//! the keystroke-to-echo latency of the real remote-attach path against a
//! constrained link and compares a flooding session with an idle one.
//!
//! The link constraint is a user-space throttling proxy standing between the
//! client and the daemon's remote listener: a token-bucket bandwidth cap plus
//! a fixed per-chunk delay, the unprivileged equivalent of `tc netem` (the
//! scenario needs no root and no network namespace). The proxy drains the
//! daemon's socket at the configured rate, so the daemon's kernel send buffer
//! fills and the end-to-end flow control of the worker backpressures, exactly
//! as on a constrained overlay link.
//!
//! Run by hand (prints the latency tables; no CI job runs it):
//!
//! ```text
//! cargo build -p pohunek-session-worker --bin pohunek-sessiond
//! cargo nextest run --release -p pohunek-daemon --test all -E \
//!     'test(/^remote_echo_latency::/)' --run-ignored only --no-capture
//! ```
//!
//! Each timed keystroke is a per-sample marker token (see [`token`]): `Q<run
//! nonce>-<sample index>Z`, matched contiguously with flood NULs skipped in
//! bytes received after the send, with the matcher state reset per sample. Its
//! echo must arrive before `ECHO_TIMEOUT`; a sample below the `2 x LINK_DELAY`
//! floor fails the run. Because the token occurs in no earlier screen content,
//! a stale match is impossible by construction. The numbers are the result.
//! Post them on issue #2537.
//!
//! Recorded results (D1 of issue #2537): three full runs at 124466eb5 on an
//! idle AMD Ryzen 9 9900X (12C/24T, Linux 7.3.6-arch1 `x86_64`, rustc 1.99.0)
//! over this link (1 MiB/s per direction, 20 ms per chunk; 30 idle and 10
//! flood marker keystrokes after an 8 MiB flood warm-up). The idle baseline
//! echoes in 43-46 ms (per-run minimum 43-44 ms at samples 5-7, median 44 ms);
//! under the flood the per-sample minimum was 7723-7781 ms (samples 2 and 8),
//! the per-run medians 8260-8758 ms and the per-run maxima 11232-11652 ms
//! (11.2-11.7 s). Earlier runs that posted 39-671 ms (or a 244 ms minimum)
//! flood values matched stale marker bytes carried by repaints and
//! under-reported; the nonce-indexed per-sample token matched contiguously
//! in post-send bytes fixed that.

mod support;

use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use protocol::{
    Request as ProtocolRequest, Response, SessionAttachParams, SessionInfo, SessionNewParams,
    SessionStopResult,
};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio_util::codec::{Framed, LinesCodec};

use pohunek_daemon::api::{DaemonState, HealthInfo, RemoteServer};
use pohunek_daemon::governance::HostGovernanceService;
use pohunek_daemon::runtime::{SubprocessWorkerEnvironment, SubprocessWorkerLauncher};
use pohunek_daemon::session::{SessionRegistry, SessionRegistryConfig, ShellCommand};
use pohunek_test_support::worker_binary;

use protocol::method;

/// Bandwidth the throttling proxy serves each direction at.
///
// Slow enough that a realistic kernel send buffer takes seconds to drain
// (the phenomenon under measurement) and fast enough that one scenario
// finishes in minutes: `timing-allowed: #2537 the constrained link itself is
// the subject; the wait is the measurement`.
const LINK_BYTES_PER_SECOND: f64 = 1024.0 * 1024.0;

/// Fixed one-way delay the proxy adds to every forwarded chunk.
///
// Roughly an overlay-RTT half; larger values only scale the baseline
// latency, not the flood degradation under measurement.
// `timing-allowed: #2537 the constrained link itself is the subject; the
// wait is the measurement`.
const LINK_DELAY: Duration = Duration::from_millis(20);

/// Read size of the proxy pumps.
const PROXY_CHUNK_BYTES: usize = 16 * 1024;

/// Keystrokes timed in the idle baseline.
const IDLE_SAMPLES: u32 = 30;

/// Keystrokes timed while the session floods output.
const FLOOD_SAMPLES: u32 = 10;

/// Flood output bytes received before the first timed keystroke, so the
/// pipeline (kernel buffers and every flow-control window) is full and every
/// timed keystroke queues behind the same steady backlog.
const FLOOD_WARMUP_BYTES: usize = 8 << 20;

/// The test shell's pinned prompt: `> ` holds no ASCII letter or digit, so no
/// marker token (letters, digits and `-` only) can appear in it. The prompt
/// is pinned through the shell command itself because `PS1` is not on the
/// worker environment allowlist.
const PINNED_PS1: &str = "> ";

/// Run nonce shared by every token of one scenario run: process id plus a
/// per-run counter, so tokens of different runs never collide either.
static RUN_NONCE: AtomicU64 = AtomicU64::new(0);

fn next_nonce() -> u64 {
    (u64::from(std::process::id()) << 32) | RUN_NONCE.fetch_add(1, Ordering::Relaxed)
}

/// The marker token typed as the keystroke of sample `index` of the run with
/// `nonce`: `Q<nonce>-<index>Z`, ASCII letters, digits and `-` only — no
/// shell-special and no prompt characters. It is printable, so it survives the
/// terminal-snapshot repaint the attach switches to when its queue overflows
/// under the flood (a control byte would be dropped with the queued flood), and
/// because it embeds the run nonce and the sample index it cannot occur in any
/// earlier screen content: the pinned prompt, the command line and repaint
/// escape sequences hold no `Q`, and repaints only re-render earlier tokens.
fn token(nonce: u64, index: u32) -> String {
    format!("Q{nonce:x}-{index}Z")
}

/// Streaming matcher for one sample's token: the token must match
/// contiguously in the received bytes with NUL bytes (the `/dev/zero` flood)
/// skipped. State is reset per sample and only bytes received after that
/// sample's send are fed, so a match is necessarily the echo of the token just
/// typed — a stale match is impossible by construction, because repaints only
/// re-render earlier tokens and the current token occurs in no earlier screen
/// content.
struct TokenMatcher {
    token: Vec<u8>,
    progress: usize,
}

impl TokenMatcher {
    fn new(token: &[u8]) -> Self {
        Self {
            token: token.to_vec(),
            progress: 0,
        }
    }

    /// Feeds received bytes; returns true once the token has matched.
    fn feed(&mut self, bytes: &[u8]) -> bool {
        for &byte in bytes {
            if byte == 0 {
                continue; // flood NULs never break the token's contiguity
            }
            if byte == self.token[self.progress] {
                self.progress += 1;
                if self.progress == self.token.len() {
                    return true;
                }
            } else if byte == self.token[0] {
                // `Q` occurs only at the token start, so a mismatch restarts
                // cleanly at a fresh token beginning.
                self.progress = 1;
            } else {
                self.progress = 0;
            }
        }
        false
    }
}

/// Self-test of the matcher, run once per scenario: a captured repaint byte
/// sequence (prompt row plus echo line carrying only earlier tokens) must not
/// match the current sample's token, and the token itself — also when split
/// by flood NULs across reads — must match. A token matched before it was sent
/// would fail the run here.
fn matcher_self_test(nonce: u64) {
    let earlier = token(nonce, 0);
    let current = token(nonce, 1);
    let repaint =
        format!("{PINNED_PS1}dd if=/dev/zero {earlier}\x1b[2J\x1b[H{PINNED_PS1}{earlier}");
    let mut matcher = TokenMatcher::new(current.as_bytes());
    assert!(
        !matcher.feed(repaint.as_bytes()),
        "a repaint carrying only earlier tokens must not match the current token"
    );
    assert!(
        !matcher.feed(b"\x00\x00\x00"),
        "flood NULs alone must not match"
    );
    let mut matcher = TokenMatcher::new(current.as_bytes());
    assert!(
        matcher.feed(current.as_bytes()),
        "the sent token must match"
    );
    let mut matcher = TokenMatcher::new(current.as_bytes());
    let bytes = current.as_bytes();
    assert!(!matcher.feed(&bytes[..3]), "a partial token must not match");
    assert!(
        !matcher.feed(b"\x00"),
        "an interleaved flood NUL must not match"
    );
    assert!(
        matcher.feed(&bytes[3..]),
        "the token split by flood NULs must still match contiguously"
    );
}

/// Lowest latency a fresh keystroke-to-echo round trip can take: each proxy
/// pump sleeps [`LINK_DELAY`] per chunk in each direction, so a sample below
/// `2 * LINK_DELAY` was not produced by the token just typed (a stale match)
/// and fails the run.
fn echo_floor() -> Duration {
    LINK_DELAY * 2
}

/// Timeout for one keystroke echo.
///
// Generous: a healthy link echoes in seconds even under the flood, and the
// bound only turns a wedged attach into a failing run.
// `timing-allowed: #2537 a real link drains in real time; the deadline only
// bounds the failure case`.
const ECHO_TIMEOUT: Duration = Duration::from_secs(120);

struct Request;

impl Request {
    fn make(id: &str, m: &str, params: Value) -> ProtocolRequest {
        ProtocolRequest::new(id, m, params).expect("valid test request")
    }
}

/// The test shell with the prompt pinned to [`PINNED_PS1`]: `PS1` is not on the
/// worker environment allowlist, so the prompt is pinned through the shell
/// command itself — the outer `sh -c` sets it and execs an interactive shell.
fn pinned_shell() -> ShellCommand {
    let inner = format!("PS1='{PINNED_PS1}' exec /bin/sh -i");
    ShellCommand::new("/bin/sh", ["-c".to_owned(), inner])
}

/// Directory name, next to the socket, that sessions of a fixture work in.
const WORK_DIR_NAME: &str = "work";

/// The working directory of the sessions served next to `socket`.
fn work_dir(socket: &Path) -> PathBuf {
    socket.with_file_name(WORK_DIR_NAME)
}

async fn governance_service(socket: &Path) -> Arc<HostGovernanceService> {
    let state_root = socket
        .parent()
        .expect("test socket has an isolated parent")
        .join("state");
    Arc::new(
        HostGovernanceService::open(state_root)
            .await
            .expect("open real isolated host-governance service"),
    )
}

/// Binds the daemon's remote listener on loopback with a real worker
/// launcher, returning the TCP address, the session working directory, the
/// shutdown trigger and the joined server task.
async fn spawn_remote_server(
    tag: &str,
) -> (
    SocketAddr,
    PathBuf,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let socket_dir = pohunek_test_support::tempdir_with_prefix(&format!("ph-{tag}-"))
        .expect("create the socket directory");
    std::fs::create_dir(socket_dir.path().join(WORK_DIR_NAME))
        .expect("create the session working directory");
    let socket = socket_dir.path().join("daemon.sock");
    let worker_home_dir =
        pohunek_test_support::tempdir_with_prefix("pw-r-").expect("create the worker home");
    let worker_home = worker_home_dir.path().to_path_buf();
    let worker_environment = SubprocessWorkerEnvironment {
        runtime_home: worker_home.join("runtime"),
        state_home: worker_home.join("state"),
        data_home: worker_home.join("data"),
        config_home: worker_home.join("config"),
        cache_home: worker_home.join("cache"),
        home: worker_home.clone(),
        daemon_socket: socket.clone(),
    };
    let config = SessionRegistryConfig {
        shell_command: pinned_shell(),
        socket_path: Some(socket.clone()),
        worker_runtime_root: Some(worker_environment.runtime_home.join("pohunek/workers")),
        worker_state_root: Some(worker_environment.state_home.join("pohunek/workers")),
        supervision: Some(
            worker_environment
                .supervision(worker_binary())
                .with_environment_source(support::hermetic_environment_source()),
        ),
        ..SessionRegistryConfig::default()
    };
    let registry = SessionRegistry::new_with_launcher_and_inspector(
        config,
        Arc::new(SubprocessWorkerLauncher::new()),
        Arc::new(pohunek_daemon::procwatch::HostInspector::new()),
    );
    let state = DaemonState::new(
        HealthInfo::new("0.0.0"),
        registry,
        governance_service(&socket).await,
        support::overlay_registry(),
        pohunek_daemon::api::OverlaySource::Default,
    );
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback tcp bind");
    let remote = RemoteServer::from_listener(listener, state);
    let addr = remote.local_addr();
    let (tx, rx) = oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        let _fixture_dirs = (socket_dir, worker_home_dir);
        let serve = remote.serve(
            pohunek_daemon::api::ConnectionTasks::new(
                "remote_connections",
                &tokio_util::sync::CancellationToken::new(),
            ),
            async move {
                let _ = rx.await;
            },
        );
        serve.await;
    });
    (addr, work_dir(&socket), tx, handle)
}

/// One direction of the throttling proxy: forwards chunks at the link rate
/// with the link delay.
async fn pump(
    mut reader: tokio::net::tcp::OwnedReadHalf,
    mut writer: tokio::net::tcp::OwnedWriteHalf,
) {
    let mut buffer = vec![0_u8; PROXY_CHUNK_BYTES];
    loop {
        let read = reader.read(&mut buffer).await.expect("proxy read");
        if read == 0 {
            return;
        }
        // The per-chunk delay and the byte-proportional pacing model the
        // constrained link; see the constants for the issue reference.
        // timing-allowed: #2537 the constrained link itself is the subject; the wait is the measurement.
        tokio::time::sleep(LINK_DELAY).await;
        #[allow(
            clippy::cast_precision_loss,
            reason = "read is a chunk size, far below the f64 mantissa"
        )]
        // timing-allowed: #2537 the constrained link itself is the subject; the wait is the measurement.
        tokio::time::sleep(Duration::from_secs_f64(read as f64 / LINK_BYTES_PER_SECOND)).await;
        writer
            .write_all(&buffer[..read])
            .await
            .expect("proxy write");
        writer.flush().await.expect("proxy flush");
    }
}

/// Spawns the throttling proxy in front of `addr` and returns its address.
///
/// Every accepted connection gets its own pump pair, so the control
/// connection and the attach stream are constrained alike.
async fn spawn_proxy(addr: SocketAddr) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("proxy loopback bind");
    let local = listener.local_addr().expect("proxy local address");
    tokio::spawn(async move {
        loop {
            let Ok((client, _)) = listener.accept().await else {
                return;
            };
            let Ok(daemon) = TcpStream::connect(addr).await else {
                return;
            };
            let (client_read, client_write) = client.into_split();
            let (daemon_read, daemon_write) = daemon.into_split();
            tokio::spawn(async move {
                tokio::join!(
                    pump(client_read, daemon_write),
                    pump(daemon_read, client_write)
                );
            });
        }
    });
    local
}

/// Connects a line-framed control client through the proxy.
async fn connect_control(addr: SocketAddr) -> Framed<TcpStream, LinesCodec> {
    let stream = TcpStream::connect(addr).await.expect("control connect");
    Framed::new(stream, LinesCodec::new())
}

/// Sends one request line and reads one response.
async fn exchange(
    framed: &mut Framed<TcpStream, LinesCodec>,
    request: &ProtocolRequest,
) -> Response {
    let line = serde_json::to_string(request).expect("serialize request");
    framed.send(line).await.expect("send");
    let reply = framed
        .next()
        .await
        .expect("a response line")
        .expect("response framing ok");
    serde_json::from_str(&reply).expect("parse response")
}

fn ok_payload(response: Response) -> Value {
    response
        .into_result()
        .unwrap_or_else(|error| panic!("expected ok, got error: {error}"))
}

/// Creates one shell session in `work_dir`.
async fn create_session(
    framed: &mut Framed<TcpStream, LinesCodec>,
    work_dir: &Path,
) -> SessionInfo {
    let request = Request::make(
        "session-new",
        method::SESSION_NEW,
        serde_json::to_value(SessionNewParams {
            client_request_id: None,
            name: None,
            agent: "shell".to_owned(),
            cwd: Some(work_dir.to_path_buf()),
            cols: 80,
            rows: 24,
            project: None,
            repo: None,
            branch: None,
            base_branch: None,
            input: None,
            extended_input_ready_wait: None,
            branch_source: None,
            on_diverged: None,
            input_ack_timeout_ms: None,
            metadata: std::collections::BTreeMap::new(),
            secret_env: protocol::SessionSecretEnv::default(),
            context_package_digest: None,
            fetch_ref: None,
            agent_options: std::collections::BTreeMap::new(),
            skip_repo_hooks: false,
            sandbox: false,
        })
        .expect("serialize params"),
    );
    serde_json::from_value(ok_payload(exchange(framed, &request).await)).expect("session info")
}

/// Sends one keystroke token over the attach stream and returns the time until
/// its echo arrives.
///
/// The matcher state is reset per sample and only fed bytes received after
/// the send, and the token is matched contiguously with flood NULs skipped, so
/// it can straddle chunk boundaries, arrive inside a repaint, or be split by
/// flood bytes. Because the token embeds the run nonce and the sample index,
/// it occurs in no earlier screen content — repaints only re-render earlier
/// tokens — so a stale match is impossible by construction. A sample below
/// the echo floor was a stale match and fails the run.
async fn timed_keystroke(raw: &mut TcpStream, token: &[u8]) -> Duration {
    let mut matcher = TokenMatcher::new(token);
    raw.write_all(token).await.expect("type the marker token");
    raw.flush().await.expect("flush the marker token");
    let start = std::time::Instant::now();
    tokio::time::timeout(ECHO_TIMEOUT, async {
        let mut buffer = [0_u8; 8192];
        loop {
            let read = raw.read(&mut buffer).await.expect("attach read");
            assert_ne!(read, 0, "attach stream closed before the echo arrived");
            if matcher.feed(&buffer[..read]) {
                return;
            }
        }
    })
    .await
    .expect("echo arrives before the deadline");
    let latency = start.elapsed();
    assert!(
        latency >= echo_floor(),
        "a sample below the 2 x LINK_DELAY floor ({latency:?}) fails the run: stale match"
    );
    latency
}

/// Median of a non-empty sample list.
fn median(samples: &mut [Duration]) -> Duration {
    samples.sort();
    samples[samples.len() / 2]
}

/// One attach lifecycle against one session: runs `scenario` with the raw
/// attach stream after the session's foreground command settled.
async fn measure_scenario(name: &str, command: &str, samples: u32, warmup_bytes: usize) {
    let (addr, work_dir, shutdown, handle) = spawn_remote_server(name).await;
    let proxied = spawn_proxy(addr).await;
    let mut control = connect_control(proxied).await;
    let created = create_session(&mut control, &work_dir).await;

    let attach = {
        let request = Request::make(
            "session-attach",
            method::SESSION_ATTACH,
            serde_json::to_value(SessionAttachParams {
                session_id: created.id.clone(),
                initial_dimensions: None,
                origin_session_id: None,
                origin_daemon_id: None,
                origin_worker_id: None,
                ownership: None,
                client_label: None,
                stream_format: None,
                resume: None,
            })
            .expect("serialize attach params"),
        );
        serde_json::from_value::<protocol::SessionAttachResult>(ok_payload(
            exchange(&mut control, &request).await,
        ))
        .expect("attach result")
    };
    let mut raw = TcpStream::connect(proxied)
        .await
        .expect("raw attach connect");
    let header = serde_json::to_string(&protocol::AttachHeader {
        attach: attach.stream_id.clone(),
    })
    .expect("serialize attach header");
    raw.write_all(header.as_bytes())
        .await
        .expect("send attach header");
    raw.write_all(b"\n").await.expect("terminate header");

    // Type the scenario's foreground command on the attach stream, as a
    // remote client would, and wait for its output to settle before timing
    // anything.
    raw.write_all(format!("{command}\n").as_bytes())
        .await
        .expect("type the scenario command");
    raw.flush().await.expect("flush the scenario command");

    // Drain until `warmup_bytes` of output passed (or, for the idle case, a
    // single warm-up keystroke echoed), then time the samples.
    let mut received = 0_usize;
    while received < warmup_bytes {
        let mut buffer = [0_u8; 8192];
        let read = tokio::time::timeout(ECHO_TIMEOUT, raw.read(&mut buffer))
            .await
            .expect("warmup output arrives")
            .expect("warmup read");
        assert_ne!(read, 0, "attach stream closed during warm-up");
        received += read;
    }
    // One warm-up keystroke not counted: proves the echo path works. The
    // matcher self-test fails the run if a token could match before it was
    // sent (a stale repaint byte sequence must not match).
    let nonce = next_nonce();
    matcher_self_test(nonce);
    let warmup = token(nonce, u32::MAX);
    let _ = timed_keystroke(&mut raw, warmup.as_bytes()).await;

    let mut latencies = Vec::with_capacity(samples as usize);
    for index in 0..samples {
        let sample_token = token(nonce, index);
        let latency = timed_keystroke(&mut raw, sample_token.as_bytes()).await;
        eprintln!(
            "scenario={name} sample={index} latency_ms={}",
            latency.as_millis()
        );
        latencies.push(latency);
    }
    let min = *latencies.iter().min().expect("samples");
    let min_sample = latencies
        .iter()
        .position(|latency| *latency == min)
        .expect("samples");
    let max = *latencies.iter().max().expect("samples");
    let half = median(&mut latencies);
    eprintln!(
        "RESULT scenario={name} link_bps={LINK_BYTES_PER_SECOND} delay_ms={} samples={samples} \
         min_ms={} min_sample={min_sample} median_ms={} max_ms={}",
        LINK_DELAY.as_millis(),
        min.as_millis(),
        half.as_millis(),
        max.as_millis()
    );

    // Stop the flood and the session so the fixture does not leak processes.
    raw.write_all(&[0x03]).await.expect("interrupt the flood");
    let stop = Request::make(
        "session-stop",
        method::SESSION_STOP,
        serde_json::to_value(&created.id).expect("serialize id"),
    );
    let _: SessionStopResult =
        serde_json::from_value(ok_payload(exchange(&mut control, &stop).await))
            .expect("stop result");
    let _ = shutdown.send(());
    let _ = handle.await;
}

/// The recorded measurement: idle baseline against flood, both over the same
/// constrained link. Results go to stderr; post them on issue #2537.
#[tokio::test]
#[ignore = "measurement; run with --run-ignored only --no-capture (docs/development.md, Benchmarks)"]
async fn measure_keystroke_echo_latency_under_flood() {
    // Idle: `cat` keeps the session in foreground with the PTY echo on, and
    // produces no output of its own. One marker keystroke as warm-up.
    measure_scenario("idle", "cat", IDLE_SAMPLES, 0).await;
    // Flood: `dd` writes NUL bytes forever; the marker tokens never appear in
    // the flood, and the pipeline fills during the warm-up.
    measure_scenario(
        "flood",
        "dd if=/dev/zero bs=65536 count=1000000",
        FLOOD_SAMPLES,
        FLOOD_WARMUP_BYTES,
    )
    .await;
}
