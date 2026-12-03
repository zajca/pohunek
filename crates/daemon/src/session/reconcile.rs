//! Startup adoption of durable session workers.

use std::collections::{HashMap, HashSet, VecDeque};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pohunek_platform::{filesystem::TrustedDir, process::BootIdentity, supervisor::WorkerKey};
use pohunek_service_config::preflight::CODE_WORKER_MARKER_LEGACY;
use pohunek_session_worker::OutdatedJournal;
use pohunek_worker_protocol::{
    AncestryMatcher, ControlCode, InspectSnapshot, PtyRelation, ReleasedIdentityClaim,
    RuntimePhase, SubagentField, BACKGROUND_MAX_ITEMS,
};
use protocol::{
    AgentActivity, BackgroundItem, BackgroundKind, BackgroundRevision, BackgroundStatus,
    RuntimeInventoryEntry, RuntimeInventoryEvent, RuntimeInventoryStatus, RuntimeRef,
    SessionBackground, SessionInitialInput, SessionInitialInputDrop, SessionInitialInputState,
    SubagentInfo, SubagentLifecycle, SubagentRevision, SubagentStateEvent, UnconfirmedProcess,
};
use serde::Deserialize;

use super::claim::{same_claim, ClaimKey, ClaimOrigin, PendingRelease};
use super::conflict_stop::is_conflict_proven_removal;
use super::settle::RescanSignal;
use super::supervision::{
    classify_unreachable, count_unaccepted, describe_unreadable_candidates, job_identity_mismatch,
    observe, record_accepted_process, with_settle_window, Cleanup, JobEvidence, JournalWorker,
    ManagerRecord, SweepOutcome, Unreachable, WorkerBounds, CREATE_COMPENSATION_PENDING,
    MAX_ACCEPTED_UNCONFIRMED_PROCESSES, RUNTIME_LOST, RUNTIME_LOST_CLEANUP_UNCONFIRMED,
    UNREADABLE_CANDIDATES_RECOVER, UNSUPERVISED_WORKER,
};
use super::tmpdir::TmpdirOwners;
use super::{
    clear_activity, current_time_millis, event, event_payload, event_runtime,
    identity_claim_expiry_is_valid, mpsc, present_lost_runtime, preserve_durable_worker_metadata,
    preserve_newer_updated_at, runtime_error, sort_subagents, terminalize_running_subagents,
    timestamp_now, watch, ActiveAgentReport, CancellationToken, DesiredState, DetectorConfig,
    DetectorConfigUpdate, DetectorInputs, DetectorScope, LossCause, LossProof, Mutex,
    ObservedAgent, ProtocolError, ResumeSnapshot, RuntimeHandle, RuntimeState,
    RuntimeWatchIdentity, SessionEntry, SessionId, SessionRecord, SessionRef, SessionRefKind,
    SessionRegistry, SessionRuntime, SessionState, StateSource, TurnEvents, Unavailability,
    UnconfirmedCleanup, Worker, WorkerError, WorkerMetadataApplyOutcome, WORKER_CONNECT_RETRY,
};
use crate::agent::host::RuntimeDefinition;
use crate::agent::profile::rights::ProfileRights;
use crate::agent::NativeReferenceProvenance;
use crate::procwatch::ProcessInspector;
use crate::runtime::lifecycle::{
    journal_schema_supported, observation_live, require_supported_journal_schema, Lifecycle,
    UnsupportedJournalSchema, IDENTITY_MISMATCH, SUPERVISION_AMBIGUOUS, SUPERVISION_UNAVAILABLE,
};
use crate::store::{ActiveAgentOrigin, ResumeBinding};

// Rust guideline compliant 2026-10-12

pub mod upgrade_preflight;

/// Discovery reason of a worker socket that does not answer.
const UNREACHABLE_SOCKET: &str = "worker_unavailable";

/// Reason of a worker whose id or runtime instance differs from the record's.
pub(super) const RUNTIME_IDENTITY_MISMATCH: &str = "runtime_identity_mismatch";

/// Reason of a recovery that found the worker it was meant to replace.
pub(super) const WORKER_GENERATION_NOT_ADVANCED: &str = "worker_generation_not_advanced";

/// `record` carrying the identity of the live worker the daemon observed, so
/// a runtime it will not adopt still has its processes attributed to the
/// session.
fn with_observed_worker(mut record: SessionRecord, snapshot: &InspectSnapshot) -> SessionRecord {
    record.worker_process = observed_worker(snapshot);
    record
}

/// The process identity a worker reports in its snapshot, bound to the
/// running boot.
fn observed_worker(snapshot: &InspectSnapshot) -> Option<crate::store::WorkerProcess> {
    Some(crate::store::WorkerProcess {
        pid: snapshot.worker_process.pid,
        start_identity: snapshot.worker_process.start_identity,
        boot_identity: super::host_boot_id()?,
    })
}

/// Whether the worker named by `worker_id` and `worker_instance_id` is not the
/// runtime the record binds; ids the record does not carry never conflict.
pub(super) fn runtime_identity_conflict(
    record: &SessionRecord,
    worker_id: &str,
    worker_instance_id: Option<&str>,
) -> bool {
    record
        .runtime
        .worker_id
        .as_deref()
        .is_some_and(|expected| expected != worker_id)
        || record
            .runtime
            .worker_instance_id
            .as_deref()
            .zip(worker_instance_id)
            .is_some_and(|(expected, actual)| expected != actual)
}

/// Whether the record's recovery is still waiting for a worker other than
/// `worker_id`.
pub(super) fn recovery_not_advanced(record: &SessionRecord, worker_id: &str) -> bool {
    record.transaction.as_ref().is_some_and(|transaction| {
        transaction.kind == crate::store::TransactionKind::Recover
            && transaction.previous_worker_id.as_deref() == Some(worker_id)
    })
}

/// Maximum worker journal accepted during daemon reconciliation.
const MAX_WORKER_JOURNAL_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone)]
struct DiscoveredWorker {
    slot: String,
    worker: Worker,
    snapshot: InspectSnapshot,
}

/// The classification of a worker whose supervisor cannot be reached.
const RECONNECTING: Unavailability = Unavailability::Other(RuntimeState::Reconnecting);
/// The classification of a worker or job that may still be live.
const CONFLICT: Unavailability = Unavailability::Other(RuntimeState::Conflict);

/// The proof and loss reason of a worker whose job ended and was retired.
///
/// A sweep that could not confirm every marked process gone leaves processes
/// that may survive, so that loss is not proven to end the session. The one
/// exception is a sweep blocked solely by processes whose markers are
/// unreadable while the user manager that held the worker is proven gone
/// within the recorded boot: those processes can only be members of the
/// manager's new instance, so the cause stands in for the sweep. Any other
/// blocker (a sweep that did not run, an inspection or signal error, a
/// signalled process that still runs) keeps the loss unproven, so
/// `session.resume` still makes its own confirmed sweep.
fn ended_loss(
    journaled: bool,
    swept: &SweepOutcome,
    loss_cause: Option<LossCause>,
) -> (LossProof, &'static str) {
    match (journaled, swept.cleanup) {
        (false, _) => (LossProof::Ended, "worker_unavailable"),
        (true, Cleanup::Complete) => (LossProof::Ended, RUNTIME_LOST),
        (true, Cleanup::Unconfirmed)
            if loss_cause == Some(LossCause::UserManagerLost)
                && swept.only_unreadable_candidates_blocked() =>
        {
            (LossProof::Ended, RUNTIME_LOST)
        }
        (true, Cleanup::Unconfirmed) => (LossProof::Unproven, RUNTIME_LOST_CLEANUP_UNCONFIRMED),
    }
}

/// Whether classifying an unreachable running worker finished its watch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LossClassification {
    /// The runtime was classified, or another operation already replaced it.
    Settled,
    /// Nothing was decided; the watcher keeps reconnecting.
    Pending,
}

/// What the per-session worker socket yielded during reconciliation.
#[derive(Debug)]
enum SocketEvidence {
    /// No socket exists for the session.
    Absent,
    /// Exactly one authenticated worker answered on the session's socket.
    Worker(Box<DiscoveredWorker>),
    /// A socket answered but cannot be adopted (incompatible protocol or a
    /// mismatched identity); its worker is left alive. The process identity
    /// is that of the worker when it answered with a snapshot.
    Unusable(
        RuntimeState,
        &'static str,
        Option<crate::store::WorkerProcess>,
    ),
    /// Several live workers claim the session.
    Multiple,
    /// The runtime root could not be enumerated, or the session's socket did
    /// not answer before the connect deadline, so whether a worker still
    /// serves the session is unknown.
    Unknown(String),
}

/// Why a discovered worker socket yielded no inspected worker.
#[derive(Debug)]
enum ProbeFailure {
    /// The connection or the inspection failed with this error.
    Failed(WorkerError),
    /// The socket did not answer before the connect deadline; carries the
    /// detail reported as unknown evidence.
    Unresponsive(String),
}

/// Workers found by startup discovery.
#[derive(Debug, Default)]
struct WorkerDiscovery {
    /// Inspected workers, keyed by the session each claims.
    workers: HashMap<String, Vec<DiscoveredWorker>>,
    /// Inventory of every answering socket.
    inventory: Vec<RuntimeInventoryEntry>,
    /// Runtime slots whose socket did not answer before the connect deadline,
    /// with the detail reported as unknown evidence.
    unresponsive: HashMap<String, String>,
    /// The process identity of each answering worker startup refuses to
    /// adopt, keyed by the runtime slot it answers in.
    refused: HashMap<String, crate::store::WorkerProcess>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct JournalEvidence {
    schema_version: u32,
    session_id: String,
    worker_id: String,
    /// Daemon-issued generation the worker was started as.
    generation: String,
    /// Absolute executable the worker runs.
    executable: PathBuf,
    worker_pid: u32,
    worker_start_identity: String,
    boot_identity: String,
    /// Kernel creation number of the worker, valid within `boot_identity`;
    /// absent for a worker on a host without process lineage and for a worker
    /// of the previous release.
    #[serde(default)]
    worker_spawn_id: Option<String>,
    /// Kernel coalitions of the worker as `<resource>:<jetsam>`, valid within
    /// `boot_identity`; absent for a worker on a host without coalitions and
    /// for a worker of the previous release.
    #[serde(default)]
    worker_coalitions: Option<String>,
    /// Unified control-group path of the worker, valid within `boot_identity`;
    /// absent for a worker on a host without a unified hierarchy and for a
    /// worker of the previous release.
    #[serde(default)]
    worker_control_group: Option<String>,
    /// The user service manager that held the worker as its unit, valid within
    /// `boot_identity`; absent for a worker that was not a unit of a user
    /// manager and for a worker of the previous release.
    #[serde(default)]
    worker_manager: Option<JournalManager>,
    /// Identifier of the boot the worker ran in; absent for a worker that did
    /// not record one.
    #[serde(default)]
    boot_session_id: Option<String>,
    #[serde(rename = "runtime_id")]
    worker_instance_id: Option<String>,
    /// Package release of the worker that wrote the journal; every journal of
    /// a readable schema carries it.
    #[serde(default)]
    version: Option<String>,
    child: Option<JournalChild>,
    cols: Option<u16>,
    rows: Option<u16>,
    phase: JournalPhase,
    outcome: Option<JournalOutcome>,
    #[serde(default)]
    subagents: Vec<pohunek_worker_protocol::SubagentSnapshot>,
    /// Hook schema id the worker journaled; absent for a worker that predates
    /// schema delivery.
    #[serde(default)]
    hook_schema: Option<String>,
    /// Lowest private-protocol version the worker serves.
    #[serde(default)]
    protocol_minimum: Option<u16>,
    /// Highest private-protocol version the worker serves.
    #[serde(default)]
    protocol_maximum: Option<u16>,
    /// Immutable launch identity the worker accepted, when it accepted one.
    #[serde(default)]
    launch_identity: Option<JournalLaunchIdentity>,
    /// Latest active identity claim the worker journaled.
    #[serde(default)]
    active_identity: Option<JournalActiveIdentity>,
    /// Latest accepted release of an active identity.
    #[serde(default)]
    active_identity_release: Option<JournalReleasedIdentity>,
    /// Latest native reference the verified launch process reported.
    #[serde(default)]
    native_reference_claim: Option<JournalNativeReference>,
}

/// The latest native reference a worker journaled for its launch process.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct JournalNativeReference {
    provider: String,
    process: JournalProcess,
    sequence: u64,
    reference_kind: String,
    native_reference: String,
}

/// The recovery facts of a worker's accepted launch identity.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct JournalLaunchIdentity {
    provider: String,
    reference_kind: String,
    native_reference: String,
    process: Option<JournalProcess>,
}

/// First worker release that marks its PTY children with
/// `POHUNEK_WORKER_INSTANCE_ID`.
///
/// Earlier workers mark them only with `POHUNEK_RUNTIME_ID`, which no sweep,
/// hook or process inspector reads, so a runtime they own could never be
/// cleaned up or reported on; such a worker is not adopted
/// ([`CODE_WORKER_MARKER_LEGACY`]). Lowering the bound lets startup adopt a
/// runtime whose processes no sweep can attribute.
const FIRST_INSTANCE_MARKER_RELEASE: semver::Version = semver::Version::new(0, 33, 1);

/// How the retirement of a terminal generation's job ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Retirement {
    /// The job is gone: retired, absent, or there was none to retire.
    Done,
    /// The job holding the service ID is not the generation's and was left alone.
    Refused,
    /// The job could not be inspected or retired; the background re-check retries.
    Pending,
}

impl JournalEvidence {
    /// Whether the journaled worker release marks its children with
    /// `POHUNEK_WORKER_INSTANCE_ID`.
    ///
    /// A journal whose release is missing or not a semantic version proves
    /// nothing and counts as not marking them.
    pub(super) fn marks_worker_instance(&self) -> bool {
        self.version
            .as_deref()
            .and_then(|version| semver::Version::parse(version).ok())
            .is_some_and(|version| version >= FIRST_INSTANCE_MARKER_RELEASE)
    }

    /// The journaled worker release, for operator-facing text.
    pub(super) fn release(&self) -> &str {
        self.version.as_deref().unwrap_or("unknown")
    }

    /// Returns the worker process facts this journal records.
    pub(super) fn worker(&self) -> JournalWorker<'_> {
        JournalWorker {
            session_id: &self.session_id,
            worker_id: &self.worker_id,
            pid: self.worker_pid,
            start_identity: &self.worker_start_identity,
            boot_identity: &self.boot_identity,
            spawn_id: self.worker_spawn_id.as_deref(),
            coalitions: self.worker_coalitions.as_deref(),
            control_group: self.worker_control_group.as_deref(),
            manager: self.worker_manager.as_ref().map(|manager| ManagerRecord {
                pid: manager.pid,
                start_identity: &manager.start_identity,
            }),
            boot_session_id: self.boot_session_id.as_deref(),
            worker_instance_id: self.worker_instance_id.as_deref(),
        }
    }
}

/// The service-manager process a worker journaled.
#[derive(Debug, Clone, Deserialize)]
struct JournalManager {
    pid: u32,
    /// Platform start identity, as the worker recorded it.
    start_identity: String,
}

#[derive(Debug, Clone, Deserialize)]
struct JournalChild {
    pid: u32,
    /// Platform start identity, as the worker recorded it.
    #[serde(default)]
    start_identity: String,
}

/// A process a journaled identity names.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct JournalProcess {
    pid: u32,
    #[serde(default)]
    start_identity: String,
}

impl JournalProcess {
    /// The process as the worker reports it over its socket; `None` for a
    /// start identity that is not a number.
    fn wire(&self) -> Option<pohunek_worker_protocol::ProcessIdentity> {
        Some(pohunek_worker_protocol::ProcessIdentity {
            pid: self.pid,
            start_identity: self.start_identity.parse().ok()?,
        })
    }
}

/// The live active identity claim a worker journaled.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct JournalActiveIdentity {
    provider: String,
    process: JournalProcess,
    sequence: u64,
    expires_at: String,
    reference_kind: Option<String>,
    native_reference: Option<String>,
}

/// The release of an active identity a worker journaled.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct JournalReleasedIdentity {
    provider: String,
    process: JournalProcess,
    sequence: u64,
}

impl JournalEvidence {
    /// The inspection snapshot this journal stands for, as the live worker
    /// would report it, or the reason it cannot be built.
    ///
    /// The upgrade preflight cannot ask the worker, so it judges the snapshot
    /// its journal implies with the functions adoption applies to the real one.
    pub(super) fn snapshot(&self) -> Result<InspectSnapshot, &'static str> {
        const UNREADABLE: &str = "worker_journal_unreadable";
        let wire = |process: &JournalProcess| process.wire().ok_or(UNREADABLE);
        let child_process = match &self.child {
            Some(child) => Some(wire(&JournalProcess {
                pid: child.pid,
                start_identity: child.start_identity.clone(),
            })?),
            None => None,
        };
        let launch_identity = match &self.launch_identity {
            Some(claim) => Some(pohunek_worker_protocol::ReportedLaunchIdentity {
                provider: claim.provider.clone(),
                process: wire(claim.process.as_ref().ok_or(UNREADABLE)?)?,
                reference_kind: claim.reference_kind.clone(),
                native_reference: claim.native_reference.clone(),
            }),
            None => None,
        };
        // The worker reports an active claim only while it has not expired.
        let active_identity = match &self.active_identity {
            Some(claim) if identity_claim_expiry_is_valid(&claim.expires_at) => {
                Some(pohunek_worker_protocol::ActiveIdentityClaim {
                    provider: claim.provider.clone(),
                    process: wire(&claim.process)?,
                    sequence: claim.sequence,
                    expires_at: claim.expires_at.clone(),
                    reference_kind: claim.reference_kind.clone(),
                    native_reference: claim.native_reference.clone(),
                    agent: None,
                    origin: None,
                    reported_session: None,
                })
            }
            _ => None,
        };
        let active_identity_release = match &self.active_identity_release {
            Some(release) => Some(ReleasedIdentityClaim {
                provider: release.provider.clone(),
                process: wire(&release.process)?,
                sequence: release.sequence,
            }),
            None => None,
        };
        let native_reference = match &self.native_reference_claim {
            Some(claim) => Some(pohunek_worker_protocol::ReportedNativeReference {
                provider: claim.provider.clone(),
                process: wire(&claim.process)?,
                sequence: claim.sequence,
                reference_kind: claim.reference_kind.clone(),
                native_reference: claim.native_reference.clone(),
            }),
            None => None,
        };
        let phase = match self.phase {
            JournalPhase::Bootstrap => RuntimePhase::Uninitialized,
            JournalPhase::Starting => RuntimePhase::Starting,
            JournalPhase::Live => RuntimePhase::Running,
            JournalPhase::Terminal => RuntimePhase::Exited,
            JournalPhase::NeverInitialized | JournalPhase::Faulted => RuntimePhase::Faulted,
        };
        Ok(InspectSnapshot {
            session_id: pohunek_worker_protocol::SessionId::new(&self.session_id)
                .map_err(|_invalid| UNREADABLE)?,
            worker_id: pohunek_worker_protocol::WorkerId::new(&self.worker_id)
                .map_err(|_invalid| UNREADABLE)?,
            worker_instance_id: self
                .worker_instance_id
                .as_deref()
                .map(pohunek_worker_protocol::WorkerInstanceId::new)
                .transpose()
                .map_err(|_invalid| UNREADABLE)?,
            phase,
            worker_process: wire(&JournalProcess {
                pid: self.worker_pid,
                start_identity: self.worker_start_identity.clone(),
            })?,
            child_process,
            dimensions: None,
            history_start_offset: 0,
            next_offset: 0,
            exit: None,
            launch_identity,
            active_identity,
            active_identity_release,
            native_reference,
            subagents: self.subagents.clone(),
            hook_schema: self.hook_schema.clone(),
            background: None,
            active_identity_revision: None,
            prompt_accepted_sequence: None,
            drains_streams_on_terminal_ack: false,
            placement: None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum JournalPhase {
    Bootstrap,
    Starting,
    Live,
    Terminal,
    NeverInitialized,
    Faulted,
}

#[derive(Debug, Clone, Deserialize)]
struct JournalOutcome {
    exit_code: Option<i32>,
    signal: Option<String>,
    success: bool,
    /// The worker force-closed the PTY output before it reached EOF; absent,
    /// and so `false`, in a previous release's journal.
    #[serde(default)]
    output_forced_closed: bool,
}

#[derive(Debug)]
struct WorkerIdentityProjection {
    active: Option<ActiveAgentReport>,
    release: Option<ReleasedIdentityClaim>,
    /// Whether `release` names the active agent the record held.
    release_names_held: bool,
    privately_reported: bool,
}

impl WorkerIdentityProjection {
    fn unreported() -> Self {
        Self {
            active: None,
            release: None,
            release_names_held: false,
            privately_reported: false,
        }
    }
}

impl SessionRegistry {
    /// Gives a forwarded active identity the profile label it was reported
    /// under.
    ///
    /// The label is opaque to the worker. It becomes the active agent only when
    /// it resolves, against `pinned` for a pinned session, to a profile whose
    /// base is the claim's provider; otherwise the active agent stays the
    /// provider and the unresolved label is logged.
    fn relabel_forwarded_identity(
        &self,
        record: &mut SessionRecord,
        projection: &mut WorkerIdentityProjection,
        snapshot: &InspectSnapshot,
        pinned: Option<&Arc<RuntimeDefinition>>,
    ) {
        let Some(claim) = snapshot
            .active_identity
            .as_ref()
            .filter(|claim| claim.origin == Some(pohunek_worker_protocol::ClaimOrigin::Forwarded))
        else {
            return;
        };
        let (Some(label), Some(active)) = (claim.agent.as_deref(), projection.active.as_mut())
        else {
            return;
        };
        if label == claim.provider {
            return;
        }
        let resolved = match pinned {
            Some(pinned) => self.inner.profiles.resolve_agent_pinned(label, pinned),
            None => self.inner.profiles.resolve_agent(label),
        };
        if resolved.is_ok_and(|resolved| resolved.base.as_str() == claim.provider) {
            label.clone_into(&mut active.agent);
            record.info.active_agent = Some(label.to_owned());
        } else {
            tracing::warn!(
                name: "session.active_identity.label_unresolved",
                session_id = %record.info.id.0,
                label,
                provider = %claim.provider,
                "the forwarded agent label does not resolve to a profile of its provider; the provider is the active agent"
            );
        }
    }

    /// The hook schema id `snapshot` is validated with: the one the worker
    /// journaled, else the schema of the session's pinned runtime.
    ///
    /// A worker that predates schema delivery journals none, so the daemon
    /// re-projects its claims with the schema its runtime resolves to now.
    fn effective_hook_schema_id(
        &self,
        record: &SessionRecord,
        snapshot: &InspectSnapshot,
    ) -> Option<String> {
        if snapshot.hook_schema.is_some() {
            return snapshot.hook_schema.clone();
        }
        let pin = record
            .recovery
            .as_ref()
            .map(|binding| binding.launch_binding.clone())
            .unwrap_or_default();
        self.session_hook_schema(&record.info.agent_base, &pin)
            .map(|schema| schema.id.to_owned())
    }

    /// The hook schema a snapshot a worker of `record` carries is validated
    /// with: the schema id the journal names must resolve, and a worker that
    /// journaled none is validated with the schema of the record's own
    /// runtime.
    pub(super) fn record_hook_schema(
        &self,
        record: &SessionRecord,
        journaled: Option<&str>,
    ) -> Result<Option<&'static pohunek_worker_protocol::HookSchema>, &'static str> {
        reported_hook_schema(journaled).map(|reported| {
            reported.or_else(|| {
                let pin = record
                    .recovery
                    .as_ref()
                    .map(|binding| binding.launch_binding.clone())
                    .unwrap_or_default();
                self.session_hook_schema(&record.info.agent_base, &pin)
            })
        })
    }

    pub(super) async fn apply_worker_metadata_snapshot(
        &self,
        id: &SessionId,
        snapshot: &InspectSnapshot,
    ) -> WorkerMetadataApplyOutcome {
        let commit = {
            let sessions = self.inner.sessions.lock().await;
            let Some(entry) = sessions.get(id) else {
                return WorkerMetadataApplyOutcome::Discarded;
            };
            Arc::clone(&entry.identity_commit)
        };
        let _held = commit.lock().await;
        Box::pin(self.apply_worker_metadata_snapshot_locked(id, snapshot)).await
    }

    /// [`Self::apply_worker_metadata_snapshot`] for a caller that holds the
    /// session's identity-commit guard.
    #[expect(
        clippy::too_many_lines,
        reason = "one locked projection keeps identity and subagent snapshot updates atomic"
    )]
    pub(super) async fn apply_worker_metadata_snapshot_locked(
        &self,
        id: &SessionId,
        snapshot: &InspectSnapshot,
    ) -> WorkerMetadataApplyOutcome {
        #[cfg(test)]
        if snapshot.phase == RuntimePhase::Running
            && self
                .inner
                .worker_imports_blocked
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            return WorkerMetadataApplyOutcome::Retryable(super::WorkerMetadataRetryCause::Commit);
        }
        let expected_worker_id = snapshot.worker_id.to_string();
        let expected_worker_instance_id = snapshot
            .worker_instance_id
            .as_ref()
            .map(ToString::to_string);
        let (mut memory_base, import_pin, fence, claim_reported_activity) = {
            let sessions = self.inner.sessions.lock().await;
            let Some(entry) = sessions.get(id) else {
                return WorkerMetadataApplyOutcome::Discarded;
            };
            let record = Self::session_record(id, entry, entry.desired_state, None);
            if let Some(outcome) = metadata_currency_outcome(
                id,
                worker_metadata_record_currency(
                    &record,
                    &expected_worker_id,
                    expected_worker_instance_id.as_deref(),
                ),
            ) {
                return outcome;
            }
            (
                record,
                entry.pinned.clone(),
                entry.identity_fence.clone(),
                entry
                    .active_agent
                    .as_ref()
                    .is_some_and(|active| active.activity_reported),
            )
        };
        #[cfg(test)]
        self.hold_snapshot_window().await;
        // A snapshot older than the identity revision already committed for
        // this worker instance cannot change the active identity; everything
        // else it carries still applies.
        let identity_superseded = fence.as_ref().is_some_and(|fence| {
            Some(fence.worker_instance_id.as_str()) == expected_worker_instance_id.as_deref()
                && snapshot
                    .active_identity_revision
                    .is_some_and(|revision| revision < fence.revision)
        });
        let mut projected = InspectSnapshot {
            hook_schema: self.effective_hook_schema_id(&memory_base, snapshot),
            ..snapshot.clone()
        };
        if identity_superseded {
            projected.active_identity = None;
            projected.active_identity_release = None;
        }
        let snapshot = &projected;
        let mut outcome = WorkerMetadataApplyOutcome::Applied;
        let mut identities_accepted = true;
        if snapshot.launch_identity.is_some() || snapshot.active_identity.is_some() {
            if let Err(failure) =
                validate_worker_identity_processes(&*self.inner.inspector, snapshot)
            {
                let (reason, retryable) = failure.reason_and_retryability();
                if retryable {
                    tracing::debug!(session_id = %id.0, reason, "worker identity process validation is retryable");
                } else {
                    tracing::warn!(session_id = %id.0, reason, "rejected worker identity process claim");
                }
                identities_accepted = false;
                outcome = if retryable {
                    WorkerMetadataApplyOutcome::Retryable(
                        super::WorkerMetadataRetryCause::IdentityValidation,
                    )
                } else {
                    WorkerMetadataApplyOutcome::Discarded
                };
            }
        }
        let subagents = match import_worker_subagents(snapshot) {
            Ok(subagents) => subagents,
            Err(reason) => {
                tracing::warn!(session_id = %id.0, reason, "rejected worker subagent snapshot");
                return WorkerMetadataApplyOutcome::Discarded;
            }
        };
        // `None` leaves the held snapshot as it is: a rejected background must not
        // discard the subagent and identity updates of the same snapshot.
        let background_update = match import_worker_background(snapshot) {
            Ok((background, drops)) => {
                log_background_drops(id, drops);
                Some(background)
            }
            Err(reason) => {
                tracing::warn!(session_id = %id.0, reason, "rejected worker background snapshot");
                None
            }
        };
        let durable_base = match self.load_durable_session_record(id).await {
            Ok(Some(record)) => record,
            Ok(None) if self.inner.store.is_none() => memory_base.clone(),
            Ok(None) => return WorkerMetadataApplyOutcome::Discarded,
            Err(error) => {
                tracing::debug!(session_id = %id.0, error = %error, "worker metadata store load is retryable");
                return WorkerMetadataApplyOutcome::Retryable(
                    super::WorkerMetadataRetryCause::Commit,
                );
            }
        };
        if let Some(outcome) = metadata_currency_outcome(
            id,
            worker_metadata_record_currency(
                &durable_base,
                &expected_worker_id,
                expected_worker_instance_id.as_deref(),
            ),
        ) {
            return outcome;
        }
        let mut candidate = memory_base.clone();
        preserve_durable_worker_metadata(&durable_base, &mut candidate);
        // The snapshot above may predate a `set_metadata` edit that the durable
        // base already holds; the owner's metadata is not the worker's to change.
        candidate
            .info
            .metadata
            .clone_from(&durable_base.info.metadata);
        if let (Some(recovery), Some(durable)) =
            (candidate.recovery.as_mut(), durable_base.recovery.as_ref())
        {
            recovery.metadata.clone_from(&durable.metadata);
        }
        // The journaled reference is trusted by its generation binding, not by
        // the liveness of the processes the identity claims name.
        import_native_reference(&mut candidate, snapshot);
        let projection = if identities_accepted {
            match import_worker_identities(&mut candidate, snapshot) {
                Ok(mut projection) => {
                    self.relabel_forwarded_identity(
                        &mut candidate,
                        &mut projection,
                        snapshot,
                        import_pin.as_ref(),
                    );
                    projection
                }
                Err(reason) => {
                    tracing::warn!(session_id = %id.0, reason, "rejected worker identity snapshot");
                    identities_accepted = false;
                    outcome = WorkerMetadataApplyOutcome::Discarded;
                    WorkerIdentityProjection::unreported()
                }
            }
        } else {
            WorkerIdentityProjection::unreported()
        };
        // The activity a claim reported ends with the claim, in the record the
        // release is written to as well as in memory.
        let activity_ends = projection.release_names_held && claim_reported_activity;
        let end_reported_activity = |record: &mut SessionRecord| {
            if activity_ends {
                clear_activity(&mut record.info);
                record.info.state_source = StateSource::Process;
            }
        };
        end_reported_activity(&mut candidate);
        candidate.info.subagents.clone_from(&subagents);
        if let Some(update) = &background_update {
            candidate.info.background.clone_from(update);
        }
        if candidate != durable_base {
            candidate.info.updated_at = timestamp_now();
        }
        preserve_newer_updated_at(&memory_base.info.updated_at, &mut candidate.info.updated_at);
        #[cfg(test)]
        if projection.privately_reported {
            self.hold_metadata_apply().await;
        }
        // The record holds the worker's journaled claim even when a memory
        // claim overlays it in memory: the journal is the durable truth.
        if candidate != durable_base {
            if let Err(error) = self
                .write_session_record_if_current(durable_base, candidate.clone())
                .await
            {
                tracing::debug!(session_id = %id.0, error = %error, "worker metadata store write did not commit");
                return metadata_write_failure_outcome(&error);
            }
        }
        #[cfg(test)]
        self.hold_first_store_write().await;

        let (current_after_store, pinned) = {
            let sessions = self.inner.sessions.lock().await;
            let Some(entry) = sessions.get(id) else {
                return WorkerMetadataApplyOutcome::Discarded;
            };
            let current = Self::session_record(id, entry, entry.desired_state, None);
            if let Some(outcome) = metadata_currency_outcome(
                id,
                worker_metadata_record_currency(
                    &current,
                    &expected_worker_id,
                    expected_worker_instance_id.as_deref(),
                ),
            ) {
                return outcome;
            }
            (current, entry.pinned.clone())
        };
        if current_after_store != memory_base {
            let durable_before_rebase = candidate.clone();
            candidate = current_after_store.clone();
            preserve_durable_worker_metadata(&durable_before_rebase, &mut candidate);
            end_reported_activity(&mut candidate);
            if candidate != durable_before_rebase {
                if let Err(error) = self
                    .write_session_record_if_current(durable_before_rebase, candidate.clone())
                    .await
                {
                    tracing::debug!(session_id = %id.0, error = %error, "rebased worker metadata store write did not commit");
                    return metadata_write_failure_outcome(&error);
                }
            }
            memory_base = current_after_store;
        }

        let mut pinned = pinned;
        let mut stale_resolutions = 0;
        let updated = loop {
            // A worker-reported agent runs the detector a live report of it
            // selects. Its profile is read off the sessions lock.
            let registry = self.inner.profiles.runtimes().registry();
            let reported_detector_config = projection.active.as_ref().and_then(|active| {
                self.active_agent_detector_config(&candidate.info, pinned.as_ref(), Some(active))
            });
            let mut sessions = self.inner.sessions.lock().await;
            let Some(entry) = sessions.get_mut(id) else {
                return WorkerMetadataApplyOutcome::Discarded;
            };
            let current = Self::session_record(id, entry, entry.desired_state, None);
            // The narrow projection may rebase once across a benign live-state
            // change, but another concurrent change keeps the snapshot retryable.
            if current != memory_base {
                return WorkerMetadataApplyOutcome::Retryable(
                    super::WorkerMetadataRetryCause::Commit,
                );
            }
            // A package change replaced a definition the detector resolved
            // against: applying it would restore the previous detector rules,
            // so it is resolved again against the current one.
            if projection.privately_reported
                && (!super::same_pin(entry.pinned.as_ref(), pinned.as_ref())
                    || !Arc::ptr_eq(&registry, &self.inner.profiles.runtimes().registry()))
            {
                pinned = entry.pinned.clone();
                drop(sessions);
                stale_resolutions += 1;
                if stale_resolutions > super::MAX_STALE_REPORT_RESOLUTIONS {
                    return WorkerMetadataApplyOutcome::Retryable(
                        super::WorkerMetadataRetryCause::Commit,
                    );
                }
                continue;
            }
            let subagent_events = subagents
                .iter()
                .filter(|subagent| {
                    entry.info.subagents.iter().find(|current| {
                        current.provider == subagent.provider && current.id == subagent.id
                    }) != Some(*subagent)
                })
                .cloned()
                .collect::<Vec<_>>();
            let projected = apply_identity_projection(
                entry,
                &candidate,
                &projection,
                snapshot,
                &self.inner.turns,
            );
            if identities_accepted && !identity_superseded {
                advance_identity_fence(
                    entry,
                    expected_worker_instance_id.as_deref(),
                    snapshot.active_identity_revision,
                );
            }
            if projected.active {
                // A projected claim is bound or released by a scan that reads
                // its process, so ask for one.
                entry.procwatch_rescan.request();
                let mut config = reported_detector_config
                    .clone()
                    .unwrap_or_else(|| entry.default_detector_config.clone());
                // The running configuration carries the generation's launch
                // name, which a candidate does not.
                config.launch_name.clone_from(&entry.launch_name);
                // Reconfiguring restarts detection, so an agent whose
                // configuration already runs keeps its detector state.
                if entry.detector_config.borrow().config != config {
                    super::send_detector_config(entry, config);
                }
            }
            let subagents_changed = entry.info.subagents != subagents;
            entry.info.subagents = subagents;
            let background_changed = match background_update.as_ref() {
                Some(update) if entry.info.background != *update => {
                    entry.info.background.clone_from(update);
                    true
                }
                _ => false,
            };
            let changed = projected.any || subagents_changed || background_changed;
            entry
                .last_native_report
                .clone_from(&candidate.native_identity_ordering);
            if changed {
                let mut updated_at = candidate.info.updated_at.clone();
                preserve_newer_updated_at(&entry.info.updated_at, &mut updated_at);
                entry.info.updated_at = updated_at;
            }
            break (
                changed,
                entry.published_info(),
                subagent_events,
                background_changed,
            );
        };
        if updated.0 {
            self.persist_resume_binding(id).await;
            self.emit(event::SESSION_UPDATED, &updated.1);
            let runtime = event_runtime(&updated.1);
            for subagent in updated.2 {
                let event = crate::events::event(
                    event::SUBAGENT_STATE,
                    event_payload(SubagentStateEvent {
                        session_id: id.clone(),
                        subagent,
                        runtime: runtime.clone(),
                    }),
                );
                self.publish(event);
            }
            if updated.3 {
                self.emit_background_state(&updated.1);
            }
        } else if identities_accepted
            && (snapshot.launch_identity.is_some() || snapshot.active_identity.is_some())
        {
            // A concurrent applier may have committed the same identity to
            // memory and still be writing its resume binding. Persisting here
            // queues behind that write on the persist lock, so an applied
            // snapshot always leaves the binding matching the record.
            self.persist_resume_binding(id).await;
        }
        if identities_accepted {
            Box::pin(self.settle_pending_activity(id)).await;
            WorkerMetadataApplyOutcome::Applied
        } else {
            outcome
        }
    }

