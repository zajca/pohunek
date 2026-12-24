//! Cleanup of a previous-release session quarantined over its launch identity.

use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use pohunek_platform::supervisor::{
    DefinitionFacts, Error as SupervisorError, ServiceId, ServiceState, Supervisor,
};
use pohunek_session_worker::{Journal, JournalRecord, RuntimePhase, WorkerOrigin};
use protocol::{RuntimeGeneration, RuntimeState, SessionId, SessionRuntime};

use super::{
    hermetic_shell, temp_dir, RemovalMarkedProcess, UnreadableCandidateHost,
    UNREADABLE_CANDIDATE_PID,
};
use crate::procwatch::readable_host::ReadableHost;
use crate::procwatch::{HostInspector, ProcessIdentity, ProcessInspector};
use crate::runtime::lifecycle::tests::{InspectStep, JobScript, ScriptedSupervisor};
use crate::runtime::WorkerLauncher;
use crate::session::{test_supervision, SessionRegistry, SessionRegistryConfig};
use crate::store::{migrate_at_startup, DesiredState, Store, TransactionKind};

/// Store serialized by the v0.33.0 daemon before it had `native_launch`.
const PREVIOUS_STORE: &str =
    include_str!("../../../../daemon-store/src/fixtures/v0.33.0/metadata.jsonl");
const SESSION: &str = "s-512";
const WORKER: &str = "w-fixture";
const GENERATION: &str = "abcd2345";
const RUNTIME: &str = "r-fixture";
const OTHER_RUNTIME: &str = "r-other-fixture";
const WORKER_EXECUTABLE: &str = "/opt/pohunek/libexec/pohunek/0.33.0/pohunek-sessiond";

/// How much of a worker generation a fixture record names.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RecordedGeneration {
    /// Service id, generation and executable.
    Full,
    /// The executable only: a partial generation no job can be read from.
    Partial,
    /// Nothing but the worker and its instance.
    None,
}

struct Fixture {
    store: PathBuf,
    journal: PathBuf,
    runtime_root: PathBuf,
    state_root: PathBuf,
    registry: SessionRegistry,
    supervisor: Arc<ScriptedSupervisor>,
    id: SessionId,
}

impl Fixture {
    /// A fixture whose registry sees the host through [`ReadableHost`]: the
    /// journal names no spawn id, so a process whose environment the kernel
    /// withholds (every platform binary on macOS 27, and so most of a loaded
    /// host) could not be told apart from the dead generation's and would keep
    /// the cleanup unconfirmed.
    async fn new(journal_runtime: &str) -> Self {
        Self::new_over(journal_runtime, Arc::new(ReadableHost::new())).await
    }

    async fn new_over(
        journal_runtime: &str,
        inspector: Arc<dyn crate::procwatch::ProcessInspector>,
    ) -> Self {
        Self::build(
            journal_runtime,
            inspector,
            "launch_identity_reference_kind_mismatch",
            RecordedGeneration::Full,
        )
        .await
    }

    /// A conflict over `reason` whose record names `generation` of the worker.
    async fn build(
        journal_runtime: &str,
        inspector: Arc<dyn crate::procwatch::ProcessInspector>,
        reason: &str,
        generation: RecordedGeneration,
    ) -> Self {
        let root = temp_dir("previous-release-conflict-cleanup");
        let data = root.join("data");
        let state = root.join("state/workers");
        let runtime = root.join("runtime/workers");
        for directory in [&data, &state, &runtime] {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(directory)
                .expect("create private fixture directory");
        }
        let store = data.join("metadata.jsonl");
        fs::write(&store, PREVIOUS_STORE.replace("s-fixture-session", SESSION))
            .expect("write previous-release fixture");
        fs::set_permissions(&store, fs::Permissions::from_mode(0o600))
            .expect("private metadata store");
        migrate_at_startup(&store).expect("migrate previous-release store");
        let db = Store::new(store.clone());
        let mut record = db
            .load_sessions()
            .expect("load migrated store")
            .into_iter()
            .find(|record| record.session_id == SESSION)
            .expect("fixture session");
        assert_eq!(
            record
                .recovery
                .as_ref()
                .and_then(crate::store::ResumeBinding::reference_kind),
            Some(crate::agent::SessionRefKind::Id),
            "the current migration restored the historical launch kind"
        );
        // The migrated fixture carries a generation of its own, so every
        // field is set or cleared explicitly.
        let full = generation == RecordedGeneration::Full;
        record.runtime.service_id = full.then(|| service_id().to_string());
        record.runtime.generation = full.then(|| GENERATION.to_owned());
        record.runtime.worker_instance_id = Some(RUNTIME.to_owned());
        record.runtime.executable =
            (generation != RecordedGeneration::None).then(|| PathBuf::from(WORKER_EXECUTABLE));
        record.info.runtime = Some(SessionRuntime {
            state: RuntimeState::Live,
            runtime_generation: RuntimeGeneration::new(1),
            worker_id: Some(WORKER.to_owned()),
            worker_instance_id: Some(RUNTIME.to_owned()),
            started_at: None,
            last_connected_at: None,
            loss_reason: None,
            exit: None,
            loss_cause: None,
            loss_detected_at: None,
            loss_group: None,
            generation_recorded: None,
        });
        db.record_session(&record)
            .expect("record supervised generation");
        write_dead_journal(&state, journal_runtime);
        let journal = state.join(SESSION).join(format!("{WORKER}.json"));
        let supervisor = Arc::new(ScriptedSupervisor::scripted());
        let registry = Self::registry(
            &store,
            &runtime,
            &state,
            Arc::clone(&supervisor) as Arc<dyn WorkerLauncher>,
            inspector,
        );
        assert!(
            registry
                .insert_unavailable_record(record, RuntimeState::Conflict, reason)
                .await
        );
        Self {
            store,
            journal,
            runtime_root: runtime,
            state_root: state,
            registry,
            supervisor,
            id: SessionId(SESSION.to_owned()),
        }
    }

    /// Builds the fixture's registry configuration over these paths for an
    /// extra registry standing for a fresh daemon.
    fn registry(
        store: &Path,
        runtime: &Path,
        state: &Path,
        launcher: Arc<dyn WorkerLauncher>,
        inspector: Arc<dyn crate::procwatch::ProcessInspector>,
    ) -> SessionRegistry {
        SessionRegistry::new_with_launcher_and_inspector(
            SessionRegistryConfig {
                shell_command: hermetic_shell(),
                store_path: Some(store.to_owned()),
                worker_runtime_root: Some(runtime.to_owned()),
                worker_state_root: Some(state.to_owned()),
                supervision: Some(test_supervision(runtime, state)),
                ..SessionRegistryConfig::default()
            },
            launcher,
            inspector,
        )
    }

