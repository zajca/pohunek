//! Startup reconciliation beside worker jobs that do not retire (#2919).
//!
//! Every scenario runs on a paused clock. A stuck job models a systemd unit
//! whose process cannot be reaped: each retirement waits for the whole settle
//! bound and fails as timed out, until the process goes away.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use protocol::SessionState;

use super::*;
use crate::procwatch::{
    Error as InspectorError, ExitWatch, OwnershipMarkers, Pid, ProcessFact,
    ProcessIdentity as OsIdentity,
};

/// The systemd settle bound of a worker unit with a 30 s stop timeout.
const SETTLE_BOUND: Duration = Duration::from_secs(65);

/// Half of the 60 s start timeout of the daemon unit: what a startup pass may
/// take at most beside stuck jobs.
const READY_CEILING: Duration = Duration::from_secs(30);

/// Virtual-time bound on a state the background retry reaches.
const RETRY_BOUND: Duration = Duration::from_secs(600);

/// Persists a record whose generation's job ended and whose worker is dead.
fn ended_generation(fixture: &Fixture, session_id: &str) -> ServiceId {
    persist_record(&fixture.root, session_id, None);
    write_live_journal(&fixture.root, session_id, dead_worker(), None);
    let id = service_id(session_id, TEST_GENERATION);
    fixture
        .supervisor
        .script_job(id.clone(), present(ServiceState::Failed, None));
    id
}

/// An [`ended_generation`] whose job does not retire.
fn stuck_generation(fixture: &Fixture, session_id: &str) -> ServiceId {
    let id = ended_generation(fixture, session_id);
    fixture.supervisor.script_stuck(id.clone(), SETTLE_BOUND);
    id
}

/// Runs the startup pass and returns how long readiness waited for it.
async fn reconcile(fixture: &Fixture) -> Duration {
    let started = tokio::time::Instant::now();
    Box::pin(fixture.registry.reconcile_workers())
        .await
        .expect("reconcile");
    started.elapsed()
}