    /// Loads logical records and adopts their exact surviving workers.
    ///
    /// Evidence is the native supervisor's jobs, the worker sockets, and the
    /// worker journals, joined on each record's current generation; every
    /// record is classified under its session's lifecycle lock. Ended jobs of
    /// stale generations are retired, and sessions whose supervisor cannot be
    /// inspected are retried in the background.
    ///
    /// This never invokes provider-native resume. An absent, conflicting, or
    /// incompatible runtime remains visible with an explicit runtime state.
    ///
    /// Afterwards every private temporary directory without a record or a
    /// resume binding is deleted.
    ///
    /// # Errors
    ///
    /// Returns a store error when logical records cannot be loaded. Individual
    /// worker failures are classified per session and do not abort startup.
    #[expect(
        clippy::too_many_lines,
        reason = "startup reconciliation is one ordered pass whose evidence feeds the TMPDIR sweep at its end"
    )]
    pub async fn reconcile_workers(&self) -> Result<(), ProtocolError> {
        let Some(store) = self.inner.store.clone() else {
            return Ok(());
        };
        let (records, resume_bindings, rejected) = load_durable_state(Arc::clone(&store)).await?;
        warn_unimported_legacy_state(&store, &records, &resume_bindings);
        let mut resume_bindings = resume_bindings
            .into_iter()
            .map(|binding| (binding.session_id.clone(), binding))
            .collect::<HashMap<_, _>>();

        let lifecycle = self.lifecycle().ok();
        let (mut discovered, socket_failure) = match self.discover_workers(&records).await {
            Ok(discovered) => (discovered, None),
            Err(detail) => (WorkerDiscovery::default(), Some(detail)),
        };
        let mut inventory = std::mem::take(&mut discovered.inventory);
        let mut journals =
            scan_all_worker_journals(self.inner.config.worker_state_root.clone()).await;
        let stale_journal = |key: &WorkerKey| match &journals {
            Ok(journals) => journals.get(key.session_id()).map_or(Ok(None), |scan| {
                scan.journal_of_generation(key.generation())
                    .map(|journal| journal.map(JournalEvidence::worker))
            }),
            Err(detail) => Err(detail.clone()),
        };
        let (stale_jobs, job_failure) = self
            .retire_stale_jobs(lifecycle.as_ref(), &records, stale_journal)
            .await;
        inventory.extend(stale_jobs);
        for entry in inventory
            .iter()
            .filter(|entry| entry.status != RuntimeInventoryStatus::Managed)
        {
            let event = crate::events::event(
                event::SESSION_RUNTIME_DISCOVERED,
                event_payload(RuntimeInventoryEvent {
                    entry: entry.clone(),
                }),
            );
            self.publish(event);
        }
        let session_owners = session_owners(
            &records,
            &resume_bindings,
            &rejected,
            &discovered,
            &inventory,
            DiscoveryFailures {
                sockets: socket_failure.as_deref(),
                jobs: job_failure.as_deref(),
            },
            &journals,
        );
        *self.inner.runtime_inventory.lock().await = inventory;
        let journal_sessions: HashSet<String> = journals
            .as_ref()
            .map(|journals| journals.keys().cloned().collect())
            .unwrap_or_default();
        // The scans of sessions no startup evidence names are the candidates of
        // the journal collection; the per-record loop below consumes the rest.
        let orphan_scans: HashMap<String, WorkerJournalScan> =
            match (&mut journals, &session_owners) {
                (Ok(scans), TmpdirOwners::Known(owners)) => {
                    scans.extract_if(|id, _| !owners.contains(id)).collect()
                }
                _ => HashMap::new(),
            };

        // Every record is reconciled inline in this task before the daemon
        // reports readiness, so the sweeps of all of them share one settle
        // window and startup waits at most one sweep grace for
        // unreadable-marker processes, however many runtimes they block.
        with_settle_window(Box::pin(async {
            for mut record in records {
                let id = SessionId(record.session_id.clone());
                let _guard = self.lock_lifecycle(&id).await;
                let binding = resume_bindings.remove(&record.session_id);
                if let Err(reason) = self.merge_resume_binding(&mut record, binding) {
                    if !self
                        .insert_unavailable_record(record, RuntimeState::Conflict, reason)
                        .await
                    {
                        self.schedule_supervision_retry(&id);
                    }
                    continue;
                }
                let socket = self
                    .startup_socket_evidence(
                        &record.session_id,
                        socket_failure.as_deref(),
                        &mut discovered,
                    )
                    .await;
                let scan = match &mut journals {
                    Ok(journals) => Ok(journals.remove(&record.session_id).unwrap_or_default()),
                    Err(detail) => Err(detail.clone()),
                };
                if Box::pin(self.reconcile_logical(
                    record,
                    socket,
                    scan.as_ref().map_err(String::as_str),
                    lifecycle.as_ref(),
                    false,
                ))
                .await
                {
                    self.schedule_supervision_retry(&id);
                }
            }
        }))
        .await;
        let owners = self
            .complete_session_owners(session_owners, lifecycle.as_ref())
            .await;
        self.delete_orphaned_session_tmpdirs(owners.clone().with_sessions(journal_sessions))
            .await;
        self.collect_worker_journals(owners, orphan_scans).await;
        Ok(())
    }

    /// Completes the owners startup evidence names with a strict discovery of
    /// the supervisor's jobs.
    ///
    /// The supervisor's lenient discovery may omit a job whose inspection
    /// raced; a strict discovery that cannot list every job leaves the
    /// ownership unknown, so neither temporary directories nor journal
    /// directories are deleted.
    async fn complete_session_owners(
        &self,
        owners: TmpdirOwners,
        lifecycle: Option<&Lifecycle<'_>>,
    ) -> TmpdirOwners {
        match (owners, lifecycle) {
            (TmpdirOwners::Known(mut known), Some(lifecycle)) => {
                match lifecycle.supervisor.discover_strict().await {
                    Ok(jobs) => {
                        known.extend(jobs.iter().filter_map(|job| {
                            WorkerKey::from_service_id(&job.id)
                                .ok()
                                .map(|key| key.session_id().to_owned())
                        }));
                        TmpdirOwners::Known(known)
                    }
                    Err(error) => TmpdirOwners::unknown_after_failure(format!(
                        "the strict worker job discovery failed: {error}"
                    )),
                }
            }
            (owners, _) => owners,
        }
    }

    /// The detector configuration of a session whose active agent is `active`,
    /// chosen as a live report or observation chooses it, or `None` when the
    /// session's default configuration runs.
    ///
    /// A reconciled session starts with it, and a worker-reported identity
    /// switches to it. It reads profile files, so callers resolve it outside
    /// the sessions lock.
    fn active_agent_detector_config(
        &self,
        info: &protocol::SessionInfo,
        pinned: Option<&Arc<RuntimeDefinition>>,
        active: Option<&ActiveAgentReport>,
    ) -> Option<DetectorConfig> {
        let (Some(active), Some(active_base)) = (active, info.active_agent_base.as_ref()) else {
            return None;
        };
        let unresolved = |error: &ProtocolError| {
            tracing::warn!(
                name: "session.active_agent.detector_unresolved",
                session_id = %info.id.0,
                agent = %active.agent,
                error = %error,
                "the active agent does not resolve; the session's default detector runs until it reports again"
            );
        };
        let own_runtime = *active_base == info.agent_base;
        if active.observed {
            // Without a pin, the session's own runtime is unserved.
            if own_runtime {
                return pinned.map(|definition| DetectorConfig::for_definition(definition));
            }
            return match self.inner.profiles.runtimes().resolve_ref(active_base) {
                Ok(definition) => Some(DetectorConfig::for_definition(&definition)),
                Err(error) => {
                    unresolved(&error);
                    None
                }
            };
        }
        let resolved = match pinned {
            Some(pinned) => self
                .inner
                .profiles
                .resolve_agent_pinned(&active.agent, pinned),
            None => self.inner.profiles.resolve_agent(&active.agent),
        };
        match resolved {
            // Without a pin, the session's own runtime is unserved and a
            // report of it is refused, so the launch default stays.
            Ok(resolved)
                if pinned.is_none()
                    && RuntimeRef::from(resolved.base.clone()) == info.agent_base =>
            {
                None
            }
            Ok(resolved) => Some(super::detector_config_for_resolved_agent(&resolved)),
            Err(error) => {
                unresolved(&error);
                None
            }
        }
    }

    /// Classifies the socket evidence startup discovery found for a session,
    /// taking its candidates out of `discovered`; `failure` is why the
    /// runtime root could not be enumerated at all.
    async fn startup_socket_evidence(
        &self,
        session_id: &str,
        failure: Option<&str>,
        discovered: &mut WorkerDiscovery,
    ) -> SocketEvidence {
        let unresponsive = discovered.unresponsive.get(session_id);
        if let Some(detail) = failure.or(unresponsive.map(String::as_str)) {
            return SocketEvidence::Unknown(detail.to_owned());
        }
        let mut candidates = discovered.workers.remove(session_id).unwrap_or_default();
        match candidates.as_slice() {
            [candidate] if candidate.slot == session_id => {
                SocketEvidence::Worker(Box::new(candidates.remove(0)))
            }
            [] => match self.inventory_state_for_slot(session_id).await {
                Some((state, reason)) => {
                    SocketEvidence::Unusable(state, reason, discovered.refused.remove(session_id))
                }
                None => SocketEvidence::Absent,
            },
            _ => SocketEvidence::Multiple,
        }
    }

    /// Repairs the native recovery of `record` and merges its persisted
    /// resume `binding`.
    ///
    /// Returns the reason when the binding contradicts the record, which
    /// quarantines adoption. A record that carries a stop or removal intent
    /// adopts nothing, so a contradiction does not stop it from being finished
    /// from the record and the worker evidence alone.
    fn merge_resume_binding(
        &self,
        record: &mut SessionRecord,
        mut binding: Option<ResumeBinding>,
    ) -> Result<(), &'static str> {
        self.repair_native_recovery(record, binding.as_mut());
        let Some(binding) = binding else {
            return Ok(());
        };
        let merged = merge_persisted_recovery(record, binding);
        if record.desired_state == DesiredState::Running {
            merged
        } else {
            Ok(())
        }
    }

    /// Reads the persisted resume binding of `session_id`.
    async fn load_resume_binding(
        &self,
        session_id: &str,
    ) -> Result<Option<ResumeBinding>, ProtocolError> {
        let Some(store) = self.inner.store.clone() else {
            return Ok(None);
        };
        let wanted = session_id.to_owned();
        tokio::task::spawn_blocking(move || {
            store.load_resume().map(|bindings| {
                bindings
                    .into_iter()
                    .rev()
                    .find(|binding| binding.session_id == wanted)
            })
        })
        .await
        .map_err(|_join_error| {
            runtime_error(
                "session_store_failed",
                format!("resume binding read task panicked for {session_id}"),
            )
        })?
        .map_err(|error| {
            runtime_error(
                "session_store_failed",
                format!("failed to read the resume binding of {session_id}: {error}"),
            )
        })
    }

    /// Re-reconciles one durable record from fresh evidence.
    ///
    /// Used by the supervision retry, with the session's lifecycle lock held.
    /// Returns whether the supervisor is still unavailable; the in-memory entry
    /// is left untouched in that case.
    pub(super) async fn reconcile_single_session(&self, mut record: SessionRecord) -> bool {
        // The persisted binding is judged again on every pass, so a
        // quarantine whose classification could not be written stays in force.
        let binding = match self.load_resume_binding(&record.session_id).await {
            Ok(binding) => binding,
            Err(error) => {
                tracing::warn!(session_id = %record.session_id, error = %error, "the resume binding cannot be read; the session stays pending");
                return true;
            }
        };
        if let Err(reason) = self.merge_resume_binding(&mut record, binding) {
            return !self
                .insert_unavailable_record(record, RuntimeState::Conflict, reason)
                .await;
        }
        let lifecycle = self.lifecycle().ok();
        let socket = self.session_socket_evidence(&record).await;
        let scan = self.session_journals(&record.session_id).await;
        // One re-check waits at most one sweep grace for unreadable-marker
        // processes, whichever of its sweeps meet them.
        with_settle_window(Box::pin(self.reconcile_logical(
            record,
            socket,
            scan.as_ref().map_err(String::as_str),
            lifecycle.as_ref(),
            true,
        )))
        .await
    }

    /// Collects the socket evidence of one session from every worker socket.
    ///
    /// The session's own slot decides what answers there; every other slot is
    /// probed too, because a worker anywhere under the runtime root can claim
    /// the session. Any such claim is [`SocketEvidence::Multiple`] whatever
    /// the own slot shows, exactly as startup discovery treats duplicate
    /// claims. A slot held by the controller of another session is not
    /// probed: its claim is that session's.
    ///
    /// Every connection and inspection is bounded by the connect deadline; a
    /// session slot that does not answer in time is unknown evidence, so
    /// nothing is touched and the session stays pending.
    async fn session_socket_evidence(&self, record: &SessionRecord) -> SocketEvidence {
        let Some(runtime_root) = self.inner.config.worker_runtime_root.clone() else {
            return SocketEvidence::Absent;
        };
        let slots = match tokio::task::spawn_blocking(move || discover_runtime_slots(&runtime_root))
            .await
        {
            Ok(Ok(slots)) => slots,
            Ok(Err(error)) => {
                tracing::warn!(error = %error, "failed to enumerate durable worker runtime root");
                return SocketEvidence::Unknown(format!(
                    "worker runtime root cannot be enumerated: {error}"
                ));
            }
            Err(error) => {
                tracing::warn!(error = %error, "durable worker discovery task panicked");
                return SocketEvidence::Unknown(format!(
                    "worker runtime root discovery failed: {error}"
                ));
            }
        };
        let held = self.controlled_worker_sockets().await;
        let mut own = SocketEvidence::Absent;
        for (slot, socket) in slots {
            if slot == record.session_id {
                own = self.own_slot_evidence(record, slot, &socket).await;
                continue;
            }
            match held.iter().find(|(path, _)| *path == socket) {
                Some((_, owner)) if *owner != record.session_id => continue,
                Some(_) => return SocketEvidence::Multiple,
                None => {}
            }
            // A slot that fails or stays silent proves no claim, as in
            // startup discovery, where it is inventoried or ignored.
            if let Ok((_worker, snapshot)) = self.connect_and_inspect(&socket).await {
                if snapshot.session_id.as_str() == record.session_id {
                    return SocketEvidence::Multiple;
                }
            }
        }
        own
    }

    /// Worker sockets some registered session's controller holds, with the
    /// session each belongs to.
    async fn controlled_worker_sockets(&self) -> Vec<(PathBuf, String)> {
        self.inner
            .sessions
            .lock()
            .await
            .iter()
            .filter_map(|(id, entry)| match &entry.runtime {
                super::RuntimeHandle::Worker(worker) => {
                    Some((worker.socket_path().to_path_buf(), id.0.clone()))
                }
                super::RuntimeHandle::Unavailable(_) => None,
            })
            .collect()
    }

    /// Connects the worker socket of the session's own slot and classifies
    /// what answers there.
    async fn own_slot_evidence(
        &self,
        record: &SessionRecord,
        slot: String,
        socket: &Path,
    ) -> SocketEvidence {
        match self.connect_and_inspect(socket).await {
            Ok((worker, snapshot)) => {
                if snapshot.session_id.as_str() != slot
                    || persisted_identity_mismatch(record, &snapshot)
                {
                    SocketEvidence::Unusable(
                        RuntimeState::Conflict,
                        IDENTITY_MISMATCH,
                        observed_worker(&snapshot),
                    )
                } else {
                    SocketEvidence::Worker(Box::new(DiscoveredWorker {
                        slot,
                        worker,
                        snapshot,
                    }))
                }
            }
            Err(ProbeFailure::Unresponsive(detail)) => SocketEvidence::Unknown(detail),
            Err(ProbeFailure::Failed(error)) => {
                // Same classification startup discovery applies to its inventory.
                match classify_connect_error(&error) {
                    (RuntimeState::Incompatible, reason) => {
                        SocketEvidence::Unusable(RuntimeState::Incompatible, reason, None)
                    }
                    (RuntimeState::Lost, _) => SocketEvidence::Absent,
                    _ => SocketEvidence::Unusable(RuntimeState::Conflict, IDENTITY_MISMATCH, None),
                }
            }
        }
    }

    /// Classifies one durable record from its socket, journal, and job evidence.
    ///
    /// The record's current generation binds the evidence: a socket counts only
    /// when its worker's journal names that generation, terminal journals of
    /// other generations are history, and only that generation's job is
    /// inspected. Returns whether the session needs the background re-check:
    /// its supervisor was unavailable, its generation is ambiguous, a worker
    /// that answers or a job the supervisor shows keeps it in conflict, the
    /// job of its proven-ended generation could not be retired, or its
    /// durable removal intent could not be finished. In `retry` mode an
    /// unchanged outcome leaves the current entry untouched.
    ///
    /// A removal intent is finished, not imported, once the generation is
    /// proven ended with no worker answering (an exact terminal journal or an
    /// ended job) or its answering worker confirms the stop. A stop intent
    /// (or committed stop) over a generation whose job ended and whose worker
    /// is gone ends `stopped` ([`Self::settle_ended_stop`]), never `lost`.
    ///
    /// `scan` is `Err` when the journals could not be scanned. Missing socket
    /// or journal evidence decides nothing: the session is ambiguous and
    /// re-checked, because only a successful scan without a journal of the
    /// generation proves that its worker never journaled.
    #[expect(
        clippy::too_many_lines,
        reason = "the classification table stays in one place so every row is visible together"
    )]
    async fn reconcile_logical(
        &self,
        record: SessionRecord,
        socket: SocketEvidence,
        scan: Result<&WorkerJournalScan, &str>,
        lifecycle: Option<&Lifecycle<'_>>,
        retry: bool,
    ) -> bool {
        let mut record = match self.roll_back_undelivered_create(record).await {
            UndeliveredCreate::Proceed(record) => record,
            UndeliveredCreate::Pending(record) => {
                Box::pin(self.hold_pending_unpersisted(record, retry)).await;
                return true;
            }
            UndeliveredCreate::Gone(id) => {
                let _evicted = self.remove_session_entry(&id).await;
                return false;
            }
        };
        let generation = match super::Generation::from_record(&record.session_id, &record.runtime) {
            Ok(generation) => generation,
            Err(error) => {
                tracing::debug!(session_id = %record.session_id, error = %error, "record names a malformed worker generation");
                if let SocketEvidence::Worker(candidate) = &socket {
                    record = with_observed_worker(record, &candidate.snapshot);
                }
                return !self
                    .insert_unavailable_record(record, RuntimeState::Conflict, IDENTITY_MISMATCH)
                    .await;
            }
        };
        let complete = match (&socket, scan) {
            (SocketEvidence::Unknown(detail), _) => Err(detail.as_str()),
            (_, scan) => scan,
        };
        let scan = match complete {
            Ok(scan) => scan,
            Err(detail) => {
                tracing::debug!(session_id = %record.session_id, detail, "worker evidence is incomplete; nothing is touched");
                self.mark_ambiguous(record, retry).await;
                return true;
            }
        };
        match socket {
            SocketEvidence::Multiple => {
                self.mark_pending(
                    record,
                    RuntimeState::Conflict,
                    "multiple_worker_candidates",
                    retry,
                )
                .await;
                return true;
            }
            SocketEvidence::Worker(candidate) => {
                let bound = generation.as_ref().and_then(|generation| {
                    scan.evidence
                        .iter()
                        .find(|journal| journal.worker_id == candidate.snapshot.worker_id.as_str())
                        .filter(|journal| journal.generation == generation.generation())
                        .map(|journal| (generation, journal))
                });
                let Some((generation, journal)) = bound else {
                    tracing::debug!(
                        session_id = %record.session_id,
                        worker_id = %candidate.snapshot.worker_id,
                        "live worker is not bound to the record's generation"
                    );
                    self.mark_pending(
                        with_observed_worker(record, &candidate.snapshot),
                        RuntimeState::Conflict,
                        IDENTITY_MISMATCH,
                        retry,
                    )
                    .await;
                    return true;
                };
                // A worker older than the worker-instance marker leaves children
                // no sweep can attribute, so its live runtime is refused and left
                // alone. A stop or removal intent and an ended worker are settled
                // through the worker below.
                if record.desired_state == DesiredState::Running
                    && matches!(
                        candidate.snapshot.phase,
                        RuntimePhase::Running | RuntimePhase::Starting
                    )
                    && !journal.marks_worker_instance()
                {
                    tracing::warn!(
                        name: "session.runtime.legacy_worker",
                        session_id = %record.session_id,
                        worker_id = %journal.worker_id,
                        worker.release = journal.release(),
                        "live worker of release {{worker.release}} predates the worker-instance \
                         marker and is not adopted; removing the session retires it and loses \
                         its runtime"
                    );
                    self.mark_inventory_unmanaged(&record.session_id, CODE_WORKER_MARKER_LEGACY)
                        .await;
                    self.mark_pending(
                        with_observed_worker(record, &candidate.snapshot),
                        RuntimeState::Incompatible,
                        CODE_WORKER_MARKER_LEGACY,
                        retry,
                    )
                    .await;
                    return false;
                }
                match observe(lifecycle, generation).await {
                    JobEvidence::Present(observation) => {
                        if let Some(detail) =
                            job_identity_mismatch(&observation, generation, Some(&journal.worker()))
                        {
                            tracing::debug!(session_id = %record.session_id, detail, "live worker's job does not match its generation");
                            self.mark_pending(
                                with_observed_worker(record, &candidate.snapshot),
                                RuntimeState::Conflict,
                                IDENTITY_MISMATCH,
                                retry,
                            )
                            .await;
                            return true;
                        }
                    }
                    // The authenticated worker proves its generation through
                    // its journal; a job the supervisor cannot show does not
                    // make its live PTY any less adoptable.
                    JobEvidence::Absent => {
                        self.note_unsupervised_worker(
                            &record.session_id,
                            &candidate.snapshot,
                            &generation.service_id(),
                        )
                        .await;
                    }
                    JobEvidence::Unavailable(detail) => {
                        tracing::warn!(session_id = %record.session_id, detail, "adopting a live worker without supervisor evidence");
                    }
                }
                return Box::pin(self.reconcile_record(
                    record,
                    Some((candidate.worker, candidate.snapshot)),
                    retry,
                ))
                .await;
            }
            SocketEvidence::Absent | SocketEvidence::Unusable(..) | SocketEvidence::Unknown(_) => {}
        }

        let creating = uncommitted_create(&record);
        let scoped = scan.scoped_to(generation.as_ref());
        match classify_terminal_journals(&scoped, &record) {
            // The journal proves the generation ended and no worker answers,
            // so the removal intent is finished; the finalizer still proves
            // every worker journaled for the generation gone.
            TerminalJournalClassification::Exact(_)
                if record.desired_state == DesiredState::Removed
                    && generation.is_some()
                    && matches!(socket, SocketEvidence::Absent) =>
            {
                return Box::pin(self.finish_removal_intent(
                    record,
                    generation.as_ref(),
                    lifecycle,
                    retry,
                ))
                .await;
            }
            // The create never committed and its runtime ended, so it is
            // compensated instead of imported as a terminal session.
            TerminalJournalClassification::Exact(_)
                if creating && matches!(socket, SocketEvidence::Absent) =>
            {
                return self
                    .settle_ended_create(record, generation.as_ref(), lifecycle, retry)
                    .await;
            }
            TerminalJournalClassification::Exact(evidence) => {
                let session_id = record.session_id.clone();
                // A pending stop ends only with confirmed cleanup, whichever
                // way the worker's end is proven.
                if is_pending_stop(&record)
                    && matches!(socket, SocketEvidence::Absent)
                    && !self
                        .stop_cleanup_confirmed(&record.session_id, generation.as_ref())
                        .await
                {
                    self.mark_pending(record, RuntimeState::Conflict, SUPERVISION_AMBIGUOUS, retry)
                        .await;
                    return true;
                }
                let worker = evidence.worker().identity();
                if !self.import_terminal_journal(record, *evidence).await {
                    return true;
                }
                // The imported outcome is recorded first; the job of the
                // proven-terminal generation otherwise stays registered (a
                // launchd `RunAtLoad` job stays loaded after its worker exits).
                // A worker that still answers keeps its final output until it
                // exits, and a later reconciliation retires the job then.
                if !matches!(socket, SocketEvidence::Absent) {
                    return false;
                }
                return self
                    .retire_terminal_generation(
                        &session_id,
                        generation.as_ref(),
                        lifecycle,
                        Some(worker),
                    )
                    .await
                    == Retirement::Pending;
            }
            TerminalJournalClassification::Conflict => {
                return !self
                    .insert_unavailable_record(
                        record,
                        RuntimeState::Conflict,
                        "worker_journal_identity_mismatch",
                    )
                    .await;
            }
            TerminalJournalClassification::Absent => {}
        }
        if let SocketEvidence::Unusable(state, reason, worker) = socket {
            // A conflicting worker still answers there, so its end is watched.
            let watched = state == RuntimeState::Conflict;
            if worker.is_some() {
                record.worker_process = worker;
            }
            self.mark_pending(record, state, reason, retry).await;
            return watched;
        }
        let id = SessionId(record.session_id.clone());
        let Some(generation) = generation else {
            if creating {
                self.compensate_abandoned_create(&id).await;
                return false;
            }
            return !self
                .insert_lost_record(record, "worker_unavailable", LossProof::Unproven, None)
                .await;
        };

        let live_journals = scoped
            .evidence
            .iter()
            .filter(|journal| journal.phase != JournalPhase::Terminal)
            .collect::<Vec<_>>();
        let journal = match live_journals.as_slice() {
            [] => None,
            [journal] => Some(*journal),
            [_, _, ..] => {
                tracing::debug!(session_id = %id.0, "several journals claim the record's generation");
                self.mark_ambiguous(record, retry).await;
                return true;
            }
        };
        if let (Some(journal), Some(expected)) = (journal, record.runtime.worker_id.as_deref()) {
            if journal.worker_id != expected {
                return !self
                    .insert_unavailable_record(record, RuntimeState::Conflict, IDENTITY_MISMATCH)
                    .await;
            }
        }
        let job = observe(lifecycle, &generation).await;
        if creating && scoped.evidence.is_empty() {
            if let JobEvidence::Present(observation) = &job {
                if observation_live(observation)
                    && job_identity_mismatch(observation, &generation, None).is_none()
                {
                    // No worker of this generation ever journaled, so the
                    // create that registered it died with its daemon.
                    tracing::info!(session_id = %id.0, service_id = %generation.service_id(), "settling the live job of an abandoned create");
                    self.mark_ambiguous(record, retry).await;
                    self.settle_abandoned_create(id, generation);
                    return false;
                }
            }
        }
        // A worker that cannot be reached may still have journaled a switch the
        // daemon never imported; its own generation's journal is the evidence.
        // A previous-release worker keeps that switch only as its active claim,
        // which the terminal import applies when no reference is journaled.
        if let Some(snapshot) = journal.and_then(|journal| journal.snapshot().ok()) {
            let schema = self.record_hook_schema(&record, snapshot.hook_schema.as_deref());
            import_terminal_native_reference(&mut record, &snapshot, schema);
        }
        let worker = journal.map(JournalEvidence::worker);
        match classify_unreachable(
            &job,
            &generation,
            worker.as_ref(),
            self.inner.inspector.as_ref(),
        ) {
            Unreachable::Unavailable(detail) => {
                tracing::debug!(session_id = %id.0, detail, "worker supervisor is unavailable; nothing is touched");
                if !retry || self.classification_unpersisted(&record.session_id) {
                    // An uncommitted classification leaves the session pending
                    // all the same.
                    let _persisted = self
                        .insert_unavailable_record(
                            record,
                            RuntimeState::Reconnecting,
                            SUPERVISION_UNAVAILABLE,
                        )
                        .await;
                }
                true
            }
            Unreachable::Ambiguous(detail) => {
                tracing::debug!(session_id = %id.0, detail, "worker generation is ambiguous; nothing is touched");
                self.mark_ambiguous(record, retry).await;
                true
            }
            Unreachable::Mismatch(detail) => {
                tracing::debug!(session_id = %id.0, detail, "worker job identity mismatch; failing closed");
                self.mark_pending(record, RuntimeState::Conflict, IDENTITY_MISMATCH, retry)
                    .await;
                true
            }
            Unreachable::Ended {
                journaled,
                worker_instance_id,
                bounds,
                loss_cause,
            } => {
                // The removal finalizer sweeps every runtime of the
                // generation itself and finishes only on a confirmed sweep.
                if !creating && record.desired_state == DesiredState::Removed {
                    return Box::pin(self.finish_removal_intent(
                        record,
                        Some(&generation),
                        lifecycle,
                        retry,
                    ))
                    .await;
                }
                // `worker_instance_id` is set only for a journaled worker proven gone;
                // a generation that never journaled has nothing proven to
                // sweep, so only its job is retired.
                let swept = match worker_instance_id.as_deref() {
                    Some(worker_instance_id) => {
                        self.sweep_lost_runtime_detailed(&id.0, worker_instance_id, bounds)
                            .await
                    }
                    None => SweepOutcome::complete(),
                };
                let exit = match lifecycle {
                    Some(lifecycle) => {
                        Box::pin(self.read_exit(&id.0, lifecycle, &generation)).await
                    }
                    None => None,
                };
                let retired = match lifecycle {
                    Some(lifecycle) => lifecycle.retire(&generation).await,
                    None => Ok(()),
                };
                if let Err(error) = &retired {
                    tracing::warn!(
                        session_id = %id.0,
                        service_id = %generation.service_id(),
                        error = %error,
                        "failed to retire the ended worker generation"
                    );
                }
                if creating {
                    // The abandoned create is compensated only once its job
                    // is gone, so the deleted record never hides a job.
                    if retired.is_ok() {
                        self.forget_exit(&id.0);
                        self.compensate_abandoned_create(&id).await;
                        return false;
                    }
                    if !retry || self.classification_unpersisted(&record.session_id) {
                        // An uncommitted classification leaves the session
                        // pending all the same.
                        let _persisted = self
                            .insert_unavailable_record(
                                record,
                                RuntimeState::Reconnecting,
                                SUPERVISION_UNAVAILABLE,
                            )
                            .await;
                    }
                    return true;
                }
                // `Lost` counts as ended, so a later removal skips retirement:
                // it is published only once the job is gone, and a failed
                // retirement is re-checked until it succeeds.
                if retired.is_err() {
                    self.mark_pending(
                        record,
                        RuntimeState::Reconnecting,
                        SUPERVISION_UNAVAILABLE,
                        retry,
                    )
                    .await;
                    return true;
                }
                // A stop the user asked for ended the runtime on purpose:
                // the outcome is a stop, never a loss.
                if record.desired_state == DesiredState::Stopped {
                    self.forget_exit(&id.0);
                    return Box::pin(self.settle_ended_stop(record, Some(&generation), retry))
                        .await;
                }
                let (proof, reason) = ended_loss(journaled, &swept, loss_cause);
                let committed = self
                    .insert_ended_record(record, reason, proof, exit, loss_cause)
                    .await;
                if committed {
                    self.forget_exit(&id.0);
                }
                !committed
            }
        }
    }

    /// Whether the marked processes of every runtime of `generation` are
    /// proven gone, the cleanup a stop requires before it can end.
    ///
    /// The sweep covers only runtimes the journals of the generation prove
    /// and never accepts unreadable-marker processes. Without a generation
    /// there is nothing to sweep.
    async fn stop_cleanup_confirmed(
        &self,
        session_id: &str,
        generation: Option<&super::Generation>,
    ) -> bool {
        if generation.is_none() {
            return true;
        }
        match self
            .sweep_removed_runtimes(
                &SessionId(session_id.to_owned()),
                generation,
                None,
                UnconfirmedCleanup::Refuse,
                false,
            )
            .await
        {
            Ok(_accepted) => true,
            Err(error) => {
                tracing::warn!(session_id, error = %error, "the stop waits for its cleanup to be confirmed");
                false
            }
        }
    }

    /// Settles the stop of a runtime proven ended: its worker gone and its
    /// job retired by the caller.
    ///
    /// A runtime ended through its supervisor (the stop of a conflicted
    /// runtime retires the job) leaves a live-phase journal, so no terminal
    /// journal can prove the stop. The record's own stop evidence does: a
    /// stop intent that was not committed yet is finished as `stopped`, and a
    /// stop that was committed is kept as it is. Cleanup that is not confirmed
    /// ([`Self::stop_cleanup_confirmed`]) decides nothing; the session stays
    /// pending and the re-check sweeps again. Returns whether the session
    /// needs that re-check.
    ///
    /// The caller imported the generation journal's native reference into
    /// `record` before classifying the unreachable worker, so the stop keeps
    /// a switch the dead worker journaled.
    async fn settle_ended_stop(
        &self,
        mut record: SessionRecord,
        generation: Option<&super::Generation>,
        retry: bool,
    ) -> bool {
        if !self
            .stop_cleanup_confirmed(&record.session_id, generation)
            .await
        {
            self.mark_pending(record, RuntimeState::Conflict, SUPERVISION_AMBIGUOUS, retry)
                .await;
            return true;
        }
        let id = SessionId(record.session_id.clone());
        record.transaction = None;
        record.info.state = SessionState::Stopped;
        record.info.state_source = StateSource::Process;
        clear_activity(&mut record.info);
        clear_active_identity(&mut record);
        if !self
            .insert_unavailable_record(record, RuntimeState::Terminal, "")
            .await
        {
            return true;
        }
        self.persist_resume_binding(&id).await;
        false
    }

    /// Turns a committed create whose initial input was never delivered into
    /// a removal intent, which the rest of reconciliation finishes exactly as
    /// an interrupted `session rm`.
    ///
    /// Only a marker another daemon instance wrote (or one naming no
    /// instance) is orphaned: that instance held the input in memory and is
    /// gone, so the session cannot get it and must not keep running without
    /// it. A marker of this instance belongs to a create still delivering
    /// its input, which reconciliation treats as the running session it is.
    ///
    /// The conversion starts from the current durable record and is persisted
    /// conditionally on it; only an applied intent proceeds to the removal.
    /// A record that changed meanwhile, or a write that failed, stops nothing
    /// and cleans nothing: the session stays pending for the retry, which
    /// re-reads it.
    async fn roll_back_undelivered_create(&self, record: SessionRecord) -> UndeliveredCreate {
        // A kept create holds its prompt text in daemon memory only, so a
        // deferred marker of another instance (or none) after a restart
        // means the text is gone: the session proceeds without it and the
        // entry records the drop reason. The durable
        // marker stays until the classification commits it away (through
        // `write_record_and_install` or the pending-entry fallback), so a
        // lost classification replays the drop from the same record instead
        // of degrading it to an inapplicable reason. Only the delivering
        // `initial_input` marker of another instance rolls back.
        if is_orphaned_deferred_initial_input(&record, self.daemon_instance_id()) {
            // The durable marker stays until `unavailable_entry` settles
            // the classification: a later reconcile must see the same
            // deferred record and replay the same drop, never a rollback.
            tracing::warn!(session_id = %record.session_id, reason = "daemon_restart", "dropping a deferred initial prompt the restarted daemon no longer holds");
            return UndeliveredCreate::Proceed(record);
        }
        if !self.orphaned_initial_input(&record) {
            return UndeliveredCreate::Proceed(record);
        }
        let id = SessionId(record.session_id.clone());
        let durable = match self.load_durable_session_record(&id).await {
            Ok(Some(durable)) => durable,
            Ok(None) => return UndeliveredCreate::Gone(id),
            Err(error) => {
                tracing::warn!(session_id = %id.0, error = %error, "cannot read the record of an undelivered create; it stays pending");
                return UndeliveredCreate::Pending(record);
            }
        };
        if !self.orphaned_initial_input(&durable) {
            // Settled by another writer since the evidence was read.
            return UndeliveredCreate::Pending(durable);
        }
        #[cfg(test)]
        self.hold_undelivered_conversion(&id).await;
        tracing::warn!(session_id = %id.0, "rolling back a create whose initial input was never delivered");
        let mut intent = durable.clone();
        intent.desired_state = DesiredState::Removed;
        intent.transaction = Some(crate::store::SessionTransaction {
            id: format!("remove-create-{}", id.0),
            kind: crate::store::TransactionKind::Remove,
            phase: "requested".to_owned(),
            previous_worker_id: None,
            previous_worker_instance_id: None,
            daemon_instance_id: None,
        });
        match self
            .write_session_record_if_current(durable.clone(), intent.clone())
            .await
        {
            Ok(()) => UndeliveredCreate::Proceed(intent),
            Err(error) => {
                tracing::warn!(
                    session_id = %id.0,
                    error = %error,
                    "the removal intent of an undelivered create was not persisted; nothing is stopped"
                );
                UndeliveredCreate::Pending(durable)
            }
        }
    }

    /// Whether `record` is a running create whose `initial_input` marker was
    /// written by another daemon instance, or names none.
    fn orphaned_initial_input(&self, record: &SessionRecord) -> bool {
        initial_input_orphaned(record, self.daemon_instance_id())
    }

    /// Parks an undelivered-create conversion before its conditional write
    /// when a test armed the hold.
    #[cfg(test)]
    async fn hold_undelivered_conversion(&self, id: &SessionId) {
        let gate = self
            .inner
            .undelivered_conversion_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_if(|gate| gate.session_id.as_deref().is_none_or(|held| held == id.0));
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }

    /// Shows `record` as `Conflict` with `runtime_supervision_ambiguous`
    /// without persisting it, and leaves it for the supervision retry.
    ///
    /// Used where the durable record is newer than this snapshot or could
    /// not be written, so the snapshot must not overwrite it.
    async fn hold_pending_unpersisted(&self, record: SessionRecord, retry: bool) {
        let id = SessionId(record.session_id.clone());
        if retry
            && self
                .inner
                .sessions
                .lock()
                .await
                .get(&id)
                .is_some_and(|entry| {
                    entry.info.runtime.as_ref().is_some_and(|runtime| {
                        runtime.state == RuntimeState::Conflict
                            && runtime.loss_reason.as_deref() == Some(SUPERVISION_AMBIGUOUS)
                    })
                })
        {
            return;
        }
        let (_record, entry) = self.unavailable_entry(
            record,
            &Unavailability::other(RuntimeState::Conflict),
            SUPERVISION_AMBIGUOUS,
        );
        let info = entry.published_info();
        self.install_session_entry(&id, entry).await;
        warn_unavailable(
            &id.0,
            info_worker_id(&info),
            RuntimeState::Conflict,
            SUPERVISION_AMBIGUOUS,
            "",
        );
        self.emit(event::SESSION_RUNTIME_CONFLICT, &info);
    }

    /// Shows `record` as `Conflict` with `runtime_supervision_ambiguous`.
    ///
    /// A retry that finds the same ambiguity leaves the entry, and its
    /// subscribers, untouched.
    async fn mark_ambiguous(&self, record: SessionRecord, retry: bool) {
        self.mark_pending(record, RuntimeState::Conflict, SUPERVISION_AMBIGUOUS, retry)
            .await;
    }

    /// Shows `record` as `state` with `reason` while it waits for the
    /// background re-check.
    ///
    /// A retry that finds the entry already showing the same state and
    /// reason leaves it, and its subscribers, untouched. Callers keep the
    /// session pending, so an uncommitted classification is re-checked.
    async fn mark_pending(
        &self,
        record: SessionRecord,
        state: RuntimeState,
        reason: &str,
        retry: bool,
    ) {
        let id = SessionId(record.session_id.clone());
        if retry && !self.classification_unpersisted(&id.0) {
            let unchanged = self
                .inner
                .sessions
                .lock()
                .await
                .get(&id)
                .is_some_and(|entry| {
                    entry.info.runtime.as_ref().is_some_and(|runtime| {
                        runtime.state == state && runtime.loss_reason.as_deref() == Some(reason)
                    })
                });
            if unchanged {
                return;
            }
        }
        // A pending classification is never proven ended: its `Lost` comes
        // from a worker socket that could not be reached.
        let _persisted = if state == RuntimeState::Lost {
            self.insert_lost_record(record, reason, LossProof::Unproven, None)
                .await
        } else {
            self.insert_unavailable_record(record, state, reason).await
        };
    }

    /// Shows the discovered worker of `session_id` as `incompatible` with
    /// `reason` in the runtime inventory and announces the entry.
    ///
    /// Discovery lists every answering worker as managed; a worker startup
    /// refuses to adopt is not, so its entry says why.
    async fn mark_inventory_unmanaged(&self, session_id: &str, reason: &str) {
        let entry = {
            let mut inventory = self.inner.runtime_inventory.lock().await;
            let Some(entry) = inventory.iter_mut().find(|entry| {
                entry.runtime_slot == session_id && entry.status == RuntimeInventoryStatus::Managed
            }) else {
                return;
            };
            entry.status = RuntimeInventoryStatus::Incompatible;
            entry.reason = Some(reason.to_owned());
            entry.clone()
        };
        let event = crate::events::event(
            event::SESSION_RUNTIME_DISCOVERED,
            event_payload(RuntimeInventoryEvent { entry }),
        );
        self.publish(event);
    }

    /// Records that a live worker was adopted while its job is proven absent.
    ///
    /// The native manager has lost track of a worker that still owns a PTY,
    /// so the anomaly is logged as a structured warning and noted on the
    /// session's inventory entry, which is re-announced to subscribers.
    async fn note_unsupervised_worker(
        &self,
        session_id: &str,
        snapshot: &InspectSnapshot,
        service_id: &pohunek_platform::supervisor::ServiceId,
    ) {
        // A re-check that meets the same unsupervised worker again reports
        // nothing new.
        let noted = self
            .inner
            .runtime_inventory
            .lock()
            .await
            .iter()
            .any(|entry| {
                entry.runtime_slot == session_id
                    && entry.status == RuntimeInventoryStatus::Managed
                    && entry.reason.as_deref() == Some(UNSUPERVISED_WORKER)
                    && entry.worker_id.as_deref() == Some(snapshot.worker_id.as_str())
                    && entry.worker_instance_id.as_deref()
                        == snapshot
                            .worker_instance_id
                            .as_ref()
                            .map(pohunek_worker_protocol::WorkerInstanceId::as_str)
            });
        if noted {
            return;
        }
        tracing::warn!(
            name: "reconcile.adopt.job_absent",
            session_id,
            service_id = %service_id,
            worker_id = %snapshot.worker_id,
            "adopting a live worker whose supervisor job is absent"
        );
        let entry = {
            let mut inventory = self.inner.runtime_inventory.lock().await;
            let position = inventory.iter().position(|entry| {
                entry.runtime_slot == session_id && entry.status == RuntimeInventoryStatus::Managed
            });
            let entry = if let Some(position) = position {
                &mut inventory[position]
            } else {
                inventory.push(RuntimeInventoryEntry {
                    runtime_slot: session_id.to_owned(),
                    claimed_session_id: Some(session_id.to_owned()),
                    worker_id: Some(snapshot.worker_id.to_string()),
                    worker_instance_id: snapshot
                        .worker_instance_id
                        .as_ref()
                        .map(ToString::to_string),
                    status: RuntimeInventoryStatus::Managed,
                    reason: None,
                });
                inventory.sort_by(|left, right| left.runtime_slot.cmp(&right.runtime_slot));
                inventory
                    .iter_mut()
                    .find(|entry| {
                        entry.runtime_slot == session_id
                            && entry.status == RuntimeInventoryStatus::Managed
                    })
                    .expect("the managed entry was just inserted")
            };
            entry.reason = Some(UNSUPERVISED_WORKER.to_owned());
            entry.clone()
        };
        let event = crate::events::event(
            event::SESSION_RUNTIME_DISCOVERED,
            event_payload(RuntimeInventoryEvent { entry }),
        );
        self.publish(event);
    }

    /// Classifies a running session whose worker control connection is gone.
    ///
    /// Runs the unreachable-worker rows of reconciliation for the exact
    /// generation the entry names, under the session's lifecycle lock: a
    /// proven crash sweeps the runtime's marked processes, retires the job,
    /// and is `Lost` only once the job is retired; a job or process that may
    /// still be live is `Conflict` and re-checked in the background; an
    /// unavailable supervisor, or a job it could not retire, leaves the
    /// runtime `Reconnecting` and schedules the background retry. With
    /// `proven_only`, anything short of a proven crash is left `Pending` so
    /// the watcher keeps reconnecting.
    pub(super) async fn classify_lost_worker(
        &self,
        id: &SessionId,
        expected: &super::RuntimeWatchIdentity,
        proven_only: bool,
    ) -> LossClassification {
        let _guard = self.lock_lifecycle(id).await;
        let job = {
            let sessions = self.inner.sessions.lock().await;
            let Some(entry) = sessions.get(id) else {
                return LossClassification::Settled;
            };
            if !expected.matches(entry) || entry.stopping {
                return LossClassification::Settled;
            }
            entry.job.clone()
        };
        let lifecycle = self.lifecycle().ok();
        let decision = self
            .classify_running_generation(id, expected, job.as_ref(), lifecycle.as_ref())
            .await;
        if proven_only
            && !matches!(
                decision,
                Unreachable::Ended {
                    journaled: true,
                    ..
                }
            )
        {
            return LossClassification::Pending;
        }
        let (classification, reason) = match decision {
            Unreachable::Unavailable(detail) => {
                tracing::debug!(session_id = %id.0, detail, "worker supervisor is unavailable; nothing is touched");
                (RECONNECTING, SUPERVISION_UNAVAILABLE)
            }
            Unreachable::Ambiguous(detail) => {
                tracing::debug!(session_id = %id.0, detail, "unreachable worker may still be live; nothing is touched");
                (CONFLICT, SUPERVISION_AMBIGUOUS)
            }
            Unreachable::Mismatch(detail) => {
                tracing::debug!(session_id = %id.0, detail, "unreachable worker identity mismatch; failing closed");
                (CONFLICT, IDENTITY_MISMATCH)
            }
            Unreachable::Ended {
                journaled,
                worker_instance_id,
                bounds,
                loss_cause,
            } => {
                // Only a journaled worker whose process is proven gone proves
                // which runtime died. Without a journal nothing proves what
                // ran, so no process is swept; the ended job is still retired.
                let swept = if journaled {
                    let worker_instance_id =
                        worker_instance_id.unwrap_or_else(|| expected.worker_instance_id.clone());
                    self.sweep_lost_runtime_detailed(&id.0, &worker_instance_id, bounds)
                        .await
                } else {
                    SweepOutcome::complete()
                };
                let (exit, retired) = self
                    .read_exit_and_retire(&id.0, lifecycle.as_ref(), job.as_ref())
                    .await;
                // `Lost` counts as ended, so a later removal skips retirement:
                // until the job is retired the session stays unavailable and
                // the background re-check reaches this classification again.
                if retired.is_err() {
                    (RECONNECTING, SUPERVISION_UNAVAILABLE)
                } else {
                    let (proof, reason) = ended_loss(journaled, &swept, loss_cause);
                    (
                        Unavailability::lost(proof, exit).with_loss_cause(loss_cause),
                        reason,
                    )
                }
            }
        };
        let state = classification.state();
        let outcome = self
            .mark_worker_unavailable(id, expected, classification, reason)
            .await;
        if state == RuntimeState::Lost
            && matches!(
                outcome,
                super::RuntimeTransitionOutcome::Applied(_)
                    | super::RuntimeTransitionOutcome::IdentityMismatch
            )
        {
            self.forget_exit(&id.0);
        }
        match outcome {
            super::RuntimeTransitionOutcome::Applied(_) => {
                // A conflicted runtime is watched too: its worker or job may
                // end without anything else noticing.
                if state == RuntimeState::Conflict || reason == SUPERVISION_UNAVAILABLE {
                    self.schedule_supervision_retry(id);
                }
                LossClassification::Settled
            }
            super::RuntimeTransitionOutcome::IdentityMismatch => LossClassification::Settled,
            super::RuntimeTransitionOutcome::RetryablePersistenceFailure(_)
            | super::RuntimeTransitionOutcome::RetryableConcurrentChange => {
                LossClassification::Pending
            }
        }
    }

    /// Retires the ended job of a crashed worker generation after reading its
    /// verdict, which the retirement resets.
    async fn read_exit_and_retire(
        &self,
        session_id: &str,
        lifecycle: Option<&Lifecycle<'_>>,
        job: Option<&super::Generation>,
    ) -> (Option<protocol::RuntimeExit>, Result<(), ()>) {
        let (Some(lifecycle), Some(generation)) = (lifecycle, job) else {
            return (None, Ok(()));
        };
        let exit = Box::pin(self.read_exit(session_id, lifecycle, generation)).await;
        let retired = lifecycle.retire(generation).await.map_err(|error| {
            tracing::warn!(
                session_id,
                service_id = %generation.service_id(),
                error = %error,
                "failed to retire the crashed worker generation"
            );
        });
        (exit, retired)
    }

    /// Reads the verdict of the failed job of `generation` before the job is
    /// retired, which resets it.
    ///
    /// A verdict read earlier for the same job and not yet recorded is
    /// returned when the job holds none any more: the classification that
    /// retired it did not commit.
    async fn read_exit(
        &self,
        session_id: &str,
        lifecycle: &Lifecycle<'_>,
        generation: &super::Generation,
    ) -> Option<protocol::RuntimeExit> {
        let read = lifecycle.exit_evidence(generation).await;
        let service_id = generation.service_id();
        let mut unrecorded = self
            .inner
            .unrecorded_exits
            .lock()
            .expect("unrecorded exits are never poisoned");
        match read {
            Some(exit) => {
                unrecorded.insert(session_id.to_owned(), (service_id, exit.clone()));
                Some(exit)
            }
            None => unrecorded
                .get(session_id)
                .filter(|(job, _)| *job == service_id)
                .map(|(_, exit)| exit.clone()),
        }
    }

    /// Drops the verdict kept for `session_id` once its classification is
    /// committed or superseded.
    fn forget_exit(&self, session_id: &str) {
        self.inner
            .unrecorded_exits
            .lock()
            .expect("unrecorded exits are never poisoned")
            .remove(session_id);
    }

    /// Decides what the unreachable worker of a running entry is.
    async fn classify_running_generation(
        &self,
        id: &SessionId,
        expected: &super::RuntimeWatchIdentity,
        job: Option<&super::Generation>,
        lifecycle: Option<&Lifecycle<'_>>,
    ) -> Unreachable {
        let Some(generation) = job else {
            return Unreachable::Mismatch("the session names no worker generation".to_owned());
        };
        let scan = match self.session_journals(&id.0).await {
            Ok(scan) => scan,
            Err(detail) => return Unreachable::Ambiguous(detail),
        };
        // An unreadable journal of the session could be this worker's, so
        // its absence below would prove nothing.
        if scan.conflict {
            return Unreachable::Ambiguous(format!(
                "session {} has an unreadable or mismatched worker journal",
                id.0
            ));
        }
        let journal = scan
            .evidence
            .iter()
            .find(|journal| journal.worker_id == expected.worker_id);
        if let Some(journal) = journal {
            if journal.generation != generation.generation() {
                return Unreachable::Mismatch(format!(
                    "worker journal names generation {} instead of {}",
                    journal.generation,
                    generation.generation()
                ));
            }
        }
        let evidence = observe(lifecycle, generation).await;
        let worker = journal.map(JournalEvidence::worker);
        classify_unreachable(
            &evidence,
            generation,
            worker.as_ref(),
            self.inner.inspector.as_ref(),
        )
    }

    /// Compensates a create that never produced a usable runtime: removes
    /// its worktree and binding, then its record.
    ///
    /// Callers prove the create's generation ended first (never started, or
    /// retired by exact generation), since removing the worktree deletes the
    /// checkout. The record goes last and stays while any checkout of the
    /// session is still on disk or its binding cannot be dropped, so it keeps
    /// guarding the rollback. A compensation that cannot finish leaves the
    /// session listed as `reconnecting` with
    /// [`CREATE_COMPENSATION_PENDING`], and the supervision retry repeats it
    /// in the running daemon ([`Self::try_compensate_create`]); a later
    /// reconciliation of the preparing record repeats it as well, and a
    /// repeat finds nothing left to remove.
    ///
    /// Returns whether the create is fully compensated.
    pub(super) async fn compensate_abandoned_create(&self, id: &SessionId) -> bool {
        if self.try_compensate_create(id).await {
            return true;
        }
        self.defer_create_compensation(id).await;
        false
    }

    /// Makes one attempt at [`Self::compensate_abandoned_create`].
    ///
    /// A listed entry of the create leaves the registry with its record, and
    /// subscribers see it removed.
    ///
    /// Returns whether the create is fully compensated; `false` keeps the
    /// record and any entry untouched.
    pub(super) async fn try_compensate_create(&self, id: &SessionId) -> bool {
        self.delete_session_tmpdir(id).await;
        if !self.cleanup_bound_worktree(id).await {
            tracing::warn!(
                session_id = %id.0,
                "abandoned create keeps its record until its worktree and binding are removed"
            );
            return false;
        }
        if let Err(error) = self.delete_session_record(id).await {
            tracing::warn!(
                session_id = %id.0,
                error = %error,
                "failed to compensate abandoned preparing session"
            );
            return false;
        }
        let removed = self.remove_session_entry(id).await;
        if let Some(entry) = removed {
            let info = entry.published_info();
            self.emit(event::SESSION_REMOVED, &info);
        }
        true
    }

    /// Lists a create whose compensation did not finish as
    /// [`CREATE_COMPENSATION_PENDING`] and hands it to the supervision retry.
    ///
    /// An entry already showing that reason is left, and its subscribers,
    /// untouched. A record that cannot be loaded or classified stays on disk
    /// for the next startup reconciliation.
    async fn defer_create_compensation(&self, id: &SessionId) {
        let listed = self
            .inner
            .sessions
            .lock()
            .await
            .get(id)
            .is_some_and(|entry| {
                entry.info.runtime.as_ref().is_some_and(|runtime| {
                    runtime.state == RuntimeState::Reconnecting
                        && runtime.loss_reason.as_deref() == Some(CREATE_COMPENSATION_PENDING)
                })
            });
        if !listed {
            match self.load_durable_session_record(id).await {
                Ok(Some(record)) => {
                    // The retry is scheduled below whether or not the listing
                    // was committed.
                    let _persisted = self
                        .insert_unavailable_record(
                            record,
                            RuntimeState::Reconnecting,
                            CREATE_COMPENSATION_PENDING,
                        )
                        .await;
                }
                Ok(None) => return,
                Err(error) => {
                    tracing::warn!(
                        session_id = %id.0,
                        error = %error,
                        "unfinished create record cannot be loaded; the next start compensates it"
                    );
                    return;
                }
            }
        }
        self.schedule_supervision_retry(id);
    }

    /// Settles a preparing create whose runtime is proven ended: its child
    /// exited (a worker may still retain the final output) or its terminal
    /// journal says so.
    ///
    /// The job of `generation` is retired first, so no runtime of the create
    /// can still use its checkout; the worktree and binding are compensated
    /// next and the record goes last ([`Self::compensate_abandoned_create`]).
    /// A retirement the supervisor cannot confirm keeps the session
    /// `runtime_supervision_unavailable` for the supervision retry, and an
    /// incomplete compensation leaves it `create_compensation_pending` for the
    /// same retry, which schedules itself.
    ///
    /// Returns whether the session needs the background re-check.
    async fn settle_ended_create(
        &self,
        record: SessionRecord,
        generation: Option<&super::Generation>,
        lifecycle: Option<&Lifecycle<'_>>,
        retry: bool,
    ) -> bool {
        let id = SessionId(record.session_id.clone());
        if self
            .retire_terminal_generation(&id.0, generation, lifecycle, None)
            .await
            != Retirement::Done
        {
            if !retry || self.classification_unpersisted(&record.session_id) {
                // An uncommitted classification leaves the session pending
                // all the same.
                let _persisted = self
                    .insert_unavailable_record(
                        record,
                        RuntimeState::Reconnecting,
                        SUPERVISION_UNAVAILABLE,
                    )
                    .await;
            }
            return true;
        }
        self.compensate_abandoned_create(&id).await;
        false
    }

    /// Collects the worker processes a removal of `id` must prove gone.
    ///
    /// Reads every journal of the session from a fresh scan, the same one
    /// reconciliation uses, independent of which worker the record names:
    /// a preparing record names no worker, and several journals may claim
    /// one generation. Each journal of `generation` whose runtime has not
    /// ended contributes its worker process. A worker journaled under
    /// another generation must already be gone, since retiring `generation`
    /// cannot stop it. A worker journals before it owns a PTY, so a
    /// successful scan without such journals proves no PTY to orphan.
    ///
    /// # Errors
    ///
    /// Returns `runtime_supervision_ambiguous` when the journals cannot be
    /// scanned or one of them is unreadable, or a foreign-generation worker
    /// cannot be inspected, and `runtime_identity_mismatch` when a journal
    /// records a malformed worker identity or a worker of another generation
    /// still runs.
    pub(super) async fn removal_worker_processes(
        &self,
        id: &SessionId,
        generation: &super::Generation,
    ) -> Result<Vec<crate::procwatch::ProcessIdentity>, ProtocolError> {
        let ambiguous = |detail: String| {
            ProtocolError::new(
                protocol::ErrorClass::Runtime,
                SUPERVISION_AMBIGUOUS,
                format!("session {} runtime cannot be released: {detail}", id.0),
                None,
            )
        };
        let mismatch = |detail: String| {
            ProtocolError::new(
                protocol::ErrorClass::Runtime,
                IDENTITY_MISMATCH,
                format!("session {} runtime cannot be released: {detail}", id.0),
                None,
            )
        };
        let scan = self.session_journals(&id.0).await.map_err(ambiguous)?;
        if scan.conflict {
            return Err(ambiguous(
                "the session has an unreadable or mismatched worker journal".to_owned(),
            ));
        }
        let mut workers = Vec::new();
        for journal in scan.evidence.iter().filter(|journal| {
            !matches!(
                journal.phase,
                JournalPhase::Terminal | JournalPhase::NeverInitialized
            )
        }) {
            let identity = journal.worker().identity().map_err(mismatch)?;
            if journal.generation == generation.generation() {
                workers.push(identity);
                continue;
            }
            match self.inner.inspector.is_running(identity) {
                Ok(false) => {}
                Ok(true) => {
                    return Err(mismatch(format!(
                        "worker {} of generation {} is still running",
                        journal.worker_id, journal.generation
                    )));
                }
                Err(error) => {
                    return Err(ambiguous(format!(
                        "worker {} of generation {} cannot be inspected: {error}",
                        journal.worker_id, journal.generation
                    )));
                }
            }
        }
        Ok(workers)
    }

    /// Proves that the runtime a conflicted session records is the one a stop
    /// may end: the journal of the recorded generation names the recorded
    /// worker, and the job the supervisor shows under the generation's service
    /// id is that worker's.
    ///
    /// A stop acts on a service id, which a foreign or rewritten job can hold,
    /// so nothing is retired on unproven identity.
    ///
    /// # Errors
    ///
    /// Returns `runtime_supervision_ambiguous` when the journals cannot be
    /// scanned or one is unreadable, `runtime_supervision_unavailable` when
    /// the job cannot be inspected, and `runtime_identity_mismatch` when no
    /// journal of the generation names the recorded worker, the journal does
    /// not name the recorded runtime (`worker_instance_id`), or the job is not
    /// that worker's.
    pub(super) async fn prove_conflicted_runtime(
        &self,
        id: &SessionId,
        generation: &super::Generation,
        worker_id: &str,
        worker_instance_id: Option<&str>,
        lifecycle: &Lifecycle<'_>,
    ) -> Result<(), ProtocolError> {
        let refusal = |code: &str, detail: String| {
            ProtocolError::new(
                protocol::ErrorClass::Runtime,
                code,
                format!("session {} cannot be stopped: {detail}", id.0),
                None,
            )
        };
        let scan = self
            .session_journals(&id.0)
            .await
            .map_err(|detail| refusal(SUPERVISION_AMBIGUOUS, detail))?;
        let journal = scan
            .journal_of_generation(generation.generation())
            .map_err(|detail| refusal(SUPERVISION_AMBIGUOUS, detail))?
            .filter(|journal| journal.worker_id == worker_id)
            .ok_or_else(|| {
                refusal(
                    IDENTITY_MISMATCH,
                    format!(
                        "no worker journal of generation {} names worker {worker_id}",
                        generation.generation()
                    ),
                )
            })?;
        // The stop sweeps the runtime the journal proves; a recorded runtime
        // the journal does not name could belong to any other session.
        if let Some(recorded) = worker_instance_id {
            if journal.worker().worker_instance_id != Some(recorded) {
                return Err(refusal(
                    IDENTITY_MISMATCH,
                    format!(
                        "the record names runtime {recorded}, which the journal of worker {worker_id} does not"
                    ),
                ));
            }
        }
        match lifecycle.inspect(generation).await {
            Ok(Some(observation)) => {
                if let Some(detail) =
                    job_identity_mismatch(&observation, generation, Some(&journal.worker()))
                {
                    return Err(refusal(IDENTITY_MISMATCH, detail));
                }
            }
            // No job holds the worker, so retiring cannot end it: a worker
            // that still runs is refused before anything is written.
            Ok(None) => {
                let identity = journal
                    .worker()
                    .identity()
                    .map_err(|detail| refusal(IDENTITY_MISMATCH, detail))?;
                match self.inner.inspector.is_running(identity) {
                    Ok(false) => {}
                    Ok(true) => {
                        return Err(refusal(
                            SUPERVISION_AMBIGUOUS,
                            format!(
                                "no supervisor job holds worker process {}, which still runs",
                                identity.pid
                            ),
                        ));
                    }
                    Err(error) => {
                        return Err(refusal(
                            SUPERVISION_AMBIGUOUS,
                            format!(
                                "worker process {} cannot be inspected: {error}",
                                identity.pid
                            ),
                        ));
                    }
                }
            }
            Err(error) => {
                return Err(refusal(
                    SUPERVISION_UNAVAILABLE,
                    format!(
                        "job {} cannot be inspected: {error}",
                        generation.service_id()
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Retires `generation` for the removal of `id` and proves every worker
    /// that may still own one of its PTYs gone.
    ///
    /// Removal deletes the only record of the generation, so the workers are
    /// collected from a fresh journal scan ([`Self::removal_worker_processes`])
    /// and must be gone after the job is retired
    /// ([`Lifecycle::retire_for_removal`]).
    ///
    /// # Errors
    ///
    /// Returns `runtime_supervision_unavailable` when the supervisor cannot
    /// retire the job, and `runtime_supervision_ambiguous` or
    /// `runtime_identity_mismatch` when a worker is not proven gone.
    pub(super) async fn retire_generation_for_removal(
        &self,
        id: &SessionId,
        generation: &super::Generation,
        lifecycle: &Lifecycle<'_>,
    ) -> Result<(), ProtocolError> {
        let workers = self.removal_worker_processes(id, generation).await?;
        lifecycle
            .retire_for_removal(generation, &workers)
            .await
            .map_err(crate::runtime::lifecycle::PreviousLive::into_error)
    }

    /// Refuses a consented removal that would skip the identity proof while
    /// the daemon holds evidence that a worker of the session may still run.
    ///
    /// The evidence is a worker answering or claiming the session's slot (the
    /// slot sockets under the runtime root), an unreadable or mismatched
    /// journal, or a non-terminal journal whose worker process runs. The record and the
    /// journals are kept in every refused case.
    ///
    /// # Errors
    ///
    /// Returns `runtime_identity_mismatch` for a worker that answers, claims
    /// the slot or still runs, and `runtime_supervision_ambiguous` when the
    /// evidence cannot be read.
    pub(super) async fn ensure_no_worker_may_run(
        &self,
        id: &SessionId,
    ) -> Result<(), ProtocolError> {
        let error = |code: &'static str, detail: String| {
            ProtocolError::new(
                protocol::ErrorClass::Runtime,
                code,
                format!(
                    "session {} runtime cannot be removed without its identity proof: {detail}",
                    id.0
                ),
                None,
            )
        };
        let record = self
            .load_durable_session_record(id)
            .await?
            .ok_or_else(|| error(SUPERVISION_AMBIGUOUS, "its record is not stored".to_owned()))?;
        match self.session_socket_evidence(&record).await {
            SocketEvidence::Absent => {}
            SocketEvidence::Unknown(detail) => return Err(error(SUPERVISION_AMBIGUOUS, detail)),
            SocketEvidence::Worker(_) | SocketEvidence::Unusable(..) | SocketEvidence::Multiple => {
                return Err(error(
                    IDENTITY_MISMATCH,
                    "a worker answers or claims the session's runtime slot".to_owned(),
                ));
            }
        }
        let scan = self
            .session_journals(&id.0)
            .await
            .map_err(|detail| error(SUPERVISION_AMBIGUOUS, detail))?;
        if scan.conflict {
            return Err(error(
                SUPERVISION_AMBIGUOUS,
                "the session has an unreadable or mismatched worker journal".to_owned(),
            ));
        }
        for journal in scan.evidence.iter().filter(|journal| {
            !matches!(
                journal.phase,
                JournalPhase::Terminal | JournalPhase::NeverInitialized
            )
        }) {
            let identity = journal
                .worker()
                .identity()
                .map_err(|detail| error(IDENTITY_MISMATCH, detail))?;
            match self.inner.inspector.is_running(identity) {
                Ok(false) => {}
                Ok(true) => {
                    return Err(error(
                        IDENTITY_MISMATCH,
                        format!(
                            "worker {} of its journal is still running",
                            journal.worker_id
                        ),
                    ));
                }
                Err(inspect) => {
                    return Err(error(
                        SUPERVISION_AMBIGUOUS,
                        format!(
                            "worker {} cannot be inspected: {inspect}",
                            journal.worker_id
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Confirms cleanup of the exact journaled runtime before native recovery.
    ///
    /// The record's runtime id is not a signal permit by itself: only a
    /// matching journal of its generation proves which markers may be swept.
    ///
    /// # Errors
    ///
    /// Returns `runtime_supervision_ambiguous` when journal evidence is missing
    /// or inconsistent, or when the marker sweep cannot confirm cleanup.
    pub(super) async fn confirm_recovery_cleanup(
        &self,
        id: &SessionId,
        generation: Option<&super::Generation>,
        worker_id: Option<&str>,
        worker_instance_id: Option<&str>,
    ) -> Result<(), ProtocolError> {
        let refusal = |detail: String| {
            ProtocolError::new(
                protocol::ErrorClass::Runtime,
                SUPERVISION_AMBIGUOUS,
                format!("session {} cannot be recovered: {detail}", id.0),
                Some("inspect and end the previous runtime's marked processes, then retry session.resume".to_owned()),
            )
        };
        let (Some(generation), Some(worker_id), Some(worker_instance_id)) =
            (generation, worker_id, worker_instance_id)
        else {
            return Err(refusal(
                "the previous runtime has no complete journal identity".to_owned(),
            ));
        };
        let scan = self.session_journals(&id.0).await.map_err(refusal)?;
        let journal = scan
            .journal_of_generation(generation.generation())
            .map_err(refusal)?
            .filter(|journal| {
                journal.worker_id == worker_id
                    && journal.worker().worker_instance_id == Some(worker_instance_id)
            })
            .ok_or_else(|| {
                refusal(
                    "the recorded worker and runtime do not match a journal of their generation"
                        .to_owned(),
                )
            })?;
        let worker = journal.worker();
        worker.identity().map_err(refusal)?;
        let outcome = self
            .sweep_lost_runtime_detailed(&id.0, worker_instance_id, worker.bounds())
            .await;
        if outcome.cleanup == Cleanup::Unconfirmed {
            let mut detail = "marked process cleanup is still unconfirmed".to_owned();
            if outcome.only_unreadable_candidates_blocked() {
                detail = format!(
                    "{detail}; processes whose environment cannot be read may belong to it: {}",
                    describe_unreadable_candidates(&outcome.unreadable)
                );
            }
            return Err(refusal(detail));
        }
        Ok(())
    }

    /// Proves that no marked process of a runtime the removal of `id`
    /// forgets is left.
    ///
    /// Removal deletes the only record of the session's runtimes, and a
    /// descendant that left the worker's process group (launchd kills only
    /// the group) is reaped by nothing but the marker sweep. Every runtime
    /// the record names (`worker_instance_id`) or a journal of `generation` records,
    /// terminal journals included, is swept. A journaled runtime is bounded
    /// by its worker's start identity. A runtime only the record names also
    /// requires a matching session marker, because its runtime marker alone
    /// could belong to another session. Callers sweep only
    /// once every worker of the generation is proven gone, so no live
    /// worker is still starting marked processes.
    ///
    /// With `proof_skipped` (a consented removal that had no recorded
    /// generation to prove) the journals of every generation of the session
    /// are swept, each runtime within its worker's bounds.
    ///
    /// Under [`UnconfirmedCleanup::Accept`] a runtime whose sweep is
    /// unconfirmed solely because of unreadable-marker processes does not
    /// fail the sweep: those processes are returned (all runtimes
    /// concatenated, each with the runtime that first listed it) and never
    /// signalled.
    ///
    /// # Errors
    ///
    /// Returns `runtime_supervision_ambiguous` when the journals cannot be
    /// scanned or one of them is unreadable, or a sweep cannot confirm that
    /// every marked process exited and `cleanup` does not cover why. The
    /// caller keeps the record and its removal intent.
    pub(super) async fn sweep_removed_runtimes(
        &self,
        id: &SessionId,
        generation: Option<&super::Generation>,
        worker_instance_id: Option<&str>,
        cleanup: UnconfirmedCleanup,
        proof_skipped: bool,
    ) -> Result<Vec<(UnconfirmedProcess, String)>, ProtocolError> {
        let ambiguous = |detail: String| {
            ProtocolError::new(
                protocol::ErrorClass::Runtime,
                SUPERVISION_AMBIGUOUS,
                format!("session {} runtime cannot be released: {detail}", id.0),
                None,
            )
        };
        self.clear_unreadable_blockers(id);
        // The marker requirement applies only to a runtime no journal names.
        let mut runtimes: Vec<(String, WorkerBounds, bool)> = Vec::new();
        if generation.is_some() || proof_skipped {
            let scan = self.session_journals(&id.0).await.map_err(ambiguous)?;
            if scan.conflict {
                return Err(ambiguous(
                    "the session has an unreadable or mismatched worker journal".to_owned(),
                ));
            }
            for journal in scan.evidence.iter().filter(|journal| {
                generation.is_none_or(|generation| journal.generation == generation.generation())
            }) {
                let worker = journal.worker();
                let Some(journaled) = worker.worker_instance_id else {
                    continue;
                };
                // A malformed start identity proves no bystander foreign, so
                // the sweep then treats every unreadable marker as the
                // runtime's own.
                let bounds = worker.bounds();
                match runtimes.iter_mut().find(|(known, _, _)| known == journaled) {
                    // Several workers journaling one runtime cannot tell
                    // which one started it, so a fact bounds it only when
                    // every one of them agrees on it.
                    Some((_, known, _)) => *known = std::mem::take(known).agreeing(&bounds),
                    None => runtimes.push((journaled.to_owned(), bounds, false)),
                }
            }
        }
        if let Some(worker_instance_id) = worker_instance_id {
            if !runtimes
                .iter()
                .any(|(known, _, _)| known == worker_instance_id)
            {
                runtimes.push((worker_instance_id.to_owned(), WorkerBounds::NONE, true));
            }
        }
        // The runtimes of one removal share one settle window, so the removal
        // waits at most one sweep grace for unreadable-marker processes.
        with_settle_window(async {
            // Each accepted process with the runtime that first listed it. The
            // caller logs them once the removal has completed.
            let mut accepted: Vec<(UnconfirmedProcess, String)> = Vec::new();
            for (worker_instance_id, bounds, requires_session_marker) in runtimes {
                let outcome = if requires_session_marker {
                    self.sweep_unjournaled_removed_runtime_detailed(&id.0, &worker_instance_id)
                        .await
                } else {
                    self.sweep_lost_runtime_detailed(&id.0, &worker_instance_id, bounds)
                        .await
                };
                if outcome.cleanup != Cleanup::Unconfirmed {
                    continue;
                }
                if cleanup == UnconfirmedCleanup::Accept && outcome.only_unreadable_candidates_blocked()
                {
                    for (index, candidate) in outcome.unreadable.iter().enumerate() {
                        record_accepted_process(&mut accepted, candidate, &worker_instance_id);
                        // Stops at the first excess process so the work stays
                        // bounded however many candidates a host has.
                        if accepted.len() > MAX_ACCEPTED_UNCONFIRMED_PROCESSES {
                            let found = accepted.len()
                                + count_unaccepted(&accepted, &outcome.unreadable[index + 1..]);
                            let mut error = ambiguous(format!(
                                "at least {found} unreadable processes may belong to its runtimes, more than the {MAX_ACCEPTED_UNCONFIRMED_PROCESSES} one removal can accept"
                            ));
                            error.recover = Some(UNREADABLE_CANDIDATES_RECOVER.to_owned());
                            return Err(error);
                        }
                    }
                    continue;
                }
                let mut error = ambiguous(format!(
                    "processes of runtime {worker_instance_id} are not proven gone"
                ));
                if outcome.only_unreadable_candidates_blocked() {
                    error.msg = format!(
                        "{}; processes whose environment cannot be read may belong to it: {}",
                        error.msg,
                        describe_unreadable_candidates(&outcome.unreadable)
                    );
                    self.note_unreadable_blockers(
                        id,
                        generation.map(super::Generation::generation),
                        &outcome.unreadable,
                    );
                    error.recover = Some(UNREADABLE_CANDIDATES_RECOVER.to_owned());
                }
                return Err(error);
            }
            Ok(accepted)
        })
        .await
    }

    /// Finishes the durable removal intent of `record` once its runtime is
    /// proven ended or stopped.
    ///
    /// The exact recorded generation is retired and its workers proven gone,
    /// then [`Self::release_removed_session`] sweeps the session's runtimes
    /// and deletes everything the session owns, the durable record last. The
    /// sweep always refuses on unconfirmed cleanup
    /// ([`UnconfirmedCleanup::Refuse`]): only an explicit `session.remove`
    /// call consents to it.
    /// Without a supervisor or a recorded generation there is no job to
    /// retire. Returns whether the removal needs the background re-check: a
    /// generation the supervisor cannot retire keeps the session
    /// `runtime_supervision_unavailable`, a worker or a marked process not
    /// proven gone keeps it `runtime_supervision_ambiguous`, and a failed
    /// cleanup keeps it `runtime_supervision_unavailable`; each re-check
    /// reaches this finalizer again from fresh evidence. A worker of another
    /// generation that still runs is an identity conflict and is not retried.
    ///
    /// A Remove intent with the conflict-proven transaction phase
    /// (`PROVEN_CONFLICT_REMOVAL_PHASE`, a conflict removal whose identity
    /// was proven once, then interrupted) is re-proven
    /// ([`Self::prove_conflicted_runtime`]) before any retirement: the job
    /// under the service ID may have changed while the daemon was down, and a
    /// foreign or replaced job is never retired.
    async fn finish_removal_intent(
        &self,
        record: SessionRecord,
        generation: Option<&super::Generation>,
        lifecycle: Option<&Lifecycle<'_>>,
        retry: bool,
    ) -> bool {
        let id = SessionId(record.session_id.clone());
        if let (Some(generation), Some(lifecycle)) = (generation, lifecycle) {
            if let Err(error) = self
                .retire_removal_intent(&id, &record, generation, lifecycle)
                .await
            {
                return self.settle_failed_removal(record, &error, retry).await;
            }
        }
        let worker_instance_id = record.runtime.worker_instance_id.clone();
        match self
            .release_removed_session(
                &id,
                generation,
                worker_instance_id.as_deref(),
                UnconfirmedCleanup::Refuse,
                false,
            )
            .await
        {
            Ok(_released) => false,
            Err(error) => {
                tracing::warn!(session_id = %id.0, error = %error, "failed to finish reconciled removal");
                let (state, reason) = if error.code == SUPERVISION_AMBIGUOUS {
                    (RuntimeState::Conflict, SUPERVISION_AMBIGUOUS)
                } else {
                    (RuntimeState::Reconnecting, SUPERVISION_UNAVAILABLE)
                };
                self.mark_pending(record, state, reason, retry).await;
                true
            }
        }
    }

    /// Re-proves a conflict-proven Remove intent's recorded identity before
    /// its retirement, then retires its recorded generation.
    ///
    /// The re-proof ([`Self::prove_conflicted_runtime`]) judges the recorded
    /// worker ID and runtime against a fresh journal scan and the job the
    /// supervisor currently shows under the service ID, as a live removal
    /// does, so a foreign or replaced job is never retired.
    ///
    /// # Errors
    ///
    /// The errors of [`Self::prove_conflicted_runtime`] and
    /// [`Self::retire_generation_for_removal`], and
    /// `runtime_identity_mismatch` when the intent names no complete worker
    /// identity.
    async fn retire_removal_intent(
        &self,
        id: &SessionId,
        record: &SessionRecord,
        generation: &super::Generation,
        lifecycle: &Lifecycle<'_>,
    ) -> Result<(), ProtocolError> {
        if is_conflict_proven_removal(record) {
            Box::pin(self.reprove_conflict_removal_intent(id, record, generation, lifecycle))
                .await?;
        }
        if let Err(error) =
            Box::pin(self.retire_generation_for_removal(id, generation, lifecycle)).await
        {
            tracing::warn!(
                session_id = %id.0,
                service_id = %generation.service_id(),
                error = %error,
                "removal intent waits for its generation to be retired"
            );
            return Err(error);
        }
        Ok(())
    }

    /// Re-proves a conflict-proven Remove intent's recorded identity before
    /// its retirement.
    ///
    /// The recorded worker ID and runtime are judged against a fresh journal
    /// scan and the job the supervisor currently shows under the service ID,
    /// as [`Self::prove_conflicted_runtime`] does for a live removal.
    ///
    /// # Errors
    ///
    /// The errors of [`Self::prove_conflicted_runtime`], and
    /// `runtime_identity_mismatch` when the record names no worker.
    async fn reprove_conflict_removal_intent(
        &self,
        id: &SessionId,
        record: &SessionRecord,
        generation: &super::Generation,
        lifecycle: &Lifecycle<'_>,
    ) -> Result<(), ProtocolError> {
        let worker_id = record.runtime.worker_id.as_deref();
        let worker_instance_id = record.runtime.worker_instance_id.as_deref();
        Box::pin(async {
            match (worker_id, worker_instance_id) {
                (Some(worker_id), Some(worker_instance_id)) => {
                    self.prove_conflicted_runtime(
                        id,
                        generation,
                        worker_id,
                        Some(worker_instance_id),
                        lifecycle,
                    )
                    .await
                }
                // The proof pinned a recorded worker; a record without one can no
                // longer be proven.
                _ => Err(ProtocolError::new(
                    protocol::ErrorClass::Runtime,
                    IDENTITY_MISMATCH,
                    format!(
                        "session {} cannot be removed: its removal intent names no complete worker identity",
                        id.0
                    ),
                    None,
                )),
            }
        })
        .await
    }

    /// Shows `record` after a failed removal retirement or identity proof.
    ///
    /// Identity conflicts are not retried; everything else waits for a
    /// re-check that reaches the finalizer again from fresh evidence.
    async fn settle_failed_removal(
        &self,
        record: SessionRecord,
        error: &ProtocolError,
        retry: bool,
    ) -> bool {
        let (state, reason) = match error.code.as_str() {
            SUPERVISION_UNAVAILABLE => (RuntimeState::Reconnecting, SUPERVISION_UNAVAILABLE),
            SUPERVISION_AMBIGUOUS => (RuntimeState::Conflict, SUPERVISION_AMBIGUOUS),
            _ => {
                return !self
                    .insert_unavailable_record(record, RuntimeState::Conflict, IDENTITY_MISMATCH)
                    .await;
            }
        };
        self.mark_pending(record, state, reason, retry).await;
        true
    }

    /// Reads the journal of exactly `key`'s generation from a fresh scan.
    ///
    /// # Errors
    ///
    /// Returns why the journal cannot be decided: the scan failed, a journal
    /// file of the session is unreadable, or several journals name the
    /// generation.
    pub(super) async fn generation_journal(
        &self,
        key: &WorkerKey,
    ) -> Result<Option<JournalEvidence>, String> {
        let scan = self.session_journals(key.session_id()).await?;
        scan.journal_of_generation(key.generation())
            .map(Option::<&JournalEvidence>::cloned)
    }

    /// The snapshot the journal of exactly `record`'s runtime generation
    /// stands for, or `None` when that journal is absent, ambiguous or
    /// unreadable.
    pub(super) async fn generation_journal_snapshot(
        &self,
        record: &SessionRecord,
    ) -> Option<InspectSnapshot> {
        self.generation_journal_snapshot_checked(record)
            .await
            .ok()
            .flatten()
    }

    /// Reads an exact generation without treating failed evidence as absence.
    ///
    /// Explicit recovery must propagate the reason; terminal import may use
    /// [`Self::generation_journal_snapshot`] to leave a target unchanged.
    pub(super) async fn generation_journal_snapshot_checked(
        &self,
        record: &SessionRecord,
    ) -> Result<Option<InspectSnapshot>, String> {
        let Some(generation) = record.runtime.generation.as_deref() else {
            return Ok(None);
        };
        let scan = self.session_journals(&record.session_id).await?;
        scan.journal_of_generation(generation)?
            .map(|journal| journal.snapshot().map_err(str::to_owned))
            .transpose()
    }

    /// Whether this generation journal carries an unpromoted native claim.
    /// An unreadable or ambiguous journal is never classified as absent.
    ///
    /// The claim is read from the durable journal itself, not from the
    /// snapshot it builds: the snapshot filters an active claim whose lease
    /// has expired, while the report the agent made stays in the journal. A
    /// diagnostic must not turn the verification failure it expired from into
    /// a claim of absence, so an expired unpromoted claim still reads as
    /// present. The snapshot is still built first, so malformed evidence
    /// remains an error instead of a false absence.
    pub(super) async fn generation_has_native_claim(
        &self,
        record: &SessionRecord,
    ) -> Result<bool, String> {
        let Some(generation) = record.runtime.generation.as_deref() else {
            return Ok(false);
        };
        let scan = self.session_journals(&record.session_id).await?;
        let Some(journal) = scan.journal_of_generation(generation)? else {
            return Ok(false);
        };
        journal.snapshot().map_err(str::to_owned)?;
        Ok(journal
            .active_identity
            .as_ref()
            .is_some_and(|claim| claim.native_reference.is_some())
            || journal.native_reference_claim.is_some())
    }

    /// Scans the worker journals of session `id` alone.
    ///
    /// Returns why the scan failed instead of an empty scan: a failed scan is
    /// no proof that the session never journaled. A session without a journal
    /// directory yields an empty scan. Only startup reconciliation
    /// ([`scan_all_worker_journals`]) and the upgrade preflight read every
    /// session's journals.
    async fn session_journals(&self, id: &str) -> Result<WorkerJournalScan, String> {
        let Some(state_root) = self.inner.config.worker_state_root.clone() else {
            return Ok(WorkerJournalScan::default());
        };
        let session_id = id.to_owned();
        match tokio::task::spawn_blocking(move || scan_session_journals(&state_root, &session_id))
            .await
        {
            Ok(Ok(scan)) => Ok(scan),
            Ok(Err(error)) => {
                tracing::warn!(session_id = id, error = %error, "failed to scan durable worker journals");
                Err(format!("worker journals cannot be scanned: {error}"))
            }
            Err(error) => {
                tracing::warn!(session_id = id, error = %error, "durable worker journal scan task panicked");
                Err(format!("worker journal scan failed: {error}"))
            }
        }
    }

    /// Retires the job of a generation whose terminal journal proves it ended.
    ///
    /// Retirement acts on the service ID, which a replaced or rewritten job
    /// can hold, so the job is inspected first and retired only when it is
    /// provably the generation's ([`job_identity_mismatch`], with the worker's
    /// process identity when the caller has one). An absent job counts as
    /// retired; a raced or unreachable job, or a failed retirement, is logged
    /// and left [`Retirement::Pending`] for the background re-check; a job that
    /// is not the generation's is [`Retirement::Refused`] and never touched.
    /// With no generation or supervisor there is nothing to retire.
    pub(super) async fn retire_terminal_generation(
        &self,
        session_id: &str,
        generation: Option<&super::Generation>,
        lifecycle: Option<&Lifecycle<'_>>,
        worker: Option<Result<pohunek_platform::process::ProcessIdentity, String>>,
    ) -> Retirement {
        let (Some(generation), Some(lifecycle)) = (generation, lifecycle) else {
            return Retirement::Done;
        };
        match lifecycle.inspect(generation).await {
            Ok(None) => return Retirement::Done,
            Ok(Some(observation)) => {
                if let Some(detail) = crate::runtime::lifecycle::job_identity_mismatch(
                    &observation,
                    generation,
                    worker,
                ) {
                    tracing::warn!(
                        name: "session.terminal.retirement_refused",
                        session_id,
                        service_id = %generation.service_id(),
                        detail = %detail,
                        "the job is not the terminal generation's; it is not retired"
                    );
                    return Retirement::Refused;
                }
            }
            Err(error) => {
                tracing::warn!(
                    session_id,
                    service_id = %generation.service_id(),
                    error = %error,
                    "the terminal worker job cannot be inspected before its retirement"
                );
                return Retirement::Pending;
            }
        }
        match lifecycle.retire(generation).await {
            Ok(()) => Retirement::Done,
            Err(error) => {
                tracing::warn!(
                    session_id,
                    service_id = %generation.service_id(),
                    error = %error,
                    "failed to retire the terminal worker generation"
                );
                Retirement::Pending
            }
        }
    }

    /// Re-attempts the retirement of a terminal record's generation.
    ///
    /// Used by the supervision retry, with the session's lifecycle lock held,
    /// for a session whose terminal entry kept its generation's job. The
    /// generation is retired only while its journal still proves it terminal
    /// exactly as reconciliation did and no worker answers on the session's
    /// socket; the entry itself is never changed. Returns whether the session
    /// no longer needs a retry: incomplete evidence or a failed retirement
    /// keeps it pending, while evidence that proves nothing leaves the job to
    /// the next startup reconciliation.
    pub(super) async fn retry_terminal_retirement(&self, record: &SessionRecord) -> bool {
        // A malformed generation was already classified; nothing names a job.
        let Ok(Some(generation)) =
            super::Generation::from_record(&record.session_id, &record.runtime)
        else {
            return true;
        };
        let Ok(lifecycle) = self.lifecycle() else {
            return true;
        };
        match self.session_socket_evidence(record).await {
            SocketEvidence::Absent => {}
            SocketEvidence::Unknown(_) => return false,
            SocketEvidence::Worker(_) | SocketEvidence::Unusable(..) | SocketEvidence::Multiple => {
                return true;
            }
        }
        let Ok(scan) = self.session_journals(&record.session_id).await else {
            return false;
        };
        let scoped = scan.scoped_to(Some(&generation));
        let TerminalJournalClassification::Exact(evidence) =
            classify_terminal_journals(&scoped, record)
        else {
            tracing::warn!(
                session_id = %record.session_id,
                service_id = %generation.service_id(),
                "terminal generation is no longer proven by its journal; its job is left to the next reconciliation"
            );
            return true;
        };
        self.retire_terminal_generation(
            &record.session_id,
            Some(&generation),
            Some(&lifecycle),
            Some(evidence.worker().identity()),
        )
        .await
            != Retirement::Pending
    }

    /// Records the terminal outcome the journal proves; returns whether it was
    /// committed.
    async fn import_terminal_journal(
        &self,
        mut record: SessionRecord,
        evidence: JournalEvidence,
    ) -> bool {
        let runtime_generation = record
            .info
            .runtime
            .as_ref()
            .map_or(protocol::RuntimeGeneration::new(1), |runtime| {
                runtime.runtime_generation
            });
        record.transaction = None;
        // An ended runtime has no background tasks left to report.
        record.info.background = None;
        let schema = self
            .record_hook_schema(&record, evidence.hook_schema.as_deref())
            .and_then(|schema| map_worker_subagents(&evidence.subagents, schema));
        match schema {
            Ok(subagents) => record.info.subagents = subagents,
            Err(reason) => {
                tracing::warn!(session_id = %record.session_id, reason, "rejected terminal worker subagent journal");
            }
        }
        match evidence.snapshot() {
            Ok(snapshot) => {
                let schema = self.record_hook_schema(&record, snapshot.hook_schema.as_deref());
                import_terminal_native_reference(&mut record, &snapshot, schema);
            }
            Err(reason) => {
                tracing::warn!(session_id = %record.session_id, reason, "unreadable terminal worker journal; its native reference is not imported");
            }
        }
        record.info.pid = evidence.child.as_ref().map_or(0, |child| child.pid);
        if let Some(cols) = evidence.cols {
            record.info.cols = cols;
        }
        if let Some(rows) = evidence.rows {
            record.info.rows = rows;
        }
        let stopped_by_intent = record.desired_state != DesiredState::Running;
        if let Some(outcome) = evidence.outcome {
            record.info.exit_code = outcome.exit_code;
            if outcome.output_forced_closed {
                super::note_output_force_closed(&mut record.info);
            }
            record.info.state = if stopped_by_intent {
                SessionState::Stopped
            } else if outcome.success && outcome.signal.is_none() {
                SessionState::Done
            } else {
                SessionState::Failed
            };
        } else {
            record.info.state = if stopped_by_intent {
                SessionState::Stopped
            } else {
                SessionState::Failed
            };
        }
        record.info.state_source = StateSource::Process;
        record.runtime.state = RuntimeState::Terminal;
        record.runtime.worker_id = Some(evidence.worker_id.clone());
        record
            .runtime
            .worker_instance_id
            .clone_from(&evidence.worker_instance_id);
        record.runtime.reason = None;
        record.info.runtime = Some(SessionRuntime {
            state: RuntimeState::Terminal,
            runtime_generation,
            worker_id: Some(evidence.worker_id),
            worker_instance_id: evidence.worker_instance_id,
            started_at: record
                .info
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.started_at.clone()),
            last_connected_at: None,
            loss_reason: None,
            exit: None,
            loss_cause: None,
            generation_recorded: None,
        });
        self.insert_unavailable_record(record, RuntimeState::Terminal, "worker_journal_terminal")
            .await
    }

    /// Classifies the session's socket from the startup inventory.
    ///
    /// A socket nothing answers on (a crashed worker leaves its socket file
    /// behind) is no evidence either way; the supervisor and journal decide.
    async fn inventory_state_for_slot(&self, slot: &str) -> Option<(RuntimeState, &'static str)> {
        self.inner
            .runtime_inventory
            .lock()
            .await
            .iter()
            .filter(|entry| entry.reason.as_deref() != Some(UNREACHABLE_SOCKET))
            .find(|entry| {
                entry.runtime_slot == slot
                    || entry
                        .claimed_session_id
                        .as_deref()
                        .is_some_and(|id| id == slot)
            })
            .map(|entry| match entry.status {
                RuntimeInventoryStatus::Incompatible => {
                    (RuntimeState::Incompatible, "worker_protocol_incompatible")
                }
                RuntimeInventoryStatus::Conflict
                | RuntimeInventoryStatus::IdentityMismatch
                | RuntimeInventoryStatus::Orphaned
                | RuntimeInventoryStatus::Unknown => (RuntimeState::Conflict, IDENTITY_MISMATCH),
                RuntimeInventoryStatus::Managed => {
                    (RuntimeState::Reconnecting, "worker_unavailable")
                }
            })
    }

    /// Reconciles `record` with the worker that answers on its socket.
    ///
    /// Returns whether the session needs the background re-check: its durable
    /// intent (removal, stop, or an abandoned create's settlement) is not
    /// finished yet.
    async fn reconcile_record(
        &self,
        record: SessionRecord,
        candidate: Option<(Worker, InspectSnapshot)>,
        retry: bool,
    ) -> bool {
        let id = SessionId(record.session_id.clone());
        let Some((worker, snapshot)) = candidate else {
            return !self
                .insert_lost_record(record, "worker_unavailable", LossProof::Unproven, None)
                .await;
        };

        if runtime_identity_conflict(
            &record,
            snapshot.worker_id.as_str(),
            snapshot
                .worker_instance_id
                .as_ref()
                .map(pohunek_worker_protocol::WorkerInstanceId::as_str),
        ) {
            self.mark_pending(
                with_observed_worker(record, &snapshot),
                RuntimeState::Conflict,
                RUNTIME_IDENTITY_MISMATCH,
                retry,
            )
            .await;
            return true;
        }
        if recovery_not_advanced(&record, snapshot.worker_id.as_str()) {
            return !self
                .insert_lost_record(
                    record,
                    WORKER_GENERATION_NOT_ADVANCED,
                    LossProof::Unproven,
                    None,
                )
                .await;
        }

        if record.desired_state == DesiredState::Removed {
            return Box::pin(self.finish_reconciled_removal(worker, record, retry)).await;
        }

        // A worker still `Stopping` may own its PTY through the stop grace or
        // wait for its terminal journal commit, so a stop intent is replayed
        // there too; the replay returns only once the outcome is committed.
        let replays_stop = record.desired_state == DesiredState::Stopped
            && snapshot.phase == RuntimePhase::Stopping;
        if !replays_stop
            && !matches!(
                snapshot.phase,
                RuntimePhase::Running | RuntimePhase::Starting
            )
        {
            if uncommitted_create(&record) {
                // The worker only retains the final output of a create that
                // never committed; the session is settled without it. The
                // caller bound the worker to the record's generation.
                drop(worker);
                let generation =
                    super::Generation::from_record(&record.session_id, &record.runtime)
                        .ok()
                        .flatten();
                let lifecycle = self.lifecycle().ok();
                return self
                    .settle_ended_create(record, generation.as_ref(), lifecycle.as_ref(), retry)
                    .await;
            }
            let generation = super::Generation::from_record(&record.session_id, &record.runtime)
                .ok()
                .flatten();
            let exited = snapshot.phase == RuntimePhase::Exited;
            let imported = self.import_ended_worker(record, &snapshot).await;
            // The outcome is durable, so the worker that still serves its
            // exited runtime is released and its job retired.
            if imported && exited {
                self.acknowledge_committed_terminal(&id, worker, generation)
                    .await;
            }
            return !imported;
        }

        if record.desired_state == DesiredState::Stopped {
            return Box::pin(self.finish_reconciled_stop(&id, worker, record, retry)).await;
        }

        Box::pin(self.adopt_live_record(id, worker, record, snapshot, retry)).await
    }

    /// Records the outcome of an answering worker whose runtime is no longer
    /// live: `terminal` with its exit when it exited, `lost` otherwise, with
    /// its final subagent snapshot.
    async fn import_ended_worker(
        &self,
        mut record: SessionRecord,
        snapshot: &InspectSnapshot,
    ) -> bool {
        let projected = InspectSnapshot {
            hook_schema: self.effective_hook_schema_id(&record, snapshot),
            ..snapshot.clone()
        };
        let snapshot = &projected;
        let state = if snapshot.phase == RuntimePhase::Exited {
            RuntimeState::Terminal
        } else {
            RuntimeState::Lost
        };
        match import_worker_subagents(snapshot) {
            Ok(subagents) if !subagents.is_empty() || record.info.subagents.is_empty() => {
                record.info.subagents = subagents;
            }
            Ok(_) => {}
            Err(reason) => {
                return self
                    .insert_unavailable_record(record, RuntimeState::Conflict, reason)
                    .await;
            }
        }
        terminalize_running_subagents(&mut record.info.subagents, current_time_millis());
        record.info.background = None;
        import_terminal_native_reference(
            &mut record,
            snapshot,
            reported_hook_schema(snapshot.hook_schema.as_deref()),
        );
        // An exited runtime has completed any stop it was asked for; a durable
        // stop intent decides the outcome even when the worker saw the root exit
        // before the stop request. A lost runtime proves nothing about its
        // transaction, so that one stays for the next reconciliation.
        let exited = snapshot.phase == RuntimePhase::Exited;
        if exited {
            record.transaction = None;
        }
        let stopped_by_intent = exited && record.desired_state != DesiredState::Running;
        if let Some(exit) = &snapshot.exit {
            record.info.exit_code = exit.code;
            record.info.state = if exit.stopped_by_user || stopped_by_intent {
                SessionState::Stopped
            } else if exit.code == Some(0) && exit.signal.is_none() {
                SessionState::Done
            } else {
                SessionState::Failed
            };
            record.info.state_source = StateSource::Process;
            if exit.output_forced_closed {
                super::note_output_force_closed(&mut record.info);
            }
        } else if exited {
            // The wire does not require an exit status with `Exited`.
            record.info.state = if stopped_by_intent {
                SessionState::Stopped
            } else {
                SessionState::Failed
            };
            record.info.state_source = StateSource::Process;
        }
        if state == RuntimeState::Lost {
            // The worker still answers: a `Stopping` or `Faulted` runtime may
            // still own processes, so nothing proves the session's end.
            self.insert_lost_record(record, "worker_runtime_terminal", LossProof::Unproven, None)
                .await
        } else {
            self.insert_unavailable_record(record, state, "worker_runtime_terminal")
                .await
        }
    }

    /// Connects every worker socket under the runtime root.
    ///
    /// Returns why the runtime root could not be enumerated instead of an
    /// empty result: a failed enumeration is no proof that a socket is absent.
    /// Each socket is bounded by the connect deadline; one that does not
    /// answer in time is reported as unresponsive rather than absent.
    async fn discover_workers(&self, records: &[SessionRecord]) -> Result<WorkerDiscovery, String> {
        let Some(runtime_root) = self.inner.config.worker_runtime_root.clone() else {
            return Ok(WorkerDiscovery::default());
        };
        let slots = match tokio::task::spawn_blocking(move || discover_runtime_slots(&runtime_root))
            .await
        {
            Ok(Ok(slots)) => slots,
            Ok(Err(error)) => {
                tracing::warn!(error = %error, "failed to enumerate durable worker runtime root");
                return Err(format!("worker runtime root cannot be enumerated: {error}"));
            }
            Err(error) => {
                tracing::warn!(error = %error, "durable worker discovery task panicked");
                return Err(format!("worker runtime root discovery failed: {error}"));
            }
        };

        let mut candidates = Vec::new();
        let mut inventory = Vec::new();
        let mut unresponsive = HashMap::new();
        for (slot, socket) in slots {
            match self.connect_and_inspect(&socket).await {
                Ok((worker, snapshot)) => candidates.push(DiscoveredWorker {
                    slot,
                    worker,
                    snapshot,
                }),
                Err(ProbeFailure::Failed(error)) => {
                    // A refused or vanished endpoint is no identity evidence:
                    // supervisor and journal proof decide the session, so no
                    // contradictory inventory entry exists. Other failures
                    // (unreadable or unowned path, real protocol/identity
                    // mismatch) still quarantine.
                    if no_listener_on_socket(&error) {
                        tracing::debug!(slot = %slot, error = %error, "no durable worker listens");
                    } else {
                        inventory.push(discovery_failure_entry(slot, &error));
                    }
                }
                // Nothing proves who answers there, so the slot is not
                // inventoried; the session it names stays pending.
                Err(ProbeFailure::Unresponsive(detail)) => {
                    unresponsive.insert(slot, detail);
                }
            }
        }

        let logical: HashMap<&str, &SessionRecord> = records
            .iter()
            .map(|record| (record.session_id.as_str(), record))
            .collect();
        let mut claim_counts = HashMap::<String, usize>::new();
        for candidate in &candidates {
            *claim_counts
                .entry(candidate.snapshot.session_id.to_string())
                .or_default() += 1;
        }

        let mut grouped = HashMap::<String, Vec<DiscoveredWorker>>::new();
        let mut refused = HashMap::new();
        for candidate in candidates {
            let claimed = candidate.snapshot.session_id.to_string();
            let record = logical.get(claimed.as_str()).copied();
            let status = if candidate.slot != claimed {
                RuntimeInventoryStatus::IdentityMismatch
            } else if claim_counts.get(&claimed).copied().unwrap_or_default() > 1 {
                RuntimeInventoryStatus::Conflict
            } else if let Some(record) = record {
                if persisted_identity_mismatch(record, &candidate.snapshot) {
                    RuntimeInventoryStatus::IdentityMismatch
                } else {
                    RuntimeInventoryStatus::Managed
                }
            } else {
                RuntimeInventoryStatus::Orphaned
            };
            let reason = inventory_reason(status);
            inventory.push(RuntimeInventoryEntry {
                runtime_slot: candidate.slot.clone(),
                claimed_session_id: Some(claimed.clone()),
                worker_id: Some(candidate.snapshot.worker_id.to_string()),
                worker_instance_id: candidate
                    .snapshot
                    .worker_instance_id
                    .as_ref()
                    .map(ToString::to_string),
                status,
                reason,
            });
            if status == RuntimeInventoryStatus::Managed {
                grouped.entry(claimed).or_default().push(candidate);
            } else if let Some(worker) = observed_worker(&candidate.snapshot) {
                refused.insert(candidate.slot, worker);
            }
        }
        inventory.sort_by(|left, right| left.runtime_slot.cmp(&right.runtime_slot));
        Ok(WorkerDiscovery {
            workers: grouped,
            inventory,
            unresponsive,
            refused,
        })
    }

    /// Connects a discovered worker socket and inspects its worker.
    ///
    /// Negotiation, controller acquisition (including waiting out a previous
    /// daemon's lease), and the inspection share one absolute deadline of
    /// `worker_connect_deadline`, so a socket that accepts and then stops
    /// answering cannot stall reconciliation or the lifecycle lock its caller
    /// holds.
    async fn connect_and_inspect(
        &self,
        socket_path: &Path,
    ) -> Result<(Worker, InspectSnapshot), ProbeFailure> {
        let deadline = tokio::time::Instant::now() + self.inner.config.worker_connect_deadline;
        let worker = self
            .connect_discovered_worker(socket_path, deadline)
            .await?;
        match tokio::time::timeout_at(deadline, worker.inspect()).await {
            Ok(Ok(snapshot)) => Ok((worker, snapshot)),
            Ok(Err(error)) => Err(ProbeFailure::Failed(error)),
            Err(_elapsed) => Err(self.unresponsive(socket_path)),
        }
    }

    /// Connects a discovered worker socket before `deadline`.
    ///
    /// A `ControllerBusy` rejection is retried until `deadline`; when the
    /// deadline cuts a retry short, that rejection is the result.
    async fn connect_discovered_worker(
        &self,
        socket_path: &Path,
        deadline: tokio::time::Instant,
    ) -> Result<Worker, ProbeFailure> {
        let mut busy = None;
        loop {
            let attempt = tokio::time::timeout_at(
                deadline,
                Worker::connect_discovered(socket_path, self.daemon_instance_id()),
            )
            .await
            .inspect(|connected| {
                if let Ok(worker) = connected {
                    worker.set_exchange_deadlines(self.inner.config.worker_exchange_deadlines);
                }
            });
            match attempt {
                Ok(Ok(worker)) => return Ok(worker),
                Ok(Err(
                    error @ WorkerError::Rejected {
                        code: ControlCode::ControllerBusy,
                        ..
                    },
                )) => {
                    let now = tokio::time::Instant::now();
                    if now >= deadline {
                        return Err(ProbeFailure::Failed(error));
                    }
                    tracing::debug!(
                        path = %socket_path.display(),
                        error = %error,
                        "waiting for the previous daemon discovery lease to close"
                    );
                    busy = Some(error);
                    tokio::time::sleep(WORKER_CONNECT_RETRY.min(deadline - now)).await;
                }
                Ok(Err(error)) => return Err(ProbeFailure::Failed(error)),
                Err(_elapsed) => {
                    return Err(
                        busy.map_or_else(|| self.unresponsive(socket_path), ProbeFailure::Failed)
                    );
                }
            }
        }
    }

    /// Reports a worker socket that did not answer within the deadline.
    fn unresponsive(&self, socket_path: &Path) -> ProbeFailure {
        let deadline = self.inner.config.worker_connect_deadline;
        tracing::warn!(
            path = %socket_path.display(),
            deadline_ms = deadline.as_millis(),
            "durable worker socket did not answer before the connect deadline; nothing is touched"
        );
        ProbeFailure::Unresponsive(format!(
            "worker socket did not answer within {}ms",
            deadline.as_millis()
        ))
    }

    #[expect(
        clippy::too_many_lines,
        reason = "worker adoption reconstructs one complete observer-backed session entry"
    )]
    /// Adopts the live `worker` as the session's runtime.
    ///
    /// Returns whether the session needs the background re-check: a worker
    /// that answers but cannot be adopted leaves the session `Conflict`, and
    /// the re-check classifies it from fresh evidence once the worker or its
    /// job is gone.
    pub(super) async fn adopt_live_record(
        &self,
        id: SessionId,
        worker: Worker,
        mut record: SessionRecord,
        snapshot: pohunek_worker_protocol::InspectSnapshot,
        retry: bool,
    ) -> bool {
        let snapshot = InspectSnapshot {
            hook_schema: self.effective_hook_schema_id(&record, &snapshot),
            ..snapshot
        };
        let native_recovery = record.transaction.as_ref().and_then(|transaction| {
            (transaction.kind == crate::store::TransactionKind::Recover)
                .then(|| transaction.previous_worker_instance_id.clone())
        });
        let worker_process = snapshot.worker_process;
        let Some(child) = snapshot.child_process else {
            return !self
                .insert_lost_record(
                    record,
                    "worker_child_missing",
                    // A worker still `Starting` has not spawned its child yet.
                    if snapshot.phase == RuntimePhase::Starting {
                        LossProof::Unproven
                    } else {
                        LossProof::Ended
                    },
                    None,
                )
                .await;
        };
        let job = match super::Generation::from_record(&record.session_id, &record.runtime) {
            Ok(job) => job,
            Err(error) => {
                return !self
                    .insert_unavailable_record(record, RuntimeState::Conflict, error.code.as_str())
                    .await;
            }
        };
        let mut retry_identity = false;
        let mut root_missing_during_drain = false;
        if snapshot.launch_identity.is_some() || snapshot.active_identity.is_some() {
            if let Err(failure) =
                validate_worker_identity_processes(&*self.inner.inspector, &snapshot)
            {
                let (reason, retryable) = failure.reason_and_retryability();
                if failure.is_missing_root() {
                    tracing::debug!(
                        session_id = %id.0,
                        reason,
                        "preserving durable identity while an adopted worker drains its PTY"
                    );
                    root_missing_during_drain = true;
                } else if retryable {
                    tracing::debug!(
                        session_id = %id.0,
                        reason,
                        "deferring startup worker identity validation"
                    );
                    retry_identity = true;
                } else {
                    self.mark_pending(record, RuntimeState::Conflict, reason, retry)
                        .await;
                    return true;
                }
            }
        }
        import_native_reference(&mut record, &snapshot);
        let identity_applied = !(root_missing_during_drain || retry_identity);
        let adopted_fence = identity_applied
            .then(|| snapshot_revision(&snapshot))
            .flatten();
        let identity_projection = if identity_applied {
            match import_worker_identities(&mut record, &snapshot) {
                Ok(mut projection) => {
                    let pin = record
                        .recovery
                        .as_ref()
                        .map(|binding| binding.launch_binding.clone())
                        .unwrap_or_default();
                    let pinned = self
                        .inner
                        .profiles
                        .runtimes()
                        .pinned_definition(&record.info.agent_base, &pin);
                    self.relabel_forwarded_identity(
                        &mut record,
                        &mut projection,
                        &snapshot,
                        pinned.as_ref(),
                    );
                    projection
                }
                Err(reason) => {
                    self.mark_pending(record, RuntimeState::Conflict, reason, retry)
                        .await;
                    return true;
                }
            }
        } else {
            clear_active_identity(&mut record);
            WorkerIdentityProjection::unreported()
        };
        record.info.subagents = match import_worker_subagents(&snapshot) {
            Ok(subagents) => subagents,
            Err(reason) => {
                self.mark_pending(record, RuntimeState::Conflict, reason, retry)
                    .await;
                return true;
            }
        };
        // A rejected background keeps the record's own snapshot, so a reconciled
        // record never shows a snapshot the worker did not validate.
        match import_worker_background(&snapshot) {
            Ok((background, drops)) => {
                log_background_drops(&id, drops);
                record.info.background = background;
            }
            Err(reason) => {
                tracing::warn!(session_id = %id.0, reason, "rejected worker background snapshot");
            }
        }
        let active_agent = identity_projection
            .active
            .or_else(|| active_report_from_record(&record));
        let detector_output = match self.open_detector_output(&worker, &id).await {
            Ok(output) => output,
            Err(error) => {
                return !self
                    .insert_unavailable_record(
                        record,
                        RuntimeState::Reconnecting,
                        error.code.as_str(),
                    )
                    .await;
            }
        };
        let now = timestamp_now();
        let worker_instance_id = snapshot
            .worker_instance_id
            .as_ref()
            .map(ToString::to_string);
        let runtime_generation = record
            .info
            .runtime
            .as_ref()
            .map_or(protocol::RuntimeGeneration::new(1), |runtime| {
                runtime.runtime_generation
            });
        record.info.pid = child.pid;
        if let Some(dimensions) = snapshot.dimensions {
            record.info.cols = dimensions.columns();
            record.info.rows = dimensions.rows();
        }
        record.info.state = SessionState::Running;
        record.info.ended_at = None;
        record.info.state_source = StateSource::Process;
        record.info.runtime = Some(SessionRuntime {
            state: RuntimeState::Live,
            runtime_generation,
            worker_id: Some(snapshot.worker_id.to_string()),
            worker_instance_id: worker_instance_id.clone(),
            started_at: record
                .info
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.started_at.clone())
                .or_else(|| Some(record.info.created_at.clone())),
            last_connected_at: Some(now.clone()),
            loss_reason: None,
            exit: None,
            loss_cause: None,
            generation_recorded: None,
        });
        record.info.updated_at = now;
        // A deferred marker of a kept create means the restarted daemon no
        // longer holds the prompt text: the adopted live entry records the
        // drop reason, never the text.
        let adopted_deferred_drop = deferred_drop_from_record(&record);
        record.transaction = None;
        record.runtime.state = RuntimeState::Live;
        record.runtime.worker_id = Some(snapshot.worker_id.to_string());
        record.runtime.worker_instance_id = worker_instance_id;
        record.runtime.reason = None;

        let recovery = record.recovery.clone();
        let input_rules = recovery.as_ref().map_or_else(
            || {
                super::input_rules_for_agent(
                    self.inner.profiles.runtimes(),
                    &record.info.agent_base,
                    &self.inner.config,
                )
            },
            |binding| {
                crate::agent::recovered_input_rules(
                    self.inner.profiles.runtimes(),
                    &binding.agent_base,
                    &binding.launch_binding,
                    binding.input_rules,
                )
            },
        );
        let snapshot = recovery
            .as_ref()
            .map_or_else(ResumeSnapshot::empty, ResumeSnapshot::from_binding);
        let pin = recovery
            .as_ref()
            .map(|binding| binding.launch_binding.clone())
            .unwrap_or_default();
        let manifest_override = match self
            .inner
            .profiles
            .runtimes()
            .definition_for_pin(&record.info.agent_base, &pin)
        {
            Ok(pinned) => self
                .inner
                .profiles
                .resolve_agent_pinned(&record.info.agent, &pinned),
            Err(_unresolved) => self.inner.profiles.resolve_agent(&record.info.agent),
        }
        .ok()
        .and_then(|resolved| resolved.profile.and_then(|profile| profile.manifest));
        let mut default_detector_config = DetectorConfig::for_pinned(
            self.inner.profiles.runtimes(),
            &record.info.agent_base,
            &pin,
            manifest_override,
        );
        let pinned = self
            .inner
            .profiles
            .runtimes()
            .pinned_definition(&record.info.agent_base, &pin);
        // The launch name is not stored: a reconciled session takes its
        // current name, which is the launch name unless it was renamed since.
        let launch_name =
            super::launch_input::launch_name(pinned.as_deref(), record.info.name.as_deref());
        default_detector_config.launch_name.clone_from(&launch_name);
        // The release is not stored. Every launch the package accepted ran at or
        // above its minimum, so that bound stands in for the release: a gate
        // whose `authority_from` is at or below the minimum is open, and the
        // records stay authoritative across a daemon restart.
        // The bound is used only when it opens the gate: a lower bound below
        // `authority_from` would report a release the session may not run.
        let runtime_version = pinned
            .as_deref()
            .and_then(RuntimeDefinition::version_probe_policy)
            .map(package::version_probe::VersionProbePolicy::min)
            .filter(|bound| {
                crate::detect::AuthorityGate::evaluate(
                    default_detector_config.manifest.as_deref(),
                    Some(*bound),
                    false,
                )
                .open
            });
        default_detector_config.runtime_version = runtime_version;
        let probe_answered_at_reattach = default_detector_config.answers_program_status_probe();
        let mut restored_detector_config = self
            .active_agent_detector_config(&record.info, pinned.as_ref(), active_agent.as_ref())
            .unwrap_or_else(|| default_detector_config.clone());
        if super::program_status_app(&restored_detector_config)
            == super::program_status_app(&default_detector_config)
        {
            restored_detector_config.runtime_version = runtime_version;
        } else {
            restored_detector_config.gate_waived =
                super::program_status_app(&restored_detector_config).is_some();
        }
        restored_detector_config
            .launch_name
            .clone_from(&launch_name);
        let detector_cancel = self.background_token();
        let procwatch_cancel = self.background_token();
        let runtime_watch_cancel = self.background_token();
        let procwatch_rescan = RescanSignal::new(self.inner.settle.gate(&id));
        let (detector_resize, detector_resize_rx) =
            watch::channel((record.info.rows, record.info.cols));
        let (detector_config, detector_config_rx) = watch::channel(DetectorConfigUpdate {
            generation: 0,
            config: self.apply_detector_startup_grace(restored_detector_config),
        });
        let (detector_preview, detector_preview_rx) = mpsc::channel(1);
        let (input_ready_tx, input_ready) = watch::channel(false);
        let mut info = record.info.clone();
        if adopted_deferred_drop.is_some() {
            info.initial_input = Some(SessionInitialInput {
                state: SessionInitialInputState::Dropped,
                reason: Some(SessionInitialInputDrop::DaemonRestart),
            });
        }
        let entry = SessionEntry {
            info: info.clone(),
            activity_revision: 0,
            entry_incarnation: super::next_entry_incarnation(),
            agent_incarnation: 0,
            activity_evidence: VecDeque::new(),
            hook_agent_error: None,
            prompt_acceptances: VecDeque::new(),
            prompt_sequence_seen: None,
            input_gate: Arc::new(Mutex::new(())),
            identity_commit: Arc::new(Mutex::new(())),
            // The snapshot's identity state was applied above, so its revision
            // is the newest this entry has committed.
            identity_fence: adopted_fence,
            #[cfg(feature = "test-util")]
            detection_startup_grace: self.inner.config.detection_startup_grace,
            identity_observed: None,
            pending_activity: None,
            pending_release: None,
            displaced_pending: Vec::new(),
            not_durable_logged: HashSet::new(),
            runtime: RuntimeHandle::Worker(worker.clone()),
            job,
            generation_malformed: false,
            desired_state: DesiredState::Running,
            detector_cancel: detector_cancel.clone(),
            detector_resize,
            detector_config,
            detector_preview,
            input_ready,
            initial_input_done: cancelled_initial_input(),
            default_detector_config,
            launch_name,
            runtime_version,
            hook_spoke: None,
            probe_answered: probe_answered_at_reattach,
            pinned,
            procwatch_cancel: procwatch_cancel.clone(),
            runtime_watch_cancel: runtime_watch_cancel.clone(),
            procwatch_rescan: Arc::clone(&procwatch_rescan),
            procwatch_scan: Arc::new(Mutex::new(())),
            stopping: false,
            stop_transaction_id: None,
            input_rules,
            snapshot,
            active_agent: active_agent.clone(),
            foreground_process_group: None,
            last_agent_report: active_agent,
            last_native_report: record.native_identity_ordering.clone(),
            observed_agents: Vec::<ObservedAgent>::new(),
            bound_reporter: None,
            cwd_observed_at: crate::time::now(),
            reference_launch: None,
            initial_input_owner: initial_input_owner(&record),
            deferred_initial_input: adopted_deferred_drop
                .or_else(|| deferred_drop_from_record(&record)),
            create_request: record.create_request.clone(),
            root_process: Some(crate::procwatch::ProcessIdentity {
                pid: child.pid,
                start_identity: crate::procwatch::StartIdentity::new(child.start_identity),
            }),
            worker_root: Some(crate::procwatch::ProcessIdentity {
                pid: worker_process.pid,
                start_identity: crate::procwatch::StartIdentity::new(worker_process.start_identity),
            }),
            recorded_worker: super::RecordedWorker::Unrecorded,
            launch_rights: record
                .launch_rights
                .as_ref()
                .map(|held| Box::new(ProfileRights::from_record(held))),
        };
        let listed = record.clone();
        // Boxed so the entry does not widen the futures of the callers.
        match Box::pin(self.write_record_and_install(&id, record, entry)).await {
            Ok(metadata) => info.metadata = metadata,
            Err(error) => {
                tracing::warn!(session_id = %id.0, error = %error, "failed to commit reconciled worker");
                Box::pin(self.list_pending(&listed)).await;
                return true;
            }
        }
        let expected = RuntimeWatchIdentity::from_info(&info)
            .expect("reconciled live runtime has a complete watcher identity");
        self.spawn_detector(DetectorInputs {
            scope: DetectorScope {
                id: id.clone(),
                runtime: expected.clone(),
            },
            output: detector_output,
            initial_size: (info.rows, info.cols),
            cancel: detector_cancel,
            resize: detector_resize_rx,
            config: detector_config_rx,
            preview: detector_preview_rx,
            input_ready: input_ready_tx,
            initial_input_done: cancelled_initial_input(),
        });
        if root_missing_during_drain {
            // No scan loop serves this entry, so its requests are not counted.
            procwatch_rescan.gate().close();
        } else {
            self.spawn_procwatch(
                id.clone(),
                expected.clone(),
                crate::procwatch::ProcessIdentity {
                    pid: child.pid,
                    start_identity: crate::procwatch::StartIdentity::new(child.start_identity),
                },
                procwatch_cancel,
                procwatch_rescan,
            );
        }
        self.spawn_worker_exit_watcher(id, worker, expected, runtime_watch_cancel);
        if let Some(previous_worker_instance_id) = native_recovery {
            self.emit_native_recovered(&info, previous_worker_instance_id);
        } else {
            self.emit(event::SESSION_RUNTIME_RECONNECTED, &info);
        }
        false
    }

    /// Persists `record` as classified `state` for `reason`, shows it, and
    /// announces it.
    ///
    /// Logs the classification's one WARN ([`warn_unavailable`]) once it is
    /// applied.
    ///
    /// Returns whether the classification was committed. A failed write
    /// changes nothing the registry shows, except that a session without an
    /// entry is listed as `runtime_supervision_unavailable` in memory, so it
    /// is never absent from the registry; the caller keeps the session
    /// pending for the re-check.
    #[must_use = "an uncommitted classification must keep the session pending"]
    pub(super) async fn insert_unavailable_record(
        &self,
        record: SessionRecord,
        state: RuntimeState,
        reason: &str,
    ) -> bool {
        Box::pin(self.insert_classified_record(record, Unavailability::other(state), reason)).await
    }

    /// [`Self::insert_unavailable_record`] for a `Lost` runtime, with what the
    /// caller proved about its end.
    #[must_use = "an uncommitted classification must keep the session pending"]
    pub(super) async fn insert_lost_record(
        &self,
        record: SessionRecord,
        reason: &str,
        proof: LossProof,
        exit: Option<protocol::RuntimeExit>,
    ) -> bool {
        Box::pin(self.insert_classified_record(record, Unavailability::lost(proof, exit), reason))
            .await
    }

    /// [`Self::insert_lost_record`] for a worker generation proven ended,
    /// with the journal's explanation of a loss that has no manager verdict.
    #[must_use = "an uncommitted classification must keep the session pending"]
    async fn insert_ended_record(
        &self,
        record: SessionRecord,
        reason: &str,
        proof: LossProof,
        exit: Option<protocol::RuntimeExit>,
        loss_cause: Option<LossCause>,
    ) -> bool {
        let classification = Unavailability::lost(proof, exit).with_loss_cause(loss_cause);
        Box::pin(self.insert_classified_record(record, classification, reason)).await
    }

    #[must_use = "an uncommitted classification must keep the session pending"]
    async fn insert_classified_record(
        &self,
        record: SessionRecord,
        classification: Unavailability,
        reason: &str,
    ) -> bool {
        let state = classification.state();
        let id = SessionId(record.session_id.clone());
        let stored_runtime = record.info.runtime.clone();
        let stored_state = record.info.state;
        let (classified, entry) = self.unavailable_entry(record.clone(), &classification, reason);
        // Boxed so the entry does not widen the futures of the callers.
        let entry = Box::new(entry);
        let mut info = entry.published_info();
        // A placeholder that already logged this very classification does not
        // log it again once the write succeeds.
        let logged = self
            .inner
            .unpersisted_classifications
            .lock()
            .expect("unpersisted classifications are never poisoned")
            .get(&id.0)
            .is_some_and(|(shown, shown_reason)| *shown == state && shown_reason == reason);
        let had_background = self
            .inner
            .sessions
            .lock()
            .await
            .get(&id)
            .is_some_and(|current| current.info.background.is_some());
        // Boxed so the entry does not widen the futures of the callers.
        match Box::pin(self.write_record_and_install(&id, classified, *entry)).await {
            Ok(metadata) => info.metadata = metadata,
            Err(error) => {
                tracing::warn!(session_id = %id.0, error = %error, "failed to persist runtime classification");
                Box::pin(self.list_pending(&record)).await;
                return false;
            }
        }
        if !logged {
            warn_unavailable(&id.0, info_worker_id(&info), state, reason, "");
        }
        let event_name = match state {
            RuntimeState::Conflict => event::SESSION_RUNTIME_CONFLICT,
            RuntimeState::Lost | RuntimeState::Incompatible => event::SESSION_RUNTIME_LOST,
            RuntimeState::Starting
            | RuntimeState::Live
            | RuntimeState::Reconnecting
            | RuntimeState::Terminal
            | RuntimeState::Unknown => event::SESSION_UPDATED,
        };
        // A record that was lost in the same generation and state is loaded
        // unchanged at every start: a baseline, not a new loss. Any other
        // change, including the proof of a stored unproven loss, is a live
        // event whose dedupe the notification projector decides.
        let loaded_unchanged = stored_runtime
            .as_ref()
            .zip(info.runtime.as_ref())
            .is_some_and(|(stored, current)| {
                stored.state == RuntimeState::Lost
                    && current.state == RuntimeState::Lost
                    && stored.runtime_generation == current.runtime_generation
            })
            && stored_state == info.state;
        if loaded_unchanged {
            self.emit_replayed(event_name, &info);
        } else {
            self.emit(event_name, &info);
        }
        if had_background {
            self.emit_background_state(&info);
        }
        true
    }

    /// Lists a session without an entry as `runtime_supervision_unavailable`
    /// in memory, so a classification that could not be committed never
    /// leaves it absent from the registry and the re-check finds it.
    async fn list_pending(&self, record: &SessionRecord) {
        let id = SessionId(record.session_id.clone());
        if self.inner.sessions.lock().await.contains_key(&id) {
            return;
        }
        let (_, placeholder) = self.unavailable_entry(
            record.clone(),
            &Unavailability::other(RuntimeState::Reconnecting),
            SUPERVISION_UNAVAILABLE,
        );
        let info = placeholder.info.clone();
        let shown = (
            RuntimeState::Reconnecting,
            SUPERVISION_UNAVAILABLE.to_owned(),
        );
        if !self
            .install_placeholder_entry(&id, placeholder, shown)
            .await
        {
            return;
        }
        warn_unavailable(
            &id.0,
            info_worker_id(&info),
            RuntimeState::Reconnecting,
            SUPERVISION_UNAVAILABLE,
            "",
        );
    }

    /// Whether the classification of `id` is shown only by a placeholder.
    fn classification_unpersisted(&self, id: &str) -> bool {
        self.inner
            .unpersisted_classifications
            .lock()
            .expect("unpersisted classifications are never poisoned")
            .contains_key(id)
    }

    /// Classifies `record` as `state` for `reason` and builds the in-memory
    /// entry that shows it, returning the classified record with it.
    ///
    /// A kept create whose worker is gone keeps no marker behind: a deferred
    /// marker loses its prompt text on a restart and a
    /// delivering marker is finished with the worker.
    #[expect(
        clippy::too_many_lines,
        reason = "one struct literal initializes every entry field"
    )]
    pub(super) fn unavailable_entry(
        &self,
        record: SessionRecord,
        classification: &Unavailability,
        reason: &str,
    ) -> (SessionRecord, SessionEntry) {
        // A deferred marker of a kept create means the restarted daemon no
        // longer holds the prompt text: the entry records the drop reason
        // never the text. Read before the marker is
        // settled below: the classified record keeps no create marker
        // behind, or a later reconcile would replay the drop from the old
        // record as a rollback.
        let deferred_initial_input = deferred_drop_from_record(&record);
        // The marker of a kept create is settled by the classification: a
        // deferred marker loses its prompt text when the daemon restarts
        // and a delivering marker is finished once
        // the worker is gone. Keeping either would replay the drop or the
        // rollback on every reconcile while the entry claims a reason.
        let mut record = record;
        if record.transaction.as_ref().is_some_and(|transaction| {
            transaction.is_initial_input() || transaction.is_deferred_initial_input()
        }) {
            record.transaction = None;
        }
        let state = classification.state();
        let now = timestamp_now();
        let runtime = record.info.runtime.get_or_insert(SessionRuntime {
            state,
            runtime_generation: protocol::RuntimeGeneration::new(1),
            worker_id: record.runtime.worker_id.clone(),
            worker_instance_id: record.runtime.worker_instance_id.clone(),
            started_at: None,
            last_connected_at: None,
            loss_reason: Some(reason.to_owned()),
            exit: None,
            loss_cause: None,
            generation_recorded: None,
        });
        classification.apply_exit(runtime);
        runtime.state = state;
        runtime.loss_reason = (state != RuntimeState::Terminal).then(|| reason.to_owned());
        record.runtime.state = state;
        record.runtime.reason.clone_from(&runtime.loss_reason);
        present_unavailable_record(&mut record, classification);
        super::settle_ended_at(&mut record.info, &now);
        record.info.updated_at = now;
        let recovery = record.recovery.clone();
        let input_rules = recovery.as_ref().map_or_else(
            || {
                super::input_rules_for_agent(
                    self.inner.profiles.runtimes(),
                    &record.info.agent_base,
                    &self.inner.config,
                )
            },
            |binding| {
                crate::agent::recovered_input_rules(
                    self.inner.profiles.runtimes(),
                    &binding.agent_base,
                    &binding.launch_binding,
                    binding.input_rules,
                )
            },
        );
        let relaunch = recovery
            .as_ref()
            .map_or_else(ResumeSnapshot::empty, ResumeSnapshot::from_binding);
        let pin = recovery
            .as_ref()
            .map(|binding| binding.launch_binding.clone())
            .unwrap_or_default();
        let default_detector_config = DetectorConfig::for_pinned(
            self.inner.profiles.runtimes(),
            &record.info.agent_base,
            &pin,
            None,
        );
        let (detector_resize, _) = watch::channel((record.info.rows, record.info.cols));
        let (detector_config, _) = watch::channel(DetectorConfigUpdate {
            generation: 0,
            config: self.apply_detector_startup_grace(default_detector_config.clone()),
        });
        let (detector_preview, _) = mpsc::channel::<super::DetectionPreviewRequest>(1);
        let (_, input_ready) = watch::channel(false);
        let mut info = record.info.clone();
        info.initial_input = None;
        let recorded_generation =
            super::Generation::from_record(&record.session_id, &record.runtime);
        // The boot is read once so the worker-root placement and the
        // other-boot judgement cannot disagree within one restore.
        let recorded = super::recorded_worker_process(&record, self.current_boot_id().as_deref());
        let entry = SessionEntry {
            info,
            activity_revision: 0,
            entry_incarnation: super::next_entry_incarnation(),
            agent_incarnation: 0,
            activity_evidence: VecDeque::new(),
            hook_agent_error: None,
            prompt_acceptances: VecDeque::new(),
            prompt_sequence_seen: None,
            input_gate: Arc::new(Mutex::new(())),
            identity_commit: Arc::new(Mutex::new(())),
            identity_fence: None,
            identity_observed: None,
            pending_activity: None,
            pending_release: None,
            displaced_pending: Vec::new(),
            not_durable_logged: HashSet::new(),
            runtime: RuntimeHandle::Unavailable(state),
            #[cfg(feature = "test-util")]
            detection_startup_grace: self.inner.config.detection_startup_grace,
            // A malformed job reference is not adoptable evidence; the runtime is
            // already classified unavailable, so the entry keeps no job.
            job: recorded_generation.clone().ok().flatten(),
            generation_malformed: recorded_generation.is_err(),
            desired_state: record.desired_state,
            detector_cancel: CancellationToken::new(),
            detector_resize,
            detector_config,
            detector_preview,
            input_ready,
            initial_input_done: cancelled_initial_input(),
            default_detector_config,
            launch_name: None,
            runtime_version: None,
            hook_spoke: None,
            probe_answered: false,
            pinned: self
                .inner
                .profiles
                .runtimes()
                .pinned_definition(&record.info.agent_base, &pin),
            procwatch_cancel: CancellationToken::new(),
            runtime_watch_cancel: CancellationToken::new(),
            procwatch_rescan: RescanSignal::detached(self.inner.settle.gate(&record.info.id)),
            procwatch_scan: Arc::new(Mutex::new(())),
            stopping: false,
            stop_transaction_id: None,
            input_rules,
            snapshot: relaunch,
            active_agent: None,
            foreground_process_group: None,
            last_agent_report: None,
            last_native_report: record.native_identity_ordering.clone(),
            observed_agents: Vec::new(),
            bound_reporter: None,
            cwd_observed_at: crate::time::now(),
            reference_launch: None,
            initial_input_owner: initial_input_owner(&record),
            deferred_initial_input,
            create_request: record.create_request.clone(),
            root_process: None,
            worker_root: match recorded {
                super::RecordedProcess::Current(worker_root) => worker_root,
                super::RecordedProcess::OtherBoot | super::RecordedProcess::BootUnknown => None,
            },
            recorded_worker: match recorded {
                // An unreadable boot identity leaves the entry unrecorded:
                // the session is unverified until the runtime is settled
                // (reattached or lost), so a transient read error cannot
                // keep owner rights.
                super::RecordedProcess::Current(_) | super::RecordedProcess::BootUnknown => {
                    super::RecordedWorker::Unrecorded
                }
                super::RecordedProcess::OtherBoot => super::RecordedWorker::OtherBoot,
            },
            launch_rights: record
                .launch_rights
                .as_ref()
                .map(|held| Box::new(ProfileRights::from_record(held))),
        };
        (record, entry)
    }

    /// Replays the durable stop intent of `record` through its answering
    /// worker.
    ///
    /// Only a stop that returns the runtime's terminal outcome proves the PTY
    /// ended; the record is then committed `stopped`. A stop without an
    /// outcome or a failed stop keeps the session
    /// `runtime_supervision_unavailable` with its intent and returns `true`
    /// for the background re-check, which reconnects the worker and replays
    /// the stop again.
    async fn finish_reconciled_stop(
        &self,
        id: &SessionId,
        worker: Worker,
        record: SessionRecord,
        retry: bool,
    ) -> bool {
        let transaction_id = record
            .transaction
            .as_ref()
            .map_or_else(|| format!("stop-reconcile-{}", id.0), |tx| tx.id.clone());
        let transaction = match pohunek_worker_protocol::TransactionId::new(transaction_id) {
            Ok(transaction) => transaction,
            Err(error) => {
                return !self
                    .insert_unavailable_record(
                        record,
                        RuntimeState::Conflict,
                        &format!("invalid_stop_transaction:{error}"),
                    )
                    .await;
            }
        };
        match worker.stop(transaction).await {
            Ok(Some(exit)) => {
                let generation =
                    super::Generation::from_record(&record.session_id, &record.runtime)
                        .ok()
                        .flatten();
                let mut terminal = record;
                if let Ok(final_snapshot) = worker.inspect().await {
                    let snapshot = InspectSnapshot {
                        hook_schema: self.effective_hook_schema_id(&terminal, &final_snapshot),
                        ..final_snapshot
                    };
                    import_terminal_native_reference(
                        &mut terminal,
                        &snapshot,
                        reported_hook_schema(snapshot.hook_schema.as_deref()),
                    );
                }
                terminal.transaction = None;
                terminal.info.state = SessionState::Stopped;
                terminal.info.exit_code = exit.code;
                if exit.output_forced_closed {
                    super::note_output_force_closed(&mut terminal.info);
                }
                terminal
                    .info
                    .runtime
                    .get_or_insert(SessionRuntime {
                        state: RuntimeState::Terminal,
                        runtime_generation: protocol::RuntimeGeneration::new(1),
                        worker_id: terminal.runtime.worker_id.clone(),
                        worker_instance_id: terminal.runtime.worker_instance_id.clone(),
                        started_at: None,
                        last_connected_at: None,
                        loss_reason: None,
                        exit: None,
                        loss_cause: None,
                        generation_recorded: None,
                    })
                    .state = RuntimeState::Terminal;
                let imported = self
                    .insert_unavailable_record(
                        terminal,
                        RuntimeState::Terminal,
                        "worker_runtime_terminal",
                    )
                    .await;
                if imported {
                    self.acknowledge_committed_terminal(id, worker, generation)
                        .await;
                }
                !imported
            }
            Ok(None) => {
                tracing::warn!(session_id = %id.0, "worker returned no terminal outcome for the replayed stop");
                self.mark_pending(
                    record,
                    RuntimeState::Reconnecting,
                    SUPERVISION_UNAVAILABLE,
                    retry,
                )
                .await;
                true
            }
            Err(error) => {
                tracing::warn!(session_id = %id.0, error = %error, "failed to replay the durable stop intent");
                self.mark_pending(
                    record,
                    RuntimeState::Reconnecting,
                    SUPERVISION_UNAVAILABLE,
                    retry,
                )
                .await;
                true
            }
        }
    }

    /// Replays the durable removal intent of `record` through its answering
    /// worker.
    ///
    /// Only a stop that returns the runtime's terminal outcome proves the PTY
    /// ended; the removal is then finished by [`Self::finish_removal_intent`],
    /// which retires the exact generation (the worker otherwise retains its
    /// final output) before the record is deleted. A stop without an outcome
    /// or a failed stop keeps the session `runtime_supervision_unavailable`
    /// and returns `true` for the background re-check, which reconnects the
    /// worker and replays the intent again.
    async fn finish_reconciled_removal(
        &self,
        worker: Worker,
        record: SessionRecord,
        retry: bool,
    ) -> bool {
        let id = SessionId(record.session_id.clone());
        let transaction_id = record
            .transaction
            .as_ref()
            .map_or_else(|| format!("remove-reconcile-{}", id.0), |tx| tx.id.clone());
        let transaction = match pohunek_worker_protocol::TransactionId::new(transaction_id) {
            Ok(transaction) => transaction,
            Err(error) => {
                return !self
                    .insert_unavailable_record(
                        record,
                        RuntimeState::Conflict,
                        &format!("invalid_remove_transaction:{error}"),
                    )
                    .await;
            }
        };
        match worker.stop(transaction).await {
            Ok(Some(_exit)) => {}
            Ok(None) => {
                tracing::warn!(session_id = %id.0, "worker returned no terminal outcome for the replayed removal");
                self.mark_pending(
                    record,
                    RuntimeState::Reconnecting,
                    SUPERVISION_UNAVAILABLE,
                    retry,
                )
                .await;
                return true;
            }
            Err(error) => {
                tracing::warn!(session_id = %id.0, error = %error, "failed to stop the worker of a replayed removal");
                self.mark_pending(
                    record,
                    RuntimeState::Reconnecting,
                    SUPERVISION_UNAVAILABLE,
                    retry,
                )
                .await;
                return true;
            }
        }
        // `reconcile_logical` already rejected a malformed generation.
        let generation = super::Generation::from_record(&record.session_id, &record.runtime)
            .ok()
            .flatten();
        let lifecycle = self.lifecycle().ok();
        Box::pin(self.finish_removal_intent(record, generation.as_ref(), lifecycle.as_ref(), retry))
            .await
    }
}

/// Outcome of converting an orphaned undelivered create
/// ([`SessionRegistry::roll_back_undelivered_create`]).
enum UndeliveredCreate {
    /// Reconcile this record: it is not orphaned, or its removal intent is
    /// durable.
    Proceed(SessionRecord),
    /// The intent was not persisted: nothing may be stopped or cleaned, and
    /// the session stays pending for the retry.
    Pending(SessionRecord),
    /// The record no longer exists.
    Gone(SessionId),
}

/// The daemon instance an `initial_input` marker of `record` names, which
/// keeps holding the undelivered input while it runs.
/// Whether `record` is a running create whose `initial_input` marker was not
/// written by the daemon instance `daemon_instance_id`.
fn initial_input_orphaned(record: &SessionRecord, daemon_instance_id: &str) -> bool {
    record.desired_state == DesiredState::Running
        && record
            .transaction
            .as_ref()
            .is_some_and(crate::store::SessionTransaction::is_initial_input)
        && initial_input_owner(record).as_deref() != Some(daemon_instance_id)
}

/// Whether `record` is a kept create whose deferred prompt another daemon
/// instance held in memory: the marker names another
/// instance (or none), so the restart lost the text and the session
/// proceeds with the drop recorded, never rolled back.
fn is_orphaned_deferred_initial_input(record: &SessionRecord, daemon_instance_id: &str) -> bool {
    record.desired_state == DesiredState::Running
        && record
            .transaction
            .as_ref()
            .is_some_and(crate::store::SessionTransaction::is_deferred_initial_input)
        && record
            .transaction
            .as_ref()
            .and_then(|transaction| transaction.daemon_instance_id.clone())
            .as_deref()
            != Some(daemon_instance_id)
}

fn initial_input_owner(record: &SessionRecord) -> Option<String> {
    record
        .transaction
        .as_ref()
        .filter(|transaction| transaction.is_initial_input())
        .and_then(|transaction| transaction.daemon_instance_id.clone())
}

/// The deferred drop a record's kept marker records: a deferred marker of
/// another instance (or none) means the restarted daemon no longer holds
/// the prompt text, so the entry carries the drop reason, never the text.
fn deferred_drop_from_record(record: &SessionRecord) -> Option<super::DeferredInitialInput> {
    record
        .transaction
        .as_ref()
        .filter(|transaction| transaction.is_deferred_initial_input())
        .map(|_| super::DeferredInitialInput {
            text: String::new(),
            ack_timeout_ms: None,
            outcome: Some(super::DeferredInitialInputOutcome::DaemonRestart),
            delivering: false,
            ended_by: None,
        })
}

/// Whether `record` is a create that has not committed its session yet.
///
/// A committed create still delivering its initial input is a running
/// session, not an uncommitted create, so no create compensation applies.
fn uncommitted_create(record: &SessionRecord) -> bool {
    record.transaction.as_ref().is_some_and(|transaction| {
        transaction.kind == crate::store::TransactionKind::Create
            && !transaction.is_initial_input()
            && !transaction.is_deferred_initial_input()
    })
}

/// Resolves the hook schema id a worker reported, if any, against the compiled
/// registry.
fn reported_hook_schema(
    id: Option<&str>,
) -> Result<Option<&'static pohunek_worker_protocol::HookSchema>, &'static str> {
    id.map(|id| pohunek_worker_protocol::hook_schema(id).ok_or("hook_schema_unknown"))
        .transpose()
}

pub(super) fn import_worker_subagents(
    snapshot: &InspectSnapshot,
) -> Result<Vec<SubagentInfo>, &'static str> {
    map_worker_subagents(
        &snapshot.subagents,
        reported_hook_schema(snapshot.hook_schema.as_deref())?,
    )
}

/// Maps journaled subagents to public state, admitting only the providers,
/// claim fields and outcomes the session's hook schema lets report subagents.
///
/// An agent type that fails the shared agent-type rule is dropped from the
/// record while the subagent itself is kept, so a journal written under a
/// weaker rule never makes the whole snapshot unimportable.
///
/// A schema that declares no subagent sequence rule admits no subagent record.
fn map_worker_subagents(
    subagents: &[pohunek_worker_protocol::SubagentSnapshot],
    schema: Option<&pohunek_worker_protocol::HookSchema>,
) -> Result<Vec<SubagentInfo>, &'static str> {
    let mut mapped = subagents
        .iter()
        .map(|subagent| {
            let schema = schema
                .filter(|schema| schema.admits_subagent_provider(&subagent.provider))
                .ok_or("subagent_provider_invalid")?;
            if !schema.admits_subagents() {
                return Err("subagent_sequence_rule_missing");
            }
            if (subagent.parent_id.is_some()
                && !schema.admits_subagent_field(SubagentField::ParentId))
                || (subagent.agent_type.is_some()
                    && !schema.admits_subagent_field(SubagentField::AgentType))
                || (matches!(
                    subagent.phase,
                    pohunek_worker_protocol::SubagentPhase::Failed
                        | pohunek_worker_protocol::SubagentPhase::Cancelled
                ) && !schema.admits_subagent_field(SubagentField::Outcome))
            {
                return Err("subagent_field_invalid");
            }
            let provider = RuntimeRef::from_wire(&subagent.provider);
            let lifecycle = match subagent.phase {
                pohunek_worker_protocol::SubagentPhase::Running => SubagentLifecycle::Running,
                pohunek_worker_protocol::SubagentPhase::Completed => SubagentLifecycle::Completed,
                pohunek_worker_protocol::SubagentPhase::Failed => SubagentLifecycle::Failed,
                pohunek_worker_protocol::SubagentPhase::Cancelled => SubagentLifecycle::Cancelled,
                pohunek_worker_protocol::SubagentPhase::Lost => SubagentLifecycle::Lost,
            };
            Ok(SubagentInfo {
                id: subagent.id.clone(),
                parent_id: subagent.parent_id.clone(),
                provider,
                agent_type: subagent
                    .agent_type
                    .as_ref()
                    .filter(|value| pohunek_worker_protocol::is_valid_agent_type(value))
                    .cloned(),
                lifecycle,
                activity: (lifecycle == SubagentLifecycle::Running)
                    .then_some(AgentActivity::Working),
                revision: SubagentRevision::new(subagent.revision),
                started_at_ms: subagent.started_at_ms,
                updated_at_ms: subagent.updated_at_ms,
                finished_at_ms: subagent.finished_at_ms,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    sort_subagents(&mut mapped);
    Ok(mapped)
}

/// Maps the worker's background snapshot to its public form, and returns with
/// it what the mapping dropped, counted by reason.
///
/// The worker takes the snapshot from the same claim as the subagent rows, so
/// only a schema that declares a subagent sequence rule admits it.
fn import_worker_background(
    snapshot: &InspectSnapshot,
) -> Result<(Option<SessionBackground>, BackgroundDrops), &'static str> {
    let Some(background) = snapshot.background.as_ref() else {
        return Ok((None, BackgroundDrops::default()));
    };
    let admitted = reported_hook_schema(snapshot.hook_schema.as_deref())?
        .is_some_and(pohunek_worker_protocol::HookSchema::admits_subagents);
    if !admitted {
        return Err("background_sequence_rule_missing");
    }
    let (mapped, drops) = map_worker_background(background)?;
    Ok((Some(mapped), drops))
}

/// What a background snapshot dropped while it was mapped, counted by reason.
///
/// Only counts are kept, so a log line carries no task text.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct BackgroundDrops {
    /// Items whose identifier broke its rule. The whole item is dropped.
    items_invalid_id: usize,
    /// Optional fields whose value broke their rule. Only the field is dropped.
    fields_invalid: usize,
    /// Optional fields the item's kind does not carry. Only the field is dropped.
    fields_kind_mismatch: usize,
}

impl BackgroundDrops {
    /// Whether nothing was dropped.
    const fn is_empty(self) -> bool {
        self.items_invalid_id == 0 && self.fields_invalid == 0 && self.fields_kind_mismatch == 0
    }
}

/// Logs what a snapshot dropped, as counts only.
fn log_background_drops(id: &SessionId, drops: BackgroundDrops) {
    if !drops.is_empty() {
        tracing::warn!(
            session_id = %id.0,
            dropped_items_invalid_id = drops.items_invalid_id,
            dropped_fields_invalid = drops.fields_invalid,
            dropped_fields_kind_mismatch = drops.fields_kind_mismatch,
            "dropped background task fields that broke their rule"
        );
    }
}

/// Maps the worker's bounded background snapshot. The snapshot is rejected when
/// it lists more items than the worker may send, since the worker never
/// produces such a snapshot; otherwise each item is mapped by [`map_background_item`].
fn map_worker_background(
    background: &pohunek_worker_protocol::BackgroundSnapshot,
) -> Result<(SessionBackground, BackgroundDrops), &'static str> {
    if background.items.len() > BACKGROUND_MAX_ITEMS {
        return Err("background_items_too_many");
    }
    let mut drops = BackgroundDrops::default();
    let items = background
        .items
        .iter()
        .filter_map(|item| map_background_item(item, &mut drops))
        .collect();
    Ok((
        SessionBackground {
            revision: BackgroundRevision::new(background.revision),
            observed_at_ms: background.observed_at_ms,
            items,
        },
        drops,
    ))
}

/// Maps one background item by the worker's granularity.
///
/// An item whose identifier breaks its rule is dropped. Its optional fields are
/// checked by their own rules and dropped alone: a program is carried only by a
/// shell, an agent type only by a subagent, and a provider type only by the
/// other kind.
fn map_background_item(
    item: &pohunek_worker_protocol::BackgroundItem,
    drops: &mut BackgroundDrops,
) -> Option<BackgroundItem> {
    use pohunek_worker_protocol::BackgroundKind as Worker;
    if !pohunek_worker_protocol::is_valid_task_id(&item.id) {
        drops.items_invalid_id += 1;
        return None;
    }
    let kind = map_background_kind(item.kind);
    let label = match item.label.as_deref() {
        None => None,
        Some(label) if pohunek_worker_protocol::is_valid_label(label) => Some(label.to_owned()),
        Some(_) => {
            drops.fields_invalid += 1;
            None
        }
    };
    let program = checked_kind_field(
        item.program.as_deref(),
        item.kind == Worker::Shell,
        pohunek_worker_protocol::is_valid_program,
        drops,
    );
    let agent_type = checked_kind_field(
        item.agent_type.as_deref(),
        item.kind == Worker::Subagent,
        pohunek_worker_protocol::is_valid_agent_type,
        drops,
    );
    let provider_kind = checked_kind_field(
        item.provider_kind.as_deref(),
        item.kind == Worker::Other,
        pohunek_worker_protocol::is_valid_provider_kind,
        drops,
    );
    Some(BackgroundItem {
        id: item.id.clone(),
        kind,
        provider_kind,
        status: map_background_status(item.status),
        agent_type,
        label,
        program,
        first_seen_ms: item.first_seen_ms,
        last_seen_ms: item.last_seen_ms,
    })
}

/// Checks one optional field of an item of a given kind.
///
/// A value on an item whose kind does not carry the field is counted as a kind
/// mismatch; a value of a carrying kind that breaks `valid` is counted as
/// invalid. Either way only this field is dropped.
fn checked_kind_field(
    value: Option<&str>,
    carried: bool,
    valid: fn(&str) -> bool,
    drops: &mut BackgroundDrops,
) -> Option<String> {
    match value {
        None => None,
        Some(_) if !carried => {
            drops.fields_kind_mismatch += 1;
            None
        }
        Some(value) if valid(value) => Some(value.to_owned()),
        Some(_) => {
            drops.fields_invalid += 1;
            None
        }
    }
}

fn map_background_kind(kind: pohunek_worker_protocol::BackgroundKind) -> BackgroundKind {
    use pohunek_worker_protocol::BackgroundKind as Worker;
    match kind {
        Worker::Subagent => BackgroundKind::Subagent,
        Worker::Workflow => BackgroundKind::Workflow,
        Worker::Shell => BackgroundKind::Shell,
        Worker::Monitor => BackgroundKind::Monitor,
        Worker::McpTask => BackgroundKind::McpTask,
        Worker::Teammate => BackgroundKind::Teammate,
        Worker::Dream => BackgroundKind::Dream,
        Worker::AutoModeScan => BackgroundKind::AutoModeScan,
        Worker::MemoryImport => BackgroundKind::MemoryImport,
        Worker::CloudSession => BackgroundKind::CloudSession,
        Worker::Other => BackgroundKind::Other,
    }
}

fn map_background_status(status: pohunek_worker_protocol::BackgroundStatus) -> BackgroundStatus {
    use pohunek_worker_protocol::BackgroundStatus as Worker;
    match status {
        Worker::Running => BackgroundStatus::Running,
        Worker::Pending => BackgroundStatus::Pending,
        Worker::Other => BackgroundStatus::Other,
    }
}

/// Whether `record` carries a stop intent no outcome committed yet.
fn is_pending_stop(record: &SessionRecord) -> bool {
    record.desired_state == DesiredState::Stopped
        && record
            .transaction
            .as_ref()
            .is_some_and(|transaction| transaction.kind == crate::store::TransactionKind::Stop)
}

pub(super) fn merge_persisted_recovery(
    record: &mut SessionRecord,
    mut binding: crate::store::ResumeBinding,
) -> Result<(), &'static str> {
    if binding.agent != record.info.agent || binding.agent_base != record.info.agent_base {
        return Err("resume_binding_agent_mismatch");
    }
    if let Some(recovery) = record.recovery.as_ref() {
        if recovery.agent != binding.agent
            || recovery.agent_base != binding.agent_base
            || recovery.native_launch != binding.native_launch
        {
            return Err("resume_binding_shape_mismatch");
        }
    }

    // A sequenced native identity in the session record is authoritative over
    // the separately persisted resume projection. The session write commits
    // first, so a crash or I/O failure can legitimately leave the resume
    // projection one report behind. Every replacement of the reference carries
    // an ordering key, so a keyed record is the newer side.
    if record.native_identity_ordering.is_some() {
        if let Some(recovery) = record.recovery.as_ref().filter(|recovery| {
            recovery.native_session_id.is_some() || recovery.native_session_path.is_some()
        }) {
            binding
                .native_session_id
                .clone_from(&recovery.native_session_id);
            binding
                .native_session_path
                .clone_from(&recovery.native_session_path);
            binding.native_reference_provenance = recovery.native_reference_provenance;
        }
    }

    let persisted_kind = binding.reference_kind();
    let record_kind = record
        .recovery
        .as_ref()
        .and_then(ResumeBinding::reference_kind);
    let kind = persisted_kind.or(record_kind);
    let (native_id, native_path) = match (
        kind,
        binding.native_session_id.as_deref(),
        binding.native_session_path.as_deref(),
    ) {
        (Some(SessionRefKind::Id) | None, Some(native), None) => (
            Some(
                validate_native_reference(SessionRefKind::Id, native)
                    .ok_or("resume_binding_reference_invalid")?,
            ),
            None,
        ),
        (Some(SessionRefKind::Path) | None, None, Some(native)) => (
            None,
            Some(
                validate_native_reference(SessionRefKind::Path, native)
                    .ok_or("resume_binding_reference_invalid")?,
            ),
        ),
        (_, None, None) => return Ok(()),
        _ => return Err("resume_binding_reference_kind_mismatch"),
    };

    if record
        .info
        .native_session_id
        .as_ref()
        .is_some_and(|existing| Some(existing) != native_id.as_ref())
        || record
            .info
            .native_session_path
            .as_ref()
            .is_some_and(|existing| Some(existing) != native_path.as_ref())
    {
        return Err("resume_binding_reference_mismatch");
    }
    if let Some(recovery) = record.recovery.as_ref() {
        if recovery
            .native_session_id
            .as_ref()
            .is_some_and(|existing| Some(existing) != native_id.as_ref())
            || recovery
                .native_session_path
                .as_ref()
                .is_some_and(|existing| Some(existing) != native_path.as_ref())
        {
            return Err("resume_binding_reference_mismatch");
        }
    }

    record.info.native_session_id.clone_from(&native_id);
    record.info.native_session_path.clone_from(&native_path);
    let recovery = record.recovery.get_or_insert(binding);
    recovery.native_session_id = native_id;
    recovery.native_session_path = native_path;
    Ok(())
}

fn import_worker_identities(
    record: &mut SessionRecord,
    snapshot: &pohunek_worker_protocol::InspectSnapshot,
) -> Result<WorkerIdentityProjection, &'static str> {
    let mut candidate = record.clone();
    let projection = apply_worker_identities(&mut candidate, snapshot)?;
    *record = candidate;
    Ok(projection)
}

/// What a worker identity projection changed in a session entry.
#[derive(Debug, Clone, Copy)]
struct ProjectedIdentity {
    /// The native reference or the active identity changed.
    any: bool,
    /// The active identity changed: agent, process, references or origin.
    active: bool,
}

/// Records that the identity revision `revision` of worker instance
/// `instance` is committed. A snapshot without a revision (a worker that
/// predates it) sets no fence, and a new worker instance starts a new one.
fn advance_identity_fence(entry: &mut SessionEntry, instance: Option<&str>, revision: Option<u64>) {
    let (Some(instance), Some(revision)) = (instance, revision) else {
        return;
    };
    match &mut entry.identity_fence {
        Some(fence) if fence.worker_instance_id == instance => {
            fence.revision = fence.revision.max(revision);
        }
        fence => {
            *fence = Some(super::IdentityFence {
                worker_instance_id: instance.to_owned(),
                revision,
            });
        }
    }
}

/// The identity revision a snapshot carries, with the worker instance that
/// counted it; absent for a worker that predates revisions.
fn snapshot_revision(snapshot: &InspectSnapshot) -> Option<super::IdentityFence> {
    Some(super::IdentityFence {
        worker_instance_id: snapshot.worker_instance_id.as_ref()?.to_string(),
        revision: snapshot.active_identity_revision?,
    })
}

/// Whether a claim this daemon recorded in memory outranks what the worker
/// journaled: the snapshot is at or below the revision the claim was recorded
/// over, on the same worker instance, or its change is the operation the claim
/// was recorded after without knowing its revision. A claim released from
/// memory keeps that floor in its tombstone.
fn memory_claim_holds(
    entry: &SessionEntry,
    snapshot: &InspectSnapshot,
    projection: &WorkerIdentityProjection,
) -> bool {
    let (over, shadow) = match entry.active_agent.as_ref() {
        Some(active) if !active.observed => match &active.origin {
            ClaimOrigin::Memory { over, shadow, .. } => (over.as_ref(), shadow.as_slice()),
            ClaimOrigin::Journaled { .. } => (None, &[][..]),
        },
        Some(_) => (None, &[][..]),
        None => match entry.last_agent_report.as_ref().map(|last| &last.origin) {
            Some(ClaimOrigin::Memory { over, shadow, .. }) => (over.as_ref(), shadow.as_slice()),
            _ => (None, &[][..]),
        },
    };
    let below = over
        .zip(snapshot_revision(snapshot))
        .is_some_and(|(over, revision)| {
            revision.worker_instance_id == over.worker_instance_id
                && revision.revision <= over.revision
        });
    let shadowed = shadow.iter().any(|shadow| {
        if shadow.released {
            projection.release.as_ref().is_some_and(|release| {
                release.provider == shadow.key.provider
                    && release.process.pid == shadow.key.pid
                    && release.process.start_identity == shadow.key.start_identity
                    && release.sequence == shadow.key.sequence
            })
        } else {
            projection
                .active
                .as_ref()
                .and_then(|active| active.origin.key())
                == Some(&shadow.key)
        }
    });
    below || shadowed
}

/// Whether the release a snapshot carries is one this daemon forwarded for a
/// claim it never projected: the entry holds no claim and the release waits
/// for its commit, so its public order must be recorded although the release
/// names no claim the record holds.
fn release_ends_unprojected_claim(
    entry: &SessionEntry,
    projection: &WorkerIdentityProjection,
    previous: Option<&ActiveAgentReport>,
) -> bool {
    let Some(release) = &projection.release else {
        return false;
    };
    previous.is_none() && waiting_release(entry, release).is_some()
}

/// Whether `pending` is the forwarded release the snapshot carries.
fn is_release_of(pending: &PendingRelease, release: &ReleasedIdentityClaim) -> bool {
    pending.provider == release.provider
        && pending.pid == release.process.pid
        && pending.start_identity == release.process.start_identity
        && pending.sequence == release.sequence
}

/// The forwarded release `release` carries, whether it holds the release slot
/// or lost it to a later operation.
fn waiting_release<'a>(
    entry: &'a SessionEntry,
    release: &ReleasedIdentityClaim,
) -> Option<&'a PendingRelease> {
    entry
        .pending_release
        .as_deref()
        .into_iter()
        .chain(
            entry
                .displaced_pending
                .iter()
                .filter_map(|operation| match operation {
                    crate::session::claim::Unacknowledged::Release(pending) => Some(&**pending),
                    crate::session::claim::Unacknowledged::Report(_) => None,
                }),
        )
        .filter(|pending| is_release_of(pending, release))
        .max_by_key(|pending| pending.admitted)
}