    /// A fresh registry over the same store, journals and supervisor roots,
    /// standing for a daemon restarted after the interruption it reconciles.
    fn restarted(&self, launcher: Arc<dyn WorkerLauncher>) -> SessionRegistry {
        Self::registry(
            &self.store,
            &self.runtime_root,
            &self.state_root,
            launcher,
            Arc::new(ReadableHost::new()),
        )
    }

    fn record_count(&self) -> usize {
        Store::new(self.store.clone())
            .load_sessions()
            .expect("read durable sessions")
            .len()
    }
}

fn service_id() -> ServiceId {
    ServiceId::parse(format!("{SESSION}.{GENERATION}")).expect("valid worker service id")
}

fn write_dead_journal(state: &Path, runtime: &str) {
    let mut child = pohunek_test_support::process_env::command("true")
        .spawn()
        .expect("spawn short-lived worker stand-in");
    let pid = child.id();
    child.wait().expect("reap worker stand-in");
    // The worker is dead, but its journal needs a realistic start identity
    // to distinguish older unreadable host processes from its descendants.
    let start = HostInspector::new()
        .identity(std::process::id())
        .expect("inspect the test process")
        .expect("the test process runs")
        .start_identity;
    write_journal(state, runtime, pid, start, RuntimePhase::Live);
}

fn write_terminal_journal(state: &Path, runtime: &str) {
    let mut child = pohunek_test_support::process_env::command("true")
        .spawn()
        .expect("spawn short-lived worker stand-in");
    let pid = child.id();
    child.wait().expect("reap worker stand-in");
    let start = HostInspector::new()
        .identity(std::process::id())
        .expect("inspect the test process")
        .expect("the test process runs")
        .start_identity;
    write_journal(state, runtime, pid, start, RuntimePhase::Terminal);
}

fn write_live_journal(state: &Path, runtime: &str, stand_in: &LiveWorkerStandIn) {
    let identity = stand_in.identity();
    write_journal(
        state,
        runtime,
        identity.pid,
        identity.start_identity,
        RuntimePhase::Live,
    );
}

fn write_journal(
    state: &Path,
    runtime: &str,
    pid: super::Pid,
    start: super::StartIdentity,
    phase: RuntimePhase,
) {
    let mut journal = JournalRecord::bootstrap(
        SESSION.to_owned(),
        WORKER.to_owned(),
        WorkerOrigin {
            executable: PathBuf::from(WORKER_EXECUTABLE),
            version: "0.33.0".to_owned(),
            generation: GENERATION.to_owned(),
        },
        pid,
        start.get().to_string(),
        "boot-test".to_owned(),
        (1, 2),
        "2026-10-04T00:00:00Z".to_owned(),
    );
    journal.phase = phase;
    journal.worker_instance_id = Some(runtime.to_owned());
    let directory = state.join(SESSION);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)
        .expect("create worker journal directory");
    Journal::new(directory.join(format!("{WORKER}.json")))
        .write(&journal)
        .expect("write worker journal");
}

/// A live process standing in for the journaled worker of the fixture: its
/// exact identity goes into the journal, so the supervisor's job can name it
/// and a scripted retirement can end it. Killed and reaped on drop.
struct LiveWorkerStandIn(std::process::Child);

impl LiveWorkerStandIn {
    fn spawn() -> Self {
        let child = pohunek_test_support::process_env::command("cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("spawn live worker stand-in");
        Self(child)
    }

    /// The process table identity of the stand-in, as the reports would
    /// observe it.
    fn identity(&self) -> ProcessIdentity {
        HostInspector::new()
            .identity(self.0.id())
            .expect("inspect live worker stand-in")
            .expect("live worker stand-in runs")
    }
}

impl Drop for LiveWorkerStandIn {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn a_proven_dead_conflict_without_a_supervisor_job_can_be_removed_directly() {
    let fixture = Fixture::new(RUNTIME).await;
    let listed = fixture.registry.inspect(&fixture.id).await.expect("listed");
    assert_eq!(
        listed.runtime.expect("runtime").state,
        RuntimeState::Conflict
    );
    assert_eq!(fixture.record_count(), 1);
    let job = fixture.supervisor.inspect(&service_id()).await;
    assert!(matches!(job, Err(SupervisorError::NotFound(_))));

