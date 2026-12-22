//! A real `pohunek-sessiond` runs its async work on one thread and still
//! serves a busy session (issue #2753).
//!
//! The worker serves one session, so it needs no executor thread per CPU: its
//! threads are the runtime thread, the log writer, the PTY reader and the
//! child waiter (plus the transient held-echo helper and the blocking pool).
//! One scenario takes that inventory from `/proc/<pid>/task`; the other drives
//! attach input, control input, inspect, resize and a second attach stream at
//! once against a PTY that floods output, which a blocking call on the only
//! runtime thread would stall.
//!
//! The daemon side is an in-process `SessionRegistry` over the subprocess
//! launcher, so the worker is the shipped binary (`POHUNEK_WORKER_BIN` or the
//! one beside the test executable).

// Rust guideline compliant 2026-12-09

#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use pohunek_daemon::runtime::{
    DataStream, EnvironmentSource, SubprocessWorkerEnvironment, SubprocessWorkerLauncher,
};
use pohunek_daemon::session::{
    RedeemedRuntime, SessionRegistry, SessionRegistryConfig, ShellCommand,
};
use pohunek_test_support::env::TestEnv;
use pohunek_test_support::process_env::ProcessEnv;
use pohunek_test_support::wait::{guard, wait_until};
use pohunek_test_support::worker_binary;
use pohunek_worker_protocol::{
    read_frame, write_frame, DataFrame, FrameHeader, FrameKind, StreamId, Version,
    WorkerInstanceId, WriteId,
};
use protocol::{
    AttachOwnership, AttachStreamFormat, SessionAttachParams, SessionId, SessionInputParams,
    SessionNewParams, SessionState, ENV_DAEMON_ID, ENV_SESSION_ID,
};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::watch;

#[path = "../src/procwatch/readable_host.rs"]
mod readable_host;

/// Name Tokio gives a runtime thread unless the builder names it
/// (`Builder::thread_name`).
const TOKIO_DEFAULT_COMM: &str = "tokio-rt-worker";

/// Thread name of the worker's blocking pool (`pohunek-sessiond`'s
/// `BLOCKING_THREAD_NAME`). Its size follows the blocking work in flight, not
/// the CPU count, and an idle pool thread exits after Tokio's keep-alive.
const BLOCKING_COMM: &str = "sessiond-block";

/// Threads of a worker outside its blocking pool: the runtime thread, the log
/// writer, the PTY reader, the child waiter and the held-echo helper.
const MAX_DEDICATED_THREADS: usize = 5;

/// Blocking-pool threads the inventory scenario allows: its blocking work (a
/// journal write, an input write, a handshake write) is a few tasks at once,
/// so a pool that grows with the CPU count, as executor threads would, exceeds
/// it on any host with more CPUs.
const MAX_BLOCKING_THREADS: usize = 4;

/// File the session's root appends every byte of PTY input to.
const TYPED_FILE: &str = "typed";

/// Rounds of concurrent requests the flood scenario sends at least.
const ROUNDS: usize = 8;

/// Output bytes the viewer stream must receive while the requests run; the
/// request loops keep going until it has, so the relay is proven concurrent.
const MIN_VIEWER_BYTES: u64 = 64 * 1024;

/// Two terminal sizes the resize task alternates between.
const SIZES: [(u16, u16); 2] = [(100, 30), (80, 24)];

/// A session on a real worker process, read through a hermetic host.
struct Fixture {
    env: TestEnv,
    _launcher: Arc<SubprocessWorkerLauncher>,
    registry: SessionRegistry,
    id: SessionId,
    worker: u32,
}

