//! Deterministic protocol simulation scenarios over `SimNetwork`.
//!
//! Runs the daemon's real [`Worker`] client against a real
//! `pohunek_session_worker::Server` over an in-memory duplex transport with
//! paused Tokio time, zero retries, and zero PTY child processes.

// Rust guideline compliant 2026-06-26

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use pohunek_session_worker::{Server, ServerArgs, ServerHandle, WorkerConfig};
use pohunek_test_support::process_env::ProcessEnv;
use pohunek_test_support::wait::guard;
use pohunek_worker_protocol::sim::{
    parse_seeds, step_hash, CutMode, CutOffset, Direction, Fault, FaultPlan, FrameTrace,
    SimNetwork, DEFAULT_SEEDED_CHUNK_MAX_BYTES,
};
use pohunek_worker_protocol::ControlCode;

use super::client::{ExchangeDeadlines, ExchangePhase, Worker, WorkerError};
use super::transport::WorkerDialer;

mod adoption;

const SESSION_ID: &str = "s-2640";
const WORKER_ID: &str = "worker-sim";
const DAEMON_ID: &str = "daemon-sim";
const GENERATION: &str = "abcd2345";

/// Keeps the server's initialize timer far beyond `HANG_GUARD` so paused
/// virtual-time advances in deadline scenarios never expire the worker first.
const SIM_INITIALIZE_DEADLINE: Duration = Duration::from_secs(600);

/// Short send deadline used in paused-time expiry checks.
const SIM_SHORT_DEADLINE: Duration = Duration::from_millis(50);

/// Generous answer deadline when testing the send deadline (and vice versa).
const SIM_LONG_DEADLINE: Duration = Duration::from_millis(500);

/// Maximum buffered bytes in partial-write and send-deadline scenarios.
///
/// Smaller than a serialized control `inspect` request so the first write
/// blocks mid-frame deterministically on every platform.
const SMALL_C2S_CAPACITY_R2: usize = 48;
const SMALL_C2S_CAPACITY_R4: usize = 32;

struct SimHarness {
    _root: tempfile::TempDir,
    socket_path: PathBuf,
    network: SimNetwork,
    handle: ServerHandle,
    server_task: tokio::task::JoinHandle<Result<(), pohunek_session_worker::WorkerError>>,
}

impl SimHarness {
    async fn start(seed: u64, plan: FaultPlan) -> Self {
        let root = pohunek_test_support::tempdir().expect("create sim tempdir");
        let socket_path = root.path().join("socket/worker.sock");
        let server = Server::bind(ServerArgs {
            session_id: SESSION_ID.to_owned(),
            worker_id: WORKER_ID.to_owned(),
            generation: GENERATION.to_owned(),
            socket_path: socket_path.clone(),
            journal_path: root.path().join("journal/worker.json"),
            daemon_socket_path: root.path().join("daemon.sock"),
            hook_trace_path: root
                .path()
                .join(pohunek_platform::logging::config::HOOK_TRACE_FILE_NAME),
            config: WorkerConfig {
                initialize_deadline: SIM_INITIALIZE_DEADLINE,
                ..WorkerConfig::new()
            },
        })
        .await
        .expect("bind simulated worker");
        let handle = server.handle();
        let network = SimNetwork::new(seed, plan);
        let endpoint_handle = handle.clone();
        network.register_endpoint(
            socket_path.clone(),
            Arc::new(move |stream| {
                let _ = endpoint_handle.serve_simulated(stream);
            }),
        );
        let server_task = tokio::spawn(server.serve());
        Self {
            _root: root,
            socket_path,
            network,
            handle,
            server_task,
        }
    }

    fn dialer(&self) -> WorkerDialer {
        WorkerDialer::Sim(self.network.clone())
    }

    async fn connect(&self) -> Result<Worker, WorkerError> {
        Worker::connect_via(self.dialer(), &self.socket_path, SESSION_ID, DAEMON_ID).await
    }

    async fn finish(mut self) -> FrameTrace {
        let trace = self.network.trace();
        self.network.unregister_endpoint(&self.socket_path);
        self.server_task.abort();
        let _ = (&mut self.server_task).await;
        self.handle.terminate().await;
        trace
    }
}

impl Drop for SimHarness {
    fn drop(&mut self) {
        self.server_task.abort();
    }
}

