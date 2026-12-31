//! Heavy-shard registry adoption, reconnect, and release scenarios over `SimNetwork`.
//!
//! Each scenario runs a real `SessionRegistry` backed by [`SimWorkerLauncher`],
//! a real `ReadableHost`, and an idle `pohunek_test_support::hold` child in a
//! real PTY. Because a real child process is spawned, `.config/nextest.toml`
//! routes this module to `profile.heavy` with `retries = 0`.
//!
//! [`AutoAdvanceInhibitor`] is held during setup (`create` / `Initialize`) and
//! teardown (`stop` / `shutdown` / `retire_all`) so the paused Tokio clock
//! never auto-advances past real child-process waits; it is released during the
//! simulated protocol phase so retry and reconnect timers advance on virtual
//! time.

// Rust guideline compliant 2026-06-26

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use pohunek_daemon_store::Store;
use pohunek_test_support::process_env::{in_own_process, ProcessEnv};
use pohunek_test_support::time::AutoAdvanceInhibitor;
use pohunek_test_support::wait::{guard, wait_until};
use pohunek_worker_protocol::sim::{
    parse_seeds, step_hash, CutMode, Direction, Fault, FaultPlan, FrameTrace, SimNetwork,
};
use protocol::{RuntimeState, SessionId, SessionInfo, SessionNewParams};

use crate::procwatch::readable_host::ReadableHost;
use crate::procwatch::ProcessInspector;
use crate::runtime::{
    SimWorkerLauncher, SubprocessWorkerEnvironment, Worker, WorkerDialer, WorkerLauncher,
};
use crate::session::{SessionRegistry, SessionRegistryConfig};

use super::{configured_seeds, format_failure, seeded_chunk_plan};

/// Generous connect deadline for adoption and reconnect under chunked delivery.
const SIM_CONNECT_DEADLINE: Duration = Duration::from_secs(10);

/// Sweep grace for test fixtures.
const SIM_SWEEP_GRACE: Duration = Duration::from_millis(300);

/// Name of the tracing event emitted when a forwarded active-identity operation fails.
const FORWARD_FAILED_EVENT: &str = "session.active_identity.forward_failed";

/// Exact message emitted when a release forward fails after the request left.
const RELEASE_FORWARD_FAILED: &str = "forwarding an active-agent release failed; the daemon ends a memory claim and leaves a claim the worker journaled to the worker's journal";

/// Fixed test seed for `R8` replay checks.
const R8_EXPLICIT_SEED: u64 = 0x2640_cafe;

/// Tracing layer capturing `session.active_identity.forward_failed` messages on the test thread.
#[derive(Clone, Default)]
struct ForwardFailedLog(
    Arc<std::sync::Mutex<Vec<String>>>,
    Arc<std::sync::Mutex<Vec<String>>>,
);

impl ForwardFailedLog {
    fn install(&self) -> tracing::subscriber::DefaultGuard {
        use tracing_subscriber::layer::SubscriberExt as _;
        static ANCHOR: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
        ANCHOR.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new()));
        tracing::subscriber::set_default(tracing_subscriber::registry().with(self.clone()))
    }

    fn messages(&self) -> Vec<String> {
        self.0.lock().expect("forward failure log").clone()
    }

    fn trace(&self) -> String {
        let events = self.1.lock().expect("event trace").join("\n  ");
        format!(
            "test thread {:?}; events seen:\n  {events}",
            std::thread::current().id()
        )
    }
}

#[derive(Default)]
struct LoggedMessage(String);

impl tracing::field::Visit for LoggedMessage {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ForwardFailedLog {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut message = LoggedMessage::default();
        event.record(&mut message);
        self.1.lock().expect("event trace").push(format!(
            "{} {} on {:?}: {}",
            event.metadata().level(),
            event.metadata().name(),
            std::thread::current().id(),
            message.0
        ));
        if event.metadata().name() == FORWARD_FAILED_EVENT {
            self.0.lock().expect("forward failure log").push(message.0);
        }
    }
}

struct SimRegistryFixture {
    registry: Option<SessionRegistry>,
    launcher: Arc<SimWorkerLauncher>,
    network: SimNetwork,
    root: PathBuf,
    runtime_root: PathBuf,
    state_root: PathBuf,
    agents_dir: PathBuf,
    /// Declared last so `ScopeReaper` ends any surviving `hold` process after
    /// `registry` and `launcher` drop, while the directory still exists.
    _root: crate::test_support::ScopedDir,
}

impl Drop for SimRegistryFixture {
    fn drop(&mut self) {
        self.launcher.abort_all();
    }
}