    let removed = fixture
        .registry
        .remove(&fixture.id)
        .await
        .expect("the journal-proven dead generation can be removed");
    assert!(removed.removed);
    assert!(removed.stopped);
    assert_eq!(fixture.record_count(), 0);
    fixture.registry.inspect(&fixture.id).await.unwrap_err();
    let retired = fixture.supervisor.retired();
    assert_eq!(retired.len(), 1);
    assert!(retired.iter().all(|job| job == &service_id()));
}

#[tokio::test]
async fn a_proven_dead_conflict_can_be_stopped_then_removed() {
    let fixture = Fixture::new(RUNTIME).await;
    let stopped = fixture
        .registry
        .stop(&fixture.id)
        .await
        .expect("stop dead worker");
    assert!(stopped.stopped);
    assert_eq!(fixture.record_count(), 1);
    let removed = fixture
        .registry
        .remove(&fixture.id)
        .await
        .expect("remove stopped session");
    assert!(removed.removed);
    assert_eq!(fixture.record_count(), 0);
}

/// A journal-proven conflict whose job takes long to exit keeps its stop
/// waiting: the stop neither fails early nor times out on the daemon side, and
/// ends with the typed result once the job is gone, so a client that budgets
/// for the retirement sees the result instead of a timeout.
#[tokio::test]
async fn a_conflict_stop_waits_for_a_held_job_exit_and_returns_the_typed_result() {
    let fixture = Fixture::new(RUNTIME).await;
    let stand_in = LiveWorkerStandIn::spawn();
    let identity = stand_in.identity();
    write_live_journal(&fixture.state_root, RUNTIME, &stand_in);
    fixture.supervisor.script_job(
        service_id(),
        JobScript::Present {
            state: ServiceState::Running,
            process: Some(identity),
            definition: None,
        },
    );
    fixture
        .supervisor
        .script_retire_ends(service_id(), identity.pid);
    let gate = crate::runtime::lifecycle::tests::StartGate {
        session_id: None,
        entered: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
    };
    fixture.supervisor.hold_retire(gate.clone());

    let registry = fixture.registry.clone();
    let id = fixture.id.clone();
    let stopping = tokio::spawn(async move { registry.stop(&id).await });
    gate.entered.notified().await;
    assert!(!stopping.is_finished(), "the stop waits for the job's exit");

    gate.release.notify_one();
    let stopped = pohunek_test_support::wait::guard("the held stop", stopping)
        .await
        .expect("stop task joins")
        .expect("the stop ends with the typed result, not an error");
    assert!(stopped.stopped);
    let info = fixture.registry.inspect(&fixture.id).await.expect("listed");
    assert_eq!(info.state, protocol::SessionState::Stopped);
}

#[tokio::test]
async fn a_conflict_with_another_runtime_in_its_journal_stays_untouched() {
    let fixture = Fixture::new(OTHER_RUNTIME).await;
    let before = fs::read(&fixture.store).expect("read store before removal");
    let stop = fixture
        .registry
        .stop(&fixture.id)
        .await
        .expect_err("a foreign runtime must not be stopped");
    assert_eq!(stop.code, "runtime_identity_mismatch");
    let error = fixture
        .registry
        .remove(&fixture.id)
        .await
        .expect_err("a foreign runtime must not be retired");
    assert_eq!(error.code, "runtime_identity_mismatch");
    assert_eq!(
        fs::read(&fixture.store).expect("read store after refusal"),
        before
    );
    assert_eq!(fixture.record_count(), 1);
    assert!(fixture.supervisor.retired().is_empty());
}

#[tokio::test]
async fn a_conflict_without_its_worker_journal_stays_untouched() {
    let fixture = Fixture::new(RUNTIME).await;
    fs::remove_file(&fixture.journal).expect("remove worker journal");
    let before = fs::read(&fixture.store).expect("read store before removal");
    let error = fixture
        .registry
        .remove(&fixture.id)
        .await
        .expect_err("an unproven worker must not be retired");
    assert_eq!(error.code, "runtime_identity_mismatch");
    assert_eq!(
        fs::read(&fixture.store).expect("read store after refusal"),
        before
    );
    assert_eq!(fixture.record_count(), 1);
    assert!(fixture.supervisor.retired().is_empty());
}

#[tokio::test]
async fn a_conflict_with_a_foreign_supervisor_job_stays_untouched() {
    let fixture = Fixture::new(RUNTIME).await;
    fixture.supervisor.script_job(
        service_id(),
        JobScript::Present {
            state: ServiceState::Running,
            process: None,
            definition: Some(DefinitionFacts {
                executable: PathBuf::from("/opt/other/pohunek-sessiond"),
                arguments: Vec::new(),
            }),
        },
    );
    let before = fs::read(&fixture.store).expect("read store before removal");
    let error = fixture
        .registry
        .remove(&fixture.id)
        .await
        .expect_err("a foreign supervisor job must not be retired");
    assert_eq!(error.code, "runtime_identity_mismatch");
    assert_eq!(
        fs::read(&fixture.store).expect("read store after refusal"),
        before
    );
    assert_eq!(fixture.record_count(), 1);
    assert!(fixture.supervisor.retired().is_empty());
}

#[tokio::test]
async fn a_conflict_with_an_unreadable_worker_journal_stays_untouched() {
    let fixture = Fixture::new(RUNTIME).await;
    fs::write(&fixture.journal, b"not json").expect("corrupt worker journal");
    let before = fs::read(&fixture.store).expect("read store before removal");
    let error = fixture
        .registry
        .remove(&fixture.id)
        .await
        .expect_err("an unreadable worker must not be retired");
    assert_eq!(error.code, "runtime_supervision_ambiguous");
    assert_eq!(
        fs::read(&fixture.store).expect("read store after refusal"),
        before
    );
    assert_eq!(fixture.record_count(), 1);
    assert!(fixture.supervisor.retired().is_empty());
}

/// A real partial retirement: the scripted supervisor ends the live journaled
/// worker but fails the retire call, so the generation cannot be proven
/// retired through it. The removal keeps its durable Remove intent instead of
/// dying with a mere stop, and a restarted daemon finishes the removal from
/// that intent.
#[tokio::test]
async fn a_partial_retirement_keeps_the_remove_intent_for_reconciliation() {
    let fixture = Fixture::new(RUNTIME).await;
    let stand_in = LiveWorkerStandIn::spawn();
    let identity = stand_in.identity();
    write_live_journal(&fixture.state_root, RUNTIME, &stand_in);
    fixture.supervisor.script_job(
        service_id(),
        JobScript::Present {
            state: ServiceState::Running,
            process: Some(identity),
            definition: None,
        },
    );
    fixture
        .supervisor
        .script_retire_ends_then_fails(service_id(), identity.pid);

    let error = fixture
        .registry
        .remove(&fixture.id)
        .await
        .expect_err("the supervisor failed its retire call");
    assert_eq!(
        error.code,
        crate::runtime::lifecycle::SUPERVISION_UNAVAILABLE,
        "{error:?}"
    );
    assert_eq!(
        fixture.supervisor.retired(),
        vec![service_id()],
        "only the recorded generation's job was retired"
    );
    let pending = Store::new(fixture.store.clone())
        .load_sessions()
        .expect("read durable sessions")
        .into_iter()
        .find(|record| record.session_id == SESSION)
        .expect("the Remove intent stays durable over a partial retirement");
    assert_eq!(pending.desired_state, DesiredState::Removed);
    let transaction = pending.transaction.expect("removal transaction");
    assert_eq!(transaction.kind, TransactionKind::Remove);

    let restarted = fixture.restarted(Arc::new(ScriptedSupervisor::scripted()));
    restarted
        .reconcile_workers()
        .await
        .expect("startup reconciliation");
    assert_eq!(
        fixture.record_count(),
        0,
        "reconciliation finished the removal from its intent"
    );
    restarted
        .inspect(&fixture.id)
        .await
        .expect_err("the session is gone after reconciliation");
}

/// `session.remove_accepting_unconfirmed` finishes a journal-proven conflict
/// sweep that an unreadable-marker candidate blocks: that candidate's
/// identity stays live and it is reported to the caller.
#[tokio::test]
async fn an_accepting_cleanup_removes_a_conflict_past_an_unreadable_marker_candidate() {
    let inspector = Arc::new(UnreadableCandidateHost::default());
    let fixture =
        Fixture::new_over(RUNTIME, Arc::clone(&inspector) as Arc<dyn ProcessInspector>).await;
    inspector.set_live_candidates(true);
    inspector.set_candidates(1);
    let candidate = ProcessIdentity {
        pid: UNREADABLE_CANDIDATE_PID,
        start_identity: super::UNREADABLE_CANDIDATE_LIVE_START,
    };

    let removed = fixture
        .registry
        .remove_with(&fixture.id, crate::session::UnconfirmedCleanup::Accept)
        .await
        .expect("the accepting cleanup completes the journal-proven removal");
    assert!(removed.removed);
    assert_eq!(fixture.record_count(), 0);
    fixture
        .registry
        .inspect(&fixture.id)
        .await
        .expect_err("removed");
    assert_eq!(
        inspector.is_running(candidate).ok(),
        Some(true),
        "the unresolved candidate stays live"
    );
    assert_eq!(
        removed.accepted_unconfirmed_processes,
        vec![protocol::UnconfirmedProcess {
            pid: UNREADABLE_CANDIDATE_PID,
            // The identity the sieve enumerated, not the scripted live read.
            start_identity: protocol::ProcessStartIdentity::new(1),
            command: Some(UnreadableCandidateHost::candidate_comm(0)),
        }],
        "the removal reports exactly the accepted unreadable candidate"
    );
}

/// Produces the state both interrupted-removal regressions replay: a
/// journal-proven conflict removal whose supervisor retired the live
/// journaled worker but failed its retire call, leaving the durable remove
/// intent behind. The stand-in still belongs to the caller's test and is
/// killed and reaped on drop.
async fn interrupted_conflict_removal() -> (Fixture, LiveWorkerStandIn) {
    let fixture = Fixture::new(RUNTIME).await;
    let stand_in = LiveWorkerStandIn::spawn();
    let identity = stand_in.identity();
    write_live_journal(&fixture.state_root, RUNTIME, &stand_in);
    fixture.supervisor.script_job(
        service_id(),
        JobScript::Present {
            state: ServiceState::Running,
            process: Some(identity),
            definition: None,
        },
    );
    fixture
        .supervisor
        .script_retire_ends_then_fails(service_id(), identity.pid);
    let error = fixture
        .registry
        .remove(&fixture.id)
        .await
        .expect_err("the supervisor failed its retire call");
    assert_eq!(
        error.code,
        crate::runtime::lifecycle::SUPERVISION_UNAVAILABLE,
        "{error:?}"
    );
    (fixture, stand_in)
}

/// A running job script with `definition` (or none) under the fixture's
/// service ID.
fn job_script(definition: Option<DefinitionFacts>) -> JobScript {
    JobScript::Present {
        state: ServiceState::Running,
        process: None,
        definition,
    }
}

/// The job definition of the recorded worker generation, which the identity
/// proof must accept.
fn own_job_definition() -> DefinitionFacts {
    DefinitionFacts {
        executable: PathBuf::from(WORKER_EXECUTABLE),
        arguments: vec![
            "--session-id".to_owned(),
            SESSION.to_owned(),
            "--worker-generation".to_owned(),
            GENERATION.to_owned(),
        ],
    }
}

#[tokio::test]
async fn a_conflict_proven_remove_intent_reproves_before_retiring_a_replaced_job() {
    let (fixture, _stand_in) = interrupted_conflict_removal().await;

    // The ended worker journals a terminal record, and a foreign job takes
    // the recorded service ID before the next daemon starts.
    write_terminal_journal(&fixture.state_root, RUNTIME);
    let foreign = Arc::new(ScriptedSupervisor::scripted());
    foreign.script_job(
        service_id(),
        job_script(Some(DefinitionFacts {
            executable: PathBuf::from("/opt/other/pohunek-sessiond"),
            arguments: Vec::new(),
        })),
    );
    let restarted = fixture.restarted(Arc::clone(&foreign) as Arc<dyn WorkerLauncher>);
    restarted
        .reconcile_workers()
        .await
        .expect("startup reconciliation");
    assert!(
        foreign.retired().is_empty(),
        "the foreign job under the service ID is not retired"
    );
    assert_eq!(
        fixture.record_count(),
        1,
        "a failed identity proof keeps the durable session"
    );
    let listed = restarted.inspect(&fixture.id).await.expect("listed");
    let runtime = listed.runtime.expect("runtime");
    assert_eq!(runtime.state, RuntimeState::Conflict);
    assert_eq!(
        runtime.loss_reason.as_deref(),
        Some("runtime_identity_mismatch"),
        "the replay failed closed on the foreign job identity"
    );
    let pending = Store::new(fixture.store.clone())
        .load_sessions()
        .expect("read durable sessions")
        .into_iter()
        .find(|record| record.session_id == SESSION)
        .expect("durable session");
    assert_eq!(pending.desired_state, DesiredState::Removed);
    let transaction = pending.transaction.expect("removal intent");
    assert_eq!(transaction.kind, TransactionKind::Remove);
    assert_eq!(
        transaction.phase,
        super::super::conflict_stop::PROVEN_CONFLICT_REMOVAL_PHASE,
        "only the conflict-proven intent phase is re-proven"
    );

    // The recorded generation's own job is a safe neighbor: the proof
    // accepts it, so the removal finishes.
    let own = Arc::new(ScriptedSupervisor::scripted());
    own.script_job(service_id(), job_script(Some(own_job_definition())));
    let settled = fixture.restarted(Arc::clone(&own) as Arc<dyn WorkerLauncher>);
    Box::pin(settled.reconcile_workers())
        .await
        .expect("startup reconciliation");
    assert_eq!(fixture.record_count(), 0, "the removal finished");
    assert!(
        foreign.retired().is_empty(),
        "the restart never touches the foreign job either"
    );
    assert_eq!(own.retired(), vec![service_id()]);
    settled
        .inspect(&fixture.id)
        .await
        .expect_err("removed after the identity proof passed");
}

/// A reconciliation that cannot re-prove a proven-conflict Remove intent's
/// identity (an unavailable manager at startup) classes the record
/// `Reconnecting`, and a foreign job takes the service ID afterwards. An
/// explicit `session.remove` retry is the intent's replay: it re-proves the
/// recorded identity and refuses the foreign job before anything is retired,
/// keeping the record and the intent in its proven phase, and it removes once
/// the recorded identity is proven again.
#[tokio::test]
async fn an_explicit_retry_re_proves_a_conflict_intent_a_failed_reproof_left_reconnecting() {
    let (fixture, _stand_in) = interrupted_conflict_removal().await;

    // The ended worker journals a terminal record, so reconciliation reaches
    // the removal finalizer and re-proves the intent; its manager cannot
    // inspect the job, so the reproof fails closed on
    // `runtime_supervision_unavailable` and reconciles the record as
    // `Reconnecting` while the intent stays durable.
    write_terminal_journal(&fixture.state_root, RUNTIME);
    let unavailable = Arc::new(ScriptedSupervisor::scripted());
    unavailable.script_inspects([InspectStep::Unavailable]);
    let failed = fixture.restarted(Arc::clone(&unavailable) as Arc<dyn WorkerLauncher>);
    failed
        .reconcile_workers()
        .await
        .expect("startup reconciliation");
    assert!(
        unavailable.retired().is_empty(),
        "nothing is retired while the manager is unavailable"
    );
    let listed = failed.inspect(&fixture.id).await.expect("listed");
    let runtime = listed.runtime.expect("runtime");
    assert_eq!(
        runtime.state,
        RuntimeState::Reconnecting,
        "the failed reproof is classified as unavailable supervision"
    );
    assert_eq!(
        runtime.loss_reason.as_deref(),
        Some(crate::runtime::lifecycle::SUPERVISION_UNAVAILABLE)
    );
    let pending = Store::new(fixture.store.clone())
        .load_sessions()
        .expect("read durable sessions")
        .into_iter()
        .find(|record| record.session_id == SESSION)
        .expect("durable session");
    assert_eq!(
        pending.transaction.expect("removal intent").phase,
        super::super::conflict_stop::PROVEN_CONFLICT_REMOVAL_PHASE,
        "the failed reproof keeps the proven-conflict intent"
    );

    // A foreign job takes the recorded service ID, and the user retries the
    // removal explicitly.
    let foreign = foreign_definition();
    unavailable.script_job(service_id(), job_script(Some(foreign.clone())));
    let before = fs::read(&fixture.store).expect("read store before the retried removal");
    let error = failed
        .remove(&fixture.id)
        .await
        .expect_err("a foreign job under the service ID is never retired");
    assert_eq!(error.code, "runtime_identity_mismatch", "{error:?}");
    assert!(
        unavailable.retired().is_empty(),
        "the foreign job under the service ID is not retired"
    );
    assert_eq!(fixture.record_count(), 1);
    assert_eq!(
        fs::read(&fixture.store).expect("read store after refusal"),
        before,
        "the refused retry writes nothing"
    );
    let pending = Store::new(fixture.store.clone())
        .load_sessions()
        .expect("read durable sessions")
        .into_iter()
        .find(|record| record.session_id == SESSION)
        .expect("durable session");
    assert_eq!(pending.desired_state, DesiredState::Removed);
    assert_eq!(
        pending.transaction.expect("removal intent").phase,
        super::super::conflict_stop::PROVEN_CONFLICT_REMOVAL_PHASE,
        "the refused retry preserves the proven-conflict intent phase"
    );

    // The recorded generation's own job is a safe neighbor: the proof accepts
    // it, so the retried removal finishes.
    unavailable.script_job(service_id(), job_script(Some(own_job_definition())));
    let removed = failed
        .remove(&fixture.id)
        .await
        .expect("the retried removal finishes after the identity is proven");
    assert!(removed.removed);
    assert!(removed.stopped);
    assert_eq!(fixture.record_count(), 0, "the removal finished");
    assert!(
        unavailable.retired() == vec![service_id()],
        "only the recorded generation's retired job is the proven one"
    );
    failed
        .inspect(&fixture.id)
        .await
        .expect_err("removed after the identity proof passed");
}

/// The job definition of a job that replaced the recorded worker's job under
/// its service ID.
fn foreign_definition() -> DefinitionFacts {
    DefinitionFacts {
        executable: PathBuf::from("/opt/other/pohunek-sessiond"),
        arguments: Vec::new(),
    }
}

const SHAPE_MISMATCH: &str = "resume_binding_shape_mismatch";

/// A client decides from the listed session whether to offer stop and remove:
/// a resume-binding conflict that names its worker is offered both, and the
/// daemon then ends it by the proven recorded identity.
#[tokio::test]
async fn a_resume_binding_shape_conflict_is_offered_and_removed_by_its_proven_identity() {
    let fixture = Fixture::build(
        RUNTIME,
        Arc::new(ReadableHost::new()),
        SHAPE_MISMATCH,
        RecordedGeneration::Full,
    )
    .await;
    let listed = fixture.registry.inspect(&fixture.id).await.expect("listed");
    let runtime = listed.runtime.as_ref().expect("runtime");
    assert_eq!(runtime.state, RuntimeState::Conflict);
    assert_eq!(runtime.loss_reason.as_deref(), Some(SHAPE_MISMATCH));
    assert_eq!(runtime.generation_recorded, Some(true));
    assert!(listed.can_stop(), "{listed:?}");
    assert!(listed.can_remove(), "{listed:?}");

    let removed = fixture
        .registry
        .remove(&fixture.id)
        .await
        .expect("the journal-proven dead generation can be removed");
    assert!(removed.removed);
    assert!(!removed.identity_proof_skipped);
    assert_eq!(fixture.record_count(), 0);
}

/// The proof is not bypassed by the helpers: a shape conflict whose journal
/// names another runtime is offered the actions, refused by the daemon, and
/// kept.
#[tokio::test]
async fn a_resume_binding_shape_conflict_with_another_runtime_in_its_journal_is_refused() {
    let fixture = Fixture::build(
        OTHER_RUNTIME,
        Arc::new(ReadableHost::new()),
        SHAPE_MISMATCH,
        RecordedGeneration::Full,
    )
    .await;
    let listed = fixture.registry.inspect(&fixture.id).await.expect("listed");
    assert!(listed.can_remove());
    let error = fixture
        .registry
        .remove(&fixture.id)
        .await
        .expect_err("an unproven identity is not removed");
    assert_eq!(error.code, "runtime_identity_mismatch", "{error:?}");
    assert_eq!(fixture.record_count(), 1);
    let error = fixture
        .registry
        .stop(&fixture.id)
        .await
        .expect_err("an unproven identity is not stopped");
    assert_eq!(error.code, "runtime_identity_mismatch", "{error:?}");
    assert_eq!(fixture.record_count(), 1);
}

/// A conflict that names no worker generation has no journal or job to
/// prove: removal and stop refuse it, and only the operator's explicit
/// unconfirmed-cleanup consent removes it, with a result that says the
/// proof was skipped.
#[tokio::test]
async fn a_conflict_without_a_generation_is_removed_only_with_consent_and_says_so() {
    let fixture = Fixture::build(
        RUNTIME,
        Arc::new(ReadableHost::new()),
        SHAPE_MISMATCH,
        RecordedGeneration::None,
    )
    .await;
    let listed = fixture.registry.inspect(&fixture.id).await.expect("listed");
    assert_eq!(
        listed.runtime.as_ref().map(|runtime| runtime.state),
        Some(RuntimeState::Conflict)
    );
    // The listed runtime reports that no generation is recorded, so a
    // client offers neither action; the daemon refuses both below.
    assert!(!listed.can_stop() && !listed.can_remove());
    assert_eq!(
        listed
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.generation_recorded),
        Some(false)
    );
    let from_list = fixture
        .registry
        .list()
        .await
        .into_iter()
        .find(|info| info.id == fixture.id)
        .expect("the conflict is listed");
    assert_eq!(from_list.runtime, listed.runtime, "list and inspect agree");
    let stored = std::fs::read_to_string(&fixture.store).expect("read the store");
    assert!(
        !stored.contains("generation_recorded"),
        "the store never holds the projected flag"
    );