async fn until<F, Fut>(what: &str, mut reached: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    tokio::time::timeout(RETRY_BOUND, async {
        while !reached().await {
            // timing-allowed: #2919 only paused-clock tests call this helper, so the poll is virtual time
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_elapsed| panic!("not reached: {what}"));
}

async fn until_state(fixture: &Fixture, session_id: &str, state: RuntimeState) {
    until(&format!("{session_id} {state:?}"), || async {
        runtime_of(&fixture.registry, session_id).await.state == state
    })
    .await;
}

fn stored(fixture: &Fixture) -> Vec<SessionRecord> {
    Store::new(fixture.root.join("data/metadata.jsonl"))
        .load_sessions()
        .expect("load store")
}

async fn assert_held(fixture: &Fixture, session_id: &str) {
    let runtime = runtime_of(&fixture.registry, session_id).await;
    assert_eq!(runtime.state, RuntimeState::Reconnecting, "{session_id}");
    assert_eq!(
        runtime.loss_reason.as_deref(),
        Some(SUPERVISION_UNAVAILABLE),
        "{session_id}"
    );
}

#[tokio::test(start_paused = true)]
async fn stuck_generations_share_one_budget_and_stay_held() {
    let fixture = fixture(Arc::new(RetryInspector::default()));
    let first = stuck_generation(&fixture, "s-501");
    stuck_generation(&fixture, "s-502");
    stuck_generation(&fixture, "s-503");

    let waited = reconcile(&fixture).await;

    assert!(waited <= READY_CEILING, "startup waited {waited:?}");
    assert_eq!(
        fixture.supervisor.retired(),
        vec![first],
        "a spent budget calls no further retirement"
    );
    for session_id in ["s-501", "s-502", "s-503"] {
        assert_held(&fixture, session_id).await;
    }
}

#[tokio::test(start_paused = true)]
async fn healthy_generation_retires_inline_until_a_stuck_one_spends_the_budget() {
    let fixture = fixture(Arc::new(RetryInspector::default()));
    let before = ended_generation(&fixture, "s-511");
    let stuck = stuck_generation(&fixture, "s-512");
    ended_generation(&fixture, "s-513");

    let waited = reconcile(&fixture).await;

    assert!(waited <= READY_CEILING, "startup waited {waited:?}");
    assert_eq!(fixture.supervisor.retired(), vec![before, stuck.clone()]);
    let runtime = runtime_of(&fixture.registry, "s-511").await;
    assert_eq!(runtime.state, RuntimeState::Lost);
    assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
    assert_held(&fixture, "s-513").await;

    until_state(&fixture, "s-513", RuntimeState::Lost).await;
    assert_held(&fixture, "s-512").await;
    fixture.supervisor.release_stuck(&stuck);
    until_state(&fixture, "s-512", RuntimeState::Lost).await;
}

#[tokio::test(start_paused = true)]
async fn background_retry_waits_past_the_budget_for_the_process_to_go() {
    let fixture = fixture(Arc::new(RetryInspector::default()));
    let id = stuck_generation(&fixture, "s-521");
    reconcile(&fixture).await;

    // The startup attempt is still in flight, short of its settle bound: the
    // retry waits for it instead of retiring beside it.
    tokio::time::sleep(Duration::from_secs(40)).await;
    assert_eq!(fixture.supervisor.retired(), vec![id.clone()]);

    until("the retry retires", || async {
        fixture.supervisor.retired().len() == 2
    })
    .await;
    // Far beyond the startup budget and short of the settle bound.
    tokio::time::sleep(Duration::from_secs(40)).await;
    assert_held(&fixture, "s-521").await;
    fixture.supervisor.release_stuck(&id);

    until_state(&fixture, "s-521", RuntimeState::Lost).await;
    assert_eq!(
        fixture.supervisor.retired(),
        vec![id.clone(), id],
        "the one retry attempt outlived the startup budget"
    );
}

#[tokio::test(start_paused = true)]
async fn stopped_session_with_a_stuck_job_is_not_published_as_stopped() {
    let fixture = fixture(Arc::new(RetryInspector::default()));
    let id = stuck_generation(&fixture, "s-531");
    let mut record = stored(&fixture).remove(0);
    record.desired_state = DesiredState::Stopped;
    Store::new(fixture.root.join("data/metadata.jsonl"))
        .record_session(&record)
        .expect("persist stopped intent");

    let waited = reconcile(&fixture).await;

    assert!(waited <= READY_CEILING, "startup waited {waited:?}");
    assert_held(&fixture, "s-531").await;
    fixture.supervisor.release_stuck(&id);
    until("s-531 is stopped", || async {
        fixture
            .registry
            .inspect(&SessionId("s-531".to_owned()))
            .await
            .expect("session stays visible")
            .state
            == SessionState::Stopped
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn abandoned_create_with_a_stuck_job_is_compensated_only_by_the_retry() {
    let fixture = fixture(Arc::new(RetryInspector::default()));
    let mut record = persist_record(&fixture.root, "s-541", None);
    record.runtime.worker_id = None;
    record.transaction = Some(crate::store::SessionTransaction {
        id: "create-s-541".to_owned(),
        kind: crate::store::TransactionKind::Create,
        phase: "preparing".to_owned(),
        previous_worker_id: None,
        previous_worker_instance_id: None,
        daemon_instance_id: None,
    });
    Store::new(fixture.root.join("data/metadata.jsonl"))
        .record_session(&record)
        .expect("persist preparing record");
    let id = service_id("s-541", TEST_GENERATION);
    fixture
        .supervisor
        .script_job(id.clone(), present(ServiceState::Failed, None));
    fixture.supervisor.script_stuck(id.clone(), SETTLE_BOUND);

    let waited = reconcile(&fixture).await;

    assert!(waited <= READY_CEILING, "startup waited {waited:?}");
    assert_held(&fixture, "s-541").await;
    assert_eq!(stored(&fixture).len(), 1, "the record guards the job");
    fixture.supervisor.release_stuck(&id);
    until("s-541 is compensated", || async {
        stored(&fixture).is_empty()
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn terminal_generation_with_a_stuck_job_is_retired_by_the_retry() {
    let fixture = fixture(Arc::new(RetryInspector::default()));
    persist_record(&fixture.root, "s-551", Some("runtime-s-551"));
    write_terminal_journal(&fixture.root, "s-551", "runtime-s-551");
    let id = service_id("s-551", TEST_GENERATION);
    fixture
        .supervisor
        .script_job(id.clone(), present(ServiceState::Failed, None));
    fixture.supervisor.script_stuck(id.clone(), SETTLE_BOUND);

    let waited = reconcile(&fixture).await;

    assert!(waited <= READY_CEILING, "startup waited {waited:?}");
    assert_eq!(
        runtime_of(&fixture.registry, "s-551").await.state,
        RuntimeState::Terminal
    );
    until("the retry retires", || async {
        fixture.supervisor.retired().len() == 2
    })
    .await;
    fixture.supervisor.release_stuck(&id);
    until("the terminal job is retired", || async {
        matches!(
            fixture.supervisor.inspect(&id).await,
            Err(pohunek_platform::supervisor::Error::NotFound(_))
        )
    })
    .await;
    assert_eq!(fixture.supervisor.retired(), vec![id.clone(), id.clone()]);
}

#[tokio::test(start_paused = true)]
async fn removal_with_a_stuck_job_is_finished_by_the_retry() {
    let fixture = fixture(Arc::new(RetryInspector::default()));
    persist_removal_intent(&fixture.root, "s-561", None);
    write_live_journal(&fixture.root, "s-561", dead_worker(), None);
    let id = service_id("s-561", TEST_GENERATION);
    fixture
        .supervisor
        .script_job(id.clone(), present(ServiceState::Failed, None));
    fixture.supervisor.script_stuck(id.clone(), SETTLE_BOUND);

    let waited = reconcile(&fixture).await;

    assert!(waited <= READY_CEILING, "startup waited {waited:?}");
    assert_held(&fixture, "s-561").await;
    assert_eq!(stored(&fixture).len(), 1, "the record guards the job");
    fixture.supervisor.release_stuck(&id);
    until("s-561 is removed", || async { stored(&fixture).is_empty() }).await;
}

#[tokio::test(start_paused = true)]
async fn stale_job_spends_the_same_budget_as_the_records() {
    let fixture = fixture(Arc::new(RetryInspector::default()));
    let record_job = stuck_generation(&fixture, "s-572");
    let stale = service_id("s-571", "wxyz2345");
    fixture
        .supervisor
        .script_job(stale.clone(), present(ServiceState::Failed, None));
    fixture.supervisor.script_stuck(stale.clone(), SETTLE_BOUND);

    let waited = reconcile(&fixture).await;

    assert!(waited <= READY_CEILING, "startup waited {waited:?}");
    assert_eq!(fixture.supervisor.retired(), vec![stale.clone()]);
    assert_held(&fixture, "s-572").await;
    let orphaned = || async {
        fixture
            .registry
            .runtime_inventory()
            .await
            .entries
            .iter()
            .any(|entry| entry.runtime_slot == stale.as_str())
    };
    assert!(orphaned().await, "the stale job stays inventoried");
    fixture.supervisor.release_stuck(&stale);
    fixture.supervisor.release_stuck(&record_job);
    until("the stale job leaves the inventory", || async {
        !orphaned().await
    })
    .await;
    until_state(&fixture, "s-572", RuntimeState::Lost).await;
}

/// A host on which the journaled worker of one job outlives that job's
/// retirement until [`OutlivingWorker::exit`].
#[derive(Debug, Default)]
struct OutlivingWorker {
    inner: RetryInspector,
    worker: OnceLock<(u32, ServiceId, Arc<ScriptedSupervisor>)>,
    exited: AtomicBool,
}

impl OutlivingWorker {
    fn exit(&self) {
        self.exited.store(true, Ordering::Release);
    }
}

impl ProcessInspector for OutlivingWorker {
    fn is_running(&self, identity: OsIdentity) -> Result<bool, InspectorError> {
        if let Some((pid, job, supervisor)) = self.worker.get() {
            if identity.pid == *pid
                && !self.exited.load(Ordering::Acquire)
                && supervisor.retired().contains(job)
            {
                return Ok(true);
            }
        }
        self.inner.is_running(identity)
    }

    fn identity(&self, pid: Pid) -> Result<Option<OsIdentity>, InspectorError> {
        self.inner.identity(pid)
    }

    fn parent_pid(&self, pid: Pid) -> Result<Option<Pid>, InspectorError> {
        self.inner.parent_pid(pid)
    }

    fn process(&self, pid: Pid) -> Result<Option<ProcessFact>, InspectorError> {
        self.inner.process(pid)
    }

    fn descendants(&self, root: Pid) -> Result<Vec<ProcessFact>, InspectorError> {
        self.inner.descendants(root)
    }

    fn same_user_processes(&self) -> Result<Vec<ProcessFact>, InspectorError> {
        self.inner.same_user_processes()
    }

    fn cwd(&self, pid: Pid) -> Result<PathBuf, InspectorError> {
        self.inner.cwd(pid)
    }

    fn executable(&self, pid: Pid) -> Result<Option<PathBuf>, InspectorError> {
        self.inner.executable(pid)
    }

    fn exit_watch(&self, identity: OsIdentity) -> Result<ExitWatch, InspectorError> {
        self.inner.exit_watch(identity)
    }

    fn ownership_markers(&self, pid: Pid) -> Result<OwnershipMarkers, InspectorError> {
        self.inner.ownership_markers(pid)
    }

    fn foreground_process_group(&self, root_pid: Pid) -> Result<Option<Pid>, InspectorError> {
        self.inner.foreground_process_group(root_pid)
    }
}

#[tokio::test(start_paused = true)]
async fn removal_waiting_for_its_worker_to_exit_is_cut_by_the_budget() {
    let host = Arc::new(OutlivingWorker::default());
    let fixture = fixture(Arc::clone(&host) as Arc<dyn ProcessInspector>);
    persist_removal_intent(&fixture.root, "s-581", None);
    let worker = dead_worker();
    write_live_journal(&fixture.root, "s-581", worker, None);
    let id = service_id("s-581", TEST_GENERATION);
    fixture
        .supervisor
        .script_job(id.clone(), present(ServiceState::Failed, None));
    host.worker
        .set((worker.0, id, Arc::clone(&fixture.supervisor)))
        .expect("armed once");

    let waited = reconcile(&fixture).await;

    assert!(waited <= READY_CEILING, "startup waited {waited:?}");
    assert_held(&fixture, "s-581").await;
    host.exit();
    until("s-581 is removed", || async { stored(&fixture).is_empty() }).await;
}

/// Spawns a marked process inside `directory` that ignores `SIGTERM` so a
/// sweep must fall back to `SIGKILL`.
fn spawn_term_ignoring_marked(directory: &Path, worker_instance_id: &str) -> Marked {
    let output = marker_command(
        "/bin/sh",
        &[("POHUNEK_WORKER_INSTANCE_ID", worker_instance_id)],
    )
    .args([
        "-c",
        &format!(
            "trap '' HUP TERM; {} & echo $!",
            pohunek_test_support::hold::shell_words()
        ),
    ])
    .current_dir(directory)
    .output()
    .expect("spawn term-ignoring marked process");
    let pid = String::from_utf8(output.stdout)
        .expect("utf-8 pid")
        .trim()
        .parse()
        .expect("numeric pid");
    let identity = HostInspector::new()
        .identity(pid)
        .expect("inspect the marked process")
        .expect("the marked process runs");
    assert_in_fixture_view(pid, directory);
    Marked(pid, identity)
}

/// A host on which armed processes appear running past `SIGKILL` (modeling
/// uninterruptible sleep) until [`UnkillableInspector::release`].
#[derive(Debug, Default)]
struct UnkillableInspector {
    inner: RetryInspector,
    armed: std::sync::Mutex<Vec<OsIdentity>>,
    released: AtomicBool,
}

impl UnkillableInspector {
    fn arm(&self, identity: OsIdentity) {
        self.armed
            .lock()
            .expect("armed processes are never poisoned")
            .push(identity);
    }

    fn release(&self) {
        self.released.store(true, Ordering::Release);
    }
}

impl ProcessInspector for UnkillableInspector {
    fn is_running(&self, identity: OsIdentity) -> Result<bool, InspectorError> {
        if !self.released.load(Ordering::Acquire)
            && self
                .armed
                .lock()
                .expect("armed processes are never poisoned")
                .contains(&identity)
        {
            return Ok(true);
        }
        self.inner.is_running(identity)
    }

    fn identity(&self, pid: Pid) -> Result<Option<OsIdentity>, InspectorError> {
        self.inner.identity(pid)
    }

    fn parent_pid(&self, pid: Pid) -> Result<Option<Pid>, InspectorError> {
        self.inner.parent_pid(pid)
    }

    fn process(&self, pid: Pid) -> Result<Option<ProcessFact>, InspectorError> {
        self.inner.process(pid)
    }

    fn descendants(&self, root: Pid) -> Result<Vec<ProcessFact>, InspectorError> {
        self.inner.descendants(root)
    }

    fn same_user_processes(&self) -> Result<Vec<ProcessFact>, InspectorError> {
        self.inner.same_user_processes()
    }

    fn cwd(&self, pid: Pid) -> Result<PathBuf, InspectorError> {
        self.inner.cwd(pid)
    }

    fn executable(&self, pid: Pid) -> Result<Option<PathBuf>, InspectorError> {
        self.inner.executable(pid)
    }

    fn exit_watch(&self, identity: OsIdentity) -> Result<ExitWatch, InspectorError> {
        self.inner.exit_watch(identity)
    }

    fn ownership_markers(&self, pid: Pid) -> Result<OwnershipMarkers, InspectorError> {
        self.inner.ownership_markers(pid)
    }

    fn foreground_process_group(&self, root_pid: Pid) -> Result<Option<Pid>, InspectorError> {
        self.inner.foreground_process_group(root_pid)
    }
}

/// Persists an ended generation record and returns it so a test can register
/// it as `Reconnecting / SUPERVISION_UNAVAILABLE` after startup.
fn ended_record_for_retry(fixture: &Fixture, session_id: &str) -> SessionRecord {
    ended_generation(fixture, session_id);
    stored(fixture)
        .into_iter()
        .find(|record| record.session_id == session_id)
        .expect("persisted record")
}

/// Virtual-time bound on a healthy retry running beside a stuck job: two
/// initial retry intervals, well below the 65 s settle bound.
const HEALTHY_RETRY_BOUND: Duration = Duration::from_secs(2);

#[tokio::test(start_paused = true)]
async fn stuck_job_does_not_delay_healthy_retry_in_same_pass() {
    let fixture = fixture(Arc::new(RetryInspector::default()));
    // `s-601` sorts before `s-602` in the pending set, so the sequential loop
    // held `s-602` for the whole 65 s settle bound before retrying it.
    let stuck = stuck_generation(&fixture, "s-601");
    ended_generation(&fixture, "s-602");

    let waited = reconcile(&fixture).await;
    assert!(waited <= READY_CEILING, "startup waited {waited:?}");
    assert_held(&fixture, "s-601").await;
    assert_held(&fixture, "s-602").await;

    let retry_started = tokio::time::Instant::now();
    until_state(&fixture, "s-602", RuntimeState::Lost).await;
    let retry_waited = retry_started.elapsed();
    assert!(
        retry_waited <= HEALTHY_RETRY_BOUND,
        "healthy session waited {retry_waited:?} behind the stuck job"
    );
    assert_held(&fixture, "s-601").await;

    fixture.supervisor.release_stuck(&stuck);
    until_state(&fixture, "s-601", RuntimeState::Lost).await;
}

#[tokio::test(start_paused = true)]
async fn stuck_job_in_flight_does_not_delay_newly_scheduled_healthy_retry() {
    let fixture = fixture(Arc::new(RetryInspector::default()));
    let stuck = stuck_generation(&fixture, "s-611");

    reconcile(&fixture).await;
    until("the retry attempt for s-611 starts", || async {
        fixture.supervisor.retired().len() == 2
    })
    .await;

    let record = ended_record_for_retry(&fixture, "s-612");
    assert!(
        fixture
            .registry
            .insert_unavailable_record(record, RuntimeState::Reconnecting, SUPERVISION_UNAVAILABLE)
            .await
    );
    let scheduled = tokio::time::Instant::now();
    fixture
        .registry
        .schedule_supervision_retry(&SessionId("s-612".to_owned()));
    until_state(&fixture, "s-612", RuntimeState::Lost).await;
    let retry_waited = scheduled.elapsed();
    assert!(
        retry_waited <= HEALTHY_RETRY_BOUND,
        "newly scheduled healthy session waited {retry_waited:?} behind the in-flight stuck job"
    );
    assert_held(&fixture, "s-611").await;
    assert_eq!(
        fixture
            .supervisor
            .retired()
            .iter()
            .filter(|id| *id == &stuck)
            .count(),
        2,
        "the in-flight stuck session must not start a duplicate retry"
    );

    fixture.supervisor.release_stuck(&stuck);
    until_state(&fixture, "s-611", RuntimeState::Lost).await;
}

#[tokio::test(start_paused = true)]
async fn many_unkillable_sweeps_share_the_startup_budget_and_defer_to_retry() {
    const SESSIONS: [&str; 6] = ["s-621", "s-622", "s-623", "s-624", "s-625", "s-626"];
    let host = Arc::new(UnkillableInspector::default());
    let fixture = fixture_graced(
        Arc::clone(&host) as Arc<dyn ProcessInspector>,
        None,
        ScriptedSupervisor::scripted(),
        crate::session::supervision::SUPERVISION_RETRY_INITIAL,
        crate::runtime::lifecycle::DEV_SWEEP_GRACE,
        crate::agent::host::fixture::official_host_over(
            &crate::agent::host::BuiltinSource::from_host_environment(),
        ),
    );
    let mut marked = Vec::new();
    let mut jobs = Vec::new();
    for session_id in SESSIONS {
        let runtime = format!("runtime-{session_id}");
        let child = spawn_term_ignoring_marked(&fixture.root, &runtime);
        host.arm(child.1);
        marked.push(child);
        persist_record(&fixture.root, session_id, Some(&runtime));
        write_live_journal(&fixture.root, session_id, dead_worker(), Some(&runtime));
        let id = service_id(session_id, TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));
        jobs.push(id);
    }

    let waited = reconcile(&fixture).await;

    // Six 10 s sweeps would take 60 s without the shared budget.
    assert!(
        waited <= READY_CEILING,
        "startup waited {waited:?} for unkillable sweeps"
    );
    // The first session finished its 10 s sweep; the second exhausted the
    // remaining 5 s during SIGTERM wait; sessions 3..6 never started.
    let retired = fixture.supervisor.retired();
    assert_eq!(
        retired,
        vec![jobs[0].clone()],
        "deferred sweeps must not retire their jobs before processes are proven gone"
    );
    for session_id in &SESSIONS[1..] {
        assert_held(&fixture, session_id).await;
    }
    // Sessions 3..6 never started a sweep, so their marked processes were
    // never signalled during startup. Session 2 ends right on the 15 s
    // deadline, so on a paused clock its SIGTERM wait can tie with the outer
    // timeout; either way it is deferred and its job stays unretired.
    for (session_id, child) in SESSIONS[2..].iter().zip(&marked[2..]) {
        assert!(
            child.alive(),
            "deferred session {session_id} kept its marked process alive during startup"
        );
    }

    // Switch to real time before releasing the host so the retry's
    // `await_exits` does not race paused-clock auto-advance against real
    // kernel `SIGKILL` reaping.
    tokio::time::resume();
    host.release();
    for session_id in SESSIONS {
        until_state(&fixture, session_id, RuntimeState::Lost).await;
    }
    assert_eq!(
        runtime_of(&fixture.registry, SESSIONS[0])
            .await
            .loss_reason
            .as_deref(),
        Some(RUNTIME_LOST_CLEANUP_UNCONFIRMED),
        "startup sweep completed while unkillable"
    );
    for session_id in &SESSIONS[1..] {
        assert_eq!(
            runtime_of(&fixture.registry, session_id)
                .await
                .loss_reason
                .as_deref(),
            Some(RUNTIME_LOST),
            "deferred session {session_id} settles cleanly on retry"
        );
    }
    for child in &marked {
        child.wait_gone().await;
    }
}

#[tokio::test(start_paused = true)]
async fn removal_with_deferred_sweep_stays_pending_until_retry() {
    let host = Arc::new(UnkillableInspector::default());
    let fixture = fixture_graced(
        Arc::clone(&host) as Arc<dyn ProcessInspector>,
        None,
        ScriptedSupervisor::scripted(),
        crate::session::supervision::SUPERVISION_RETRY_INITIAL,
        crate::runtime::lifecycle::DEV_SWEEP_GRACE,
        crate::agent::host::fixture::official_host_over(
            &crate::agent::host::BuiltinSource::from_host_environment(),
        ),
    );
    // `s-631` spends two 5 s graces (10 s) sweeping its unkillable process,
    // leaving 5 s of the 15 s startup budget so `s-632` retires its job and
    // then exhausts the remaining budget inside `sweep_removed_runtimes`.
    let first_runtime = "runtime-s-631";
    let first_child = spawn_term_ignoring_marked(&fixture.root, first_runtime);
    host.arm(first_child.1);
    persist_record(&fixture.root, "s-631", Some(first_runtime));
    write_live_journal(&fixture.root, "s-631", dead_worker(), Some(first_runtime));
    let first_job = service_id("s-631", TEST_GENERATION);
    fixture
        .supervisor
        .script_job(first_job.clone(), present(ServiceState::Failed, None));

    let runtime = "runtime-s-632";
    let child = spawn_term_ignoring_marked(&fixture.root, runtime);
    host.arm(child.1);
    persist_removal_intent(&fixture.root, "s-632", Some(runtime));
    write_live_journal(&fixture.root, "s-632", dead_worker(), Some(runtime));
    let removed_job = service_id("s-632", TEST_GENERATION);
    fixture
        .supervisor
        .script_job(removed_job.clone(), present(ServiceState::Failed, None));

    let waited = reconcile(&fixture).await;

    assert!(waited <= READY_CEILING, "startup waited {waited:?}");
    assert_held(&fixture, "s-632").await;
    assert_eq!(
        fixture.supervisor.retired(),
        vec![first_job, removed_job],
        "s-632 retired its job while budget remained and deferred inside sweep_removed_runtimes"
    );
    assert_eq!(stored(&fixture).len(), 2, "both records remain guarded");

    // Switch to real time before releasing the host so the retry's
    // `await_exits` does not race paused-clock auto-advance against real
    // kernel `SIGKILL` reaping.
    tokio::time::resume();
    host.release();
    until("s-632 is removed by retry", || async {
        stored(&fixture)
            .iter()
            .all(|record| record.session_id != "s-632")
    })
    .await;
    first_child.wait_gone().await;
    child.wait_gone().await;
    until_state(&fixture, "s-631", RuntimeState::Lost).await;
}

#[tokio::test(start_paused = true)]
async fn pending_stop_with_deferred_sweep_stays_reconnecting_until_retry() {
    let host = Arc::new(UnkillableInspector::default());
    let fixture = fixture_graced(
        Arc::clone(&host) as Arc<dyn ProcessInspector>,
        None,
        ScriptedSupervisor::scripted(),
        crate::session::supervision::SUPERVISION_RETRY_INITIAL,
        crate::runtime::lifecycle::DEV_SWEEP_GRACE,
        crate::agent::host::fixture::official_host_over(
            &crate::agent::host::BuiltinSource::from_host_environment(),
        ),
    );
    let stuck = stuck_generation(&fixture, "s-641");
    let runtime = "runtime-s-642";
    let child = spawn_term_ignoring_marked(&fixture.root, runtime);
    host.arm(child.1);
    persist_stop_intent(&fixture.root, "s-642", Some(runtime));
    write_terminal_journal(&fixture.root, "s-642", runtime);
    let stop_job = service_id("s-642", TEST_GENERATION);
    fixture
        .supervisor
        .script_job(stop_job, present(ServiceState::Failed, None));
    let mut events = fixture.registry.subscribe();

    let waited = reconcile(&fixture).await;

    assert!(waited <= READY_CEILING, "startup waited {waited:?}");
    assert_held(&fixture, "s-642").await;
    assert!(
        child.alive(),
        "the deferred pending stop did not signal its marked process during startup"
    );
    while let Ok(event) = events.try_recv() {
        assert_ne!(
            event.event(),
            protocol::event::SESSION_RUNTIME_CONFLICT,
            "deferred pending stop must not emit session.runtime.conflict"
        );
    }

    tokio::time::resume();
    fixture.supervisor.release_stuck(&stuck);
    host.release();
    until("s-642 is stopped by retry", || async {
        fixture
            .registry
            .inspect(&SessionId("s-642".to_owned()))
            .await
            .expect("session stays visible")
            .state
            == SessionState::Stopped
    })
    .await;
    assert_eq!(
        runtime_of(&fixture.registry, "s-642").await.state,
        RuntimeState::Terminal
    );
    child.wait_gone().await;
    until_state(&fixture, "s-641", RuntimeState::Lost).await;
}
