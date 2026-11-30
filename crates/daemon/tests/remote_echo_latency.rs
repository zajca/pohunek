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
//! cargo nextest run --release -p pohunek-daemon --test remote_echo_latency --run-ignored only --no-capture
//! ```
//!
//! Each timed keystroke is a per-sample marker pair (see [`marker`]): its echo
//! must arrive before `ECHO_TIMEOUT` and at or above the `2 x LINK_DELAY`
//! floor, so a stale match of an earlier sample's echo is rejected instead of
//! under-reporting. The numbers are the result. Post them on issue #2537.
//!
//! Recorded results (D1 of issue #2537): three full runs at 0bdf6dd76 on an
//! idle AMD Ryzen 9 9900X (12C/24T, Linux 7.3.6-arch1 `x86_64`, rustc 1.99.0)
//! over this link (1 MiB/s per direction, 20 ms per chunk; 30 idle and 10
//! flood marker keystrokes after an 8 MiB flood warm-up). The idle baseline
//! echoes in 43-45 ms; under the flood the per-run maxima varied between 11.4
//! and 12.0 s (single-sample minimum 244 ms). Earlier runs that posted 39-671
//! ms flood values matched stale marker bytes carried by repaints and
//! under-reported; the per-sample marker pair and the floor fixed that.

mod support;

use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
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
use pohunek_daemon::session::{SessionRegistry, SessionRegistryConfig};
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

/// First byte of every keystroke marker: `!`. It is printable, so unlike a
/// control byte it survives the terminal-snapshot repaint the attach switches
/// to when its queue overflows under the flood (a repaint renders screen
/// cells, so a TAB echo would be dropped with the queued flood and never
/// reach the client). At the same time `!` appears in neither the prompt, nor
/// the typed command line, nor any escape sequence a repaint emits, so the
/// only `!` bytes in the stream are the markers' own.
const MARKER_PREFIX: u8 = b'!';

/// Second byte of the marker of sample `index`: cycles over the printable
/// ASCII range so every sample of a scenario gets a distinct marker pair.
fn marker_byte(index: u32) -> u8 {
    const FIRST: u8 = b'!';
    const LAST: u8 = 0x7E;
    const PRINTABLE: u32 = (LAST - FIRST + 1) as u32;
    FIRST + (index % PRINTABLE) as u8
}

/// The marker pair typed as the keystroke of sample `index`.
fn marker(index: u32) -> [u8; 2] {
    [MARKER_PREFIX, marker_byte(index)]
}

/// The warm-up marker: a `!` space pair, distinct from every sample marker.
const WARMUP_MARKER: [u8; 2] = [MARKER_PREFIX, b' '];

/// Lowest latency a fresh keystroke-to-echo round trip can take: each proxy
/// pump sleeps [`LINK_DELAY`] per chunk in each direction, so an echo that
/// arrives below `2 * LINK_DELAY` was not produced by the marker just typed
/// (a stale match), and the sample is rejected.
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
        shell_command: support::hermetic_shell(),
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
        })
        .expect("serialize params"),
    );
    serde_json::from_value(ok_payload(exchange(framed, &request).await)).expect("session info")
}

/// Sends one keystroke marker over the attach stream and returns the time
/// until its echo arrives.
///
/// The scanner matches the marker pair in order, never contiguously: the flood
/// and the echo share the stream, so flood bytes can interleave between the
/// two echo bytes, and the pair can straddle chunk boundaries or arrive inside
/// a repaint. Because the marker prefix occurs nowhere else, the first prefix
/// byte after the previous sample's match is the current marker's own, and
/// only the current sample's second byte can complete the pair — an echo of
/// an earlier sample still queued behind the flood can never match. A sample
/// that arrives below the echo floor was a stale match and is rejected.
async fn timed_keystroke(raw: &mut TcpStream, marker: [u8; 2]) -> Duration {
    raw.write_all(&marker).await.expect("type the marker");
    raw.flush().await.expect("flush the marker");
    let start = std::time::Instant::now();
    tokio::time::timeout(ECHO_TIMEOUT, async {
        let mut seen = 0_usize;
        let mut buffer = [0_u8; 8192];
        loop {
            let read = raw.read(&mut buffer).await.expect("attach read");
            assert_ne!(read, 0, "attach stream closed before the echo arrived");
            for &byte in &buffer[..read] {
                if byte == marker[seen] {
                    seen += 1;
                    if seen == marker.len() {
                        return;
                    }
                }
            }
        }
    })
    .await
    .expect("echo arrives before the deadline");
    let latency = start.elapsed();
    assert!(
        latency >= echo_floor(),
        "echo of the marker arrived in {latency:?}, below the 2 x LINK_DELAY floor: stale match"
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
    // One warm-up keystroke not counted: proves the echo path works.
    let _ = timed_keystroke(&mut raw, WARMUP_MARKER).await;

    let mut latencies = Vec::with_capacity(samples as usize);
    for index in 0..samples {
        let latency = timed_keystroke(&mut raw, marker(index)).await;
        eprintln!(
            "scenario={name} sample={index} latency_ms={}",
            latency.as_millis()
        );
        latencies.push(latency);
    }
    let min = *latencies.iter().min().expect("samples");
    let max = *latencies.iter().max().expect("samples");
    let half = median(&mut latencies);
    eprintln!(
        "RESULT scenario={name} link_bps={LINK_BYTES_PER_SECOND} delay_ms={} samples={samples} \
         min_ms={} median_ms={} max_ms={}",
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
    // Flood: `dd` writes NUL bytes forever; the marker pairs never appear in
    // the flood, and the pipeline fills during the warm-up.
    measure_scenario(
        "flood",
        "dd if=/dev/zero bs=65536 count=1000000",
        FLOOD_SAMPLES,
        FLOOD_WARMUP_BYTES,
    )
    .await;
}