/// Makes the worker's journal the source of the entry's report: the claim the
/// worker holds replaces the daemon's record of it, and a release clears the
/// activity the released report supplied.
///
/// A projection that carries the claim the entry already has changes nothing,
/// so a periodic sync does not renew a claim.
#[expect(
    clippy::too_many_lines,
    reason = "claim adoption and release adoption share one view of the entry and its pendings"
)]
fn adopt_projected_claim(
    entry: &mut SessionEntry,
    projection: &WorkerIdentityProjection,
    snapshot: &InspectSnapshot,
    turns: &TurnEvents,
) {
    let previous = entry.active_agent.take();
    if let Some(active) = &projection.active {
        let mut adopted = ActiveAgentReport {
            activity_reported: previous.as_ref().is_some_and(|previous| {
                previous.activity_reported && same_claim(&previous.origin, &active.origin)
            }),
            ..active.clone()
        };
        let waiting = entry
            .pending_activity
            .as_deref()
            .into_iter()
            .chain(
                entry
                    .displaced_pending
                    .iter()
                    .filter_map(|operation| match operation {
                        crate::session::claim::Unacknowledged::Report(pending) => Some(&**pending),
                        crate::session::claim::Unacknowledged::Release(_) => None,
                    }),
            )
            .filter(|pending| match &active.origin {
                ClaimOrigin::Journaled { key, .. } => pending.key == *key,
                ClaimOrigin::Memory { .. } => false,
            })
            .max_by_key(|pending| pending.admitted);
        if let ClaimOrigin::Journaled { key, public, .. } = &mut adopted.origin {
            // The public order of the newest report for this claim: the one
            // that waits for its commit, else the one the entry already holds.
            if let Some(pending) = waiting {
                *public = Some(pending.public.clone());
            } else if let Some(ClaimOrigin::Journaled {
                key: held,
                public: held_public,
                ..
            }) = previous.as_ref().map(|previous| &previous.origin)
            {
                if held == key {
                    public.clone_from(held_public);
                }
            }
        }
        // A revision-less (offline journal snapshot) worker cannot be
        // forwarded to, so a public report of the process it journaled stays
        // the active claim.
        let unrevised = snapshot.active_identity_revision.is_none();
        let replaces = previous
            .as_ref()
            .is_none_or(|previous| adopted.replaces(previous));
        if let Some(mut held) = previous.filter(|previous| {
            previous.origin == adopted.origin
                || (unrevised
                    && !previous.observed
                    && matches!(previous.origin, ClaimOrigin::Memory { .. })
                    && previous.agent == adopted.agent
                    && previous.pid == adopted.pid
                    && previous
                        .start_identity
                        .zip(adopted.start_identity)
                        .is_none_or(|(held, current)| held == current))
        }) {
            // The label is re-resolved on every snapshot; the report keeps its
            // time and order.
            held.agent.clone_from(&adopted.agent);
            if let Some(last) = entry
                .last_agent_report
                .as_mut()
                .filter(|last| last.origin.key() == held.origin.key())
            {
                last.agent.clone_from(&adopted.agent);
            }
            entry.active_agent = Some(held);
        } else {
            if replaces {
                entry.agent_left(turns);
            }
            entry.active_agent = Some(adopted.clone());
            entry.last_agent_report = Some(adopted);
        }
    } else if projection.release.is_some()
        && !projection.release_names_held
        && !release_ends_unprojected_claim(entry, projection, previous.as_ref())
    {
        // A release of another process ends nothing the entry holds.
        entry.active_agent = previous;
    } else {
        if previous.is_some() {
            entry.agent_left(turns);
        }
        if previous
            .as_ref()
            .is_some_and(|previous| previous.activity_reported)
        {
            clear_activity(&mut entry.info);
            entry.info.state_source = StateSource::Process;
        }
        let pending = projection.release.as_ref().and_then(|release| {
            let found = waiting_release(entry, release).cloned();
            entry
                .pending_release
                .take_if(|pending| is_release_of(pending, release));
            entry.displaced_pending.retain(|operation| match operation {
                crate::session::claim::Unacknowledged::Release(pending) => {
                    !is_release_of(pending, release)
                }
                crate::session::claim::Unacknowledged::Report(_) => true,
            });
            found
        });
        entry.last_agent_report = projection.release.as_ref().map(|release| {
            let mut tombstone = release_tombstone(snapshot, release);
            // The caller's public order outranks the worker's: a report it
            // made before the release stays released.
            if let Some(pending) = pending {
                tombstone.source = pending.public.source;
                tombstone.agent = pending.agent;
                tombstone.seq = pending.public.seq;
            }
            tombstone
        });
    }
}