fn configured_seeds() -> Vec<u64> {
    let _env = ProcessEnv::lock();
    let phsim_seed = std::env::var("PHSIM_SEED").ok();
    let seed_alias = std::env::var("SEED").ok();
    let phsim_seeds = std::env::var("PHSIM_SEEDS").ok();
    parse_seeds(
        phsim_seed.as_deref(),
        seed_alias.as_deref(),
        phsim_seeds.as_deref(),
    )
}

fn format_failure(
    test_name: &str,
    seed: u64,
    plan: &FaultPlan,
    trace: &FrameTrace,
    msg: &str,
) -> String {
    let tail_start = trace.len().saturating_sub(24);
    format!(
        "{msg}\nPHSIM_SEED=0x{seed:x}\nSEED=0x{seed:x}\nFaultPlan:\n{}\nFrameTrace (last {} of {}):\n{:#?}\nRepro: PHSIM_SEED=0x{seed:x} cargo nextest run -p pohunek-daemon --lib -E 'test(=runtime::sim_tests::{test_name})'",
        plan.to_json(),
        trace.len() - tail_start,
        trace.len(),
        &trace[tail_start..],
    )
}

async fn assert_double_run_deterministic<F, Fut>(
    test_name: &str,
    seed: u64,
    plan: FaultPlan,
    run: F,
) where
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
        trace_a,
        trace_b,
        "{}",
        format_failure(
            test_name,
            seed,
            &plan,
            &trace_b,
            "nondeterminism beyond the simulated transport (FrameTrace mismatch)"
        )
    );
}

fn seeded_chunk_plan(seed: u64, max_cap: usize) -> FaultPlan {
    let raw = usize::try_from(step_hash(seed, 0, Direction::ClientToServer, 0, 0)).unwrap_or(0);
    let max_bytes = (raw % max_cap.max(1)) + 1;
    FaultPlan::new().with_fault(Fault::Chunking { max_bytes })
}