    for error in [
        fixture
            .registry
            .remove(&fixture.id)
            .await
            .expect_err("no proof, no consent"),
        fixture
            .registry
            .stop(&fixture.id)
            .await
            .expect_err("a stop needs the proof"),
    ] {
        assert_eq!(error.code, "session_runtime_conflict", "{error:?}");
    }
    assert_eq!(fixture.record_count(), 1);
    assert!(fixture.supervisor.retired().is_empty());

    let removed = fixture
        .registry
        .remove_with(&fixture.id, crate::session::UnconfirmedCleanup::Accept)
        .await
        .expect("the consent removes a conflict without a generation");
    assert!(removed.removed);
    assert!(removed.identity_proof_skipped, "{removed:?}");
    assert_eq!(fixture.record_count(), 0);
    assert!(
        fixture.supervisor.retired().is_empty(),
        "no job is retired without a proven generation"
    );
    fixture.registry.inspect(&fixture.id).await.unwrap_err();
}

/// The consent never replaces a proof the record could give: a conflict that
/// names a generation, or only part of one, is refused and kept.
#[tokio::test]
async fn the_consent_does_not_skip_the_proof_of_a_recorded_or_partial_generation() {
    let accept = crate::session::UnconfirmedCleanup::Accept;
    let mismatching = Fixture::build(
        OTHER_RUNTIME,
        Arc::new(ReadableHost::new()),
        SHAPE_MISMATCH,
        RecordedGeneration::Full,
    )
    .await;
    let error = mismatching
        .registry
        .remove_with(&mismatching.id, accept)
        .await
        .expect_err("a named generation is proven even with consent");
    assert_eq!(error.code, "runtime_identity_mismatch", "{error:?}");
    assert_eq!(mismatching.record_count(), 1);

    let partial = Fixture::build(
        RUNTIME,
        Arc::new(ReadableHost::new()),
        SHAPE_MISMATCH,
        RecordedGeneration::Partial,
    )
    .await;
    let listed = partial.registry.inspect(&partial.id).await.expect("listed");
    assert_eq!(
        listed
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.generation_recorded),
        Some(false),
        "a partial generation is published as unrecorded"
    );
    assert!(!listed.can_stop() && !listed.can_remove());
    partial
        .registry
        .remove_with(&partial.id, accept)
        .await
        .expect_err("a partial generation is not an absent one");
    assert_eq!(partial.record_count(), 1);
}