fn apply_identity_projection(
    entry: &mut SessionEntry,
    candidate: &SessionRecord,
    projection: &WorkerIdentityProjection,
    snapshot: &InspectSnapshot,
    turns: &TurnEvents,
) -> ProjectedIdentity {
    let held = projection.privately_reported && memory_claim_holds(entry, snapshot, projection);
    let provenance = candidate
        .recovery
        .as_ref()
        .map(|binding| binding.native_reference_provenance);
    let provenance_changed =
        provenance.is_some_and(|provenance| provenance != entry.snapshot.reference_provenance);
    let native_changed = provenance_changed
        || entry.info.native_session_id != candidate.info.native_session_id
        || entry.info.native_session_path != candidate.info.native_session_path;
    let active_changed = projection.privately_reported
        && !held
        && (super::active_agent_origin(entry) != candidate.active_agent_origin
            || entry.info.active_agent != candidate.info.active_agent
            || entry.info.active_agent_base != candidate.info.active_agent_base
            || entry.info.active_agent_pid != candidate.info.active_agent_pid
            || entry.info.active_agent_session_id != candidate.info.active_agent_session_id
            || entry.info.active_agent_session_path != candidate.info.active_agent_session_path);
    if projection.privately_reported && !held {
        adopt_projected_claim(entry, projection, snapshot, turns);
    }
    if !native_changed && !active_changed {
        return ProjectedIdentity {
            any: false,
            active: false,
        };
    }
    entry
        .info
        .native_session_id
        .clone_from(&candidate.info.native_session_id);
    entry
        .info
        .native_session_path
        .clone_from(&candidate.info.native_session_path);
    if let Some(provenance) = provenance {
        entry.snapshot.reference_provenance = provenance;
    }
    if active_changed {
        entry
            .info
            .active_agent
            .clone_from(&candidate.info.active_agent);
        entry
            .info
            .active_agent_base
            .clone_from(&candidate.info.active_agent_base);
        entry.info.active_agent_pid = candidate.info.active_agent_pid;
        entry
            .info
            .active_agent_session_id
            .clone_from(&candidate.info.active_agent_session_id);
        entry
            .info
            .active_agent_session_path
            .clone_from(&candidate.info.active_agent_session_path);
    }
    ProjectedIdentity {
        any: true,
        active: active_changed,
    }
}