/// R1: Controller lease is released after clean drop or mid-frame EOF/Reset cut.
async fn run_r1_once(seed: u64, plan: FaultPlan) -> (FrameTrace, String) {
    let cut_frame = plan
        .faults
        .iter()
        .find_map(|fault| match fault {
            Fault::Cut { frame_index, .. } => Some(*frame_index),
            _ => None,
        })
        .expect("R1 plan must contain a Cut fault");

    let harness = SimHarness::start(seed, plan.clone()).await;
    let (verdict, first_order) = if cut_frame == 1 {
        let err = harness
            .connect()
            .await
            .expect_err("cut mid-AcquireController must fail connect");
        assert!(
            matches!(err, WorkerError::Protocol(_)),
            "{}",
            format_failure(
                "lease_is_released_after_mid_frame_controller_cut",
                seed,
                &plan,
                &harness.network.trace(),
                &format!("unexpected error on mid-handshake cut: {err:?}")
            )
        );
        ("handshake_cut", None)
    } else {
        let first = harness
            .connect()
            .await
            .expect("first controller connects before frame-2 cut");
        let order = first.current_order().await;
        let err = first
            .inspect()
            .await
            .expect_err("cut mid-Inspect must fail exchange");
        assert!(
            !matches!(
                err,
                WorkerError::Rejected {
                    code: ControlCode::ControllerBusy,
                    ..
                }
            ),
            "{}",
            format_failure(
                "lease_is_released_after_mid_frame_controller_cut",
                seed,
                &plan,
                &harness.network.trace(),
                &format!("unexpected busy rejection: {err:?}")
            )
        );
        drop(first);
        ("inspect_cut", Some(order))
    };

    guard("sim link 0 closed", harness.network.wait_closed(0)).await;
    guard(
        "controller lease released",
        harness.handle.wait_controller_released(),
    )
    .await;
    let second = harness.connect().await.unwrap_or_else(|err| {
        panic!(
            "{}",
            format_failure(
                "lease_is_released_after_mid_frame_controller_cut",
                seed,
                &plan,
                &harness.network.trace(),
                &format!("second controller failed to acquire released lease: {err:?}")
            )
        )
    });
    let snapshot = second.inspect().await.unwrap_or_else(|err| {
        panic!(
            "{}",
            format_failure(
                "lease_is_released_after_mid_frame_controller_cut",
                seed,
                &plan,
                &harness.network.trace(),
                &format!("second controller inspect failed: {err:?}")
            )
        )
    });
    assert_eq!(snapshot.worker_id.as_str(), WORKER_ID);
    let second_order = second.current_order().await;
    if let Some(first_order) = first_order {
        assert!(
            second_order > first_order,
            "ExchangeOrder must increase strictly across re-lease"
        );
    }
    drop(second);
    let trace = harness.finish().await;
    (trace, format!("{verdict}:ok"))
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn lease_is_released_after_mid_frame_controller_cut() {
    let fixed_plans = [
        FaultPlan::new()
            .with_fault(Fault::Chunking { max_bytes: 7 })
            .with_fault(Fault::Cut {
                link: 0,
                dir: Direction::ClientToServer,
                frame_index: 1,
                offset: CutOffset::MidFrame,
                mode: CutMode::Eof,
            }),
        FaultPlan::new()
            .with_fault(Fault::Chunking { max_bytes: 7 })
            .with_fault(Fault::Cut {
                link: 0,
                dir: Direction::ClientToServer,
                frame_index: 2,
                offset: CutOffset::MidFrame,
                mode: CutMode::Eof,
            }),
        FaultPlan::new()
            .with_fault(Fault::Chunking { max_bytes: 7 })
            .with_fault(Fault::Cut {
                link: 0,
                dir: Direction::ClientToServer,
                frame_index: 2,
                offset: CutOffset::MidFrame,
                mode: CutMode::Reset,
            }),
    ];
    for plan in fixed_plans {
        assert_double_run_deterministic(
            "lease_is_released_after_mid_frame_controller_cut",
            0x5eed_2640_0001,
            plan,
            run_r1_once,
        )
        .await;
    }

    for seed in configured_seeds() {
        let h = step_hash(seed, 0, Direction::ClientToServer, 1, 0);
        let frame_index = if h & 1 == 0 { 1 } else { 2 };
        let mode = if h & 2 == 0 {
            CutMode::Eof
        } else {
            CutMode::Reset
        };
        let plan = seeded_chunk_plan(seed, 7).with_fault(Fault::Cut {
            link: 0,
            dir: Direction::ClientToServer,
            frame_index,
            offset: CutOffset::MidFrame,
            mode,
        });
        assert_double_run_deterministic(
            "lease_is_released_after_mid_frame_controller_cut",
            seed,
            plan,
            run_r1_once,
        )
        .await;
    }
}

/// R2: Dropping a caller mid-write marks the control stream permanently torn.
async fn run_r2_once(seed: u64, plan: FaultPlan) -> (FrameTrace, String) {
    let harness = SimHarness::start(seed, plan.clone()).await;
    let worker = harness
        .connect()
        .await
        .expect("connect over bounded capacity link");

    // Frame 2 is larger than SMALL_C2S_CAPACITY_R2 and partitioned, so one poll
    // writes a prefix into tx_buf and parks with SendGuard armed.
    let dropped = worker.inspect().now_or_never();
    assert!(
        dropped.is_none(),
        "{}",
        format_failure(
            "partial_write_marks_the_control_stream_torn",
            seed,
            &plan,
            &harness.network.trace(),
            &format!("expected inspect future to block mid-write, got {dropped:?}")
        )
    );
    let trace_len_after_drop = harness.network.trace().len();

    let reserved = worker.reserve_write(Vec::new()).await;
    assert!(
        matches!(reserved, Err(WorkerError::TornStream)),
        "{}",
        format_failure(
            "partial_write_marks_the_control_stream_torn",
            seed,
            &plan,
            &harness.network.trace(),
            &format!("reserve_write must fail with TornStream, got {reserved:?}")
        )
    );
    assert_eq!(worker.input_writes_in_flight(), 0);

    let follow_up = worker.inspect().await;
    assert!(
        matches!(follow_up, Err(WorkerError::TornStream)),
        "{}",
        format_failure(
            "partial_write_marks_the_control_stream_torn",
            seed,
            &plan,
            &harness.network.trace(),
            &format!("follow-up inspect must fail with TornStream, got {follow_up:?}")
        )
    );
    assert_eq!(
        harness.network.trace().len(),
        trace_len_after_drop,
        "a torn stream must not emit additional bytes"
    );

    drop(worker);
    let trace = harness.finish().await;
    (trace, "torn_stream:ok".to_owned())
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn partial_write_marks_the_control_stream_torn() {
    let fixed = FaultPlan::new()
        .with_fault(Fault::Capacity {
            link: Some(0),
            dir: Some(Direction::ClientToServer),
            bytes: SMALL_C2S_CAPACITY_R2,
        })
        .with_fault(Fault::Partition {
            link: Some(0),
            dir: Direction::ClientToServer,
            from_frame: 2,
            until_frame: None,
        });
    assert_double_run_deterministic(
        "partial_write_marks_the_control_stream_torn",
        0x5eed_2640_0001,
        fixed,
        run_r2_once,
    )
    .await;

    for seed in configured_seeds() {
        let plan = seeded_chunk_plan(seed, DEFAULT_SEEDED_CHUNK_MAX_BYTES)
            .with_fault(Fault::Capacity {
                link: Some(0),
                dir: Some(Direction::ClientToServer),
                bytes: SMALL_C2S_CAPACITY_R2,
            })
            .with_fault(Fault::Partition {
                link: Some(0),
                dir: Direction::ClientToServer,
                from_frame: 2,
                until_frame: None,
            });
        assert_double_run_deterministic(
            "partial_write_marks_the_control_stream_torn",
            seed,
            plan,
            run_r2_once,
        )
        .await;
    }
}

/// R3: Dropping a caller mid-response line leaves framing intact for the next exchange.
async fn run_r3_once(seed: u64, plan: FaultPlan) -> (FrameTrace, String) {
    let harness = SimHarness::start(seed, plan.clone()).await;
    let worker = harness.connect().await.expect("connect for mid-line drop");
    let order_before = worker.current_order().await;

    {
        let mut first = Box::pin(worker.inspect());
        tokio::select! {
            result = &mut first => {
                panic!(
                    "{}",
                    format_failure(
                        "mid_line_response_drop_preserves_framing_for_next_exchange",
                        seed,
                        &plan,
                        &harness.network.trace(),
                        &format!("half-delivered response completed unexpectedly: {result:?}")
                    )
                );
            }
            () = harness.network.wait_paused_and_drained(0, Direction::ServerToClient, 2) => {}
        }
    }

    harness
        .network
        .release_pause(0, Direction::ServerToClient, 2);

    let snapshot = worker.inspect().await.unwrap_or_else(|err| {
        panic!(
            "{}",
            format_failure(
                "mid_line_response_drop_preserves_framing_for_next_exchange",
                seed,
                &plan,
                &harness.network.trace(),
                &format!("follow-up inspect failed after mid-line drop: {err:?}")
            )
        )
    });
    assert_eq!(snapshot.worker_id.as_str(), WORKER_ID);
    let order_after = worker.current_order().await;
    assert!(
        order_after > order_before,
        "ExchangeOrder must advance across the resumed exchange"
    );

    drop(worker);
    let trace = harness.finish().await;
    (trace, "mid_line_resume:ok".to_owned())
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn mid_line_response_drop_preserves_framing_for_next_exchange() {
    let fixed = FaultPlan::new()
        .with_fault(Fault::Chunking { max_bytes: 5 })
        .with_fault(Fault::Pause {
            link: 0,
            dir: Direction::ServerToClient,
            frame_index: 2,
            offset: CutOffset::MidFrame,
        });
    assert_double_run_deterministic(
        "mid_line_response_drop_preserves_framing_for_next_exchange",
        0x5eed_2640_0001,
        fixed,
        run_r3_once,
    )
    .await;

    for seed in configured_seeds() {
        let plan = seeded_chunk_plan(seed, 7).with_fault(Fault::Pause {
            link: 0,
            dir: Direction::ServerToClient,
            frame_index: 2,
            offset: CutOffset::MidFrame,
        });
        assert_double_run_deterministic(
            "mid_line_response_drop_preserves_framing_for_next_exchange",
            seed,
            plan,
            run_r3_once,
        )
        .await;
    }
}

/// R4: Send and answer deadlines shut down the simulated link and free the worker lease.
async fn run_r4_once(
    seed: u64,
    plan: FaultPlan,
    expect_phase: ExchangePhase,
) -> (FrameTrace, String) {
    let harness = SimHarness::start(seed, plan.clone()).await;
    let first = harness.connect().await.expect("first controller connects");
    let first_order = first.current_order().await;
    let deadlines = match expect_phase {
        ExchangePhase::Send => ExchangeDeadlines {
            send: SIM_SHORT_DEADLINE,
            answer: SIM_LONG_DEADLINE,
        },
        ExchangePhase::Answer => ExchangeDeadlines {
            send: SIM_LONG_DEADLINE,
            answer: SIM_SHORT_DEADLINE,
        },
    };
    first.set_exchange_deadlines(deadlines);

    let err = first
        .inspect()
        .await
        .expect_err("partitioned exchange must time out");
    assert!(
        matches!(
            err,
            WorkerError::ExchangeTimedOut {
                request: "inspect",
                phase,
                bound,
            } if phase == expect_phase && bound == SIM_SHORT_DEADLINE
        ),
        "{}",
        format_failure(
            "exchange_deadline_closes_sim_link_and_frees_worker_lease",
            seed,
            &plan,
            &harness.network.trace(),
            &format!("unexpected timeout error: {err:?}")
        )
    );

    // Later exchanges keep reporting the original deadline expiry.
    let later = first.inspect().await;
    assert!(
        matches!(
            later,
            Err(WorkerError::ExchangeTimedOut {
                request: "inspect",
                phase,
                ..
            }) if phase == expect_phase
        ),
        "expired connection must stay torn: {later:?}"
    );

    // Keep `first` alive while connecting `second` to prove `shut_down` freed
    // the lease despite the running reader task.
    guard("sim link 0 closed", harness.network.wait_closed(0)).await;
    guard(
        "controller lease released",
        harness.handle.wait_controller_released(),
    )
    .await;
    let second = harness.connect().await.unwrap_or_else(|err| {
        panic!(
            "{}",
            format_failure(
                "exchange_deadline_closes_sim_link_and_frees_worker_lease",
                seed,
                &plan,
                &harness.network.trace(),
                &format!("second controller blocked after {expect_phase:?} expiry: {err:?}")
            )
        )
    });
    let snapshot = second.inspect().await.expect("second controller inspects");
    assert_eq!(snapshot.worker_id.as_str(), WORKER_ID);
    assert!(
        second.current_order().await > first_order,
        "ExchangeOrder must increase across re-lease"
    );
    drop(second);
    drop(first);
    let trace = harness.finish().await;
    (trace, format!("{expect_phase}:ok"))
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn exchange_deadline_closes_sim_link_and_frees_worker_lease() {
    let send_plan = FaultPlan::new()
        .with_fault(Fault::Capacity {
            link: Some(0),
            dir: Some(Direction::ClientToServer),
            bytes: SMALL_C2S_CAPACITY_R4,
        })
        .with_fault(Fault::Partition {
            link: Some(0),
            dir: Direction::ClientToServer,
            from_frame: 2,
            until_frame: None,
        });
    assert_double_run_deterministic(
        "exchange_deadline_closes_sim_link_and_frees_worker_lease",
        0x5eed_2640_0001,
        send_plan,
        |seed, plan| run_r4_once(seed, plan, ExchangePhase::Send),
    )
    .await;

    let answer_plan = FaultPlan::new().with_fault(Fault::Partition {
        link: Some(0),
        dir: Direction::ServerToClient,
        from_frame: 2,
        until_frame: None,
    });
    assert_double_run_deterministic(
        "exchange_deadline_closes_sim_link_and_frees_worker_lease",
        0x5eed_2640_0001,
        answer_plan,
        |seed, plan| run_r4_once(seed, plan, ExchangePhase::Answer),
    )
    .await;

    for seed in configured_seeds() {
        let answer_plan =
            seeded_chunk_plan(seed, DEFAULT_SEEDED_CHUNK_MAX_BYTES).with_fault(Fault::Partition {
                link: Some(0),
                dir: Direction::ServerToClient,
                from_frame: 2,
                until_frame: None,
            });
        assert_double_run_deterministic(
            "exchange_deadline_closes_sim_link_and_frees_worker_lease",
            seed,
            answer_plan,
            |seed, plan| run_r4_once(seed, plan, ExchangePhase::Answer),
        )
        .await;
    }
}