impl SimRegistryFixture {
    fn new(seed: u64, plan: FaultPlan) -> Self {
        let root_dir = crate::test_support::scoped_dir("ps-");
        let root = root_dir.to_path_buf();
        let runtime_root = root.join("r");
        let state_root = root.join("s");
        let agents_dir = root.join("agents");
        std::fs::create_dir_all(&agents_dir).expect("create agents dir");
        let profile = format!(
            "base = \"codex\"\nprogram = \"/bin/sh\"\nargs = [\"-c\", {:?}]\n",
            format!("exec {}", pohunek_test_support::hold::shell_words())
        );
        std::fs::write(
            agents_dir.join("codex-agent.toml"),
            crate::agent::host::fixture::pin_official_base(&profile),
        )
        .expect("write codex-agent profile");

        let network = SimNetwork::new(seed, plan);
        let launcher = Arc::new(SimWorkerLauncher::new(
            runtime_root.clone(),
            state_root.clone(),
            network.clone(),
        ));
        let registry = build_registry(
            &root,
            &runtime_root,
            &state_root,
            &agents_dir,
            &network,
            &launcher,
        );
        Self {
            registry: Some(registry),
            launcher,
            network,
            root,
            runtime_root,
            state_root,
            agents_dir,
            _root: root_dir,
        }
    }

    fn registry(&self) -> &SessionRegistry {
        self.registry
            .as_ref()
            .expect("initial registry is still alive")
    }

    fn restart_registry(&self) -> SessionRegistry {
        build_registry(
            &self.root,
            &self.runtime_root,
            &self.state_root,
            &self.agents_dir,
            &self.network,
            &self.launcher,
        )
    }

    async fn create_codex_session(&self) -> SessionInfo {
        let trace_start = self.network.trace_len();
        let inhibitor = AutoAdvanceInhibitor::new();
        let created = guard(
            "create simulated codex session",
            Box::pin(self.registry().create(SessionNewParams {
                agent: "codex-agent".to_owned(),
                cwd: Some(self.root.clone()),
                cols: 80,
                rows: 24,
                ..Default::default()
            })),
        )
        .await
        .expect("create simulated codex session");
        // Park open_detector_output's FrameKind::Open frame and the watcher's
        // initial post-open inspect_ordered() before releasing auto-advance so
        // every scenario starts with the watcher parked at WORKER_CONNECT_RETRY.
        let socket_path = self
            .launcher
            .socket_path_for(&created.id.0)
            .await
            .expect("worker socket");
        let control_link = self
            .network
            .last_control_link_id(&socket_path)
            .expect("control link");
        self.await_post_open_park(self.registry(), &created.id, trace_start, control_link)
            .await;
        inhibitor.release().await;
        created
    }

    /// Waits for `open_detector_output`'s initial `FrameKind::Open` data frame
    /// and the watcher's first `resp:inspected` after `resp:data_stream_opened`
    /// on `control_link`, then settles `registry`.
    async fn await_post_open_park(
        &self,
        registry: &SessionRegistry,
        id: &SessionId,
        trace_start: usize,
        control_link: u64,
    ) {
        let _ = guard(
            "detector data stream open frame",
            self.network.wait_frame_complete_since(
                trace_start,
                None,
                Direction::ClientToServer,
                "data_frame",
            ),
        )
        .await;
        let opened_at = self
            .network
            .trace()
            .iter()
            .enumerate()
            .skip(trace_start)
            .find(|(_, entry)| {
                entry.link_id == control_link
                    && entry.dir == Direction::ServerToClient
                    && entry.frame_label == "resp:data_stream_opened"
                    && entry.action == pohunek_worker_protocol::sim::TraceAction::FrameComplete
            })
            .map(|(idx, _)| idx + 1)
            .expect("resp:data_stream_opened in trace");
        let _ = guard(
            "watcher initial inspect after data stream open",
            self.network.wait_frame_complete_since(
                opened_at,
                Some(control_link),
                Direction::ServerToClient,
                "resp:inspected",
            ),
        )
        .await;
        registry.settled(id).await;
    }

    /// Waits for every data link created before `cut_trace_len` to close so
    /// asynchronous `StreamMode::Detector` teardown completes before trace capture.
    async fn await_prior_data_links_closed(&self, cut_trace_len: usize) {
        let data_links: BTreeSet<u64> = self.network.trace()[..cut_trace_len]
            .iter()
            .filter(|entry| entry.frame_label == "data_frame")
            .map(|entry| entry.link_id)
            .collect();
        for data_link in data_links {
            guard(
                "prior data link closed",
                self.network.wait_closed(data_link),
            )
            .await;
        }
    }