/// The consent never removes a record while the daemon's evidence says a
/// worker of the session still runs: a non-terminal journal naming a running
/// worker refuses the removal, and the record and the journal survive.
#[tokio::test]
async fn the_consent_refuses_a_conflict_whose_journaled_worker_still_runs() {
    let fixture = Fixture::build(
        RUNTIME,
        Arc::new(ReadableHost::new()),
        SHAPE_MISMATCH,
        RecordedGeneration::None,
    )
    .await;
    let stand_in = LiveWorkerStandIn::spawn();
    write_live_journal(&fixture.state_root, RUNTIME, &stand_in);

    let error = fixture
        .registry
        .remove_with(&fixture.id, crate::session::UnconfirmedCleanup::Accept)
        .await
        .expect_err("a running journaled worker is never removed under the consent");
    assert_eq!(error.code, "runtime_identity_mismatch", "{error:?}");
    assert_eq!(fixture.record_count(), 1);
    assert!(fixture.journal.is_file(), "the journal survives");
}

/// The skipped proof sweeps every runtime the session's journals name, not
/// only the one the record names, and keeps the journals for the startup
/// collection.
#[tokio::test]
async fn the_consent_sweeps_a_journaled_runtime_the_record_does_not_name() {
    let fixture = Fixture::build(
        OTHER_RUNTIME,
        Arc::new(ReadableHost::new()),
        SHAPE_MISMATCH,
        RecordedGeneration::None,
    )
    .await;
    let mut marked = RemovalMarkedProcess::spawn(OTHER_RUNTIME, Some(SESSION)).await;

    let removed = fixture
        .registry
        .remove_with(&fixture.id, crate::session::UnconfirmedCleanup::Accept)
        .await
        .expect("the consent removes the conflict");
    assert!(
        removed.removed && removed.identity_proof_skipped,
        "{removed:?}"
    );
    assert!(!marked.alive(), "the journaled runtime's process was swept");
    assert_eq!(fixture.record_count(), 0);
    assert!(fixture.journal.is_file(), "the journals are kept");
}