/// How a session record relates to the worker runtime a snapshot came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WorkerMetadataCurrency {
    /// The record names the snapshot's worker and runtime as live.
    Current,
    /// The record names the snapshot's worker and runtime but has not caught
    /// up with its live state; applying the snapshot later can succeed.
    NotYet,
    /// The record no longer names the snapshot's worker and runtime as a
    /// running session, so no later attempt can apply the snapshot.
    Superseded(&'static str),
}

impl WorkerMetadataCurrency {
    fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::Superseded(reason), _) | (_, Self::Superseded(reason)) => {
                Self::Superseded(reason)
            }
            (Self::NotYet, _) | (_, Self::NotYet) => Self::NotYet,
            (Self::Current, Self::Current) => Self::Current,
        }
    }
}

fn runtime_currency(
    state: RuntimeState,
    worker_id: Option<&str>,
    worker_instance_id: Option<&str>,
    expected_worker_id: &str,
    expected_worker_instance_id: Option<&str>,
) -> WorkerMetadataCurrency {
    if worker_id != Some(expected_worker_id) || worker_instance_id != expected_worker_instance_id {
        return WorkerMetadataCurrency::Superseded("worker_replaced");
    }
    match state {
        RuntimeState::Live => WorkerMetadataCurrency::Current,
        RuntimeState::Starting | RuntimeState::Reconnecting | RuntimeState::Unknown => {
            WorkerMetadataCurrency::NotYet
        }
        RuntimeState::Terminal
        | RuntimeState::Lost
        | RuntimeState::Conflict
        | RuntimeState::Incompatible => WorkerMetadataCurrency::Superseded("runtime_ended"),
    }
}