    /// Waits after a control-link cut for `SESSION_RUNTIME_RECONNECTED`, the
    /// watcher's initial post-reconnect `resp:inspected` on the new control
    /// link, registry settlement, and closure of all prior data links.
    async fn await_reconnect_park(
        &self,
        id: &SessionId,
        socket_path: &Path,
        events: &mut tokio::sync::broadcast::Receiver<Arc<protocol::Event>>,
        cut_trace_len: usize,
    ) {
        guard("SESSION_RUNTIME_RECONNECTED event", async {
            loop {
                let event = events.recv().await.expect("receive session event");
                if event.event() == protocol::event::SESSION_RUNTIME_RECONNECTED
                    && event.payload()["session"]["id"].as_str() == Some(id.0.as_str())
                {
                    break;
                }
            }
        })
        .await;
        self.registry().settled(id).await;
        let reconnected_control_link = self
            .network
            .last_control_link_id(socket_path)
            .expect("reconnected control link");
        let _ = guard(
            "watcher initial inspect after reconnect",
            self.network.wait_frame_complete_since(
                cut_trace_len,
                Some(reconnected_control_link),
                Direction::ServerToClient,
                "resp:inspected",
            ),
        )
        .await;
        self.registry().settled(id).await;
        self.await_prior_data_links_closed(cut_trace_len).await;
    }

    async fn stop_and_retire(&self, registry: &SessionRegistry, id: &SessionId) {
        let inhibitor = AutoAdvanceInhibitor::new();
        let _ = guard("stop simulated session", Box::pin(registry.stop(id))).await;
        let _report = guard("shutdown simulated registry", Box::pin(registry.shutdown())).await;
        let () = guard(
            "retire simulated workers",
            Box::pin(self.launcher.retire_all()),
        )
        .await;
        inhibitor.release().await;
    }

    /// Adds `plan`'s faults and partitions `ServerToClient` on the active
    /// control link starting at its next frame, returning that `link_id`.
    async fn partition_next_s2c(&self, session_id: &str, plan: &FaultPlan) -> u64 {
        let socket_path = self
            .launcher
            .socket_path_for(session_id)
            .await
            .expect("worker socket");
        let link_id = self
            .network
            .last_control_link_id(&socket_path)
            .expect("active control link");
        let next_s2c = self
            .network
            .next_frame_index(link_id, Direction::ServerToClient)
            .expect("next s2c frame index");
        for fault in plan.faults.clone() {
            self.network.add_fault(fault);
        }
        self.network.add_fault(Fault::Partition {
            link: Some(link_id),
            dir: Direction::ServerToClient,
            from_frame: next_s2c,
            until_frame: None,
        });
        link_id
    }

    fn store_path(&self) -> PathBuf {
        self.root.join("data/metadata.jsonl")
    }

    fn worker_journal_sequence(&self, session_id: &str) -> Option<u64> {
        let dir = self.state_root.join(session_id);
        let entries = std::fs::read_dir(dir).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            if let Some(seq) = value
                .get("active_identity")
                .and_then(|claim| claim.get("sequence"))
                .and_then(serde_json::Value::as_u64)
            {
                return Some(seq);
            }
        }
        None
    }
}

fn build_registry(
    root: &Path,
    runtime_root: &Path,
    state_root: &Path,
    agents_dir: &Path,
    network: &SimNetwork,
    launcher: &Arc<SimWorkerLauncher>,
) -> SessionRegistry {
    let environment = SubprocessWorkerEnvironment {
        runtime_home: runtime_root.to_path_buf(),
        state_home: state_root.to_path_buf(),
        data_home: state_root.to_path_buf(),
        config_home: state_root.to_path_buf(),
        cache_home: state_root.to_path_buf(),
        home: root.to_path_buf(),
        daemon_socket: runtime_root.join("test-daemon.sock"),
    };
    let mut supervision = environment
        .supervision(PathBuf::from("/nonexistent/pohunek-sessiond"))
        .with_environment_source(crate::test_support::thread_environment_source());
    supervision.sweep_grace = SIM_SWEEP_GRACE;
    let config = SessionRegistryConfig {
        store_path: Some(root.join("data/metadata.jsonl")),
        worker_runtime_root: Some(runtime_root.to_path_buf()),
        worker_state_root: Some(state_root.to_path_buf()),
        worker_connect_deadline: SIM_CONNECT_DEADLINE,
        supervision: Some(supervision),
        agents_dir: Some(agents_dir.to_path_buf()),
        worker_dialer: WorkerDialer::Sim(network.clone()),
        ..SessionRegistryConfig::default()
    };
    SessionRegistry::new_with_runtimes_and_launcher(
        config,
        crate::agent::host::fixture::official_host_over(
            &crate::agent::host::BuiltinSource::from_host_environment(),
        ),
        Arc::clone(launcher) as Arc<dyn WorkerLauncher>,
        Arc::new(ReadableHost::new()),
    )
}

fn bound_report(
    created: &SessionInfo,
    source: &str,
    pid: u32,
    start_identity: Option<u64>,
    seq: u64,
    monotonic: u64,
) -> protocol::SessionReportAgentParams {
    protocol::SessionReportAgentParams {
        session_id: created.id.clone(),
        source: source.to_owned(),
        agent: "codex".to_owned(),
        activity: None,
        seq: Some(protocol::ReportSequence::new(seq)),
        pid: Some(pid),
        agent_session_id: Some("native-one".to_owned()),
        agent_session_path: None,
        pid_start_identity: start_identity.map(protocol::ProcessStartIdentity::new),
        monotonic_sequence: Some(protocol::ReportSequence::new(monotonic)),
        retryable_admission: false,
    }
}