/// A partial generation stays a partial generation after the entry rewrites
/// its record: the consent decides from what classification found.
#[tokio::test]
async fn a_rewritten_record_does_not_turn_a_partial_generation_into_an_absent_one() {
    let fixture = Fixture::build(
        RUNTIME,
        Arc::new(ReadableHost::new()),
        SHAPE_MISMATCH,
        RecordedGeneration::Partial,
    )
    .await;
    fixture
        .registry
        .write_entry_record(&fixture.id, |entry| {
            SessionRegistry::session_record(&fixture.id, entry, entry.desired_state, None)
        })
        .await
        .expect("rewrite the record from the entry");
    let stored = Store::new(fixture.store.clone())
        .load_sessions()
        .expect("read durable sessions")
        .remove(0);
    assert!(
        stored.runtime.executable.is_none() && stored.runtime.generation.is_none(),
        "the rewrite erased the partial generation"
    );

    fixture
        .registry
        .remove_with(&fixture.id, crate::session::UnconfirmedCleanup::Accept)
        .await
        .expect_err("the classified partial generation still refuses the skip");
    assert_eq!(fixture.record_count(), 1);
}

/// The durable stop state a `stop` left behind: the desired state and the
/// transaction of the stored record of the fixture session.
fn durable_stop_state(fixture: &Fixture) -> (DesiredState, Option<TransactionKind>) {
    durable_state_of(&fixture.store, SESSION)
}

fn durable_state_of(store: &Path, session: &str) -> (DesiredState, Option<TransactionKind>) {
    let record = Store::new(store.to_owned())
        .load_sessions()
        .expect("read durable sessions")
        .into_iter()
        .find(|record| record.session_id == session)
        .expect("durable session");
    (
        record.desired_state,
        record.transaction.map(|transaction| transaction.kind),
    )
}

/// Conflicted-runtime stop (`settle_failed_release`), `NotStopped`: the
/// supervisor is unreachable and its job is proven alive beside the live
/// journaled worker, so the retirement changed nothing. The stop intent is
/// rolled back: the durable record keeps its desired state and no
/// transaction, so a retried stop starts over.
#[tokio::test]
async fn a_stop_with_an_unproven_retirement_rolls_the_intent_back() {
    let fixture = Fixture::new(RUNTIME).await;
    let stand_in = LiveWorkerStandIn::spawn();
    let identity = stand_in.identity();
    write_live_journal(&fixture.state_root, RUNTIME, &stand_in);
    fixture.supervisor.script_job(
        service_id(),
        JobScript::Present {
            state: ServiceState::Running,
            process: Some(identity),
            definition: None,
        },
    );
    fixture.supervisor.script_retire_unavailable(service_id());

    let error = fixture
        .registry
        .stop(&fixture.id)
        .await
        .expect_err("the unreachable supervisor retires nothing");
    assert_eq!(
        error.code,
        crate::runtime::lifecycle::SUPERVISION_UNAVAILABLE,
        "{error:?}"
    );
    assert_eq!(
        fixture.supervisor.retired(),
        vec![service_id()],
        "only the recorded generation's job was retired"
    );
    assert_eq!(
        durable_stop_state(&fixture),
        (DesiredState::Running, None),
        "the untouched retirement rolls the durable stop intent back"
    );
    let info = fixture.registry.inspect(&fixture.id).await.expect("listed");
    assert_eq!(info.state, protocol::SessionState::Running);
}