impl Fixture {
    /// Starts a session whose root runs `script` under `/bin/sh -c` in the
    /// fixture's working directory.
    async fn start(name: &str, script: &str) -> Self {
        let env = TestEnv::new().expect("create the test environment");
        let launcher = Arc::new(SubprocessWorkerLauncher::new());
        let worker_environment = SubprocessWorkerEnvironment {
            runtime_home: env.runtime_dir().to_path_buf(),
            state_home: env.state_home().to_path_buf(),
            data_home: env.data_home().to_path_buf(),
            config_home: env.config_home().to_path_buf(),
            cache_home: env.cache_home().to_path_buf(),
            home: env.home().to_path_buf(),
            daemon_socket: env.root().join("daemon.sock"),
        };
        let config = SessionRegistryConfig {
            shell_command: ShellCommand::new("/bin/sh", ["-c", script]),
            worker_runtime_root: Some(worker_environment.runtime_home.join("pohunek/workers")),
            worker_state_root: Some(worker_environment.state_home.join("pohunek/workers")),
            supervision: Some(
                worker_environment
                    .supervision(worker_binary())
                    .with_environment_source(EnvironmentSource::fixed(env.environment().clone())),
            ),
            ..SessionRegistryConfig::default()
        };
        let registry = SessionRegistry::new_with_launcher_and_inspector(
            config,
            Arc::<SubprocessWorkerLauncher>::clone(&launcher),
            Arc::new(readable_host::ReadableHost::new()),
        );
        let created = {
            // A test run inside a pohunek session must not stamp the worker
            // with that session's markers.
            let mut process_env = ProcessEnv::lock();
            process_env.remove(ENV_DAEMON_ID).remove(ENV_SESSION_ID);
            registry
                .create(SessionNewParams {
                    client_request_id: None,
                    name: Some(name.to_owned()),
                    agent: "shell".to_owned(),
                    cwd: Some(env.cwd().to_path_buf()),
                    cols: SIZES[1].0,
                    rows: SIZES[1].1,
                    project: None,
                    repo: None,
                    branch: None,
                    base_branch: None,
                    input: None,
                    extended_input_ready_wait: None,
                    branch_source: None,
                    on_diverged: None,
                    input_ack_timeout_ms: None,
                    metadata: BTreeMap::new(),
                    secret_env: protocol::SessionSecretEnv::default(),
                    context_package_digest: None,
                    fetch_ref: None,
                    agent_options: BTreeMap::new(),
                    skip_repo_hooks: false,
                    sandbox: false,
                })
                .await
                .expect("create the session")
        };
        let worker = launcher
            .worker_process_id(&created.id.0)
            .await
            .expect("the session runs on a worker process");
        Self {
            env,
            _launcher: launcher,
            registry,
            id: created.id,
            worker,
        }
    }

    /// Mints and redeems one framed attach with `ownership`.
    async fn attach(&self, label: &str, ownership: AttachOwnership) -> DataStream {
        let minted = self
            .registry
            .attach(&SessionAttachParams {
                session_id: self.id.clone(),
                initial_dimensions: None,
                origin_session_id: None,
                origin_daemon_id: None,
                origin_worker_id: None,
                ownership: Some(ownership),
                client_label: Some(label.to_owned()),
                stream_format: Some(AttachStreamFormat::Framed),
                resume: None,
            })
            .await
            .expect("mint the attach");
        let attach = self
            .registry
            .redeem_attach(&minted.stream_id)
            .await
            .expect("redeem the attach");
        let RedeemedRuntime::Worker(data) = attach.runtime;
        data
    }

    /// Text the session's root has read from its PTY so far.
    fn typed(&self) -> String {
        std::fs::read(self.env.cwd().join(TYPED_FILE))
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default()
    }

    async fn stop(&self) {
        guard("the session stops", Box::pin(self.registry.stop(&self.id)))
            .await
            .expect("stop the session");
    }
}

/// Names of the threads of `pid`, as `/proc/<pid>/task/<tid>/comm` reports them.
fn thread_names(pid: u32) -> Vec<String> {
    let tasks = Path::new("/proc").join(pid.to_string()).join("task");
    std::fs::read_dir(&tasks)
        .expect("list the worker's threads")
        .filter_map(|entry| {
            let comm = entry.expect("thread entry").path().join("comm");
            // A thread that exited between the listing and the read is gone.
            std::fs::read_to_string(comm)
                .ok()
                .map(|name| name.trim_end().to_owned())
        })
        .collect()
}