pub(super) fn worker_metadata_record_currency(
    record: &SessionRecord,
    worker_id: &str,
    worker_instance_id: Option<&str>,
) -> WorkerMetadataCurrency {
    let Some(runtime) = record.info.runtime.as_ref() else {
        return WorkerMetadataCurrency::Superseded("runtime_missing");
    };
    if record.desired_state != DesiredState::Running {
        return WorkerMetadataCurrency::Superseded("stop_requested");
    }
    let state = match record.info.state {
        SessionState::Running => WorkerMetadataCurrency::Current,
        SessionState::Starting => WorkerMetadataCurrency::NotYet,
        SessionState::Stopped | SessionState::Done | SessionState::Failed => {
            WorkerMetadataCurrency::Superseded("session_ended")
        }
    };
    let transaction = if record.transaction.is_some() {
        WorkerMetadataCurrency::NotYet
    } else {
        WorkerMetadataCurrency::Current
    };
    state
        .combine(transaction)
        .combine(runtime_currency(
            runtime.state,
            runtime.worker_id.as_deref(),
            runtime.worker_instance_id.as_deref(),
            worker_id,
            worker_instance_id,
        ))
        .combine(runtime_currency(
            record.runtime.state,
            record.runtime.worker_id.as_deref(),
            record.runtime.worker_instance_id.as_deref(),
            worker_id,
            worker_instance_id,
        ))
}