/// Conflicted-runtime stop (`settle_failed_release`), `PartiallyStopped`: the
/// supervisor ended the live journaled worker but failed its retire call, so
/// the retirement partly took effect. The durable stop intent stays in its
/// requested phase, so reconciliation finishes the stop instead of treating
/// the runtime as untouched.
#[tokio::test]
async fn a_stop_with_a_partly_effective_retirement_keeps_the_intent() {
    let fixture = Fixture::new(RUNTIME).await;
    let stand_in = LiveWorkerStandIn::spawn();
    let identity = stand_in.identity();
    write_live_journal(&fixture.state_root, RUNTIME, &stand_in);
    fixture.supervisor.script_job(
        service_id(),
        JobScript::Present {
            state: ServiceState::Running,
            process: Some(identity),
            definition: None,
        },
    );
    fixture
        .supervisor
        .script_retire_ends_then_fails(service_id(), identity.pid);

    let error = fixture
        .registry
        .stop(&fixture.id)
        .await
        .expect_err("the failing supervisor proves no retirement");
    assert_eq!(
        error.code,
        crate::runtime::lifecycle::SUPERVISION_UNAVAILABLE,
        "{error:?}"
    );
    assert_eq!(
        fixture.supervisor.retired(),
        vec![service_id()],
        "only the recorded generation's job was retired"
    );
    assert_eq!(
        durable_stop_state(&fixture),
        (DesiredState::Stopped, Some(TransactionKind::Stop)),
        "the partly effective retirement keeps the durable stop intent"
    );
}

/// E6: the worker exit watcher reconnects a new `Worker` handle while a stop
/// waits for the old one. The escalation re-checks the connection identity
/// before anything is retired: it returns `session_runtime_transition_busy`
/// and clears the stop intent, so a retried stop runs against the reconnected
/// worker instead of the supervisor ending the wrong runtime.
#[tokio::test]
async fn a_stop_racing_a_reconnected_worker_returns_busy_and_clears_the_intent() {
    let mut escalation = Box::pin(Escalation::start("stop-racing-reconnect")).await;
    let registry = escalation.registry.clone();
    let id = escalation.id.clone();
    let unresponsive = escalation.worker.clone();
    let socket_path = unresponsive.socket_path().to_path_buf();
    // The original connection yields its lease, so the reconnected handle is
    // a distinct connection to the same worker identity.
    unresponsive
        .release_controller()
        .await
        .expect("release the controller lease");
    let reconnected =
        crate::runtime::Worker::connect_discovered(&socket_path, registry.daemon_instance_id())
            .await
            .expect("reconnect the worker");
    // The watcher's reconnect installs the handle after it wrote the durable
    // record, so that write lands over the committed stop intent.
    let adopted = registry
        .adopt_reconnected_worker(&id, &escalation.expected, reconnected)
        .await;
    assert!(
        matches!(
            adopted,
            crate::session::RuntimeTransitionOutcome::Applied(_)
        ),
        "the reconnect is adopted: {adopted:?}"
    );

    let error = escalation
        .end_unresponsive_worker()
        .await
        .expect_err("the reconnected worker is not the frozen one");
    assert_eq!(error.code, "session_runtime_transition_busy", "{error:?}");
    assert_eq!(
        durable_state_of(&escalation.store, &id.0),
        (DesiredState::Running, None),
        "the busy stop rolls the durable intent back"
    );

    let sessions = registry.inner.sessions.write().await;
    let entry = &sessions[&id];
    assert!(!entry.stopping, "the busy stop clears the stopping flag");
    assert_eq!(
        entry.stop_transaction_id, None,
        "the stop intent is cleared"
    );
    assert_eq!(entry.info.state, protocol::SessionState::Running);
}

/// Supervision retry delay that no scenario waits out: a scheduled retry is
/// observed as pending.
const RETRY_NEVER: Duration = Duration::from_hours(1);

/// Points the journal of the session's worker and its scripted supervisor job
/// at `identity`, so a scripted retirement ends the stand-in process instead of
/// the test process.
fn name_stand_in(
    registry: &SessionRegistry,
    supervisor: &ScriptedSupervisor,
    id: &SessionId,
    worker_id: &str,
    service: &ServiceId,
    identity: ProcessIdentity,
) {
    let journal = Journal::new(
        registry
            .inner
            .config
            .worker_state_root
            .clone()
            .expect("state root")
            .join(&id.0)
            .join(format!("{worker_id}.json")),
    );
    let mut recorded = journal.load().expect("worker journal");
    recorded.worker_pid = identity.pid;
    recorded.worker_start_identity = identity.start_identity.get().to_string();
    journal.write(&recorded).expect("rewrite worker journal");
    supervisor.script_job(
        service.clone(),
        JobScript::Present {
            state: ServiceState::Running,
            process: Some(identity),
            definition: None,
        },
    );
}

/// A live session on an in-process worker whose supervisor job and journal
/// name a stand-in process, with its stop intent committed the way a live stop
/// commits it before the worker is asked to stop.
struct Escalation {
    registry: SessionRegistry,
    supervisor: Arc<ScriptedSupervisor>,
    store: PathBuf,
    id: SessionId,
    service: ServiceId,
    worker: crate::runtime::Worker,
    identity: ProcessIdentity,
    transaction_id: String,
    expected: crate::session::RuntimeWatchIdentity,
    committed: Option<Box<crate::session::conflict_stop::CommittedStop>>,
    _stand_in: LiveWorkerStandIn,
}

impl Escalation {
    async fn start(tag: &str) -> Self {
        Box::pin(Self::start_with(
            tag,
            DesiredState::Stopped,
            TransactionKind::Stop,
        ))
        .await
    }

    /// A live worker whose committed intent is `desired` with a `kind`
    /// transaction, as the escalation of a stop or of a removal commits it.
    async fn start_with(tag: &str, desired: DesiredState, kind: TransactionKind) -> Self {
        let store = super::temp_store_path(tag);
        let (registry, supervisor) = super::scripted_registry(SessionRegistryConfig {
            shell_command: crate::session::ShellCommand::new("/bin/sh", ["-c", "sleep 30"]),
            store_path: Some(store.clone()),
            supervision_retry_initial: RETRY_NEVER,
            ..SessionRegistryConfig::default()
        });
        let created = registry.create(super::params()).await.expect("create");
        let id = created.id.clone();
        let record = super::stored_record(&store, &id);
        let service = ServiceId::parse(record.runtime.service_id.clone().expect("service id"))
            .expect("service id parses");
        let worker_id = record
            .info
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.worker_id.clone())
            .expect("worker id");