/// Reads every frame of `reader` until the stream ends or `stop` is set,
/// adding the output payload bytes to `bytes`.
async fn drain(mut reader: OwnedReadHalf, bytes: Arc<AtomicU64>, mut stop: watch::Receiver<bool>) {
    loop {
        tokio::select! {
            _ = stop.wait_for(|stopped| *stopped) => return,
            frame = read_frame(&mut reader) => {
                let Ok(Some(frame)) = frame else { return };
                let (header, payload) = frame.into_parts();
                if matches!(header.kind, FrameKind::Output { .. } | FrameKind::Replay { .. }) {
                    bytes.fetch_add(
                        u64::try_from(payload.len()).expect("payload length fits u64"),
                        Ordering::Relaxed,
                    );
                }
            }
        }
    }
}

/// What an input frame on one attach stream names.
struct AttachIdentity {
    version: Version,
    stream_id: StreamId,
    worker_instance_id: WorkerInstanceId,
}

/// Splits an attach into its identity and its socket halves.
fn split(data: DataStream) -> (AttachIdentity, OwnedReadHalf, OwnedWriteHalf) {
    let DataStream {
        stream,
        version,
        stream_id,
        worker_instance_id,
        ..
    } = data;
    let (reader, writer) = stream.into_split();
    (
        AttachIdentity {
            version,
            stream_id,
            worker_instance_id,
        },
        reader,
        writer,
    )
}

/// Writes one raw PTY input chunk as the attach's input number `sequence`.
///
/// The worker accepts only the next stream-scoped sequence, starting at 1.
async fn send_input(
    writer: &mut OwnedWriteHalf,
    attach: &AttachIdentity,
    sequence: usize,
    bytes: &[u8],
) {
    let write_id =
        WriteId::new(format!("attach-{}-{sequence}", attach.stream_id)).expect("write id");
    let frame = DataFrame::new(
        FrameHeader {
            version: attach.version,
            stream_id: attach.stream_id.clone(),
            worker_instance_id: attach.worker_instance_id.clone(),
            kind: FrameKind::Input { write_id },
        },
        bytes.to_vec(),
    )
    .expect("valid input frame");
    write_frame(writer, &frame)
        .await
        .expect("input frame written");
}

/// Sends control input, inspects and resizes through the daemon side at once,
/// each in a loop that runs while `more` holds for its round number.
async fn control_requests(fixture: &Fixture, more: &(impl Fn(usize) -> bool + Sync)) {
    let control_input = async {
        let mut round = 0;
        while more(round) {
            fixture
                .registry
                .input(SessionInputParams {
                    session_id: fixture.id.clone(),
                    text: format!("C{round}Z"),
                    wait: None,
                })
                .await
                .expect("control input is answered under the flood");
            round += 1;
        }
    };
    let inspects = async {
        let mut round = 0;
        while more(round) {
            let info = fixture
                .registry
                .inspect(&fixture.id)
                .await
                .expect("inspect is answered under the flood");
            assert_eq!(info.state, SessionState::Running);
            round += 1;
        }
    };
    let resizes = async {
        let mut round = 0;
        while more(round) {
            let (cols, rows) = SIZES[round % SIZES.len()];
            fixture
                .registry
                .resize(&fixture.id, cols, rows)
                .await
                .expect("resize is answered under the flood");
            round += 1;
        }
    };
    tokio::join!(control_input, inspects, resizes);
}