/// The outcome that ends an apply on a record that is not current, or `None`
/// when the apply proceeds. A superseded snapshot is dropped for good and says
/// why.
fn metadata_currency_outcome(
    id: &SessionId,
    currency: WorkerMetadataCurrency,
) -> Option<WorkerMetadataApplyOutcome> {
    match currency {
        WorkerMetadataCurrency::Current => None,
        WorkerMetadataCurrency::NotYet => {
            tracing::debug!(session_id = %id.0, "worker metadata waits for the record to be current");
            Some(WorkerMetadataApplyOutcome::Retryable(
                super::WorkerMetadataRetryCause::NotCurrent,
            ))
        }
        WorkerMetadataCurrency::Superseded(reason) => {
            tracing::warn!(session_id = %id.0, reason, "worker metadata discarded: the record no longer names this worker as running");
            Some(WorkerMetadataApplyOutcome::Discarded)
        }
    }
}

fn metadata_write_failure_outcome(error: &ProtocolError) -> WorkerMetadataApplyOutcome {
    match error.code.as_str() {
        "session_runtime_commit_stale" => {
            WorkerMetadataApplyOutcome::Retryable(super::WorkerMetadataRetryCause::NotCurrent)
        }
        _ => WorkerMetadataApplyOutcome::Retryable(super::WorkerMetadataRetryCause::Commit),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IdentityValidationFailure {
    Retryable(&'static str),
    Permanent(&'static str),
}

impl IdentityValidationFailure {
    pub(super) fn reason_and_retryability(self) -> (&'static str, bool) {
        match self {
            Self::Retryable(reason) => (reason, true),
            Self::Permanent(reason) => (reason, false),
        }
    }

    fn is_missing_root(self) -> bool {
        self == Self::Permanent("identity_process_root_missing")
    }
}

/// The processes a worker's identity claims must find in its PTY tree.
#[derive(Debug, Clone, Copy)]
pub(super) struct IdentityClaims {
    /// The PTY root the worker reports.
    pub(super) root: Option<pohunek_worker_protocol::ProcessIdentity>,
    /// The process of the immutable launch identity.
    pub(super) launch: Option<pohunek_worker_protocol::ProcessIdentity>,
    /// The process of the live active identity.
    pub(super) active: Option<pohunek_worker_protocol::ProcessIdentity>,
    /// The matcher the active identity is held to: its schema's, or the core
    /// matcher, the strictest one, when the schema is absent or unknown (such
    /// a snapshot is refused when its identities are applied).
    pub(super) active_matcher: AncestryMatcher,
}

impl IdentityClaims {
    /// The claims a worker reports in its inspection snapshot.
    pub(super) fn from_snapshot(snapshot: &InspectSnapshot) -> Self {
        Self {
            root: snapshot.child_process,
            launch: snapshot.launch_identity.as_ref().map(|claim| claim.process),
            active: snapshot.active_identity.as_ref().map(|claim| claim.process),
            active_matcher: reported_hook_schema(snapshot.hook_schema.as_deref())
                .ok()
                .flatten()
                .map_or(AncestryMatcher::CORE, |schema| schema.ancestry),
        }
    }

    /// Whether any claim beyond the root needs validating.
    pub(super) fn has_claims(&self) -> bool {
        self.launch.is_some() || self.active.is_some()
    }
}

fn validate_worker_identity_processes(
    inspector: &dyn ProcessInspector,
    snapshot: &InspectSnapshot,
) -> Result<(), IdentityValidationFailure> {
    validate_identity_claims(inspector, &IdentityClaims::from_snapshot(snapshot))
}

/// Validates `claims` against the live process tree below the claimed root.
///
/// Startup adoption and the upgrade preflight both decide through this
/// function, so a claim is judged the same wherever its evidence came from.
pub(super) fn validate_identity_claims(
    inspector: &dyn ProcessInspector,
    claims: &IdentityClaims,
) -> Result<(), IdentityValidationFailure> {
    let root = claims
        .root
        .ok_or(IdentityValidationFailure::Permanent("worker_child_missing"))?;
    let expected_root = crate::procwatch::ProcessIdentity {
        pid: root.pid,
        start_identity: crate::procwatch::StartIdentity::new(root.start_identity),
    };
    if !inspector.is_running(expected_root).map_err(|_error| {
        IdentityValidationFailure::Retryable("identity_process_inspection_failed")
    })? {
        return Err(IdentityValidationFailure::Permanent(
            "identity_process_root_missing",
        ));
    }
    let current_root = inspector
        .process(root.pid)
        .map_err(|_error| {
            IdentityValidationFailure::Retryable("identity_process_inspection_failed")
        })?
        .ok_or(IdentityValidationFailure::Permanent(
            "identity_process_root_missing",
        ))?;
    let descendants = inspector.descendants(root.pid).map_err(|_error| {
        IdentityValidationFailure::Retryable("identity_process_inspection_failed")
    })?;
    claim_process_facts(claims, &current_root, &descendants)
        .map_err(IdentityValidationFailure::Permanent)
}

#[cfg(test)]
fn validate_worker_identity_process_facts(
    snapshot: &InspectSnapshot,
    current_root: &crate::procwatch::ProcessFact,
    descendants: &[crate::procwatch::ProcessFact],
) -> Result<(), &'static str> {
    claim_process_facts(
        &IdentityClaims::from_snapshot(snapshot),
        current_root,
        descendants,
    )
}

fn claim_process_facts(
    claims: &IdentityClaims,
    current_root: &crate::procwatch::ProcessFact,
    descendants: &[crate::procwatch::ProcessFact],
) -> Result<(), &'static str> {
    let root = claims.root.ok_or("worker_child_missing")?;
    if current_root.pid != root.pid || current_root.start_identity.get() != root.start_identity {
        return Err("identity_process_root_reused");
    }
    let relation = |process: &pohunek_worker_protocol::ProcessIdentity| {
        PtyRelation::from_in_tree(
            (process.pid == root.pid && process.start_identity == root.start_identity)
                || descendants.iter().any(|fact| {
                    fact.pid == process.pid && fact.start_identity.get() == process.start_identity
                }),
        )
    };
    // The launch identity is core-owned and always held to the core matcher.
    if claims
        .launch
        .as_ref()
        .is_some_and(|process| !AncestryMatcher::CORE.admits(relation(process)))
    {
        return Err("launch_identity_process_invalid");
    }
    if claims
        .active
        .as_ref()
        .is_some_and(|process| !claims.active_matcher.admits(relation(process)))
    {
        return Err("active_identity_process_invalid");
    }
    // A release is validated against the live PTY tree before the worker
    // commits it. It is durable history after that point: the released process
    // may legitimately be gone before the daemon observes or reloads it.
    Ok(())
}

fn active_report_from_record(record: &SessionRecord) -> Option<ActiveAgentReport> {
    let info = &record.info;
    let agent = info.active_agent.clone()?;
    // A record before schema 10 keeps no origin. procwatch records an observed
    // agent under its own runtime id, while a reported agent carries its
    // profile's name, so such an agent named like its runtime is treated as
    // observed.
    let observed = match record.active_agent_origin {
        Some(ActiveAgentOrigin::Observed) => true,
        Some(ActiveAgentOrigin::Reported) => false,
        None => {
            let base = info.active_agent_base.as_ref().unwrap_or(&info.agent_base);
            agent == super::agent_kind_label(base)
        }
    };
    Some(ActiveAgentReport {
        source: "persisted".to_owned(),
        agent,
        seq: None,
        pid: info.active_agent_pid,
        start_identity: None,
        reported_at: crate::time::now(),
        activity_reported: false,
        observed,
        origin: ClaimOrigin::memory(),
    })
}

fn clear_active_identity(record: &mut SessionRecord) {
    record.active_agent_origin = None;
    let info = &mut record.info;
    info.active_agent = None;
    info.active_agent_base = None;
    info.active_agent_pid = None;
    info.active_agent_session_id = None;
    info.active_agent_session_path = None;
}

fn release_tombstone(
    snapshot: &InspectSnapshot,
    release: &ReleasedIdentityClaim,
) -> ActiveAgentReport {
    ActiveAgentReport {
        source: format!("worker:{}", snapshot.worker_id),
        agent: release.provider.clone(),
        seq: None,
        pid: Some(release.process.pid),
        start_identity: Some(release.process.start_identity),
        reported_at: crate::time::now(),
        activity_reported: false,
        observed: false,
        origin: ClaimOrigin::memory(),
    }
}

fn apply_worker_identities(
    record: &mut SessionRecord,
    snapshot: &pohunek_worker_protocol::InspectSnapshot,
) -> Result<WorkerIdentityProjection, &'static str> {
    apply_worker_identities_with(
        record,
        snapshot,
        reported_hook_schema(snapshot.hook_schema.as_deref()),
    )
}

/// Projects the identities of `snapshot` under `schema`, the outcome of
/// resolving the snapshot's hook schema id.
///
/// An unresolvable schema is an error only when the snapshot reports an
/// active identity or a release that needs one.
fn apply_worker_identities_with(
    record: &mut SessionRecord,
    snapshot: &pohunek_worker_protocol::InspectSnapshot,
    schema: Result<Option<&'static pohunek_worker_protocol::HookSchema>, &'static str>,
) -> Result<WorkerIdentityProjection, &'static str> {
    if snapshot.active_identity.is_some() && snapshot.active_identity_release.is_some() {
        return Err("active_identity_state_ambiguous");
    }
    let instance = snapshot
        .worker_instance_id
        .as_ref()
        .map(ToString::to_string);
    let journaled = snapshot.native_reference.as_ref();
    let journaled_reference_accepted = journaled_reference_matches_ordering(record, snapshot);
    apply_worker_launch_identity(
        record,
        snapshot.launch_identity.as_ref(),
        instance.as_deref(),
        journaled_reference_accepted,
    )?;

    let Some(identity) = &snapshot.active_identity else {
        let Some(release) = snapshot.active_identity_release.clone() else {
            return Ok(WorkerIdentityProjection::unreported());
        };
        let schema = schema?;
        let launch_runtime = super::agent_kind_label(&record.info.agent_base);
        if !schema.is_some_and(|schema| {
            schema.allows(pohunek_worker_protocol::HookAction::IdentityRelease)
                && schema.admits_identity_provider(&release.provider, Some(launch_runtime))
        }) {
            return Err("active_identity_release_provider_invalid");
        }
        // A forwarded claim shows its profile label as the active agent; the
        // release names the provider, which the active base keeps.
        let release_matches = (record.info.active_agent.as_deref() == Some(&release.provider)
            || record.info.active_agent_base == Some(RuntimeRef::from_wire(&release.provider)))
            && record.info.active_agent_pid == Some(release.process.pid);
        if release_matches {
            clear_active_identity(record);
        }
        return Ok(WorkerIdentityProjection {
            active: None,
            release: Some(release),
            release_names_held: release_matches,
            privately_reported: true,
        });
    };
    let agent_base = RuntimeRef::from_wire(&identity.provider);
    let forwarded = identity.origin == Some(pohunek_worker_protocol::ClaimOrigin::Forwarded);
    if forwarded && (identity.reference_kind.is_some() || identity.native_reference.is_some()) {
        return Err("active_identity_forwarded_reference_invalid");
    }
    let reference = verify_active_identity_reference(record, schema, identity)?;
    let (active_id, active_path) = match reference {
        Some((kind, native)) => {
            if journaled.is_none() {
                apply_active_native_reference(record, snapshot, identity, kind, &native);
            }
            match kind {
                SessionRefKind::Id => (Some(native), None),
                SessionRefKind::Path => (None, Some(native)),
            }
        }
        None if forwarded => forwarded_session_annotation(identity),
        None => (None, None),
    };
    record.active_agent_origin = Some(ActiveAgentOrigin::Reported);
    record.info.active_agent = Some(identity.provider.clone());
    record.info.active_agent_base = Some(agent_base);
    record.info.active_agent_pid = Some(identity.process.pid);
    record.info.active_agent_session_id = active_id;
    record.info.active_agent_session_path = active_path;
    Ok(WorkerIdentityProjection {
        active: Some(ActiveAgentReport {
            source: format!("worker:{}", snapshot.worker_id),
            agent: identity.provider.clone(),
            seq: None,
            pid: Some(identity.process.pid),
            start_identity: Some(identity.process.start_identity),
            reported_at: crate::time::now(),
            activity_reported: false,
            observed: false,
            origin: ClaimOrigin::Journaled {
                key: ClaimKey {
                    provider: identity.provider.clone(),
                    pid: identity.process.pid,
                    start_identity: identity.process.start_identity,
                    sequence: identity.sequence,
                },
                revision: snapshot_revision(snapshot),
                public: None,
            },
        }),
        release: None,
        release_names_held: false,
        privately_reported: true,
    })
}

/// The session annotation of a forwarded claim, as the active agent's session
/// id or path. It is a public annotation: it never becomes a native reference.
/// An annotation the daemon would refuse on the public socket is dropped.
fn forwarded_session_annotation(
    identity: &pohunek_worker_protocol::ActiveIdentityClaim,
) -> (Option<String>, Option<String>) {
    use pohunek_worker_protocol::ReportedSessionKind;

    let Some(session) = identity.reported_session.as_ref() else {
        return (None, None);
    };
    match session.kind {
        ReportedSessionKind::Id => (
            validate_native_reference(SessionRefKind::Id, &session.value),
            session
                .transcript_path
                .as_deref()
                .and_then(|path| validate_native_reference(SessionRefKind::Path, path)),
        ),
        ReportedSessionKind::Path => (
            None,
            validate_native_reference(SessionRefKind::Path, &session.value),
        ),
    }
}

/// Validates the reference part of a worker's active identity claim exactly as
/// the live identity import does: the claim must still be leased, the hook
/// schema must admit the provider for the launch runtime, and the claim's
/// frozen reference kind must carry a value.
///
/// Returns the validated reference, or `None` when the claim reports no
/// reference at all (a provider-activity report).
fn verify_active_identity_reference(
    record: &SessionRecord,
    schema: Result<Option<&'static pohunek_worker_protocol::HookSchema>, &'static str>,
    identity: &pohunek_worker_protocol::ActiveIdentityClaim,
) -> Result<Option<(SessionRefKind, String)>, &'static str> {
    if !identity_claim_expiry_is_valid(&identity.expires_at) {
        return Err("active_identity_expired_or_overlong");
    }
    let schema = schema?
        .filter(|schema| schema.allows(pohunek_worker_protocol::HookAction::IdentityReport))
        .filter(|schema| {
            schema.admits_identity_provider(
                &identity.provider,
                Some(super::agent_kind_label(&record.info.agent_base)),
            )
        })
        .ok_or("active_identity_provider_invalid")?;
    match (
        identity.reference_kind.as_deref(),
        identity.native_reference.as_deref(),
    ) {
        (Some(kind), Some(reference)) => {
            let kind = Some(kind)
                .filter(|kind| schema.admits_reference_kind(kind))
                .and_then(parse_reference_kind)
                .ok_or("active_identity_reference_kind_invalid")?;
            let native = validate_native_reference(kind, reference)
                .ok_or("active_identity_reference_invalid")?;
            Ok(Some((kind, native)))
        }
        (None, None) => Ok(None),
        _ => Err("active_identity_reference_incomplete"),
    }
}

fn journaled_reference_matches_ordering(
    record: &SessionRecord,
    snapshot: &pohunek_worker_protocol::InspectSnapshot,
) -> bool {
    let Some(reference) = snapshot.native_reference.as_ref() else {
        return false;
    };
    let instance = snapshot
        .worker_instance_id
        .as_ref()
        .map(ToString::to_string);
    record.runtime.worker_instance_id.as_deref() == instance.as_deref()
        && snapshot
            .launch_identity
            .as_ref()
            .is_some_and(|launch| launch.process == reference.process)
        && reference.provider == super::agent_kind_label(&record.info.agent_base)
        && record.recovery.as_ref().is_some_and(|binding| {
            binding.reference_kind() == parse_reference_kind(&reference.reference_kind)
        })
        && record
            .native_identity_ordering
            .as_ref()
            .is_some_and(|ordering| {
                Some(ordering.worker_instance_id.as_str()) == instance.as_deref()
                    && ordering.worker_sequence == Some(reference.sequence)
                    && ordering.pid == reference.process.pid
                    && ordering.pid_start_identity == reference.process.start_identity
                    && match reference.reference_kind.as_str() {
                        "id" => record.info.native_session_id.as_deref(),
                        "path" => record.info.native_session_path.as_deref(),
                        _ => None,
                    } == Some(reference.native_reference.as_str())
            })
}

fn apply_worker_launch_identity(
    record: &mut SessionRecord,
    identity: Option<&pohunek_worker_protocol::ReportedLaunchIdentity>,
    worker_instance_id: Option<&str>,
    journaled_reference: bool,
) -> Result<(), &'static str> {
    let Some(identity) = identity else {
        return Ok(());
    };
    let replaced = apply_launch_identity(
        record,
        &identity.provider,
        &identity.reference_kind,
        &identity.native_reference,
        &identity.process,
        worker_instance_id,
        journaled_reference,
    )?;
    // A claim has no sequence of its own: a reference it replaces is keyed to
    // its generation with no report mark, which every real report outranks.
    let keyed_here = record
        .native_identity_ordering
        .as_ref()
        .is_some_and(|ordering| Some(ordering.worker_instance_id.as_str()) == worker_instance_id);
    let assigned = record.recovery.as_ref().is_some_and(is_assigned_runtime);
    if let (true, true, false, Some(instance)) =
        (replaced, assigned, keyed_here, worker_instance_id)
    {
        record.native_identity_ordering = Some(crate::store::NativeIdentityOrdering::unsequenced(
            instance,
            identity.process.pid,
            identity.process.start_identity,
        ));
    }
    Ok(())
}

/// Whether the recovery binding's runtime assigns its reference at launch.
fn is_assigned_runtime(binding: &ResumeBinding) -> bool {
    binding
        .native_launch
        .as_ref()
        .is_some_and(|launch| launch.assigned().is_some())
}

/// Binds the launch identity a worker accepted to the record's recovery, or
/// names the contradiction.
pub(super) fn apply_launch_identity(
    record: &mut SessionRecord,
    provider: &str,
    reference_kind: &str,
    native_reference: &str,
    process: &pohunek_worker_protocol::ProcessIdentity,
    worker_instance_id: Option<&str>,
    journaled_reference: bool,
) -> Result<bool, &'static str> {
    let expected_provider = super::agent_kind_label(&record.info.agent_base);
    if provider != expected_provider {
        return Err("launch_identity_provider_mismatch");
    }
    let kind =
        parse_reference_kind(reference_kind).ok_or("launch_identity_reference_kind_invalid")?;
    let binding = record
        .recovery
        .as_mut()
        .ok_or("launch_identity_recovery_missing")?;
    // A binding whose launch spec the migration could not restore has no kind
    // to compare; only a reference stored under the other kind contradicts the
    // report.
    let contradicts = match binding.reference_kind() {
        Some(bound) => bound != kind,
        None => stored_under_other_kind(
            record.info.native_session_id.as_deref(),
            record.info.native_session_path.as_deref(),
            binding,
            kind,
        ),
    };
    if contradicts {
        return Err("launch_identity_reference_kind_mismatch");
    }
    let native = validate_native_reference(kind, native_reference)
        .ok_or("launch_identity_reference_invalid")?;
    let existing = match kind {
        SessionRefKind::Id => record.info.native_session_id.as_deref(),
        SessionRefKind::Path => record.info.native_session_path.as_deref(),
    };
    let differs = existing.is_some_and(|existing| existing != native);
    // A current journaled report of the verified launch process supersedes
    // the immutable first launch claim, including after an in-agent switch.
    if journaled_reference {
        return Ok(false);
    }
    // A report from the verified launch process in this generation has
    // already superseded its first claim. An assigned runtime keeps its
    // existing generation-ordering behavior.
    if binding.native_reference_provenance != NativeReferenceProvenance::Assigned && differs {
        if record
            .native_identity_ordering
            .as_ref()
            .is_some_and(|ordering| {
                Some(ordering.worker_instance_id.as_str()) == worker_instance_id
                    && (is_assigned_runtime(binding)
                        || (ordering.pid == process.pid
                            && ordering.pid_start_identity == process.start_identity))
            })
        {
            return Ok(false);
        }
        if !is_assigned_runtime(binding) {
            return Err("launch_identity_reference_mismatch");
        }
    }
    binding.native_reference_provenance = NativeReferenceProvenance::Reported;
    match kind {
        SessionRefKind::Id => {
            record.info.native_session_id = Some(native.clone());
            record.info.native_session_path = None;
            binding.native_session_id = Some(native);
            binding.native_session_path = None;
        }
        SessionRefKind::Path => {
            record.info.native_session_path = Some(native.clone());
            record.info.native_session_id = None;
            binding.native_session_path = Some(native);
            binding.native_session_id = None;
        }
    }
    Ok(true)
}

/// Imports the native reference the worker journaled for its launch process
/// into `record`.
///
/// The reference is trusted by its generation binding, never by the liveness
/// of any process: the snapshot must belong to the record's own worker
/// instance and the reference must name the launch process the worker
/// verified. Anything unprovable leaves the stored reference alone. Every
/// path that applies a worker snapshot or commits terminal recovery metadata
/// calls it exactly once.
pub(super) fn import_native_reference(
    record: &mut SessionRecord,
    snapshot: &pohunek_worker_protocol::InspectSnapshot,
) {
    let Some(reference) = snapshot.native_reference.as_ref() else {
        return;
    };
    let recorded = record.runtime.worker_instance_id.as_deref();
    let same_generation = recorded.is_some()
        && snapshot
            .worker_instance_id
            .as_ref()
            .map(pohunek_worker_protocol::WorkerInstanceId::as_str)
            == recorded;
    let bound_to_launch = snapshot
        .launch_identity
        .as_ref()
        .is_some_and(|launch| launch.process == reference.process);
    if same_generation && bound_to_launch {
        let _ = apply_journaled_native_reference(record, snapshot, reference);
    }
}

/// Imports a terminal snapshot's native reference, keeping the launch
/// process's active claim when the durable field is absent.
///
/// The journaled reference is the ordered record and always wins when the
/// worker reports it. A worker that predates that field keeps a conversation
/// switch only as its leased active identity claim, so a switch committed
/// between the last metadata import and the terminal transition would be lost
/// on recovery. When the durable field is absent, the fallback imports the
/// verified active claim's reference with the same proofs the live identity
/// import applies — the snapshot's worker instance, the verified launch
/// process and the ordering of the generation — and never imports a claim the
/// live import would refuse. Every terminal or final import of a worker
/// snapshot calls it in place of [`import_native_reference`].
pub(super) fn import_terminal_native_reference(
    record: &mut SessionRecord,
    snapshot: &pohunek_worker_protocol::InspectSnapshot,
    schema: Result<Option<&'static pohunek_worker_protocol::HookSchema>, &'static str>,
) {
    import_native_reference(record, snapshot);
    if snapshot.native_reference.is_some() {
        // The worker journaled the ordered record the live metadata import
        // would have applied; the active claim never outranks it here.
        return;
    }
    let Some(identity) = snapshot.active_identity.as_ref() else {
        return;
    };
    match verify_active_identity_reference(record, schema, identity) {
        Ok(Some((kind, native))) => {
            apply_active_native_reference(record, snapshot, identity, kind, &native);
        }
        // A claim without a reference, or one the live import would refuse,
        // imports nothing.
        Ok(None) => {}
        Err(reason) => {
            tracing::warn!(
                session_id = %record.session_id,
                reason,
                "rejected terminal worker active identity claim; its native reference is not imported"
            );
        }
    }
}