        let stand_in = LiveWorkerStandIn::spawn();
        let identity = stand_in.identity();
        name_stand_in(&registry, &supervisor, &id, &worker_id, &service, identity);

        let transaction_id = "stop-1".to_owned();
        let (worker, expected, previous_desired_state, intent) = {
            let mut sessions = registry.inner.sessions.write().await;
            let entry = sessions.get_mut(&id).expect("session entry");
            let crate::session::RuntimeHandle::Worker(worker) = &entry.runtime else {
                panic!("live worker runtime");
            };
            let worker = worker.clone();
            let expected = crate::session::RuntimeWatchIdentity::from_info(&entry.info)
                .expect("runtime identity");
            let previous_desired_state = entry.desired_state;
            entry.stopping = true;
            entry.stop_transaction_id = Some(transaction_id.clone());
            entry.desired_state = desired;
            let intent = SessionRegistry::session_record(
                &id,
                entry,
                desired,
                Some(crate::store::SessionTransaction {
                    id: transaction_id.clone(),
                    kind,
                    phase: "requested".to_owned(),
                    previous_worker_id: None,
                    previous_worker_instance_id: None,
                    daemon_instance_id: None,
                }),
            );
            (worker, expected, previous_desired_state, intent)
        };
        let committed = match Box::pin(registry.commit_intent(
            &id,
            intent,
            "its stop intent",
            "session_stop_intent_busy",
        ))
        .await
        .expect("commit the stop intent")
        {
            crate::session::IntentCommit::Committed { intent, previous } => {
                Box::new(crate::session::conflict_stop::CommittedStop {
                    previous_desired_state,
                    intent,
                    previous,
                })
            }
            crate::session::IntentCommit::Ended(state) => panic!("session ended: {state:?}"),
        };
        assert_eq!(
            durable_state_of(&store, &id.0),
            (desired, Some(kind)),
            "the intent is durable before the escalation"
        );
        Self {
            registry,
            supervisor,
            store,
            id,
            service,
            worker,
            identity,
            transaction_id,
            expected,
            committed: Some(committed),
            _stand_in: stand_in,
        }
    }

    async fn end_unresponsive_worker(&mut self) -> Result<(), protocol::ProtocolError> {
        let committed = self.committed.take().expect("the stop intent is committed");
        Box::pin(self.registry.end_unresponsive_worker(
            &self.id,
            &self.transaction_id,
            Some(&self.expected),
            &self.worker,
            committed,
        ))
        .await
    }

    fn supervision_retry_pending(&self) -> bool {
        self.registry
            .inner
            .supervision_retries
            .state
            .lock()
            .expect("supervision retry state is never poisoned")
            .pending
            .contains(&self.id.0)
    }

    async fn assert_stop_cleared(&self) {
        let sessions = self.registry.inner.sessions.write().await;
        let entry = &sessions[&self.id];
        assert!(!entry.stopping, "the failed escalation clears the stop");
        assert_eq!(entry.stop_transaction_id, None);
    }
}

/// E3, `NotStopped` at the live escalation: the supervisor is unreachable and
/// its job is proven alive beside the journaled worker, so the retirement
/// changed nothing. The committed stop intent is rolled back and a supervision
/// retry is scheduled.
#[tokio::test]
async fn an_escalation_that_retired_nothing_rolls_the_stop_intent_back() {
    let mut escalation = Box::pin(Escalation::start("escalation-not-stopped")).await;
    escalation
        .supervisor
        .script_retire_unavailable(escalation.service.clone());

    let error = escalation
        .end_unresponsive_worker()
        .await
        .expect_err("the unreachable supervisor retires nothing");

    assert_eq!(
        error.code,
        crate::runtime::lifecycle::SUPERVISION_UNAVAILABLE,
        "{error:?}"
    );
    assert_eq!(
        escalation.supervisor.retired(),
        vec![escalation.service.clone()],
        "only the recorded generation's job was retired"
    );
    assert_eq!(
        durable_state_of(&escalation.store, &escalation.id.0),
        (DesiredState::Running, None),
        "the untouched retirement rolls the durable stop intent back"
    );
    assert!(
        escalation.supervision_retry_pending(),
        "a supervision retry is scheduled"
    );
    escalation.assert_stop_cleared().await;
    let info = escalation
        .registry
        .inspect(&escalation.id)
        .await
        .expect("listed");
    assert_eq!(info.state, protocol::SessionState::Running);
}

/// `NotStopped` at the escalation of a removal (the rollback of a refused
/// create): the rolled-back intent is the removal that was committed, so the
/// stop is cleared and the session is back to its previous desired state.
#[tokio::test]
async fn an_escalation_of_a_removal_that_retired_nothing_rolls_the_removal_intent_back() {
    let mut escalation = Box::pin(Escalation::start_with(
        "escalation-removal-not-stopped",
        DesiredState::Removed,
        TransactionKind::Remove,
    ))
    .await;
    escalation
        .supervisor
        .script_retire_unavailable(escalation.service.clone());

    let error = escalation
        .end_unresponsive_worker()
        .await
        .expect_err("the unreachable supervisor retires nothing");

    assert_eq!(
        error.code,
        crate::runtime::lifecycle::SUPERVISION_UNAVAILABLE,
        "{error:?}"
    );
    assert_eq!(
        durable_state_of(&escalation.store, &escalation.id.0),
        (DesiredState::Running, None),
        "the untouched retirement rolls the durable removal intent back"
    );
    escalation.assert_stop_cleared().await;
    let sessions = escalation.registry.inner.sessions.write().await;
    assert_eq!(
        sessions[&escalation.id].desired_state,
        DesiredState::Running
    );
}

/// E3, `PartiallyStopped` at the live escalation: the supervisor ended the
/// journaled worker but failed its retire call. The durable stop intent is
/// kept and a supervision retry is scheduled to finish the stop.
#[tokio::test]
async fn an_escalation_with_a_partly_effective_retirement_keeps_the_intent_and_retries() {
    let mut escalation = Box::pin(Escalation::start("escalation-partially-stopped")).await;
    escalation
        .supervisor
        .script_retire_ends_then_fails(escalation.service.clone(), escalation.identity.pid);

    let error = escalation
        .end_unresponsive_worker()
        .await
        .expect_err("the failing supervisor proves no retirement");

    assert_eq!(
        error.code,
        crate::runtime::lifecycle::SUPERVISION_UNAVAILABLE,
        "{error:?}"
    );
    assert_eq!(
        escalation.supervisor.retired(),
        vec![escalation.service.clone()],
        "only the recorded generation's job was retired"
    );
    assert_eq!(
        durable_state_of(&escalation.store, &escalation.id.0),
        (DesiredState::Stopped, Some(TransactionKind::Stop)),
        "the partly effective retirement keeps the durable stop intent"
    );
    assert!(
        escalation.supervision_retry_pending(),
        "a supervision retry finishes the stop"
    );
    escalation.assert_stop_cleared().await;
}