#[tokio::test]
async fn a_session_worker_runs_no_executor_thread_per_cpu() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::start(
        "worker-thread-inventory",
        &format!("stty raw -echo; exec cat > {TYPED_FILE}"),
    )
    .await;
    // Every lazily started thread is up once an attach, an input and an
    // inspect have been served.
    let attach = fixture.attach("inventory", AttachOwnership::Auto).await;
    let (attach, reader, mut writer) = split(attach);
    let (stop_tx, stop_rx) = watch::channel(false);
    let drained = tokio::spawn(drain(reader, Arc::new(AtomicU64::new(0)), stop_rx));
    send_input(&mut writer, &attach, 1, b"inventory-mark").await;
    wait_until("the root reads the attach input", || async {
        fixture.typed().contains("inventory-mark").then_some(())
    })
    .await;
    assert_eq!(
        fixture
            .registry
            .inspect(&fixture.id)
            .await
            .expect("inspect")
            .state,
        SessionState::Running
    );

    let threads = thread_names(fixture.worker);
    let parallelism = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let executor = threads
        .iter()
        .filter(|name| name.as_str() == TOKIO_DEFAULT_COMM)
        .count();
    let blocking = threads
        .iter()
        .filter(|name| name.as_str() == BLOCKING_COMM)
        .count();
    let dedicated = threads.len() - blocking;
    assert_eq!(
        executor, 0,
        "the worker runs no default-named executor thread ({parallelism} CPUs): {threads:?}"
    );
    assert!(
        dedicated <= MAX_DEDICATED_THREADS,
        "the worker's threads outside its blocking pool stay at most \
         {MAX_DEDICATED_THREADS} on {parallelism} CPUs: {threads:?}"
    );
    // A multi-thread runtime names its executor threads like the pool, so the
    // pool bound is what catches one per CPU; it can only on a host with more
    // CPUs than the bound.
    assert!(
        blocking <= MAX_BLOCKING_THREADS,
        "the worker's blocking pool stays at most {MAX_BLOCKING_THREADS} threads \
         on {parallelism} CPUs: {threads:?}"
    );
    if parallelism <= MAX_BLOCKING_THREADS {
        eprintln!(
            "{parallelism} CPUs do not exceed the pool bound of {MAX_BLOCKING_THREADS}: \
             an executor thread per CPU would go unnoticed on this host"
        );
    }

    stop_tx.send_replace(true);
    drained.await.expect("the drain joins");
    fixture.stop().await;
}

#[tokio::test]
async fn a_single_thread_worker_serves_concurrent_requests_under_an_output_flood() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    // `yes` floods the PTY for the whole scenario while `cat` records every
    // input byte, so delivery is checked off the output stream.
    let fixture = Fixture::start(
        "worker-flood-concurrency",
        &format!("stty raw -echo; yes flood-flood-flood & exec cat > {TYPED_FILE}"),
    )
    .await;
    let owner = fixture.attach("owner", AttachOwnership::Auto).await;
    let viewer = fixture.attach("viewer", AttachOwnership::Viewer).await;
    let (owner, owner_reader, mut owner_writer) = split(owner);
    let (_viewer, viewer_reader, _viewer_writer) = split(viewer);
    let (stop_tx, stop_rx) = watch::channel(false);
    let owner_bytes = Arc::new(AtomicU64::new(0));
    let viewer_bytes = Arc::new(AtomicU64::new(0));
    let owner_drain = tokio::spawn(drain(
        owner_reader,
        Arc::clone(&owner_bytes),
        stop_rx.clone(),
    ));
    let viewer_drain = tokio::spawn(drain(viewer_reader, Arc::clone(&viewer_bytes), stop_rx));
    wait_until("the flood reaches the viewer", || async {
        (viewer_bytes.load(Ordering::Relaxed) > 0).then_some(())
    })
    .await;
    let viewer_before = viewer_bytes.load(Ordering::Relaxed);

    // Every request loop runs at least `ROUNDS` times and until the viewer has
    // received `MIN_VIEWER_BYTES` of the flood, so the relay and the requests
    // overlap for the whole measured window.
    let relayed = AtomicBool::new(false);
    let more = |round: usize| round < ROUNDS || !relayed.load(Ordering::Relaxed);
    let relay = async {
        wait_until(
            "the viewer receives the flood during the requests",
            || async {
                (viewer_bytes.load(Ordering::Relaxed) - viewer_before >= MIN_VIEWER_BYTES)
                    .then_some(())
            },
        )
        .await;
        relayed.store(true, Ordering::Relaxed);
    };
    let attach_input = async {
        let mut round = 0;
        while more(round) {
            send_input(
                &mut owner_writer,
                &owner,
                round + 1,
                format!("A{round}Z").as_bytes(),
            )
            .await;
            round += 1;
        }
    };
    guard(
        "every concurrent request is answered while the flood is relayed",
        Box::pin(async {
            tokio::join!(relay, attach_input, control_requests(&fixture, &more));
        }),
    )
    .await;
    wait_until("the root reads every attach and control input", || async {
        let typed = fixture.typed();
        (0..ROUNDS)
            .all(|round| {
                typed.contains(&format!("A{round}Z")) && typed.contains(&format!("C{round}Z"))
            })
            .then_some(())
    })
    .await;
    assert!(
        owner_bytes.load(Ordering::Relaxed) > 0,
        "the owner stream relays the flood as well"
    );

    stop_tx.send_replace(true);
    owner_drain.await.expect("the owner drain joins");
    viewer_drain.await.expect("the viewer drain joins");
    fixture.stop().await;
}