/// Imports the native reference the worker journaled for its verified launch
/// process.
///
/// It is the ordered record of every report of the launch process and has no
/// lease, so a switch made while the daemon was absent is still read. Runtimes
/// that report their reference through a hook use the same proof.
fn apply_journaled_native_reference(
    record: &mut SessionRecord,
    snapshot: &pohunek_worker_protocol::InspectSnapshot,
    reference: &pohunek_worker_protocol::ReportedNativeReference,
) -> Result<(), &'static str> {
    let kind =
        parse_reference_kind(&reference.reference_kind).ok_or("native_reference_kind_invalid")?;
    let native = validate_native_reference(kind, &reference.native_reference)
        .ok_or("native_reference_invalid")?;
    adopt_worker_reference(
        record,
        snapshot,
        &reference.provider,
        &reference.process,
        reference.sequence,
        kind,
        &native,
    );
    Ok(())
}

/// Imports the reference the launch process reports as its active identity,
/// for a worker that journals no separate native reference.
///
/// The worker rejects every launch claim after its first, so a conversation
/// switch inside the agent (`/clear`, in-session resume) reaches such a daemon
/// only as the active identity, for as long as its lease lasts.
fn apply_active_native_reference(
    record: &mut SessionRecord,
    snapshot: &pohunek_worker_protocol::InspectSnapshot,
    identity: &pohunek_worker_protocol::ActiveIdentityClaim,
    kind: SessionRefKind,
    native: &str,
) {
    adopt_worker_reference(
        record,
        snapshot,
        &identity.provider,
        &identity.process,
        identity.sequence,
        kind,
        native,
    );
}

/// Supersedes the stored reference with one the launch process reported
/// through the worker.
///
/// It applies when the report names the launch runtime, is bound to the
/// verified launch process (never a nested agent), carries the frozen
/// reference kind and is newer than the last worker report accepted for the
/// runtime generation. The replacement carries its ordering key.
fn adopt_worker_reference(
    record: &mut SessionRecord,
    snapshot: &pohunek_worker_protocol::InspectSnapshot,
    provider: &str,
    process: &pohunek_worker_protocol::ProcessIdentity,
    sequence: u64,
    kind: SessionRefKind,
    native: &str,
) {
    let Some(binding) = record.recovery.as_mut() else {
        return;
    };
    let assigned = is_assigned_runtime(binding);
    let Some(worker_instance_id) = snapshot
        .worker_instance_id
        .as_ref()
        .map(ToString::to_string)
    else {
        return;
    };
    if record.runtime.worker_instance_id.as_deref() != Some(worker_instance_id.as_str()) {
        return;
    }
    // A hook launch in a new generation must first confirm the reference it
    // was asked to resume. Its later reports may then switch conversations.
    if !assigned
        && record
            .native_identity_ordering
            .as_ref()
            .is_none_or(|ordering| ordering.worker_instance_id != worker_instance_id)
        && match kind {
            SessionRefKind::Id => record.info.native_session_id.as_deref(),
            SessionRefKind::Path => record.info.native_session_path.as_deref(),
        }
        .is_some_and(|existing| {
            snapshot
                .launch_identity
                .as_ref()
                .is_none_or(|launch| launch.native_reference != existing)
        })
    {
        return;
    }
    if binding.reference_kind() != Some(kind)
        || provider != super::agent_kind_label(&record.info.agent_base)
        || (if assigned {
            snapshot
                .launch_identity
                .as_ref()
                .map_or(snapshot.child_process.as_ref(), |launch| {
                    Some(&launch.process)
                })
                != Some(process)
        } else {
            snapshot
                .launch_identity
                .as_ref()
                .map(|launch| &launch.process)
                != Some(process)
        })
    {
        return;
    }
    if !super::native_report_is_current(
        record.native_identity_ordering.as_ref(),
        &worker_instance_id,
        sequence,
        crate::store::ReportTransport::Worker,
    ) {
        return;
    }
    match kind {
        SessionRefKind::Id => {
            record.info.native_session_id = Some(native.to_owned());
            record.info.native_session_path = None;
            binding.native_session_id = Some(native.to_owned());
            binding.native_session_path = None;
        }
        SessionRefKind::Path => {
            record.info.native_session_path = Some(native.to_owned());
            record.info.native_session_id = None;
            binding.native_session_path = Some(native.to_owned());
            binding.native_session_id = None;
        }
    }
    binding.native_reference_provenance = NativeReferenceProvenance::Reported;
    record.native_identity_ordering = Some(crate::store::NativeIdentityOrdering::accepting(
        record.native_identity_ordering.as_ref(),
        &worker_instance_id,
        process.pid,
        process.start_identity,
        crate::store::ReportTransport::Worker,
        sequence,
    ));
}

/// Prefix of the conflict reasons that say a record disagrees with its stored
/// resume binding (see [`merge_persisted_recovery`]).
const RESUME_BINDING_CONFLICT_PREFIX: &str = "resume_binding_";

/// Whether `reason` is a conflict between a record and its stored resume
/// binding.
///
/// Only startup merges the binding into the record, so a background re-check
/// of the record cannot repeat that decision and must not re-adopt a runtime
/// the merge quarantined.
pub(super) fn is_resume_binding_conflict(reason: &str) -> bool {
    reason.starts_with(RESUME_BINDING_CONFLICT_PREFIX)
}

/// The worker a session's runtime names, when it names one.
fn info_worker_id(info: &protocol::SessionInfo) -> Option<&str> {
    info.runtime
        .as_ref()
        .and_then(|runtime| runtime.worker_id.as_deref())
}

/// Logs the one WARN of a session runtime classified `Conflict`, `Lost`,
/// `Reconnecting` or `Incompatible`.
///
/// `detail` is the operator-facing evidence behind `reason`, empty when the
/// reason says it all. Classifications into `Terminal` are not logged: the
/// runtime ended as its session did.
pub(super) fn warn_unavailable(
    session_id: &str,
    worker_id: Option<&str>,
    state: RuntimeState,
    reason: &str,
    detail: &str,
) {
    if !matches!(
        state,
        RuntimeState::Conflict
            | RuntimeState::Lost
            | RuntimeState::Reconnecting
            | RuntimeState::Incompatible
    ) {
        return;
    }
    tracing::warn!(
        name: "session.runtime.unavailable",
        session_id = %session_id,
        worker_id = %worker_id.unwrap_or("none"),
        runtime.state = %super::runtime_state_label(state),
        reason = %reason,
        detail = (!detail.is_empty()).then_some(detail),
        "session runtime is {{runtime.state}}: {{reason}}"
    );
}

/// Whether a reference is stored for the kind other than `kind`, on the
/// session (`info_id`, `info_path`) or on its recovery `binding`.
fn stored_under_other_kind(
    info_id: Option<&str>,
    info_path: Option<&str>,
    binding: &ResumeBinding,
    kind: SessionRefKind,
) -> bool {
    match kind {
        SessionRefKind::Id => info_path.is_some() || binding.native_session_path.is_some(),
        SessionRefKind::Path => info_id.is_some() || binding.native_session_id.is_some(),
    }
}

pub(super) fn parse_reference_kind(kind: &str) -> Option<SessionRefKind> {
    match kind {
        "id" => Some(SessionRefKind::Id),
        "path" => Some(SessionRefKind::Path),
        _ => None,
    }
}

fn validate_native_reference(kind: SessionRefKind, value: &str) -> Option<String> {
    let reference = match kind {
        SessionRefKind::Id => SessionRef::id(value),
        SessionRefKind::Path => SessionRef::path(value),
    }
    .ok()?;
    Some(reference.value().to_owned())
}

/// Why startup worker discovery could not see every runtime.
#[derive(Clone, Copy)]
struct DiscoveryFailures<'a> {
    /// The worker socket scan failed.
    sockets: Option<&'a str>,
    /// The native supervisor's job discovery failed.
    jobs: Option<&'a str>,
}

/// The sessions startup evidence names, whether by a record, a resume binding,
/// a store line no loader accepted, a worker runtime slot, a worker's claim,
/// or a supervisor job. A worker journal alone does not name an owner: the
/// journal collection judges the directories that only a journal names.
/// Ownership is unknown when worker or job discovery or the journal scan
/// failed, or when a rejected store line names no session.
fn session_owners(
    records: &[SessionRecord],
    resume_bindings: &HashMap<String, ResumeBinding>,
    rejected: &[crate::store::RejectedLine],
    discovered: &WorkerDiscovery,
    inventory: &[RuntimeInventoryEntry],
    failures: DiscoveryFailures<'_>,
    journals: &Result<HashMap<String, WorkerJournalScan>, String>,
) -> TmpdirOwners {
    if let Some(detail) = failures.sockets {
        return TmpdirOwners::unknown_after_failure(format!("worker discovery failed: {detail}"));
    }
    if let Some(detail) = failures.jobs {
        return TmpdirOwners::unknown_after_failure(format!(
            "worker job discovery failed: {detail}"
        ));
    }
    if let Err(detail) = journals {
        return TmpdirOwners::unknown_after_failure(format!(
            "the worker journal scan failed: {detail}"
        ));
    }
    if rejected.iter().any(|line| line.session_id.is_none()) {
        return TmpdirOwners::unknown(
            "the store holds a rejected line that names no session".to_owned(),
        );
    }
    let mut owners = HashSet::new();
    owners.extend(records.iter().map(|record| record.session_id.clone()));
    owners.extend(resume_bindings.keys().cloned());
    owners.extend(rejected.iter().filter_map(|line| line.session_id.clone()));
    owners.extend(discovered.workers.keys().cloned());
    owners.extend(discovered.unresponsive.keys().cloned());
    for entry in inventory {
        owners.insert(entry.runtime_slot.clone());
        owners.extend(entry.claimed_session_id.clone());
        // A supervisor job is inventoried under its service ID, which names
        // its session and generation.
        let job = pohunek_platform::supervisor::ServiceId::parse(&entry.runtime_slot)
            .and_then(|id| WorkerKey::from_service_id(&id));
        if let Ok(key) = job {
            owners.insert(key.session_id().to_owned());
        }
    }
    TmpdirOwners::Known(owners)
}

/// What startup reads from the store: the logical sessions, the resume
/// bindings, and the lines no loader accepted.
type DurableState = (
    Vec<SessionRecord>,
    Vec<ResumeBinding>,
    Vec<crate::store::RejectedLine>,
);

/// Reports resume bindings that have no logical record, and a pending legacy
/// migration manifest, which no release imports any more.
///
/// Such a store was written by the pre-service daemon and never migrated: its
/// sessions stay invisible. They stay on disk untouched.
fn warn_unimported_legacy_state(
    store: &crate::store::Store,
    records: &[SessionRecord],
    resume_bindings: &[ResumeBinding],
) {
    if records.is_empty() && !resume_bindings.is_empty() {
        tracing::warn!(
            name: "reconcile.legacy_bindings.not_imported",
            legacy_bindings = resume_bindings.len(),
            "resume bindings exist without logical records and are not imported; they were written by the pre-service daemon, and release v0.40.1 is the last one that migrates them"
        );
    }
    let pending_manifest = store.path().parent().map(|data_dir| {
        data_dir
            .join(pohunek_paths::MIGRATIONS_SUBDIR)
            .join(pohunek_paths::LEGACY_MANIFEST_NAME)
    });
    if pending_manifest.is_some_and(|path| path.exists()) {
        tracing::warn!(
            name: "reconcile.legacy_manifest.not_imported",
            "a pending legacy migration manifest exists and is not imported; release v0.40.1 is the last one that imports it"
        );
    }
}

async fn load_durable_state(
    store: Arc<crate::store::Store>,
) -> Result<DurableState, ProtocolError> {
    tokio::task::spawn_blocking(move || {
        Ok::<_, std::io::Error>((
            store.load_sessions()?,
            store.load_resume()?,
            store.load_rejected()?,
        ))
    })
    .await
    .map_err(|_join_error| {
        runtime_error(
            "session_reconcile_failed",
            "logical-session store load task panicked",
        )
    })?
    .map_err(|error| {
        runtime_error(
            "session_reconcile_failed",
            format!("failed to load logical sessions: {error}"),
        )
    })
}

enum TerminalJournalClassification {
    Exact(Box<JournalEvidence>),
    Conflict,
    Absent,
}

/// Why a journal file of a session is not usable as evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum JournalReject {
    /// The file or its directory cannot be read or parsed.
    Unreadable,
    /// The file declares a schema the daemon does not read.
    UnsupportedSchema(u32),
    /// The file disagrees with the path it was found under, or holds a
    /// malformed identity.
    Mismatched,
}

#[derive(Debug, Clone, Default)]
pub(super) struct WorkerJournalScan {
    pub(super) evidence: Vec<JournalEvidence>,
    pub(super) conflict: bool,
    /// The journal files behind `conflict`, by file name.
    pub(super) rejected: Vec<(String, JournalReject)>,
    /// The liveness facts of each rejected journal an older build wrote, by
    /// file name.
    pub(super) outdated: Vec<(String, OutdatedJournal)>,
}

impl WorkerJournalScan {
    /// Whether the scan holds any journal or rejection.
    fn has_content(&self) -> bool {
        self.conflict || !self.evidence.is_empty() || !self.rejected.is_empty()
    }

    /// Keeps only the journals naming `generation`; `None` keeps every one.
    ///
    /// Journals of other generations are history, never evidence about the
    /// record's current generation.
    pub(super) fn scoped_to(&self, generation: Option<&super::Generation>) -> Self {
        Self {
            evidence: self
                .evidence
                .iter()
                .filter(|journal| {
                    generation
                        .is_none_or(|generation| journal.generation == generation.generation())
                })
                .cloned()
                .collect(),
            conflict: self.conflict,
            rejected: self.rejected.clone(),
            outdated: self.outdated.clone(),
        }
    }

    /// Returns the journal naming `generation`, or `None` when the session has
    /// none.
    ///
    /// # Errors
    ///
    /// Returns why the journal cannot be decided: an unreadable or mismatched
    /// journal file of the session could be that generation's, and several
    /// journals naming it are ambiguous.
    fn journal_of_generation(&self, generation: &str) -> Result<Option<&JournalEvidence>, String> {
        if self.conflict {
            return Err("the session has an unreadable or mismatched worker journal".to_owned());
        }
        let mut journals = self
            .evidence
            .iter()
            .filter(|journal| journal.generation == generation);
        match (journals.next(), journals.next()) {
            (None, _) => Ok(None),
            (Some(journal), None) => Ok(Some(journal)),
            (Some(_), Some(_)) => Err(format!("several journals name generation {generation}")),
        }
    }
}

fn classify_terminal_journals(
    scan: &WorkerJournalScan,
    record: &SessionRecord,
) -> TerminalJournalClassification {
    if scan.conflict {
        return TerminalJournalClassification::Conflict;
    }
    let mut terminal = scan
        .evidence
        .iter()
        .filter(|journal| {
            journal.phase == JournalPhase::Terminal || journal.phase == JournalPhase::Faulted
        })
        .collect::<Vec<_>>();
    if terminal.is_empty() {
        return TerminalJournalClassification::Absent;
    }
    terminal.retain(|journal| {
        journal.phase == JournalPhase::Terminal
            && journal.session_id == record.session_id
            && record
                .runtime
                .worker_id
                .as_deref()
                .is_none_or(|expected| expected == journal.worker_id)
            && record
                .runtime
                .worker_instance_id
                .as_deref()
                .is_none_or(|expected| journal.worker_instance_id.as_deref() == Some(expected))
    });
    match terminal.as_slice() {
        [journal] => TerminalJournalClassification::Exact(Box::new((*journal).clone())),
        [] | [_, _, ..] => TerminalJournalClassification::Conflict,
    }
}

pub(super) fn scan_worker_journals(
    state_root: &Path,
) -> std::io::Result<HashMap<String, WorkerJournalScan>> {
    let mut journals = HashMap::<String, WorkerJournalScan>::new();
    let Some(root) = open_journal_root(state_root)? else {
        return Ok(journals);
    };
    for session_name in root.entry_names().map_err(std::io::Error::other)? {
        let Some(session_id) = session_name
            .to_str()
            .filter(|name| pohunek_paths::valid_worker_session_id(name).is_some())
            .map(ToOwned::to_owned)
        else {
            continue;
        };
        let scan = scan_session_directory(&root, state_root, &session_name, &session_id)?;
        if scan.has_content() {
            journals.insert(session_id, scan);
        }
    }
    Ok(journals)
}

/// Scans the journals of `session_id` alone, equal to the entry of
/// [`scan_worker_journals`] for that session (an empty scan when it has none).
pub(super) fn scan_session_journals(
    state_root: &Path,
    session_id: &str,
) -> std::io::Result<WorkerJournalScan> {
    let Some(root) = open_journal_root(state_root)? else {
        return Ok(WorkerJournalScan::default());
    };
    if pohunek_paths::valid_worker_session_id(session_id).is_none() {
        return Ok(WorkerJournalScan::default());
    }
    scan_session_directory(
        &root,
        state_root,
        std::ffi::OsStr::new(session_id),
        session_id,
    )
}

/// Opens the worker state root; `None` when it does not exist.
pub(super) fn open_journal_root(state_root: &Path) -> std::io::Result<Option<TrustedDir>> {
    let root_metadata = match std::fs::symlink_metadata(state_root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    validate_discovery_path(state_root, &root_metadata, true)?;
    TrustedDir::open_absolute(state_root, 0o700)
        .map(Some)
        .map_err(std::io::Error::other)
}

#[cfg(test)]
thread_local! {
    /// Session directories the current thread opened for scanning.
    static OPENED_SESSION_DIRECTORIES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Decodes every journal of the session directory `session_name`.
///
/// A directory that does not exist yields an empty scan. An unsafe or
/// unreadable one may hold any worker's journal, so it is a conflict rather
/// than an absence.
fn scan_session_directory(
    root: &TrustedDir,
    state_root: &Path,
    session_name: &std::ffi::OsStr,
    session_id: &str,
) -> std::io::Result<WorkerJournalScan> {
    #[cfg(test)]
    OPENED_SESSION_DIRECTORIES.with(|opened| opened.set(opened.get() + 1));
    let mut scan = WorkerJournalScan::default();
    let session_directory = match root.open_child(session_name, 0o700) {
        Ok(directory) => directory,
        Err(error) if error.io_kind() == Some(std::io::ErrorKind::NotFound) => return Ok(scan),
        Err(_unsafe) => {
            scan.conflict = true;
            scan.rejected
                .push((String::new(), JournalReject::Unreadable));
            return Ok(scan);
        }
    };
    for journal_name in session_directory
        .entry_names()
        .map_err(std::io::Error::other)?
    {
        let Some(journal_stem) = journal_name
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .filter(|stem| pohunek_paths::valid_worker_id(stem).is_some())
        else {
            continue;
        };
        let bytes = session_directory
            .read_file(&journal_name, 0o600, MAX_WORKER_JOURNAL_BYTES)
            .map_err(|_unreadable| JournalReject::Unreadable);
        let name = journal_name.to_string_lossy().into_owned();
        let evidence = bytes.as_ref().map_err(Clone::clone).and_then(|bytes| {
            let path = state_root.join(session_name).join(&journal_name);
            journal_evidence(bytes, &path, session_id, journal_stem)
        });
        match evidence {
            Ok(evidence) => scan.evidence.push(evidence),
            Err(reject) => {
                if let (JournalReject::UnsupportedSchema(_), Ok(bytes)) = (&reject, &bytes) {
                    if let Some(outdated) = OutdatedJournal::from_bytes(bytes) {
                        scan.outdated.push((name.clone(), outdated));
                    }
                }
                scan.conflict = true;
                scan.rejected.push((name, reject));
            }
        }
    }
    Ok(scan)
}

/// Scans every session's worker journals, for the startup reconciliation pass.
///
/// Returns why the scan failed instead of an empty map: a failed scan is no
/// proof that any worker never journaled.
async fn scan_all_worker_journals(
    state_root: Option<PathBuf>,
) -> Result<HashMap<String, WorkerJournalScan>, String> {
    let Some(state_root) = state_root else {
        return Ok(HashMap::new());
    };
    match tokio::task::spawn_blocking(move || scan_worker_journals(&state_root)).await {
        Ok(Ok(journals)) => Ok(journals),
        Ok(Err(error)) => {
            tracing::warn!(error = %error, "failed to scan durable worker journals");
            Err(format!("worker journals cannot be scanned: {error}"))
        }
        Err(error) => {
            tracing::warn!(error = %error, "durable worker journal scan task panicked");
            Err(format!("worker journal scan failed: {error}"))
        }
    }
}

/// Decodes one journal file found under `session_id` as `journal_stem`.
fn journal_evidence(
    bytes: &[u8],
    journal: &Path,
    session_id: &str,
    journal_stem: &str,
) -> Result<JournalEvidence, JournalReject> {
    if let Err(error) = require_supported_journal_schema(bytes, journal, session_id, journal_stem) {
        return Err(error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<UnsupportedJournalSchema>())
            .map_or(JournalReject::Unreadable, |unsupported| {
                JournalReject::UnsupportedSchema(unsupported.found)
            }));
    }
    let evidence = serde_json::from_slice::<JournalEvidence>(bytes)
        .map_err(|_malformed| JournalReject::Unreadable)?;
    if !journal_schema_supported(evidence.schema_version)
        || evidence.session_id != session_id
        || evidence.worker_id != journal_stem
        || pohunek_paths::valid_worker_generation(&evidence.generation).is_none()
        || !evidence.executable.is_absolute()
        || BootIdentity::parse(evidence.boot_identity.clone()).is_err()
    {
        return Err(JournalReject::Mismatched);
    }
    Ok(evidence)
}

fn discover_runtime_slots(runtime_root: &Path) -> std::io::Result<Vec<(String, PathBuf)>> {
    let mut slots = Vec::new();
    let root_metadata = match std::fs::symlink_metadata(runtime_root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(slots),
        Err(error) => return Err(error),
    };
    validate_discovery_path(runtime_root, &root_metadata, true)?;
    let entries = match std::fs::read_dir(runtime_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(slots),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if !file_type.is_dir() || file_type.is_symlink() {
            continue;
        }
        let metadata = entry.metadata()?;
        if validate_discovery_path(&entry.path(), &metadata, true).is_err() {
            continue;
        }
        let Some(slot) = entry.file_name().to_str().map(ToOwned::to_owned) else {
            continue;
        };
        let socket = entry.path().join(pohunek_paths::WORKER_SOCKET_NAME);
        let socket_type = match std::fs::symlink_metadata(&socket) {
            Ok(metadata) => metadata.file_type(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let socket_metadata = std::fs::symlink_metadata(&socket)?;
        if socket_type.is_socket()
            && !socket_type.is_symlink()
            && validate_discovery_path(&socket, &socket_metadata, false).is_ok()
        {
            slots.push((slot, socket));
        }
    }
    slots.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(slots)
}

fn validate_discovery_path(
    path: &Path,
    metadata: &std::fs::Metadata,
    directory: bool,
) -> std::io::Result<()> {
    let expected_type = if directory {
        metadata.file_type().is_dir()
    } else {
        metadata.file_type().is_socket()
    };
    let owner_private = metadata.uid() == effective_uid() && metadata.mode().trailing_zeros() >= 6;
    if expected_type && !metadata.file_type().is_symlink() && owner_private {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "durable worker discovery rejected unsafe path {}",
                path.display()
            ),
        ))
    }
}

fn effective_uid() -> u32 {
    #[expect(
        unsafe_code,
        reason = "filesystem discovery must compare ownership to the effective Unix uid"
    )]
    // SAFETY: `geteuid` has no preconditions and only reads process identity.
    unsafe {
        libc::geteuid()
    }
}

/// Whether a socket-operation failure proves that nothing listens on the
/// discovered endpoint: the connect was refused or the endpoint vanished.
/// Any other failure — an unreadable or unowned path (`PermissionDenied`) or
/// an answered but incompatible or mismatched worker — stays quarantined in
/// the inventory.
fn no_listener_on_socket(error: &WorkerError) -> bool {
    match error {
        WorkerError::Socket { source, .. } => matches!(
            source.kind(),
            std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
        ),
        _ => false,
    }
}

fn persisted_identity_mismatch(record: &SessionRecord, snapshot: &InspectSnapshot) -> bool {
    record
        .runtime
        .worker_id
        .as_deref()
        .is_some_and(|expected| expected != snapshot.worker_id.as_str())
        || record
            .runtime
            .worker_instance_id
            .as_deref()
            .zip(snapshot.worker_instance_id.as_ref())
            .is_some_and(|(expected, actual)| expected != actual.as_str())
}

/// The reason the inventory gives for an answering worker of `status`.
fn inventory_reason(status: RuntimeInventoryStatus) -> Option<String> {
    match status {
        RuntimeInventoryStatus::Managed => None,
        RuntimeInventoryStatus::Orphaned => Some("logical_session_missing".to_owned()),
        RuntimeInventoryStatus::Conflict => Some("multiple_worker_candidates".to_owned()),
        RuntimeInventoryStatus::Incompatible => Some("worker_protocol_incompatible".to_owned()),
        RuntimeInventoryStatus::IdentityMismatch | RuntimeInventoryStatus::Unknown => {
            Some("runtime_identity_mismatch".to_owned())
        }
    }
}

fn discovery_failure_entry(slot: String, error: &WorkerError) -> RuntimeInventoryEntry {
    let (runtime_state, reason) = classify_connect_error(error);
    let status = if runtime_state == RuntimeState::Incompatible {
        RuntimeInventoryStatus::Incompatible
    } else {
        RuntimeInventoryStatus::IdentityMismatch
    };
    RuntimeInventoryEntry {
        runtime_slot: slot,
        claimed_session_id: None,
        worker_id: None,
        worker_instance_id: None,
        status,
        reason: Some(reason.to_owned()),
    }
}

fn classify_connect_error(error: &WorkerError) -> (RuntimeState, &'static str) {
    match error {
        WorkerError::Rejected {
            code: ControlCode::WorkerProtocolIncompatible,
            ..
        } => (RuntimeState::Incompatible, "worker_protocol_incompatible"),
        WorkerError::Rejected {
            code: ControlCode::ControllerBusy,
            ..
        } => (RuntimeState::Conflict, "controller_busy"),
        WorkerError::ResponseMismatch => (RuntimeState::Conflict, "runtime_identity_mismatch"),
        // `connect_discovered` cannot currently produce this error: it is only
        // emitted by attach capability checks after a controller is connected.
        // Keep a semantically correct classification for future callers rather
        // than reporting an otherwise reachable capability mismatch as loss.
        WorkerError::AttachSnapshotUnsupported { .. } => {
            (RuntimeState::Incompatible, "attach_snapshot_unsupported")
        }
        WorkerError::ObservationUnsupported { .. } => {
            (RuntimeState::Incompatible, "observation_unsupported")
        }
        WorkerError::SearchUnsupported { .. } => (RuntimeState::Incompatible, "search_unsupported"),
        WorkerError::Socket { .. }
        | WorkerError::Protocol(_)
        | WorkerError::Rejected { .. }
        | WorkerError::NotInitialized
        | WorkerError::AttachReadyTimeout { .. }
        | WorkerError::StopUnanswered { .. }
        | WorkerError::ExchangeTimedOut { .. }
        | WorkerError::AnswerLost(_)
        | WorkerError::TornStream => (RuntimeState::Lost, UNREACHABLE_SOCKET),
    }
}

/// Shows what an unavailable runtime leaves of `record`'s session: running
/// subagents end with a lost or terminal runtime, an unreachable runtime holds
/// no background snapshot it can vouch for, and a lost runtime applies its
/// [`LossProof`].
fn present_unavailable_record(record: &mut SessionRecord, classification: &Unavailability) {
    if matches!(
        classification.state(),
        RuntimeState::Lost | RuntimeState::Terminal
    ) {
        terminalize_running_subagents(&mut record.info.subagents, current_time_millis());
    }
    record.info.background = None;
    if let Some(proof) = classification.proof() {
        present_lost_runtime(&mut record.info, proof, record.desired_state);
    }
}

// Adopted sessions never own a new initial-input readiness wait.
fn cancelled_initial_input() -> CancellationToken {
    let done = CancellationToken::new();
    done.cancel();
    done
}

/// Lets the Linux-only hook scenarios drive the daemon's import of a worker's state.
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod worker_import_probe {
    use std::path::Path;

    use pohunek_worker_protocol::InspectSnapshot;
    use protocol::{SessionInfo, SubagentInfo};

    use super::{
        map_worker_subagents, reported_hook_schema, scan_session_directory, TrustedDir,
        WorkerMetadataApplyOutcome,
    };
    use crate::session::RuntimeHandle;
    use crate::session::{SessionRegistry, SessionRegistryConfig, ShellCommand};

    /// The subagents the daemon's startup scan maps from the journal `bytes`
    /// of worker `worker_id`: the scan stages them as `scratch/<session>/<worker>.json`
    /// and reads them through the trusted state tree, with its size limit and
    /// identity checks, then applies the provider and field validators.
    pub(crate) fn journal_subagents(
        bytes: &[u8],
        scratch: &Path,
        session_id: &str,
        worker_id: &str,
    ) -> Result<Vec<SubagentInfo>, String> {
        use std::os::unix::fs::PermissionsExt as _;

        let session_directory = scratch.join(session_id);
        std::fs::create_dir_all(&session_directory).map_err(|error| error.to_string())?;
        std::fs::set_permissions(scratch, std::fs::Permissions::from_mode(0o700))
            .and_then(|()| {
                std::fs::set_permissions(&session_directory, std::fs::Permissions::from_mode(0o700))
            })
            .map_err(|error| error.to_string())?;
        let journal = session_directory.join(format!("{worker_id}.json"));
        std::fs::write(&journal, bytes).map_err(|error| error.to_string())?;
        std::fs::set_permissions(&journal, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| error.to_string())?;
        let root = TrustedDir::open_absolute(scratch, 0o700).map_err(|error| error.to_string())?;
        let scan = scan_session_directory(&root, scratch, session_id.as_ref(), session_id)
            .map_err(|error| error.to_string())?;
        if !scan.rejected.is_empty() {
            return Err(format!("journal rejected: {:?}", scan.rejected));
        }
        let [evidence] = scan.evidence.as_slice() else {
            return Err(format!("{} journals scanned", scan.evidence.len()));
        };
        let schema =
            reported_hook_schema(evidence.hook_schema.as_deref()).map_err(str::to_owned)?;
        map_worker_subagents(&evidence.subagents, schema).map_err(str::to_owned)
    }

    /// What `session.inspect` shows after a daemon imports `snapshot` (as
    /// carried on the wire) for a live session, with the snapshot taken as
    /// that session's worker answer.
    pub(crate) async fn inspected_after_import(snapshot: &InspectSnapshot) -> SessionInfo {
        let registry = SessionRegistry::new(SessionRegistryConfig {
            shell_command: ShellCommand::new("/bin/sh", ["-c", "sleep 30"]),
            ..SessionRegistryConfig::default()
        });
        let created = registry
            .create(crate::session::tests::params())
            .await
            .expect("create the session the import targets");
        let own = {
            let sessions = registry.inner.sessions.lock().await;
            let entry = sessions.get(&created.id).expect("live entry");
            let RuntimeHandle::Worker(worker) = &entry.runtime else {
                panic!("worker runtime");
            };
            worker.clone()
        };
        let mut imported = own.inspect().await.expect("inspect the session's worker");
        imported.hook_schema.clone_from(&snapshot.hook_schema);
        imported.subagents.clone_from(&snapshot.subagents);
        imported.background.clone_from(&snapshot.background);
        let outcome = registry
            .apply_worker_metadata_snapshot(&created.id, &imported)
            .await;
        assert_eq!(outcome, WorkerMetadataApplyOutcome::Applied);
        let info = registry.inspect(&created.id).await.expect("inspect");
        registry.stop(&created.id).await.expect("stop the session");
        registry.settle_transactions().await;
        info
    }
}

#[cfg(test)]
mod tests;
