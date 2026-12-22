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