fn forwardable_report(
    created: &SessionInfo,
    seq: u64,
    monotonic: u64,
) -> protocol::SessionReportAgentParams {
    let start = crate::procwatch::HostInspector::new()
        .identity(created.pid)
        .expect("read root process")
        .expect("root process runs")
        .start_identity
        .get();
    bound_report(
        created,
        "pohunek:codex",
        created.pid,
        Some(start),
        seq,
        monotonic,
    )
}

fn unbound_report(created: &SessionInfo, seq: u64) -> protocol::SessionReportAgentParams {
    protocol::SessionReportAgentParams {
        activity: Some(protocol::AgentActivity::Blocked),
        seq: Some(protocol::ReportSequence::new(seq)),
        pid_start_identity: None,
        monotonic_sequence: None,
        ..forwardable_report(created, seq, 0)
    }
}

fn forwardable_release(
    created: &SessionInfo,
    seq: u64,
    monotonic: u64,
) -> protocol::SessionReleaseAgentParams {
    let start = crate::procwatch::HostInspector::new()
        .identity(created.pid)
        .expect("read root process")
        .expect("root process runs")
        .start_identity
        .get();
    protocol::SessionReleaseAgentParams {
        session_id: created.id.clone(),
        source: "pohunek:codex".to_owned(),
        agent: "codex".to_owned(),
        seq: Some(protocol::ReportSequence::new(seq)),
        pid: Some(created.pid),
        pid_start_identity: Some(protocol::ProcessStartIdentity::new(start)),
        monotonic_sequence: Some(protocol::ReportSequence::new(monotonic)),
        retryable_admission: false,
    }
}

async fn assert_boundary_deterministic<F, Fut>(test_name: &str, seed: u64, plan: FaultPlan, run: F)
where
    F: Fn(u64, FaultPlan) -> Fut,
    Fut: std::future::Future<Output = (FrameTrace, String)>,
{
    let (trace_a, verdict_a) = guard(
        &format!("{test_name} run 1 seed=0x{seed:x}"),
        run(seed, plan.clone()),
    )
    .await;
    let (trace_b, verdict_b) = guard(
        &format!("{test_name} run 2 seed=0x{seed:x}"),
        run(seed, plan.clone()),
    )
    .await;
    assert_eq!(
        verdict_a,
        verdict_b,
        "{}",
        format_failure(
            test_name,
            seed,
            &plan,
            &trace_b,
            "nondeterminism beyond the simulated transport (verdict mismatch)"
        )
    );
    assert_eq!(
        frame_boundary_trace(&trace_a),
        frame_boundary_trace(&trace_b),
        "{}",
        format_failure(
            test_name,
            seed,
            &plan,
            &trace_b,
            "nondeterminism beyond the simulated transport (frame boundary trace mismatch)"
        )
    );
}

async fn wait_until_no_tracked(registry: &SessionRegistry, id: &SessionId) {
    wait_until("tracked operations to settle", || async {
        registry.settled(id).await;
        (registry.tracked_operations_for_test(id).await == 0).then_some(())
    })
    .await;
}