/// Sessions the measurement starts, the example of issue #2753.
const MEASURED_SESSIONS: usize = 20;

/// Wait past Tokio's 10 s keep-alive of an idle blocking-pool thread, so the
/// idle sample holds only the threads a quiet worker keeps.
const POOL_KEEP_ALIVE_MARGIN: std::time::Duration = std::time::Duration::from_secs(12);

/// `Threads`, `VmRSS` and `VmHWM` (KiB) of `pid` from `/proc/<pid>/status`.
fn status_sample(pid: u32) -> (u64, u64, u64) {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).expect("worker status");
    let field = |name: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or_else(|| panic!("{name} in /proc/{pid}/status"))
    };
    (field("Threads:"), field("VmRSS:"), field("VmHWM:"))
}

/// Prints min, median, max and total of one column of the samples.
fn report(label: &str, values: &mut [u64]) {
    values.sort_unstable();
    let total: u64 = values.iter().sum();
    eprintln!(
        "{label}: min {} median {} max {} total {total}",
        values[0],
        values[values.len() / 2],
        values[values.len() - 1]
    );
}

/// The recorded measurement of D4: per-session worker threads and RSS after a
/// served attach input and again once the worker is idle. Results go to
/// stderr; run it once with each worker binary through `POHUNEK_WORKER_BIN`
/// and post the numbers on issue #2753.
#[tokio::test]
#[ignore = "measurement; run with --run-ignored only --no-capture (docs/development.md, Benchmarks)"]
async fn measure_worker_threads_and_rss_per_session() {
    let mut fixtures = Vec::with_capacity(MEASURED_SESSIONS);
    let mut active = Vec::with_capacity(MEASURED_SESSIONS);
    for index in 0..MEASURED_SESSIONS {
        let fixture = Fixture::start(
            &format!("worker-measure-{index}"),
            &format!("stty raw -echo; exec cat > {TYPED_FILE}"),
        )
        .await;
        let attach = fixture.attach("measure", AttachOwnership::Auto).await;
        let (attach, reader, mut writer) = split(attach);
        let (stop_tx, stop_rx) = watch::channel(false);
        let drained = tokio::spawn(drain(reader, Arc::new(AtomicU64::new(0)), stop_rx));
        send_input(&mut writer, &attach, 1, b"measure-mark").await;
        wait_until("the root reads the attach input", || async {
            fixture.typed().contains("measure-mark").then_some(())
        })
        .await;
        active.push(status_sample(fixture.worker));
        stop_tx.send_replace(true);
        drained.await.expect("the drain joins");
        fixtures.push(fixture);
    }
    // timing-allowed: #2753 the idle sample is defined by the pool keep-alive having elapsed
    tokio::time::sleep(POOL_KEEP_ALIVE_MARGIN).await;
    let idle: Vec<_> = fixtures
        .iter()
        .map(|fixture| status_sample(fixture.worker))
        .collect();

    eprintln!(
        "worker {} on {} CPUs, {MEASURED_SESSIONS} sessions",
        worker_binary().display(),
        std::thread::available_parallelism().map_or(1, std::num::NonZero::get)
    );
    for (name, samples) in [("active", &active), ("idle", &idle)] {
        report(
            &format!("{name} threads"),
            &mut samples.iter().map(|sample| sample.0).collect::<Vec<_>>(),
        );
        report(
            &format!("{name} VmRSS KiB"),
            &mut samples.iter().map(|sample| sample.1).collect::<Vec<_>>(),
        );
        report(
            &format!("{name} VmHWM KiB"),
            &mut samples.iter().map(|sample| sample.2).collect::<Vec<_>>(),
        );
    }
    let mut names = thread_names(fixtures[0].worker);
    names.sort();
    eprintln!("idle thread names of one worker: {names:?}");
    for fixture in &fixtures {
        fixture.stop().await;
    }
}

/// Window over which the relay measurement counts flood bytes.
const RELAY_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);

/// The recorded relay measurement: output bytes per second one worker relays
/// to an owner and a viewer stream while its PTY floods, with control
/// requests running beside them. Results go to stderr; run it once with each
/// worker binary through `POHUNEK_WORKER_BIN`.
#[tokio::test]
#[ignore = "measurement; run with --run-ignored only --no-capture (docs/development.md, Benchmarks)"]
async fn measure_flood_relay_throughput() {
    let fixture = Fixture::start(
        "worker-measure-relay",
        &format!("stty raw -echo; yes flood-flood-flood & exec cat > {TYPED_FILE}"),
    )
    .await;
    let owner = fixture.attach("owner", AttachOwnership::Auto).await;
    let viewer = fixture.attach("viewer", AttachOwnership::Viewer).await;
    let (_owner, owner_reader, _owner_writer) = split(owner);
    let (_viewer, viewer_reader, _viewer_writer) = split(viewer);
    let (stop_tx, stop_rx) = watch::channel(false);
    let owner_bytes = Arc::new(AtomicU64::new(0));
    let viewer_bytes = Arc::new(AtomicU64::new(0));
    let owner_drain = tokio::spawn(drain(
        owner_reader,
        Arc::clone(&owner_bytes),
        stop_rx.clone(),
    ));
    let viewer_drain = tokio::spawn(drain(viewer_reader, Arc::clone(&viewer_bytes), stop_rx));
    wait_until("the flood reaches the viewer", || async {
        (viewer_bytes.load(Ordering::Relaxed) > 0).then_some(())
    })
    .await;
    let owner_before = owner_bytes.load(Ordering::Relaxed);
    let viewer_before = viewer_bytes.load(Ordering::Relaxed);
    let started = tokio::time::Instant::now();
    let mut inspects = 0_u64;
    while started.elapsed() < RELAY_WINDOW {
        fixture
            .registry
            .inspect(&fixture.id)
            .await
            .expect("inspect is answered under the flood");
        inspects += 1;
    }
    let seconds = started.elapsed().as_secs_f64();
    let per_second =
        |count: u64| f64::from(u32::try_from(count).expect("a window's count fits u32")) / seconds;
    let mebibyte = 1024.0 * 1024.0;
    eprintln!(
        "worker {}: owner {:.1} MiB/s, viewer {:.1} MiB/s, {:.0} inspects/s over {seconds:.1} s",
        worker_binary().display(),
        per_second(owner_bytes.load(Ordering::Relaxed) - owner_before) / mebibyte,
        per_second(viewer_bytes.load(Ordering::Relaxed) - viewer_before) / mebibyte,
        per_second(inspects),
    );
    stop_tx.send_replace(true);
    owner_drain.await.expect("the owner drain joins");
    viewer_drain.await.expect("the viewer drain joins");
    fixture.stop().await;
}