/// R5: Restarted registry adopts a live worker across chunked delivery and a
/// transient `ControllerBusy` rejection from the outgoing controller.
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end R5 adoption scenario reads sequentially"
)]
async fn run_r5_once(seed: u64, plan: FaultPlan) -> (FrameTrace, String) {
    let mut fixture = SimRegistryFixture::new(seed, FaultPlan::new());
    let created = fixture.create_codex_session().await;
    let instance_before = created
        .runtime
        .as_ref()
        .and_then(|rt| rt.worker_instance_id.clone())
        .expect("created session has worker_instance_id");
    let socket_path = fixture
        .launcher
        .socket_path_for(&created.id.0)
        .await
        .expect("running worker socket");
    let server_handle = fixture
        .launcher
        .server_handle_for(&created.id.0)
        .await
        .expect("running worker handle");
    let initial_control_link = fixture
        .network
        .last_control_link_id(&socket_path)
        .expect("initial control link");

    // Shut down and drop registry 1 without retiring the simulated worker so
    // its controller connection closes and releases the worker lease.
    let inhibitor = AutoAdvanceInhibitor::new();
    let old_registry = fixture.registry.take().expect("initial registry");
    let _report = guard("shutdown registry 1", Box::pin(old_registry.shutdown())).await;
    drop(old_registry);
    inhibitor.release().await;
    // Bound the old link's Closed boundary before dialing the stand-in
    // controller: its ServerToClient EOF is emitted asynchronously by the
    // worker task, and racing that against the stand-in's negotiate frames
    // reorders the global control-link trace across runs.
    guard(
        "initial registry control link closed",
        fixture.network.wait_closed(initial_control_link),
    )
    .await;
    guard(
        "old registry lease released",
        server_handle.wait_controller_released(),
    )
    .await;

    // Hold the lease with a stand-in previous daemon controller so registry 2's
    // first adoption attempt hits `ControllerBusy`.
    let old_controller = Worker::connect_via(
        WorkerDialer::Sim(fixture.network.clone()),
        &socket_path,
        &created.id.0,
        "previous-daemon",
    )
    .await
    .expect("previous controller holds lease");
    let old_link_id = fixture
        .network
        .last_control_link_id(&socket_path)
        .expect("old controller link id");

    for fault in plan.faults.clone() {
        fixture.network.add_fault(fault);
    }

    let trace_start = fixture.network.trace_len();
    let restarted = fixture.restart_registry();
    let reconcile_registry = restarted.clone();
    let reconcile_task =
        tokio::spawn(async move { Box::pin(reconcile_registry.reconcile_workers()).await });

    // Wait for the worker to reject registry 2's first acquire with ControllerBusy.
    let _busy_frame = guard(
        "first reconcile attempt hits ControllerBusy",
        fixture.network.wait_frame_complete_since(
            trace_start,
            None,
            Direction::ServerToClient,
            "resp:error",
        ),
    )
    .await;

    // Release the previous controller so virtual time advances past
    // `WORKER_CONNECT_RETRY` and the retry succeeds under chunking.
    drop(old_controller);
    guard(
        "old controller link closed",
        fixture.network.wait_closed(old_link_id),
    )
    .await;
    guard(
        "previous controller lease released",
        server_handle.wait_controller_released(),
    )
    .await;

    guard("reconcile_workers succeeds", reconcile_task)
        .await
        .expect("reconcile task join")
        .unwrap_or_else(|err| {
            panic!(
                "{}",
                format_failure(
                    "adoption::restarted_registry_adopts_live_worker_across_chunked_busy_handoff",
                    seed,
                    &plan,
                    &fixture.network.trace(),
                    &format!("reconcile_workers failed after ControllerBusy handoff: {err:?}")
                )
            )
        });

    let inspected = restarted
        .inspect(&created.id)
        .await
        .expect("inspect adopted session");
    let runtime = inspected.runtime.expect("adopted session has runtime");
    assert_eq!(runtime.state, RuntimeState::Live);
    assert_eq!(
        runtime.worker_instance_id.as_deref(),
        Some(instance_before.as_str()),
        "adoption must keep the same worker_instance_id"
    );

    // Ensure the metadata store still references the same single session.
    let stored = Store::new(fixture.store_path())
        .load_sessions()
        .expect("load metadata store");
    assert_eq!(stored.len(), 1);

    // Wait for the adopted detector stream and initial watcher inspect so the
    // full post-adoption trace is deterministic without truncating.
    let adopted_control_link = fixture
        .network
        .last_control_link_id(&socket_path)
        .expect("adopted control link");
    fixture
        .await_post_open_park(&restarted, &created.id, trace_start, adopted_control_link)
        .await;
    fixture.await_prior_data_links_closed(trace_start).await;
    let trace = fixture.network.trace();
    fixture.stop_and_retire(&restarted, &created.id).await;
    (trace, "adopted:live".to_owned())
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn restarted_registry_adopts_live_worker_across_chunked_busy_handoff() {
    let fixed = FaultPlan::new().with_fault(Fault::Chunking { max_bytes: 11 });
    assert_boundary_deterministic(
        "adoption::restarted_registry_adopts_live_worker_across_chunked_busy_handoff",
        0x5eed_2640_0001,
        fixed,
        |seed, plan| Box::pin(run_r5_once(seed, plan)),
    )
    .await;

    for seed in configured_seeds() {
        let plan = seeded_chunk_plan(seed, 11);
        assert_boundary_deterministic(
            "adoption::restarted_registry_adopts_live_worker_across_chunked_busy_handoff",
            seed,
            plan,
            |seed, plan| Box::pin(run_r5_once(seed, plan)),
        )
        .await;
    }
}

/// R6: Watcher reconnect after a mid-forward `Cut` reconciles both rejected
/// and journaled `RecordActiveIdentity` forwards against the worker journal.
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end R6 reconnect scenario reads sequentially"
)]
async fn run_r6_case(seed: u64, plan: FaultPlan, journaled: bool) -> (FrameTrace, String) {
    let fixture = SimRegistryFixture::new(seed, FaultPlan::new());
    let created = fixture.create_codex_session().await;
    let instance_before = created
        .runtime
        .as_ref()
        .and_then(|rt| rt.worker_instance_id.clone())
        .expect("created session has worker_instance_id");

    // Seed a committed journaled claim so the worker owns sequence 5.
    assert!(
        fixture
            .registry()
            .report_agent(forwardable_report(&created, 2_000, 5))
            .await
            .recorded
    );
    fixture.registry().settled(&created.id).await;
    assert_eq!(fixture.worker_journal_sequence(&created.id.0), Some(5));
    assert_eq!(
        fixture
            .registry()
            .tracked_operations_for_test(&created.id)
            .await,
        0
    );

    let link_id = fixture.partition_next_s2c(&created.id.0, &plan).await;

    let report = if journaled {
        forwardable_report(&created, 2_020, 6)
    } else {
        // Foreign PID: the worker rejects it without journaling.
        bound_report(
            &created,
            "pohunek:codex-other",
            std::process::id(),
            None,
            2_020,
            1,
        )
    };
    let forward_registry = fixture.registry().clone();
    let forward_task = tokio::spawn(async move { forward_registry.report_agent(report).await });

    // Wait until the request leaves (SentAt armed) and the worker queues its reply.
    let _req_frame = guard(
        "record_active_identity sent",
        fixture.network.wait_frame_complete(
            Some(link_id),
            Direction::ClientToServer,
            "record_active_identity",
        ),
    )
    .await;
    guard(
        "worker queued response while partitioned",
        fixture
            .network
            .wait_control_line_queued(link_id, Direction::ServerToClient),
    )
    .await;
    if journaled {
        wait_until("worker journaled sequence 6", || async {
            (fixture.worker_journal_sequence(&created.id.0) == Some(6)).then_some(())
        })
        .await;
    }

    // Cut the link mid-forward so the reply is lost (AnswerLost) and the watcher reconnects.
    let cut_trace_len = fixture.network.trace_len();
    fixture.network.cut_link(link_id, CutMode::Reset);
    let result = guard("forward returns after cut", forward_task)
        .await
        .expect("forward task join");
    assert_eq!(result.recorded, journaled);

    wait_until_no_tracked(fixture.registry(), &created.id).await;
    fixture.await_prior_data_links_closed(cut_trace_len).await;
    let inspected = fixture
        .registry()
        .inspect(&created.id)
        .await
        .expect("inspect after reconnect");
    assert_eq!(
        inspected.runtime.and_then(|rt| rt.worker_instance_id),
        Some(instance_before),
        "watcher must reconnect to the same worker instance"
    );

    if journaled {
        assert_eq!(fixture.worker_journal_sequence(&created.id.0), Some(6));
        assert!(
            !fixture
                .registry()
                .report_agent(unbound_report(&created, 2_015))
                .await
                .recorded,
            "older memory report must not overwrite adopted journaled claim"
        );
    } else {
        assert_eq!(fixture.worker_journal_sequence(&created.id.0), Some(5));
        assert!(
            fixture
                .registry()
                .report_agent(unbound_report(&created, 2_010))
                .await
                .recorded,
            "dropped rejected forward must unblock a newer memory report"
        );
    }

    let trace = fixture.network.trace();
    fixture
        .stop_and_retire(fixture.registry(), &created.id)
        .await;
    let label = if journaled { "journaled" } else { "rejected" };
    (trace, format!("reconciled:{label}"))
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn watcher_reconnect_after_mid_forward_cut_reconciles_worker_journal() {
    for journaled in [false, true] {
        let fixed = FaultPlan::new().with_fault(Fault::Chunking { max_bytes: 32 });
        assert_boundary_deterministic(
            "adoption::watcher_reconnect_after_mid_forward_cut_reconciles_worker_journal",
            0x5eed_2640_0001,
            fixed,
            |seed, plan| Box::pin(run_r6_case(seed, plan, journaled)),
        )
        .await;
    }

    for seed in configured_seeds() {
        let h = step_hash(seed, 0, Direction::ServerToClient, 0, 0);
        let journaled = h & 1 == 0;
        let plan = seeded_chunk_plan(seed, 32);
        assert_boundary_deterministic(
            "adoption::watcher_reconnect_after_mid_forward_cut_reconciles_worker_journal",
            seed,
            plan,
            |seed, plan| Box::pin(run_r6_case(seed, plan, journaled)),
        )
        .await;
    }
}

/// R7: A `ReleaseActiveIdentity` forward lost via `Partition` + `Cut` logs
/// `RELEASE_FORWARD_FAILED` exactly once and respects memory vs journaled claims.
async fn run_r7_case(seed: u64, plan: FaultPlan, journaled: bool) -> (FrameTrace, String) {
    let fixture = SimRegistryFixture::new(seed, FaultPlan::new());
    let created = fixture.create_codex_session().await;

    let report = if journaled {
        forwardable_report(&created, 2_000, 1)
    } else {
        unbound_report(&created, 2_000)
    };
    assert!(fixture.registry().report_agent(report).await.recorded);
    fixture.registry().settled(&created.id).await;
    assert_eq!(
        fixture.worker_journal_sequence(&created.id.0).is_some(),
        journaled
    );

    let logs = ForwardFailedLog::default();
    let _subscriber = logs.install();
    let link_id = fixture.partition_next_s2c(&created.id.0, &plan).await;

    let release = forwardable_release(&created, 2_010, 2);
    let release_registry = fixture.registry().clone();
    let release_task = tokio::spawn(async move { release_registry.release_agent(release).await });

    let _req_frame = guard(
        "release_active_identity sent",
        fixture.network.wait_frame_complete(
            Some(link_id),
            Direction::ClientToServer,
            "release_active_identity",
        ),
    )
    .await;
    guard(
        "worker queued release reply while partitioned",
        fixture
            .network
            .wait_control_line_queued(link_id, Direction::ServerToClient),
    )
    .await;

    let socket_path = fixture
        .launcher
        .socket_path_for(&created.id.0)
        .await
        .expect("worker socket");
    let mut events = fixture.registry().subscribe();
    let cut_trace_len = fixture.network.trace_len();
    fixture.network.cut_link(link_id, CutMode::Reset);
    let released = guard("release_agent completes after cut", release_task)
        .await
        .expect("release task join");
    let tracked_after_cut = fixture
        .registry()
        .tracked_operations_for_test(&created.id)
        .await;
    fixture.registry().settle_transactions().await;

    let messages = logs.messages();
    assert_eq!(
        released.released, !journaled,
        "memory claim must release; journaled claim must stay until worker confirms"
    );
    if journaled {
        assert_eq!(
            tracked_after_cut, 1,
            "AnswerLost on a sent release must keep the operation tracked as unacknowledged"
        );
    }
    assert_eq!(
        messages,
        [RELEASE_FORWARD_FAILED],
        "{}",
        format_failure(
            "adoption::release_forward_lost_in_transit_logs_one_event",
            seed,
            &plan,
            &fixture.network.trace(),
            &format!(
                "unexpected forward failure logs: {}\n{}",
                messages.join("; "),
                logs.trace()
            )
        )
    );

    // Park the background reconnect and prior detector data-link teardown before
    // capturing the replay trace so OS spawn_blocking latency cannot shift it.
    fixture
        .await_reconnect_park(&created.id, &socket_path, &mut events, cut_trace_len)
        .await;
    let trace = fixture.network.trace();
    fixture
        .stop_and_retire(fixture.registry(), &created.id)
        .await;
    let label = if journaled { "journaled" } else { "memory" };
    (trace, format!("released={}:{label}", released.released))
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn release_forward_lost_in_transit_logs_one_event() {
    for journaled in [false, true] {
        let fixed = FaultPlan::new().with_fault(Fault::Chunking { max_bytes: 32 });
        assert_boundary_deterministic(
            "adoption::release_forward_lost_in_transit_logs_one_event",
            0x5eed_2640_0001,
            fixed,
            |seed, plan| Box::pin(run_r7_case(seed, plan, journaled)),
        )
        .await;
    }

    for seed in configured_seeds() {
        let h = step_hash(seed, 0, Direction::ServerToClient, 0, 0);
        let journaled = h & 1 == 0;
        let plan = seeded_chunk_plan(seed, 32);
        assert_boundary_deterministic(
            "adoption::release_forward_lost_in_transit_logs_one_event",
            seed,
            plan,
            |seed, plan| Box::pin(run_r7_case(seed, plan, journaled)),
        )
        .await;
    }
}

/// R8: Explicit `PHSIM_SEED` and `SEED` alias replay the exact same `FaultPlan`,
/// normalized frame-level trace, and verdict across a full create/cut/reconnect/stop
/// lifecycle with an initialized `hold` worker.
async fn run_r8_once(seed: u64, plan: FaultPlan) -> (FaultPlan, FrameTrace, String) {
    let fixture = SimRegistryFixture::new(seed, plan.clone());
    let created = fixture.create_codex_session().await;
    let instance_before = created
        .runtime
        .as_ref()
        .and_then(|rt| rt.worker_instance_id.clone())
        .expect("created session has worker_instance_id");
    let socket_path = fixture
        .launcher
        .socket_path_for(&created.id.0)
        .await
        .expect("worker socket");
    let link_id = fixture
        .network
        .last_control_link_id(&socket_path)
        .expect("active control link");
    let mut events = fixture.registry().subscribe();
    let cut_trace_len = fixture.network.trace_len();

    // Cut the active link and wait until the watcher emits SESSION_RUNTIME_RECONNECTED.
    fixture.network.cut_link(link_id, CutMode::Reset);
    fixture
        .await_reconnect_park(&created.id, &socket_path, &mut events, cut_trace_len)
        .await;

    let inspected = fixture
        .registry()
        .inspect(&created.id)
        .await
        .expect("inspect after reconnect");
    let runtime = inspected.runtime.as_ref().expect("reconnected runtime");
    assert_eq!(runtime.state, RuntimeState::Live);
    assert_eq!(
        runtime.worker_instance_id.as_deref(),
        Some(instance_before.as_str()),
        "reconnect must keep the same worker_instance_id"
    );
    let verdict = format!("{:?}", runtime.state);
    let recorded_plan = fixture.network.plan();
    let trace = fixture.network.trace();
    fixture
        .stop_and_retire(fixture.registry(), &created.id)
        .await;
    (recorded_plan, trace, verdict)
}

type BoundaryStep = (Direction, u64, &'static str, &'static str);

#[derive(Debug, PartialEq, Eq)]
struct BoundaryTrace {
    per_link: BTreeMap<u64, Vec<BoundaryStep>>,
    control_sequence: Vec<(u64, BoundaryStep)>,
}

fn boundary_step(entry: &pohunek_worker_protocol::sim::TraceEntry) -> Option<BoundaryStep> {
    let kind = match entry.action {
        pohunek_worker_protocol::sim::TraceAction::Deliver { .. } => return None,
        pohunek_worker_protocol::sim::TraceAction::FrameComplete => "complete",
        pohunek_worker_protocol::sim::TraceAction::Paused => "paused",
        pohunek_worker_protocol::sim::TraceAction::Cut { mode: CutMode::Eof } => "cut:eof",
        pohunek_worker_protocol::sim::TraceAction::Cut {
            mode: CutMode::Reset,
        } => "cut:reset",
        pohunek_worker_protocol::sim::TraceAction::Closed => "closed",
    };
    Some((entry.dir, entry.frame_index, entry.frame_label, kind))
}

/// Groups frame-boundary entries per link and also returns the global sequence
/// restricted to control links (those that exchange a `negotiate` frame).
///
/// This verifies exact request/response/cut ordering within every link and
/// across sequential control handshakes without failing when an independent
/// `StreamMode::Detector` data link finishes chunked teardown concurrently
/// with a `spawn_blocking` journal scan.
fn frame_boundary_trace(trace: &FrameTrace) -> BoundaryTrace {
    let mut per_link: BTreeMap<u64, Vec<BoundaryStep>> = BTreeMap::new();
    let mut control_links = BTreeSet::new();
    for entry in trace {
        if entry.frame_label == "negotiate" {
            control_links.insert(entry.link_id);
        }
        if let Some(step) = boundary_step(entry) {
            per_link.entry(entry.link_id).or_default().push(step);
        }
    }
    let control_sequence = trace
        .iter()
        .filter(|entry| control_links.contains(&entry.link_id))
        .filter_map(|entry| boundary_step(entry).map(|step| (entry.link_id, step)))
        .collect();
    BoundaryTrace {
        per_link,
        control_sequence,
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn seed_env_replays_identical_fault_plan_and_frame_trace() {
    if !in_own_process() {
        return;
    }
    let seed_hex = format!("0x{R8_EXPLICIT_SEED:x}");
    let seed_from_phsim = {
        let mut env = ProcessEnv::lock();
        env.remove("SEED");
        env.set("PHSIM_SEED", &seed_hex);
        let phsim_seed = std::env::var("PHSIM_SEED").ok();
        let seed_alias = std::env::var("SEED").ok();
        let phsim_seeds = std::env::var("PHSIM_SEEDS").ok();
        let parsed = parse_seeds(
            phsim_seed.as_deref(),
            seed_alias.as_deref(),
            phsim_seeds.as_deref(),
        );
        env.remove("PHSIM_SEED");
        parsed
    };
    let seed_from_alias = {
        let mut env = ProcessEnv::lock();
        env.remove("PHSIM_SEED");
        env.set("SEED", &seed_hex);
        let phsim_seed = std::env::var("PHSIM_SEED").ok();
        let seed_alias = std::env::var("SEED").ok();
        let phsim_seeds = std::env::var("PHSIM_SEEDS").ok();
        let parsed = parse_seeds(
            phsim_seed.as_deref(),
            seed_alias.as_deref(),
            phsim_seeds.as_deref(),
        );
        env.remove("SEED");
        parsed
    };
    assert_eq!(seed_from_phsim, [R8_EXPLICIT_SEED]);
    assert_eq!(seed_from_alias, [R8_EXPLICIT_SEED]);

    let plan = seeded_chunk_plan(R8_EXPLICIT_SEED, 32);
    let (plan_a, trace_a, verdict_a) = guard(
        "R8 run PHSIM_SEED",
        Box::pin(run_r8_once(seed_from_phsim[0], plan.clone())),
    )
    .await;
    let (plan_b, trace_b, verdict_b) = guard(
        "R8 run SEED alias",
        Box::pin(run_r8_once(seed_from_alias[0], plan.clone())),
    )
    .await;

    assert_eq!(
        plan_a, plan_b,
        "FaultPlan must match between PHSIM_SEED and SEED"
    );
    assert_eq!(
        verdict_a, verdict_b,
        "verdict must match between PHSIM_SEED and SEED"
    );
    assert_eq!(
        frame_boundary_trace(&trace_a),
        frame_boundary_trace(&trace_b),
        "{}",
        format_failure(
            "adoption::seed_env_replays_identical_fault_plan_and_frame_trace",
            R8_EXPLICIT_SEED,
            &plan,
            &trace_b,
            "nondeterminism beyond the simulated transport (frame boundary trace mismatch)"
        )
    );
}
