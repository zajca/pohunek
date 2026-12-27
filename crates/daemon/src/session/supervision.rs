//! Supervisor evidence for durable-worker reconciliation.
//!
//! Reconciliation joins three independent sources per `(session, generation)`:
//! the native supervisor's job, the per-session worker socket, and the
//! worker's journal. This module turns the supervisor side into
//! [`JobEvidence`], decides what a generation without a reachable worker is
//! ([`classify_unreachable`]), reaps the processes a proven-crashed generation
//! left behind, and retries sessions whose supervisor could not be inspected.
//!
//! Every classification fails closed: a job that may still own a live PTY is
//! never retired or swept, and uncertain evidence is reported, not acted on.

use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Weak};
use std::time::Duration;

use pohunek_platform::process::{
    survey_runtime_shared, sweep_runtime_shared, ControlGroupPath, HostInspector,
    ProcessCoalitions, ProcessIdentity, ProcessInspector, SkipReason, Skipped, SpawnId,
    StartIdentity, SweepReport, SweepRequest, SweepSurvey,
};
use pohunek_platform::supervisor::{
    Error as SupervisorError, ServiceId, ServiceObservation, WorkerKey,
};
use protocol::{
    ProcessStartIdentity, RuntimeInventoryEntry, RuntimeInventoryStatus, RuntimeState,
    UnconfirmedProcess,
};

use super::reconcile::JournalEvidence;
use super::{LossCause, SessionId, SessionRecord, SessionRegistry, SessionRegistryInner};
use crate::runtime::lifecycle::{
    self, observation_live, observation_unproven, Generation, Lifecycle, SUPERVISION_AMBIGUOUS,
    SUPERVISION_UNAVAILABLE,
};

// Rust guideline compliant 2026-10-12

/// Reason recorded when a generation's worker is proven crashed and the
/// marker sweep confirmed that no process of its runtime is left.
pub(crate) const RUNTIME_LOST: &str = "runtime_lost";

/// Reason recorded when a generation's worker is proven crashed but the marker
/// sweep could not confirm that every process of its runtime exited.
///
/// The runtime is still `Lost`: the worker is gone, and the sweep is never
/// repeated as a kill loop. Operators inspect the remaining processes.
pub(crate) const RUNTIME_LOST_CLEANUP_UNCONFIRMED: &str = "runtime_lost_cleanup_unconfirmed";

/// Inventory reason of an adopted live worker whose job the supervisor
/// proved absent: the native manager no longer tracks a worker that still
/// owns a PTY.
pub(crate) const UNSUPERVISED_WORKER: &str = "worker_job_absent";

/// Inventory reason of a live job whose generation no durable record names.
pub(crate) const STALE_GENERATION: &str = "stale_worker_generation";

/// Reason of an unfinished create whose runtime is proven ended but whose
/// worktree, binding, or record could not be removed yet.
///
/// The session stays listed as `reconnecting` with this reason while the
/// supervision retry repeats the compensation; nothing of it can run.
pub(crate) const CREATE_COMPENSATION_PENDING: &str = "create_compensation_pending";

/// Upper bound on marker-sweep passes for one lost runtime.
///
/// A single pass selects its targets before signalling, so a process forked
/// during the pass is only found by the next one. Three passes absorb a
/// short fork chain of a dying PTY tree; a runtime that still yields targets
/// after that is reported as unconfirmed instead of being swept forever.
pub(super) const MAX_SWEEP_PASSES: usize = 3;

/// Most unreadable-marker processes a removal refusal names.
///
/// The refusal travels in an error message every client renders, so the list
/// stays short; the rest is reported as a count. Eight covers the handful of
/// non-dumpable helpers (agents, keyrings) a desktop session typically has.
pub(super) const MAX_LISTED_UNREADABLE_CANDIDATES: usize = 8;

/// Most unmarked processes the sweep warning names by pid.
///
/// The warning is one log line, so the list stays bounded; the count covers
/// the rest. A runtime of a worker that predates the worker-instance marker
/// rarely leaves more than a few escaped descendants.
const MAX_LOGGED_UNMARKED_PROCESSES: usize = 8;

/// Most unreadable-marker processes one removal may accept.
///
/// Accepting a process never signals it: the consent only lets the record be
/// removed although the process cannot be inspected. The bound keeps the work
/// and the daemon log of one removal bounded (one WARN line per accepted
/// process); a removal with more candidates than this is refused with their
/// count before anything is deleted. A macOS host can hold several hundred
/// processes whose environment the kernel withholds.
pub(super) const MAX_ACCEPTED_UNCONFIRMED_PROCESSES: usize = 1024;

/// Most accepted processes the `session.remove` result lists.
///
/// The result is built after the destructive cleanup, so it must always fit
/// one response line (the client frames lines at 1 MiB). 64 entries of pid,
/// start identity and a bounded command name take a few kilobytes. The rest
/// is counted in `accepted_unconfirmed_total` and named in the daemon log.
pub(super) const MAX_LISTED_UNCONFIRMED_PROCESSES: usize = 64;

/// Splits the accepted processes of a removal into the part its result lists
/// and, when some do not fit, the total count.
pub(super) fn bound_accepted_listing(
    mut accepted: Vec<protocol::UnconfirmedProcess>,
) -> (Vec<protocol::UnconfirmedProcess>, Option<u32>) {
    if accepted.len() <= MAX_LISTED_UNCONFIRMED_PROCESSES {
        return (accepted, None);
    }
    let total = u32::try_from(accepted.len()).unwrap_or(u32::MAX);
    accepted.truncate(MAX_LISTED_UNCONFIRMED_PROCESSES);
    (accepted, Some(total))
}

/// Recovery hint of a removal refused because of unreadable-marker processes.
pub(super) const UNREADABLE_CANDIDATES_RECOVER: &str =
    "inspect the listed processes and end the ones that belong to this session, then retry the removal";

/// Longest command name the refusal repeats, in characters.
///
/// The kernel task name is at most 15 bytes on Linux; the bound keeps a
/// hostile or oversized name from inflating the message.
const MAX_LISTED_COMM_CHARS: usize = 32;

/// Renders a kernel command name for an operator-facing message.
///
/// The name is chosen by the process, so it is untrusted text. Only ASCII
/// letters, digits, space and `._-+:@/` pass through; every other character
/// (backticks, separators, control and bidirectional-formatting characters,
/// non-ASCII) becomes a `\u{..}` escape, which keeps the name from closing its
/// own quoting or imitating another list entry. At most
/// [`MAX_LISTED_COMM_CHARS`] characters are kept, and an ellipsis marks
/// a shortened name.
pub(super) fn escape_command_name(comm: &str) -> String {
    let mut escaped = String::new();
    let mut chars = comm.chars();
    for c in chars.by_ref().take(MAX_LISTED_COMM_CHARS) {
        if c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-' | '+' | ':' | '@' | '/') {
            escaped.push(c);
        } else {
            escaped.extend(c.escape_unicode());
        }
    }
    if chars.next().is_some() {
        escaped.push_str("...");
    }
    escaped
}

/// Renders candidates as `pid 42 (start 7, comm `name`)` entries joined by
/// commas, at most [`MAX_LISTED_UNREADABLE_CANDIDATES`] of them, then a
/// trailing `and N more`. Carries no environment or command-line content.
pub(super) fn describe_unreadable_candidates(candidates: &[UnreadableCandidate]) -> String {
    let mut listed: Vec<String> = candidates
        .iter()
        .take(MAX_LISTED_UNREADABLE_CANDIDATES)
        .map(|candidate| {
            let comm = candidate.comm.as_deref().map_or_else(
                || "command name unavailable".to_owned(),
                |comm| format!("command `{}`", escape_command_name(comm)),
            );
            format!(
                "pid {} (start {}, {comm})",
                candidate.identity.pid, candidate.identity.start_identity
            )
        })
        .collect();
    if candidates.len() > MAX_LISTED_UNREADABLE_CANDIDATES {
        listed.push(format!(
            "and {} more",
            candidates.len() - MAX_LISTED_UNREADABLE_CANDIDATES
        ));
    }
    listed.join(", ")
}

/// Liveness polling interval inside one sweep's grace windows.
///
/// Clamped to the configured grace. 50 ms notices an exit promptly without
/// busy-reading the process table while reconciliation waits.
const SWEEP_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// First delay before re-reconciling sessions whose supervisor was unavailable.
///
/// A restarting user manager usually answers again within a second.
pub(super) const SUPERVISION_RETRY_INITIAL: Duration = Duration::from_secs(1);

/// Interval between inspections of an abandoned create's job while it is
/// watched until its initialization deadline.
///
/// Matches the lifecycle engine's own polling of a not-yet-ready job; the
/// outcome only changes when the job ends or the deadline passes.
const ABANDONED_CREATE_POLL: Duration = Duration::from_millis(100);

/// Longest delay between supervision retries.
///
/// Retries double up to this bound so a long manager outage costs one
/// inspection per session per minute, while recovery is still noticed soon.
const SUPERVISION_RETRY_MAX: Duration = Duration::from_mins(1);

/// Most sessions the background supervision retry serves at once.
///
/// A small bound lets healthy sessions retry past stuck worker jobs (each held
/// for its supervisor settle bound, up to 65 s) without turning a large
/// restart into a burst of concurrent process-table sweeps and socket probes.
const SUPERVISION_RETRY_CONCURRENCY: usize = 8;

/// What the native supervisor says about one generation's job.
#[derive(Debug)]
pub(super) enum JobEvidence {
    /// The supervisor proved that the job does not exist.
    Absent,
    /// The job exists; its state and process are evidence, not readiness.
    Present(ServiceObservation),
    /// The supervisor could not be inspected, or the job kept changing.
    Unavailable(String),
}

/// Inspects the job of exactly `generation`.
///
/// A missing lifecycle engine (no supervisor configured) is unavailable
/// evidence, never absence.
pub(super) async fn observe(
    lifecycle: Option<&Lifecycle<'_>>,
    generation: &Generation,
) -> JobEvidence {
    let Some(lifecycle) = lifecycle else {
        return JobEvidence::Unavailable("no worker supervisor is configured".to_owned());
    };
    match lifecycle.inspect(generation).await {
        Ok(Some(observation)) => JobEvidence::Present(observation),
        Ok(None) => JobEvidence::Absent,
        Err(error) => JobEvidence::Unavailable(error.to_string()),
    }
}

/// The user service manager a worker journaled as the holder of its unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ManagerRecord<'a> {
    /// Manager process identifier.
    pub(super) pid: u32,
    /// Manager process start identity, as recorded.
    pub(super) start_identity: &'a str,
}

/// Journal facts that identify one generation's worker process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct JournalWorker<'a> {
    /// Session the journal belongs to; names the worker in diagnostics.
    pub(super) session_id: &'a str,
    /// Worker identifier the journal is named after.
    pub(super) worker_id: &'a str,
    /// Worker process identifier recorded by the worker itself.
    pub(super) pid: u32,
    /// Worker process start identity, as recorded.
    pub(super) start_identity: &'a str,
    /// Boot identity the worker recorded; scopes `spawn_id`.
    pub(super) boot_identity: &'a str,
    /// Kernel creation number of the worker process, as recorded; absent when
    /// the worker's host reported no lineage or the journal predates the field.
    pub(super) spawn_id: Option<&'a str>,
    /// Kernel coalitions of the worker process as `<resource>:<jetsam>`, as
    /// recorded; absent when the worker's host has none or the journal predates
    /// the field.
    pub(super) coalitions: Option<&'a str>,
    /// Unified control-group path of the worker process, as recorded; absent
    /// when the worker's host reported none or the journal predates the field.
    pub(super) control_group: Option<&'a str>,
    /// Identifier of the boot the worker ran in, as recorded; absent when the
    /// worker's host could not name one or the journal predates the field.
    pub(super) boot_session_id: Option<&'a str>,
    /// The user service manager that held the worker as its unit; absent when
    /// the worker was not one or the journal predates the field.
    pub(super) manager: Option<ManagerRecord<'a>>,
    /// Runtime (PTY) identifier after initialization; its processes carry it
    /// as their ownership marker.
    pub(super) worker_instance_id: Option<&'a str>,
}

impl JournalWorker<'_> {
    /// Parses the recorded worker process identity.
    pub(super) fn identity(&self) -> Result<ProcessIdentity, String> {
        let start_identity = self
            .start_identity
            .parse::<StartIdentity>()
            .map_err(|error| format!("worker journal start identity is malformed: {error}"))?;
        Ok(ProcessIdentity {
            pid: self.pid,
            start_identity,
        })
    }

    /// The facts of this journal that bound which processes the worker's
    /// runtime can own, as the sweep of that runtime consumes them.
    ///
    /// The start identity is the recorded one when it parses. The spawn id and
    /// the coalitions are the recorded ones only when they parse and the worker
    /// recorded them in the boot the host reports now: the numbers restart at
    /// every reboot, so one from another boot could coincide with the number of
    /// an unrelated process. A boot the host cannot name counts as another boot.
    /// The control group follows the same rule: a path from another boot could
    /// name the cgroup of an unrelated service.
    pub(super) fn bounds(&self) -> WorkerBounds {
        let start_identity = self.identity().ok().map(|identity| identity.start_identity);
        let same_boot = || {
            HostInspector::new()
                .boot_identity()
                .is_ok_and(|current| current.as_str() == self.boot_identity)
        };
        let spawn_id = self
            .spawn_id
            .and_then(|recorded| match recorded.parse::<SpawnId>() {
                Ok(spawn_id) => Some(spawn_id),
                Err(error) => {
                    tracing::warn!(
                        session_id = self.session_id,
                        worker_id = self.worker_id,
                        error = %error,
                        "worker journal spawn id is malformed; the runtime sweep ignores it"
                    );
                    None
                }
            });
        let coalitions = self.coalitions.and_then(|recorded| {
            match recorded.parse::<ProcessCoalitions>() {
                Ok(coalitions) => Some(coalitions),
                Err(error) => {
                    tracing::warn!(
                        session_id = self.session_id,
                        worker_id = self.worker_id,
                        error = %error,
                        "worker journal coalitions are malformed; the runtime sweep ignores them"
                    );
                    None
                }
            }
        });
        let control_group = self.control_group.and_then(|recorded| {
            match recorded.parse::<ControlGroupPath>() {
                Ok(control_group) => Some(control_group),
                Err(error) => {
                    tracing::warn!(
                        session_id = self.session_id,
                        worker_id = self.worker_id,
                        error = %error,
                        "worker journal control group is malformed; the runtime sweep ignores it"
                    );
                    None
                }
            }
        });
        // Creation numbers, coalition numbers and control-group paths are valid
        // only within one boot, so only the ones recorded in the current boot
        // are kept.
        let same_boot =
            (spawn_id.is_some() || coalitions.is_some() || control_group.is_some()) && same_boot();
        // Nothing survives a reboot, so a host that names another boot than the
        // one the worker recorded holds no process of its runtime. A boot the
        // host cannot name proves nothing. A journal without `boot_session_id`
        // falls back to `boot_identity` when that is a canonical UUID: on Linux
        // it is the kernel boot id, the same value; on macOS it encodes
        // `kern.boottime`, which a clock change shifts, and is never a proof.
        let recorded_boot = match self.boot_session_id {
            Some(recorded) => Some(recorded),
            None => Some(self.boot_identity).filter(|recorded| is_boot_uuid(recorded)),
        };
        let previous_boot = recorded_boot.is_some_and(|recorded| {
            if !is_boot_uuid(recorded) {
                tracing::warn!(
                    session_id = self.session_id,
                    worker_id = self.worker_id,
                    "worker journal boot session id is malformed; the runtime sweep ignores it"
                );
                return false;
            }
            HostInspector::new()
                .boot_session_id()
                .is_ok_and(|current| current != recorded)
        });
        WorkerBounds {
            start_identity,
            previous_boot,
            spawn_id: spawn_id.filter(|_| same_boot),
            coalitions: coalitions.filter(|_| same_boot),
            control_group: control_group.filter(|_| same_boot),
        }
    }
}

/// What a lost worker's journal proves about the processes of its runtime.
///
/// Each field is absent when the journal lacks it, cannot be interpreted, or
/// (for the spawn id, the coalitions and the control group) was recorded in
/// another boot. An
/// absent field proves nothing, and the sweep then treats every process whose
/// ownership markers it cannot read as possibly the runtime's.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct WorkerBounds {
    /// The host booted again after the worker was started, so no process of
    /// its runtime exists and there is nothing to sweep.
    pub(super) previous_boot: bool,
    /// Start identity of the worker process instance. A same-user process
    /// whose markers cannot be read is provably foreign when it started
    /// before the worker, on a host whose start identities order starts.
    pub(super) start_identity: Option<StartIdentity>,
    /// Kernel creation number of the worker in the current boot. It lets the
    /// sweep prove membership or exclusion of an unreadable-marker process by
    /// fork lineage, on hosts that report one.
    pub(super) spawn_id: Option<SpawnId>,
    /// Kernel coalitions of the worker in the current boot. They let the sweep
    /// prove that an unreadable-marker process whose lineage is open is not a
    /// descendant, on hosts that report coalitions.
    pub(super) coalitions: Option<ProcessCoalitions>,
    /// Unified control group of the worker in the current boot. It lets the
    /// sweep prove that an unreadable-marker process outside the user manager
    /// holding the worker is not a descendant, on hosts that report control
    /// groups.
    pub(super) control_group: Option<ControlGroupPath>,
}

impl WorkerBounds {
    /// Bounds that prove nothing.
    pub(super) const NONE: Self = Self {
        previous_boot: false,
        start_identity: None,
        spawn_id: None,
        coalitions: None,
        control_group: None,
    };

    /// Keeps each bound only when `other` carries the same one.
    ///
    /// Several workers journaling one runtime cannot tell which one started
    /// it, so a fact bounds the runtime only when every worker agrees on it.
    pub(super) fn agreeing(self, other: &Self) -> Self {
        Self {
            previous_boot: self.previous_boot && other.previous_boot,
            start_identity: self
                .start_identity
                .filter(|start| other.start_identity == Some(*start)),
            spawn_id: self.spawn_id.filter(|spawn| other.spawn_id == Some(*spawn)),
            coalitions: self
                .coalitions
                .filter(|coalitions| other.coalitions == Some(*coalitions)),
            control_group: self
                .control_group
                .filter(|control_group| other.control_group.as_ref() == Some(control_group)),
        }
    }
}

/// Returns why a present job is not exactly `generation`'s job, if it is not.
///
/// Applies [`lifecycle::job_identity_mismatch`] with the journaled worker's
/// process identity.
pub(super) fn job_identity_mismatch(
    observation: &ServiceObservation,
    generation: &Generation,
    worker: Option<&JournalWorker<'_>>,
) -> Option<String> {
    lifecycle::job_identity_mismatch(observation, generation, worker.map(JournalWorker::identity))
}

/// Classification of a generation whose worker socket yielded no worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Unreachable {
    /// The supervisor could not be inspected; nothing is touched.
    Unavailable(String),
    /// The generation may still own a live PTY; nothing is touched.
    Ambiguous(String),
    /// The job or its process is not the recorded generation's; fail closed.
    Mismatch(String),
    /// The job is absent or ended and the worker process is proven gone.
    Ended {
        /// Whether the generation's worker had journaled at all; a journaled
        /// worker that is gone crashed, while a missing journal means it
        /// never started. Callers pass no journal only after a successful
        /// scan found none for the generation.
        journaled: bool,
        /// Runtime whose marked processes may have survived the worker; set
        /// only when `journaled`, since only the journal's PID check proves
        /// which runtime died.
        worker_instance_id: Option<String>,
        /// What the journal proves about the worker process instance; set
        /// alongside `worker_instance_id`. The marker sweep decides
        /// unreadable-marker processes with it, so long-lived non-dumpable
        /// bystanders are provably not descendants of the runtime.
        bounds: WorkerBounds,
        /// Why the runtime was lost when the service manager gave no verdict;
        /// set only when the journal proves it.
        loss_cause: Option<LossCause>,
    },
}

/// Decides what a generation without a reachable worker is.
///
/// Worker death is proven only when the job is absent, ended without a
/// process, or without a process in a state that proves nothing (launchd's
/// loaded label), AND the journaled worker PID is not running with its
/// recorded start identity (a reused PID therefore counts as not running).
/// The last job form needs the journal: without one it stays ambiguous.
pub(super) fn classify_unreachable(
    job: &JobEvidence,
    generation: &Generation,
    worker: Option<&JournalWorker<'_>>,
    inspector: &dyn ProcessInspector,
) -> Unreachable {
    match job {
        JobEvidence::Unavailable(detail) => return Unreachable::Unavailable(detail.clone()),
        JobEvidence::Present(observation) => {
            if let Some(detail) = job_identity_mismatch(observation, generation, worker) {
                return Unreachable::Mismatch(detail);
            }
            // A job without a process whose state proves nothing is decided
            // by the journaled worker process below; with no journal it may
            // still spawn one.
            if observation_live(observation)
                && !(observation_unproven(observation) && worker.is_some())
            {
                return Unreachable::Ambiguous(format!(
                    "job {} is present but its worker socket is not reachable",
                    observation.id
                ));
            }
        }
        JobEvidence::Absent => {}
    }
    let Some(worker) = worker else {
        return Unreachable::Ended {
            journaled: false,
            worker_instance_id: None,
            bounds: WorkerBounds::NONE,
            loss_cause: None,
        };
    };
    let identity = match worker.identity() {
        Ok(identity) => identity,
        Err(detail) => return Unreachable::Mismatch(detail),
    };
    match inspector.is_running(identity) {
        Ok(false) => {
            let bounds = worker.bounds();
            Unreachable::Ended {
                journaled: true,
                worker_instance_id: worker.worker_instance_id.map(ToOwned::to_owned),
                loss_cause: loss_cause(worker, &bounds, inspector),
                bounds,
            }
        }
        Ok(true) => Unreachable::Ambiguous(format!(
            "worker process {} is running but its socket is not reachable",
            identity.pid
        )),
        Err(error) => Unreachable::Ambiguous(format!(
            "worker process {} cannot be inspected: {error}",
            identity.pid
        )),
    }
}

/// What the journal proves about why a worker that is gone was lost.
///
/// A host that booted again proves [`LossCause::HostRestarted`]. Within the
/// boot the worker recorded, a journaled manager process that is no longer
/// running with its recorded start identity (a reused pid counts as gone)
/// proves [`LossCause::UserManagerLost`]. A worker that journaled no manager,
/// a manager identity that cannot be read, or a boot the host cannot compare
/// proves neither.
fn loss_cause(
    worker: &JournalWorker<'_>,
    bounds: &WorkerBounds,
    inspector: &dyn ProcessInspector,
) -> Option<LossCause> {
    if bounds.previous_boot {
        return Some(LossCause::HostRestarted);
    }
    let manager = worker.manager?;
    let same_boot = HostInspector::new()
        .boot_identity()
        .is_ok_and(|current| current.as_str() == worker.boot_identity);
    if !same_boot {
        return None;
    }
    let identity = ProcessIdentity {
        pid: manager.pid,
        start_identity: manager.start_identity.parse::<StartIdentity>().ok()?,
    };
    match inspector.is_running(identity) {
        Ok(false) => Some(LossCause::UserManagerLost),
        Ok(true) | Err(_) => None,
    }
}

/// Whether the marker sweep of a lost runtime is known to be complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Cleanup {
    /// A final pass selected no process of the runtime.
    Complete,
    /// Some process may survive; the loss reason records it.
    Unconfirmed,
    /// The startup budget ran out before the sweep finished; the job is left
    /// unretired and the background retry sweeps it again.
    Deferred,
}

/// A same-user process whose ownership markers could not be read, so the sweep
/// could not prove it foreign to the runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UnreadableCandidate {
    pub(super) identity: ProcessIdentity,
    /// Kernel command name, when the process table still lists the process.
    pub(super) comm: Option<String>,
}

impl UnreadableCandidate {
    /// The wire form of an accepted candidate. The command name is escaped
    /// ([`escape_command_name`]) because clients print it to a terminal.
    pub(super) fn to_unconfirmed_process(&self) -> UnconfirmedProcess {
        UnconfirmedProcess {
            pid: self.identity.pid,
            start_identity: ProcessStartIdentity::new(self.identity.start_identity.get()),
            command: self.comm.as_deref().map(escape_command_name),
        }
    }
}

/// Adds `candidate` to `accepted` unless the same process instance is already
/// there.
///
/// Runtimes of one session can list the same process. The instance is its PID
/// plus start identity; the command name is a snapshot that can change
/// between reads, so it does not take part, and the first snapshot stays.
pub(super) fn record_accepted_process(
    accepted: &mut Vec<(UnconfirmedProcess, String)>,
    candidate: &UnreadableCandidate,
    worker_instance_id: &str,
) {
    if accepted.iter().any(|(known, _)| {
        known.pid == candidate.identity.pid
            && known.start_identity.get() == candidate.identity.start_identity.get()
    }) {
        return;
    }
    accepted.push((
        candidate.to_unconfirmed_process(),
        worker_instance_id.to_owned(),
    ));
}

/// How many of `candidates` are not among the `accepted` processes yet, so a
/// process an earlier runtime's sweep listed is counted once.
pub(super) fn count_unaccepted(
    accepted: &[(UnconfirmedProcess, String)],
    candidates: &[UnreadableCandidate],
) -> usize {
    candidates
        .iter()
        .filter(|candidate| {
            !accepted.iter().any(|(known, _)| {
                known.pid == candidate.identity.pid
                    && known.start_identity.get() == candidate.identity.start_identity.get()
            })
        })
        .count()
}

/// The verdict of a lost-runtime sweep together with what blocked it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SweepOutcome {
    pub(super) cleanup: Cleanup,
    /// Unreadable-marker processes of the deciding pass; empty unless
    /// `other_blockers` is false and the cleanup is unconfirmed.
    pub(super) unreadable: Vec<UnreadableCandidate>,
    /// Whether anything besides unreadable-marker processes kept the cleanup
    /// unconfirmed: a signalled process still running, a sweep, inspection or
    /// signal error, the current process, a missing supervision
    /// configuration, an invalid request, or a last pass that still
    /// terminated or killed processes. Meaningful only when unconfirmed.
    pub(super) other_blockers: bool,
}

impl SweepOutcome {
    pub(super) fn complete() -> Self {
        Self {
            cleanup: Cleanup::Complete,
            unreadable: Vec::new(),
            other_blockers: false,
        }
    }

    fn blocked_by_other() -> Self {
        Self {
            cleanup: Cleanup::Unconfirmed,
            unreadable: Vec::new(),
            other_blockers: true,
        }
    }

    fn deferred() -> Self {
        Self {
            cleanup: Cleanup::Deferred,
            unreadable: Vec::new(),
            other_blockers: true,
        }
    }

    /// Whether the cleanup is unconfirmed solely because of the listed
    /// unreadable-marker processes, so ending or excluding them settles it.
    pub(super) fn only_unreadable_candidates_blocked(&self) -> bool {
        self.cleanup == Cleanup::Unconfirmed && !self.other_blockers && !self.unreadable.is_empty()
    }
}

/// Builds the sweep request of one runtime, or logs why it cannot be swept.
fn sweep_request(
    session_id: &str,
    worker_instance_id: &str,
    bounds: WorkerBounds,
    expected_session_id: Option<&str>,
    grace: Duration,
) -> Option<SweepRequest> {
    let request = match SweepRequest::new(
        worker_instance_id,
        rustix::process::geteuid().as_raw(),
        grace,
        SWEEP_POLL_INTERVAL.min(grace),
    ) {
        Ok(request) => request
            .with_runtime_session(session_id)
            .with_worker_start_identity(bounds.start_identity)
            .with_worker_spawn_id(bounds.spawn_id)
            .with_worker_coalitions(bounds.coalitions)
            .with_worker_control_group(bounds.control_group),
        Err(error) => {
            tracing::warn!(session_id, worker_instance_id, error = %error, "lost runtime cannot be swept");
            return None;
        }
    };
    Some(match expected_session_id {
        Some(id) => request.with_session_id(id),
        None => request,
    })
}

/// Whether a sweep pass signalled nothing and skipped only processes whose
/// ownership markers could not be read.
fn leaves_only_unreadable(report: &SweepReport) -> bool {
    !report.skipped.is_empty()
        && report.terminated.is_empty()
        && report.killed.is_empty()
        && report.unconfirmed.is_empty()
        && report
            .skipped
            .iter()
            .all(|skipped| skipped.reason == SkipReason::MarkersUnreadable)
}

tokio::task_local! {
    /// Settle window of the operation the current task runs; see
    /// [`with_settle_window`].
    static SETTLE_WINDOW: SettleWindow;
}

/// The wait for unreadable-marker processes that every sweep of one operation
/// shares.
///
/// Its end is fixed by the first sweep pass of the operation that leaves only
/// such processes, one sweep grace after that pass, and later sweeps of the
/// operation wait only for what is left of it. An operation that sweeps many
/// runtimes, the startup reconciliation that runs before the daemon reports
/// readiness above all, therefore waits at most one grace in total, however
/// many runtimes one persistent candidate blocks.
#[derive(Debug, Default)]
struct SettleWindow {
    until: std::sync::OnceLock<tokio::time::Instant>,
}

impl SettleWindow {
    /// End of the window, fixed at `grace` from now by the first call.
    fn deadline(&self, grace: Duration) -> tokio::time::Instant {
        *self
            .until
            .get_or_init(|| tokio::time::Instant::now() + grace)
    }
}

/// Runs `operation` with one settle window shared by every sweep it makes.
///
/// Inside an operation that already holds a window, `operation` shares that
/// window, so a removal swept during startup reconciliation spends the startup
/// window. The window belongs to the current task: a sweep in a task that
/// `operation` spawns does not see it and opens its own.
pub(super) async fn with_settle_window<F: std::future::Future>(operation: F) -> F::Output {
    if SETTLE_WINDOW.try_with(|_window| ()).is_ok() {
        operation.await
    } else {
        SETTLE_WINDOW
            .scope(SettleWindow::default(), operation)
            .await
    }
}

/// Pauses one poll interval while the settle window of the current operation
/// is open, and reports whether it paused.
///
/// Nothing was signalled when only unreadable-marker processes remain, so
/// repeating the sweep at once would read the same table: the process is
/// either caught between images, or an orphan of a creator that has exited and
/// is about to follow it (the fork lineage cannot attribute it, and on macOS 27
/// its environment is withheld). The caller leaves the cleanup unconfirmed
/// once the window has closed.
///
/// # Panics
///
/// Panics outside [`with_settle_window`], which every sweep runs within.
async fn settle_unreadable(grace: Duration) -> bool {
    let deadline = SETTLE_WINDOW.with(|window| window.deadline(grace));
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return false;
    }
    tokio::time::sleep(SWEEP_POLL_INTERVAL.min(remaining)).await;
    true
}

/// Sessions waiting for their supervisor to answer again.
#[derive(Debug, Default)]
pub(super) struct SupervisionRetries {
    pub(super) state: std::sync::Mutex<RetryState>,
}

/// What a pending session waits for in the supervision retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Waiting {
    /// Supervisor or generation evidence that settles its classification.
    Evidence,
    /// Retirement of its terminal generation's job.
    Retirement,
    /// Removal of what an unfinished create bound, once its runtime is
    /// proven ended.
    Compensation,
}

/// The unreadable-marker processes that blocked a removal of one generation.
#[derive(Debug)]
struct Blocked {
    generation: Option<String>,
    identities: Vec<ProcessIdentity>,
}

#[derive(Debug, Default)]
pub(super) struct RetryState {
    /// Sessions waiting for a pass; a session is absent while its own pass
    /// runs and is inserted again when that pass does not settle it.
    pub(super) pending: BTreeSet<String>,
    /// Unreadable-marker processes that alone block a pending removal, by
    /// session. A retry skips its scan while every one of them still runs
    /// and the session still has the generation they blocked.
    blocked: std::collections::HashMap<String, Blocked>,
    pub(super) running: bool,
    /// Sessions whose passes are running. A schedule for one of them comes
    /// from its own pass and keeps the backoff.
    serving: BTreeSet<String>,
    /// Wakes the retry task when a session newly joins the pending set, so
    /// the backoff of the sessions already waiting never delays it.
    wake: Arc<tokio::sync::Notify>,
    /// Test barrier notified after each pass and before the pass outcome is
    /// applied; the retry loop waits until the receiver resumes it.
    #[cfg(test)]
    pub(super) pass_finished:
        Option<tokio::sync::mpsc::UnboundedSender<(SessionId, tokio::sync::oneshot::Sender<()>)>>,
}

impl SessionRegistry {
    fn manager_path(&self) -> Option<&crate::runtime::ManagerPath> {
        self.inner
            .config
            .supervision
            .as_ref()
            .and_then(|supervision| supervision.manager_path.as_ref())
    }

    /// The `PATH` snapshot this registry resolves executables on and gives its
    /// agents: the service manager's last read when the daemon follows it, else
    /// the process's. It never reads the manager again.
    ///
    /// Background work (diff, retention, removal, session-stop hooks, cwd
    /// tracking) takes this; an operation that resolves or launches an agent
    /// starts from [`Self::refreshed_search_path`].
    pub(crate) fn search_path_snapshot(&self) -> crate::runtime::SearchPath {
        let manager = self
            .manager_path()
            .and_then(crate::runtime::ManagerPath::manager_path);
        let resolved = manager.clone().or_else(|| std::env::var_os("PATH"));
        // The one place the test launch-path seam is applied, so a fixture
        // directory is never prefixed twice.
        #[cfg(test)]
        let resolved = crate::test_support::with_thread_launch_path(resolved);
        crate::runtime::SearchPath::new(resolved, manager)
    }

    /// [`Self::search_path_snapshot`] after re-reading the service manager's
    /// `PATH` when the daemon follows it. An operation that resolves or
    /// launches an agent takes one snapshot from this and passes it down, so
    /// it runs on the `PATH` the manager holds now and every step of the
    /// operation agrees on it.
    pub(crate) async fn refreshed_search_path(&self) -> crate::runtime::SearchPath {
        if let Some(manager_path) = self.manager_path() {
            manager_path.refresh().await;
        }
        self.search_path_snapshot()
    }

    /// Reaps the processes an ended generation's runtime left behind.
    ///
    /// Runs [`sweep_runtime`] until a pass selects nothing, at most
    /// [`MAX_SWEEP_PASSES`] times. The last pass may end the last process of
    /// the runtime, so after it a survey that sends no signal
    /// ([`survey_runtime`]) decides whether anything is left. When only
    /// unreadable-marker processes remain, the sweep re-reads the process
    /// table until the settle window of the calling operation closes ([`with_settle_window`]; one sweep grace at
    /// most, shared by every runtime the operation sweeps), so a process that
    /// is caught between images or about to exit does not leave the cleanup
    /// unconfirmed. An unconfirmed exit or a sweep error stops
    /// immediately and is reported; a crash classification never repeats the
    /// sweep as a kill loop. Removal sweeps every runtime of the session it
    /// forgets ([`Self::sweep_removed_runtimes`]) and repeats that sweep only
    /// through its backed-off retry, because it must not finish while a
    /// marked process may survive.
    ///
    /// `bounds` are the facts the journaled worker proves. With them, a
    /// same-user process whose markers cannot be read is provably foreign when
    /// it started before the worker or its fork lineage excludes the worker,
    /// and provably the runtime's when its fork lineage reaches the worker;
    /// without them, every unreadable-marker process keeps the cleanup
    /// unconfirmed.
    #[cfg(test)]
    pub(super) async fn sweep_lost_runtime(
        &self,
        session_id: &str,
        worker_instance_id: &str,
        bounds: WorkerBounds,
    ) -> Cleanup {
        self.sweep_lost_runtime_detailed(session_id, worker_instance_id, bounds)
            .await
            .cleanup
    }

    /// [`Self::sweep_lost_runtime`] with the unreadable-marker processes that
    /// kept the cleanup unconfirmed and whether anything else did.
    pub(super) async fn sweep_lost_runtime_detailed(
        &self,
        session_id: &str,
        worker_instance_id: &str,
        bounds: WorkerBounds,
    ) -> SweepOutcome {
        self.sweep_runtime_detailed(session_id, worker_instance_id, bounds, None)
            .await
    }

    /// Sweeps a runtime absent from the journal only when its marker names this session.
    ///
    /// No journal bounds the runtime, and a process whose session marker is
    /// unreadable cannot be attributed to this session, so the sweep takes no
    /// worker bounds.
    pub(super) async fn sweep_unjournaled_removed_runtime_detailed(
        &self,
        session_id: &str,
        worker_instance_id: &str,
    ) -> SweepOutcome {
        self.sweep_runtime_detailed(
            session_id,
            worker_instance_id,
            WorkerBounds::NONE,
            Some(session_id),
        )
        .await
    }

    async fn sweep_runtime_detailed(
        &self,
        session_id: &str,
        worker_instance_id: &str,
        bounds: WorkerBounds,
        expected_session_id: Option<&str>,
    ) -> SweepOutcome {
        if bounds.previous_boot {
            tracing::info!(
                session_id,
                worker_instance_id,
                "the host booted again since the worker started; no process of its runtime remains"
            );
            return SweepOutcome::complete();
        }
        let Some(grace) = self
            .inner
            .config
            .supervision
            .as_ref()
            .map(|supervision| supervision.sweep_grace)
        else {
            tracing::warn!(
                session_id,
                worker_instance_id,
                "lost runtime is not swept without a supervision configuration"
            );
            return SweepOutcome::blocked_by_other();
        };
        let Some(request) = sweep_request(
            session_id,
            worker_instance_id,
            bounds,
            expected_session_id,
            grace,
        ) else {
            return SweepOutcome::blocked_by_other();
        };
        let started = tokio::time::Instant::now();
        let mut tally = SweepTally::default();
        let outcome = with_settle_window(self.sweep_passes(
            session_id,
            worker_instance_id,
            grace,
            &request,
            &mut tally,
        ))
        .await;
        tracing::info!(
            session_id,
            worker_instance_id,
            sweep.passes = tally.passes,
            sweep.settle_polls = tally.settle_polls,
            sweep.settled = outcome.cleanup == Cleanup::Complete,
            sweep.deferred = outcome.cleanup == Cleanup::Deferred,
            sweep.unreadable = outcome.unreadable.len(),
            sweep.elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "swept processes of a lost runtime"
        );
        outcome
    }

    /// The sweep passes of [`Self::sweep_runtime_detailed`], within the settle
    /// window of the calling operation.
    async fn sweep_passes(
        &self,
        session_id: &str,
        worker_instance_id: &str,
        grace: Duration,
        request: &SweepRequest,
        tally: &mut SweepTally,
    ) -> SweepOutcome {
        // Sweep passes made, not counting the pauses of an unreadable-marker
        // wait; the pass in flight is `passes + 1`.
        let mut passes = 0;
        let deciding_pass = loop {
            let pass = passes + 1;
            tally.passes = pass;
            let report = match Box::pin(crate::runtime::retirement::within_startup_retire_budget(
                sweep_runtime_shared(Arc::clone(&self.inner.inspector), request.clone()),
            ))
            .await
            {
                Some(Ok(report)) => report,
                Some(Err(error)) => {
                    tracing::warn!(
                        session_id,
                        worker_instance_id,
                        sweep.pass = pass,
                        error = %error,
                        "lost runtime sweep aborted; remaining processes are left alone"
                    );
                    return SweepOutcome::blocked_by_other();
                }
                None => {
                    tracing::info!(
                        session_id,
                        worker_instance_id,
                        sweep.pass = pass,
                        "startup budget spent before the lost runtime sweep completed; deferring to retry"
                    );
                    return SweepOutcome::deferred();
                }
            };
            // An unreadable-marker process that could still belong to the
            // runtime counts as selected; once nothing else remains, the sweep
            // waits for it (see [`settle_unreadable`]).
            let only_unreadable = leaves_only_unreadable(&report);
            let settling = only_unreadable
                && self
                    .candidates_may_still_settle(&report.skipped, grace)
                    .await
                && settle_unreadable(grace).await;
            tally.settle_polls += usize::from(settling);
            let role = if settling {
                PassRole::Settling
            } else if only_unreadable {
                PassRole::Deciding
            } else {
                PassRole::Intermediate
            };
            log_sweep_pass(session_id, worker_instance_id, pass, role, &report);
            if settling {
                continue;
            }
            if !report.is_complete()
                || report
                    .skipped
                    .iter()
                    .any(|skipped| skipped.reason == SkipReason::CurrentProcess)
            {
                tracing::warn!(
                    session_id,
                    worker_instance_id,
                    "lost runtime sweep could not confirm every process exited"
                );
                return SweepOutcome::blocked_by_other();
            }
            // Selected counts every process this pass attributed to the
            // runtime; the sweep repeats until a pass attributes none.
            let selected = report.terminated.len()
                + report.killed.len()
                + report.unconfirmed.len()
                + report.skipped.len();
            if selected == 0 {
                return SweepOutcome::complete();
            }
            passes += 1;
            if only_unreadable {
                break report;
            }
            if passes >= MAX_SWEEP_PASSES {
                return self
                    .verify_last_pass(session_id, worker_instance_id, grace, request, tally)
                    .await;
            }
        };
        tracing::warn!(
            session_id,
            worker_instance_id,
            sweep.passes = passes,
            "lost runtime still had marked or unreadable processes after the sweep settled"
        );
        self.unreadable_outcome(&deciding_pass.skipped)
    }

    /// Decides a lost-runtime sweep after its last signalling pass, sending no
    /// signal.
    ///
    /// Nothing attributed to the runtime and nothing skipped confirms the
    /// cleanup. When only unreadable-marker processes remain, the survey
    /// repeats while the operation's settle window is open (see
    /// [`settle_unreadable`]) and then leaves the cleanup unconfirmed with
    /// them; anything else left, or a survey that cannot run, counts as
    /// another blocker.
    async fn verify_last_pass(
        &self,
        session_id: &str,
        worker_instance_id: &str,
        grace: Duration,
        request: &SweepRequest,
        tally: &mut SweepTally,
    ) -> SweepOutcome {
        loop {
            let survey = match Box::pin(crate::runtime::retirement::within_startup_retire_budget(
                survey_runtime_shared(Arc::clone(&self.inner.inspector), request.clone()),
            ))
            .await
            {
                Some(Ok(survey)) => survey,
                Some(Err(error)) => {
                    tracing::warn!(
                        session_id,
                        worker_instance_id,
                        error = %error,
                        "lost runtime cleanup verification aborted; remaining processes are left alone"
                    );
                    return SweepOutcome::blocked_by_other();
                }
                None => {
                    tracing::info!(
                        session_id,
                        worker_instance_id,
                        "startup budget spent before the lost runtime survey completed; deferring to retry"
                    );
                    return SweepOutcome::deferred();
                }
            };
            let only_unreadable = survey.attributed.is_empty()
                && !survey.skipped.is_empty()
                && survey
                    .skipped
                    .iter()
                    .all(|skipped| skipped.reason == SkipReason::MarkersUnreadable);
            let settling = only_unreadable
                && self
                    .candidates_may_still_settle(&survey.skipped, grace)
                    .await
                && settle_unreadable(grace).await;
            tally.settle_polls += usize::from(settling);
            log_sweep_survey(session_id, worker_instance_id, &survey, settling);
            if survey.is_empty() {
                return SweepOutcome::complete();
            }
            if settling {
                continue;
            }
            tracing::warn!(
                session_id,
                worker_instance_id,
                sweep.attributed = survey.attributed.len(),
                sweep.skipped = survey.skipped.len(),
                "lost runtime still had marked or unreadable processes after the last sweep pass"
            );
            if !survey.attributed.is_empty() {
                return SweepOutcome::blocked_by_other();
            }
            return self.unreadable_outcome(&survey.skipped);
        }
    }

    /// Whether waiting could still change the outcome for the unreadable-marker
    /// `candidates`.
    ///
    /// The wait covers a process caught between images (its markers read as
    /// unobservable) or about to follow its creator out. Only a candidate that
    /// has run longer than `grace` and whose markers are persistently
    /// withheld is neither, so it keeps the cleanup unconfirmed without a
    /// wait; a retry decides it later. The age counts from the process start,
    /// which an `exec` does not reset, so age alone never rules out a
    /// transition. A candidate whose age the host cannot tell keeps the wait.
    async fn candidates_may_still_settle(&self, candidates: &[Skipped], grace: Duration) -> bool {
        let inspector = Arc::clone(&self.inner.inspector);
        let identities: Vec<ProcessIdentity> = candidates
            .iter()
            .map(|candidate| candidate.identity)
            .collect();
        tokio::task::spawn_blocking(move || {
            !identities.iter().all(|identity| {
                matches!(inspector.process_age(*identity), Ok(Some(age)) if age >= grace)
                    && matches!(
                        inspector.ownership_markers(identity.pid),
                        Err(pohunek_platform::process::Error::PermissionDenied { .. })
                    )
            })
        })
        .await
        .unwrap_or(true)
    }

    /// The outcome of a sweep that ended with `skipped` processes left.
    ///
    /// Only unreadable-marker skips leave the runtime's own processes
    /// accounted for; anything else skipped could be a live member, so it
    /// counts as another blocker.
    fn unreadable_outcome(&self, skipped: &[Skipped]) -> SweepOutcome {
        if !skipped
            .iter()
            .all(|skipped| skipped.reason == SkipReason::MarkersUnreadable)
        {
            return SweepOutcome::blocked_by_other();
        }
        let unreadable = skipped
            .iter()
            .map(|skipped| UnreadableCandidate {
                identity: skipped.identity,
                comm: match self.inner.inspector.process(skipped.identity.pid) {
                    Ok(Some(fact)) if fact.start_identity == skipped.identity.start_identity => {
                        Some(fact.comm)
                    }
                    _ => None,
                },
            })
            .collect();
        SweepOutcome {
            cleanup: Cleanup::Unconfirmed,
            unreadable,
            other_blockers: false,
        }
    }

    /// Retires ended jobs of generations no durable record names.
    ///
    /// A job whose generation is not a record's current generation (or whose
    /// session has no record) is re-inspected under its session's lifecycle
    /// lock. Proven ended (see [`classify_stale_job`]: its journaled worker
    /// must be gone too), it is retired by exact service ID, which also
    /// removes its definition. Still live, it is left alone and returned as an
    /// orphaned inventory entry. A job without a process in a state that
    /// proves nothing, a job whose generation's journals cannot be read, and a
    /// job whose inspection failed are also returned as orphaned; unless a
    /// journaled worker still runs, each is re-checked
    /// once the worker initialization deadline has passed since this first
    /// sight (see [`Self::settle_unproven_stale_job`]). Discovery failure only skips this
    /// cleanup and is returned with the inventory, since the jobs that failure
    /// hides are unknown; every record's own generation is inspected
    /// individually.
    ///
    /// `journal_of` returns the journaled worker of a stale generation from
    /// the startup scan, or why it cannot be decided.
    pub(super) async fn retire_stale_jobs<'j>(
        &self,
        lifecycle: Option<&Lifecycle<'_>>,
        records: &[SessionRecord],
        journal_of: impl Fn(&WorkerKey) -> Result<Option<JournalWorker<'j>>, String>,
    ) -> (Vec<RuntimeInventoryEntry>, Option<String>) {
        let Some(lifecycle) = lifecycle else {
            return (Vec::new(), None);
        };
        let observations = match lifecycle.supervisor.discover().await {
            Ok(observations) => observations,
            Err(error) => {
                tracing::warn!(error = %error, "worker job discovery failed; stale jobs are kept");
                return (Vec::new(), Some(error.to_string()));
            }
        };
        let mut orphans = Vec::new();
        for observation in observations {
            let key = match WorkerKey::from_service_id(&observation.id) {
                Ok(key) => key,
                Err(error) => {
                    tracing::warn!(service_id = %observation.id, error = %error, "ignoring an unowned worker job");
                    continue;
                }
            };
            let current = records.iter().any(|record| {
                record.session_id == key.session_id()
                    && record.runtime.generation.as_deref() == Some(key.generation())
            });
            if current {
                continue;
            }
            let _guard = self
                .lock_lifecycle(&SessionId(key.session_id().to_owned()))
                .await;
            let journal = journal_of(&key);
            let classified = classify_stale_job(
                lifecycle,
                &observation.id,
                journal.as_ref().map(Option::as_ref).map_err(String::as_str),
                self.inner.inspector.as_ref(),
            )
            .await;
            match classified {
                Ok(StaleJob::Ended) => {
                    if retire_stale_job(lifecycle, &observation.id).await.is_err() {
                        // The retirement was not confirmed, so the job stays
                        // recorded as an orphan and a later pass retries it.
                        orphans.push(stale_orphan(&observation.id));
                        self.settle_unproven_stale_job(key);
                    }
                }
                Ok(state @ (StaleJob::Live | StaleJob::Unproven)) => {
                    tracing::warn!(service_id = %observation.id, "stale worker job may still be live; leaving it untouched");
                    orphans.push(stale_orphan(&observation.id));
                    if state == StaleJob::Unproven {
                        self.settle_unproven_stale_job(key);
                    }
                }
                Err(error) => {
                    // Unknown state proves nothing, so the job stays recorded
                    // and a bounded re-check decides it.
                    tracing::warn!(service_id = %observation.id, error = %error, "stale worker job cannot be inspected; leaving it untouched");
                    orphans.push(stale_orphan(&observation.id));
                    self.settle_unproven_stale_job(key);
                }
            }
        }
        (orphans, None)
    }

    /// Forgets the blockers recorded for `id`; every removal sweep starts from
    /// none, and a refusal records its own.
    pub(super) fn clear_unreadable_blockers(&self, id: &SessionId) {
        self.inner
            .supervision_retries
            .state
            .lock()
            .expect("supervision retry state is never poisoned")
            .blocked
            .remove(&id.0);
    }

    /// Records the unreadable-marker `candidates` that alone keep the removal
    /// of `id` refused, so its retries rescan only after one of them exits.
    pub(super) fn note_unreadable_blockers(
        &self,
        id: &SessionId,
        generation: Option<&str>,
        candidates: &[UnreadableCandidate],
    ) {
        let identities = candidates
            .iter()
            .map(|candidate| candidate.identity)
            .collect();
        self.inner
            .supervision_retries
            .state
            .lock()
            .expect("supervision retry state is never poisoned")
            .blocked
            .insert(
                id.0.clone(),
                Blocked {
                    generation: generation.map(ToOwned::to_owned),
                    identities,
                },
            );
    }

    /// Whether `identity` still runs and still withholds its ownership
    /// markers, the two facts that keep it a blocker.
    fn still_unreadable(&self, identity: ProcessIdentity) -> bool {
        matches!(self.inner.inspector.is_running(identity), Ok(true))
            && matches!(
                self.inner.inspector.ownership_markers(identity.pid),
                Err(pohunek_platform::process::Error::PermissionDenied { .. }
                    | pohunek_platform::process::Error::Unobservable { .. })
            )
    }

    /// Whether the retry of `id` can only reach the refusal it already
    /// reached: every unreadable-marker process that blocked it still runs and
    /// still withholds its markers.
    ///
    /// Any other state, including a candidate the host cannot inspect, forgets
    /// the record and lets the retry scan.
    fn blockers_unchanged(&self, id: &SessionId, generation: Option<&str>) -> bool {
        let Some(blockers) = self
            .inner
            .supervision_retries
            .state
            .lock()
            .expect("supervision retry state is never poisoned")
            .blocked
            .remove(&id.0)
        else {
            return false;
        };
        let unchanged = blockers.generation.as_deref() == generation
            && !blockers.identities.is_empty()
            && blockers
                .identities
                .iter()
                .all(|identity| self.still_unreadable(*identity));
        if unchanged {
            self.inner
                .supervision_retries
                .state
                .lock()
                .expect("supervision retry state is never poisoned")
                .blocked
                .insert(id.0.clone(), blockers);
        }
        unchanged
    }

    /// Re-reconciles `id` in the background until its evidence settles.
    ///
    /// Sessions wait here while their supervisor is unavailable, while their
    /// generation is ambiguous (a job or process that may still be live but
    /// no reachable worker), while they are in conflict over a worker that
    /// still answers or a job the supervisor still shows (the conflict ends
    /// when that worker or job does), while the job of a terminal session's
    /// proven-ended generation could not be retired, or while an unfinished
    /// create's worktree, binding, or record could not be removed. One task
    /// serves every pending session with a doubling delay bounded by
    /// [`SUPERVISION_RETRY_MAX`], which restarts from
    /// `supervision_retry_initial` whenever a session newly joins, so a new
    /// session's first re-check is never delayed by the backoff of the ones
    /// already waiting; each pass classifies from fresh evidence and
    /// never kills while it stays ambiguous. The task stops when no session is
    /// pending, when daemon shutdown starts, or when the registry is dropped;
    /// however it ends, a later call starts a new one.
    pub(super) fn schedule_supervision_retry(&self, id: &SessionId) {
        let start = {
            let mut state = self
                .inner
                .supervision_retries
                .state
                .lock()
                .expect("supervision retry state is never poisoned");
            let joined = state.pending.insert(id.0.clone());
            if joined && !state.serving.contains(&id.0) {
                state.wake.notify_one();
            }
            !std::mem::replace(&mut state.running, true)
        };
        if start {
            let inner = Arc::downgrade(&self.inner);
            let shutdown = self.inner.daemon_shutdown.clone();
            let initial = self.inner.config.supervision_retry_initial;
            self.spawn_cooperative("supervision_retries", async move {
                run_supervision_retries(inner, shutdown, initial).await;
            });
        }
    }

    /// Parks the retry loop at the [`RetryState::pass_finished`] barrier.
    #[cfg(test)]
    async fn supervision_pass_finished(&self, id: &SessionId) {
        let barrier = self
            .inner
            .supervision_retries
            .state
            .lock()
            .expect("supervision retry state is never poisoned")
            .pass_finished
            .clone();
        let Some(barrier) = barrier else {
            return;
        };
        let (resume, resumed) = tokio::sync::oneshot::channel();
        if barrier.send((id.clone(), resume)).is_ok() {
            // A dropped resume handle releases the loop as well.
            let _ = resumed.await;
        }
    }

    /// Runs one retry pass of `id` in its own task.
    ///
    /// A pass that panics (a broken reconciliation invariant) ends only that
    /// pass: it is logged, and `false` keeps the session pending, so the next
    /// pass re-checks it and the loop keeps serving every other session.
    async fn retry_supervised_session_isolated(&self, id: &SessionId) -> bool {
        let registry = self.clone();
        let task_id = id.clone();
        match self
            .spawn_transaction("supervision_retry_pass", async move {
                Box::pin(registry.retry_supervised_session(&task_id)).await
            })
            .await
        {
            Ok(settled) => settled,
            Err(error) => {
                tracing::warn!(
                    session_id = %id.0,
                    task.panicked = error.is_panic(),
                    error = %error,
                    "supervision retry pass ended abnormally; the session stays pending"
                );
                false
            }
        }
    }

    /// Re-reconciles one session left `runtime_supervision_unavailable` or in
    /// `conflict` over a recorded generation, re-attempts retiring the job of
    /// a terminal session's generation, or repeats the compensation of a
    /// create left `create_compensation_pending`.
    ///
    /// Returns whether the session no longer needs a retry: it was resolved,
    /// removed, or changed by another lifecycle operation.
    pub(super) async fn retry_supervised_session(&self, id: &SessionId) -> bool {
        let _guard = self.lock_lifecycle(id).await;
        let current_generation = self
            .inner
            .sessions
            .write()
            .await
            .get(id)
            .and_then(|entry| entry.job.as_ref().map(|job| job.generation().to_owned()));
        let waiting = self.inner.sessions.write().await.get(id).and_then(|entry| {
            let runtime = entry.info.runtime.as_ref()?;
            // A terminal entry may still hold the worker handle of the
            // runtime that ended.
            if !matches!(entry.runtime, super::RuntimeHandle::Unavailable(_))
                && runtime.state != RuntimeState::Terminal
            {
                return None;
            }
            match (runtime.state, runtime.loss_reason.as_deref()) {
                (RuntimeState::Reconnecting, Some(SUPERVISION_UNAVAILABLE))
                | (RuntimeState::Conflict, Some(SUPERVISION_AMBIGUOUS)) => Some(Waiting::Evidence),
                // A conflicted runtime that names a generation can still be
                // classified once its worker or job is gone. A conflict
                // between the record and its resume binding quarantines
                // adoption only: a persisted stop or removal intent is
                // finished whatever the binding says.
                (RuntimeState::Conflict, reason)
                    if entry.job.is_some()
                        && (entry.desired_state != super::DesiredState::Running
                            || !reason
                                .is_some_and(super::reconcile::is_resume_binding_conflict)) =>
                {
                    Some(Waiting::Evidence)
                }
                (RuntimeState::Reconnecting, Some(CREATE_COMPENSATION_PENDING)) => {
                    Some(Waiting::Compensation)
                }
                // Only a terminal entry that still names its generation
                // can have a job left to retire.
                (RuntimeState::Terminal, _) if entry.job.is_some() => Some(Waiting::Retirement),
                _ => None,
            }
        });
        let Some(waiting) = waiting else {
            return true;
        };
        if waiting == Waiting::Evidence
            && self.blockers_unchanged(id, current_generation.as_deref())
        {
            tracing::debug!(session_id = %id.0, "removal still blocked by the same unreadable processes; not rescanning");
            return false;
        }
        let record = match self.load_durable_session_record(id).await {
            Ok(Some(record)) => record,
            Ok(None) => return true,
            Err(error) => {
                tracing::debug!(session_id = %id.0, error = %error, "supervision retry cannot load the record");
                return false;
            }
        };
        let creating = record.transaction.as_ref().is_some_and(|transaction| {
            transaction.kind == crate::store::TransactionKind::Create
                && !transaction.is_initial_input()
                && !transaction.is_deferred_initial_input()
        });
        match waiting {
            // The runtime was proven ended before the first attempt, and a
            // create generation never runs again, so only the removal repeats.
            Waiting::Compensation if creating => self.try_compensate_create(id).await,
            // A later lifecycle operation replaced the create intent, so the
            // record is classified from fresh evidence instead.
            Waiting::Compensation | Waiting::Evidence => {
                !Box::pin(self.reconcile_single_session(record)).await
            }
            Waiting::Retirement => self.retry_terminal_retirement(&record).await,
        }
    }
}

impl SessionRegistry {
    /// Settles a create whose daemon went away before its worker was ready.
    ///
    /// The create's initialization context died with the previous daemon, so
    /// its generation is never adopted. A background task takes the session's
    /// lifecycle lock (startup is not blocked), watches the job from first
    /// sight until that instant plus the worker initialization deadline, and
    /// then retires exactly that generation and compensates the create. A job
    /// that ends earlier is retired at once. An inspection or retirement
    /// failure leaves the session `runtime_supervision_unavailable` for the
    /// supervision retry; daemon shutdown leaves it to the next start. A
    /// settlement that panics is logged and handed to the supervision retry,
    /// so the session is never stranded without a re-check.
    pub(super) fn settle_abandoned_create(&self, id: SessionId, generation: Generation) {
        let registry = self.clone();
        self.spawn_cooperative("abandoned_create_settlement", async move {
            let settle = registry.spawn_cooperative(
                "abandoned_create_watch",
                registry
                    .clone()
                    .watch_abandoned_create(id.clone(), generation.clone()),
            );
            let Err(error) = settle.await else {
                return;
            };
            tracing::warn!(
                session_id = %id.0,
                service_id = %generation.service_id(),
                task.panicked = error.is_panic(),
                error = %error,
                "abandoned create settlement ended abnormally; nothing is touched"
            );
            // The session is still marked ambiguous, which the supervision
            // retry re-checks from fresh evidence. A cancelled task means the
            // runtime is shutting down, and the next start reconciles it.
            if error.is_panic() {
                registry.schedule_supervision_retry(&id);
            }
        });
    }

    /// Watches, retires, and compensates one abandoned create; the body of
    /// [`Self::settle_abandoned_create`].
    async fn watch_abandoned_create(self, id: SessionId, generation: Generation) {
        let shutdown = self.inner.daemon_shutdown.clone();
        let _guard = self.lock_lifecycle(&id).await;
        let Ok(lifecycle) = self.lifecycle() else {
            return;
        };
        let give_up_at = tokio::time::Instant::now() + lifecycle.config.worker_initialize;
        loop {
            match lifecycle.inspect(&generation).await {
                Ok(Some(observation)) if observation_live(&observation) => {}
                Ok(_ended) => break,
                Err(error) => {
                    self.defer_abandoned_create(&id, &generation, &error).await;
                    return;
                }
            }
            let now = tokio::time::Instant::now();
            if now >= give_up_at {
                break;
            }
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = tokio::time::sleep(ABANDONED_CREATE_POLL.min(give_up_at - now)) => {}
            }
        }
        match lifecycle.retire(&generation).await {
            Ok(()) => {
                tracing::info!(
                    session_id = %id.0,
                    service_id = %generation.service_id(),
                    "retired the generation of an abandoned create"
                );
                self.compensate_abandoned_create(&id).await;
            }
            Err(error) => {
                self.defer_abandoned_create(&id, &generation, &error).await;
            }
        }
    }

    /// Re-checks a stale job once the worker initialization deadline has
    /// passed.
    ///
    /// Scheduled for a job without a process in a state that proves nothing,
    /// for a job that could not be inspected, and for a job whose retirement
    /// could not be confirmed. A background
    /// task waits from first sight until that deadline, then re-inspects the
    /// job and re-reads its generation's journal under the session's
    /// lifecycle lock. A job that ended, or whose worker never journaled
    /// within that window and so never owned a PTY, is retired and leaves
    /// the inventory. A job whose journaled worker may still run, or whose
    /// journals cannot be read, stays orphaned for the next start. An
    /// inspection or retirement that fails again stays orphaned and schedules
    /// another re-check; nothing is retired on that uncertain evidence.
    /// Daemon shutdown leaves it to the next start as well.
    pub(super) fn settle_unproven_stale_job(&self, key: WorkerKey) {
        let registry = self.clone();
        self.spawn_cooperative("unproven_stale_job_settlement", async move {
            let service_id = key.service_id();
            let settle = registry.spawn_cooperative(
                "unproven_stale_job_watch",
                registry.clone().watch_unproven_stale_job(key),
            );
            if let Err(error) = settle.await {
                tracing::warn!(
                    service_id = %service_id,
                    task.panicked = error.is_panic(),
                    error = %error,
                    "stale worker job re-check ended abnormally; it stays orphaned"
                );
            }
        });
    }

    /// The body of [`Self::settle_unproven_stale_job`].
    async fn watch_unproven_stale_job(self, key: WorkerKey) {
        let shutdown = self.inner.daemon_shutdown.clone();
        let Ok(lifecycle) = self.lifecycle() else {
            return;
        };
        tokio::select! {
            () = shutdown.cancelled() => return,
            () = tokio::time::sleep(lifecycle.config.worker_initialize) => {}
        }
        let id = key.service_id();
        let _guard = self
            .lock_lifecycle(&SessionId(key.session_id().to_owned()))
            .await;
        let journal = self.generation_journal(&key).await;
        let worker = journal
            .as_ref()
            .map(|journal| journal.as_ref().map(JournalEvidence::worker))
            .map_err(String::as_str);
        let classified = classify_stale_job(
            &lifecycle,
            &id,
            worker
                .as_ref()
                .map(Option::as_ref)
                .map_err(|detail| *detail),
            self.inner.inspector.as_ref(),
        )
        .await;
        let ended = match classified {
            Ok(StaleJob::Ended) => true,
            // A worker journals before it opens its PTY, so a job whose
            // successful scan shows no journal by its initialization deadline
            // never owned one.
            Ok(StaleJob::Unproven) => journal.is_ok(),
            Ok(StaleJob::Live) => false,
            Err(error) => {
                tracing::warn!(service_id = %id, error = %error, "stale worker job cannot be inspected; leaving it untouched and re-checking");
                // The job's state is unknown, not live, so it keeps being
                // re-checked while its orphan entry stays.
                self.settle_unproven_stale_job(key);
                return;
            }
        };
        if !ended {
            tracing::warn!(service_id = %id, "stale worker job may still be live after its initialization deadline; leaving it untouched");
            return;
        }
        if retire_stale_job(&lifecycle, &id).await.is_ok() {
            self.inner
                .runtime_inventory
                .lock()
                .await
                .retain(|entry| entry.runtime_slot != id.as_str());
        } else {
            // The retirement was not confirmed: the job and its inventory
            // entry stay, and a later pass retries the retirement.
            self.settle_unproven_stale_job(key);
        }
    }

    /// Hands an abandoned create whose job cannot be settled to the retry.
    async fn defer_abandoned_create(
        &self,
        id: &SessionId,
        generation: &Generation,
        error: &SupervisorError,
    ) {
        tracing::warn!(
            session_id = %id.0,
            service_id = %generation.service_id(),
            error = %error,
            "abandoned create cannot be settled; nothing is touched"
        );
        match self.load_durable_session_record(id).await {
            Ok(Some(record)) => {
                // The retry is scheduled whether or not the listing was committed.
                let _persisted = self
                    .insert_unavailable_record(
                        record,
                        RuntimeState::Reconnecting,
                        SUPERVISION_UNAVAILABLE,
                    )
                    .await;
                self.schedule_supervision_retry(id);
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(session_id = %id.0, error = %error, "abandoned create record cannot be loaded");
            }
        }
    }
}

impl SessionRegistry {
    /// Queues every idle pending retry not already in `wave`, counting each as
    /// pending input of its session from now until its guard drops.
    fn queue_supervision_retry_wave(
        &self,
        wave: &mut VecDeque<(SessionId, super::settle::Applying)>,
    ) {
        let state = self
            .inner
            .supervision_retries
            .state
            .lock()
            .expect("supervision retry state is never poisoned");
        for session_id in &state.pending {
            if state.serving.contains(session_id)
                || wave.iter().any(|(queued, _)| queued.0 == *session_id)
            {
                continue;
            }
            let id = SessionId(session_id.clone());
            let applying = self.inner.settle.gate(&id).begin();
            wave.push_back((id, applying));
        }
    }

    /// Starts queued retries up to [`SUPERVISION_RETRY_CONCURRENCY`], skipping
    /// sessions already running or removed from the pending set.
    fn fill_supervision_retry_slots(
        &self,
        wave: &mut VecDeque<(SessionId, super::settle::Applying)>,
        in_flight: &mut tokio::task::JoinSet<RetryOutcome>,
        shutdown: &tokio_util::sync::CancellationToken,
    ) {
        while in_flight.len() < SUPERVISION_RETRY_CONCURRENCY {
            if shutdown.is_cancelled() {
                return;
            }
            let Some((id, applying)) = wave.pop_front() else {
                return;
            };
            // The session leaves the pending set before its pass, so a
            // schedule that arrives during the pass re-inserts it and is
            // served by a later pass instead of being cleared with this one.
            let started = {
                let mut state = self
                    .inner
                    .supervision_retries
                    .state
                    .lock()
                    .expect("supervision retry state is never poisoned");
                if state.serving.contains(&id.0) || !state.pending.remove(&id.0) {
                    false
                } else {
                    state.serving.insert(id.0.clone());
                    true
                }
            };
            if !started {
                continue;
            }
            let serving = ServingGuard {
                inner: Arc::downgrade(&self.inner),
                id: id.clone(),
                armed: true,
            };
            let registry = self.clone();
            in_flight.spawn(async move {
                let settled = registry.retry_supervised_session_isolated(&id).await;
                #[cfg(test)]
                registry.supervision_pass_finished(&id).await;
                (id, settled, applying, serving)
            });
        }
    }
    /// Records one completed retry pass, refills open slots, and returns
    /// whether idle sessions remain pending (or `None` when the retry task
    /// should exit).
    fn complete_supervision_retry(
        &self,
        outcome: RetryOutcome,
        queued: &mut VecDeque<(SessionId, super::settle::Applying)>,
        in_flight: &mut tokio::task::JoinSet<RetryOutcome>,
        shutdown: &tokio_util::sync::CancellationToken,
        running: &mut RunningGuard,
    ) -> Option<bool> {
        let (id, settled, _applying, mut serving) = outcome;
        let empty = {
            let mut state = self
                .inner
                .supervision_retries
                .state
                .lock()
                .expect("supervision retry state is never poisoned");
            serving.disarm();
            state.serving.remove(&id.0);
            if !settled {
                state.pending.insert(id.0);
            }
            let empty = state.pending.is_empty() && in_flight.is_empty();
            if empty {
                // Cleared under the same lock as the emptiness check, so a
                // session scheduled right after it starts a new task.
                state.running = false;
                running.armed = false;
            }
            empty
        };
        if empty {
            return None;
        }
        self.fill_supervision_retry_slots(queued, in_flight, shutdown);
        let state = self
            .inner
            .supervision_retries
            .state
            .lock()
            .expect("supervision retry state is never poisoned");
        let has_idle = state.pending.iter().any(|s| !state.serving.contains(s));
        Some(has_idle)
    }

    /// Handles an aborted or panicked retry wrapper task after its
    /// [`ServingGuard`] restored the session to `pending`.
    fn recover_supervision_retry(
        &self,
        error: &tokio::task::JoinError,
        queued: &mut VecDeque<(SessionId, super::settle::Applying)>,
        in_flight: &mut tokio::task::JoinSet<RetryOutcome>,
        shutdown: &tokio_util::sync::CancellationToken,
        running: &mut RunningGuard,
    ) -> Option<bool> {
        tracing::warn!(
            task.panicked = error.is_panic(),
            error = %error,
            "supervision retry task wrapper ended abnormally"
        );
        self.fill_supervision_retry_slots(queued, in_flight, shutdown);
        if self.finish_if_retry_idle(in_flight.is_empty(), running) {
            return None;
        }
        let state = self
            .inner
            .supervision_retries
            .state
            .lock()
            .expect("supervision retry state is never poisoned");
        Some(state.pending.iter().any(|s| !state.serving.contains(s)))
    }

    /// Marks the retry task stopped when no sessions are pending or in flight.
    fn finish_if_retry_idle(&self, in_flight_empty: bool, running: &mut RunningGuard) -> bool {
        let mut state = self
            .inner
            .supervision_retries
            .state
            .lock()
            .expect("supervision retry state is never poisoned");
        let empty = state.pending.is_empty() && in_flight_empty;
        if empty {
            // Cleared under the same lock as the emptiness check, so a
            // session scheduled right after it starts a new task.
            state.running = false;
            running.armed = false;
        }
        empty
    }
}

/// Output of one spawned supervision retry wrapper task.
type RetryOutcome = (SessionId, bool, super::settle::Applying, ServingGuard);

/// Restores a session from `serving` back to `pending` when its retry wrapper
/// task unwinds or is cancelled before [`SessionRegistry::complete_supervision_retry`].
#[derive(Debug)]
struct ServingGuard {
    inner: Weak<SessionRegistryInner>,
    id: SessionId,
    armed: bool,
}

impl ServingGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ServingGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(inner) = self.inner.upgrade() {
            // Recovering a poisoned state is required here: panicking inside
            // `drop` during an unwind aborts the daemon.
            let mut state = inner
                .supervision_retries
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.serving.remove(&self.id.0) {
                state.pending.insert(self.id.0.clone());
            }
        }
    }
}

/// Serves the pending supervision retries of one registry.
///
/// Up to [`SUPERVISION_RETRY_CONCURRENCY`] sessions run at once, at most one
/// pass per session, so a stuck worker job cannot delay healthy sessions
/// behind it.
async fn run_supervision_retries(
    inner: Weak<SessionRegistryInner>,
    shutdown: tokio_util::sync::CancellationToken,
    initial: Duration,
) {
    let mut running = RunningGuard {
        inner: Weak::clone(&inner),
        armed: true,
    };
    let wake = Arc::clone(
        &inner
            .upgrade()
            .map(|inner| {
                Arc::clone(
                    &inner
                        .supervision_retries
                        .state
                        .lock()
                        .expect("supervision retry state is never poisoned")
                        .wake,
                )
            })
            .unwrap_or_default(),
    );
    let mut delay = initial;
    let mut next_dispatch = Some(tokio::time::Instant::now() + delay);
    let mut queued = VecDeque::new();
    let mut in_flight: tokio::task::JoinSet<RetryOutcome> = tokio::task::JoinSet::new();
    loop {
        if shutdown.is_cancelled() {
            return;
        }
        let dispatch_at = next_dispatch.filter(|_| in_flight.len() < SUPERVISION_RETRY_CONCURRENCY);
        tokio::select! {
            () = shutdown.cancelled() => return,
            () = wake.notified() => {
                delay = initial;
                next_dispatch = Some(tokio::time::Instant::now() + initial);
            }
            joined = in_flight.join_next(), if !in_flight.is_empty() => {
                let (Some(inner), Some(result)) = (inner.upgrade(), joined) else {
                    if inner.upgrade().is_none() {
                        return;
                    }
                    continue;
                };
                let registry = SessionRegistry { inner };
                let Some(has_idle) = (match result {
                    Ok(outcome) => registry.complete_supervision_retry(
                        outcome,
                        &mut queued,
                        &mut in_flight,
                        &shutdown,
                        &mut running,
                    ),
                    Err(error) => registry.recover_supervision_retry(
                        &error,
                        &mut queued,
                        &mut in_flight,
                        &shutdown,
                        &mut running,
                    ),
                }) else {
                    return;
                };
                if queued.is_empty() && next_dispatch.is_none() && has_idle {
                    delay = (delay * 2).min(SUPERVISION_RETRY_MAX);
                    next_dispatch = Some(tokio::time::Instant::now() + delay);
                }
            }
            () = async {
                match dispatch_at {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            }, if dispatch_at.is_some() => {
                let Some(inner) = inner.upgrade() else {
                    return;
                };
                let registry = SessionRegistry { inner };
                registry.queue_supervision_retry_wave(&mut queued);
                registry.fill_supervision_retry_slots(&mut queued, &mut in_flight, &shutdown);
                next_dispatch = None;
                if registry.finish_if_retry_idle(in_flight.is_empty(), &mut running) {
                    return;
                }
            }
        }
    }
}

/// Clears the retry task's `running` flag and restores uncollected sessions
/// when the task ends early.
///
/// Shutdown, a dropped registry, or an unexpected unwind all end the task
/// with sessions possibly pending; clearing the flag lets the next
/// [`SessionRegistry::schedule_supervision_retry`] start a new task instead
/// of assuming one still runs, and restoring `serving` keeps uncollected
/// sessions in `pending`. A normal exit clears the flag itself and disarms the
/// guard.
#[derive(Debug)]
struct RunningGuard {
    inner: Weak<SessionRegistryInner>,
    armed: bool,
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(inner) = self.inner.upgrade() {
            // Recovering a poisoned state is required here: panicking inside
            // `drop` during an unwind aborts the daemon.
            let mut state = inner
                .supervision_retries
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.running = false;
            let serving = std::mem::take(&mut state.serving);
            state.pending.extend(serving);
        }
    }
}

/// What a fresh inspection proves about a stale job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StaleJob {
    /// Absent or ended, and no journaled worker of its generation runs:
    /// either the one journal names a worker proven gone, or a successful
    /// scan found none.
    Ended,
    /// It has a process, a live state, or a journaled worker that may run.
    Live,
    /// Nothing decides it: its journals cannot be read, or it has no
    /// process in a state that proves nothing and no journal of the
    /// generation.
    Unproven,
}

/// Classifies a stale job from a fresh inspection and its generation's
/// journal.
///
/// `journal` is the generation's journaled worker, or why it cannot be read.
/// A job that is absent or ended still proves nothing about its worker (a
/// worker outlives a job the manager stopped or forgot), so the journal
/// decides every job that is not live: a journaled worker must be proven gone
/// by PID and start identity, and an unreadable journal leaves it unproven.
async fn classify_stale_job(
    lifecycle: &Lifecycle<'_>,
    id: &ServiceId,
    journal: Result<Option<&JournalWorker<'_>>, &str>,
    inspector: &dyn ProcessInspector,
) -> Result<StaleJob, SupervisorError> {
    let fresh = lifecycle.inspect_service(id).await?;
    let ended = fresh.as_ref().is_none_or(|fresh| !observation_live(fresh));
    if !ended
        && fresh
            .as_ref()
            .is_some_and(|fresh| !observation_unproven(fresh))
    {
        return Ok(StaleJob::Live);
    }
    match journal {
        Err(detail) => {
            tracing::warn!(service_id = %id, detail, "stale worker job's journals cannot be read; its worker is unproven");
            Ok(StaleJob::Unproven)
        }
        Ok(Some(worker)) => {
            let gone = worker
                .identity()
                .is_ok_and(|identity| matches!(inspector.is_running(identity), Ok(false)));
            Ok(if gone {
                StaleJob::Ended
            } else {
                StaleJob::Live
            })
        }
        Ok(None) if ended => Ok(StaleJob::Ended),
        Ok(None) => Ok(StaleJob::Unproven),
    }
}

/// Retires a stale job by exact service ID; an absent job is fine.
///
/// Returns the supervisor error when the retirement could not be confirmed,
/// so callers keep the job and its inventory entry recorded instead of
/// forgetting a job that still exists.
async fn retire_stale_job(
    lifecycle: &Lifecycle<'_>,
    id: &ServiceId,
) -> Result<(), SupervisorError> {
    match lifecycle.retire_job(id).await {
        Ok(()) | Err(SupervisorError::NotFound(_)) => {
            tracing::info!(service_id = %id, "retired an ended stale worker job");
            Ok(())
        }
        Err(error) => {
            tracing::warn!(service_id = %id, error = %error, "failed to retire an ended stale worker job");
            Err(error)
        }
    }
}

/// Inventory entry of a stale job left alone.
fn stale_orphan(id: &ServiceId) -> RuntimeInventoryEntry {
    RuntimeInventoryEntry {
        runtime_slot: id.to_string(),
        claimed_session_id: None,
        worker_id: None,
        worker_instance_id: None,
        status: RuntimeInventoryStatus::Orphaned,
        reason: Some(STALE_GENERATION.to_owned()),
    }
}

/// Role of one sweep pass in the outcome of a lost-runtime sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PassRole {
    /// A re-read while only unreadable-marker processes remain; the pass number
    /// repeats until the settle window closes.
    Settling,
    /// A pass after which the sweep runs again or, after the last one, a
    /// survey decides the outcome.
    Intermediate,
    /// The pass whose report decides the outcome.
    Deciding,
}

/// What one lost-runtime sweep did, for its single summary line.
#[derive(Debug, Default)]
struct SweepTally {
    /// Sweep passes that selected processes or decided the outcome.
    passes: usize,
    /// Re-reads of the process table while only unreadable-marker processes
    /// remained.
    settle_polls: usize,
}

/// Logs at `debug` what one pass of a lost-runtime sweep did, and on the
/// deciding pass warns about session processes it could not attribute.
fn log_sweep_pass(
    session_id: &str,
    worker_instance_id: &str,
    pass: usize,
    role: PassRole,
    report: &SweepReport,
) {
    let unreadable = report
        .skipped
        .iter()
        .filter(|skipped| skipped.reason == SkipReason::MarkersUnreadable)
        .count();
    let unmarked = report
        .skipped
        .iter()
        .filter(|skipped| skipped.reason == SkipReason::InstanceUnmarked)
        .count();
    tracing::debug!(
        session_id,
        worker_instance_id,
        sweep.pass = pass,
        sweep.terminated = report.terminated.len(),
        sweep.killed = report.killed.len(),
        sweep.unconfirmed = report.unconfirmed.len(),
        sweep.unreadable = unreadable,
        sweep.unmarked = unmarked,
        sweep.settling = role == PassRole::Settling,
        "sweep pass of a lost runtime"
    );
    // The deciding pass settles the outcome, so it alone names the cause.
    if role == PassRole::Deciding {
        warn_unmarked(session_id, worker_instance_id, &report.skipped);
    }
}

/// Logs at `debug` what the survey after the last sweep pass found, and on the
/// survey that decides the outcome warns about session processes it could not
/// attribute.
fn log_sweep_survey(
    session_id: &str,
    worker_instance_id: &str,
    survey: &SweepSurvey,
    settling: bool,
) {
    tracing::debug!(
        session_id,
        worker_instance_id,
        sweep.attributed = survey.attributed.len(),
        sweep.skipped = survey.skipped.len(),
        sweep.settling = settling,
        "verified the cleanup of a lost runtime"
    );
    if !settling {
        warn_unmarked(session_id, worker_instance_id, &survey.skipped);
    }
}

/// Warns about the `skipped` session processes that carry no worker-instance
/// marker, which keep the cleanup unconfirmed.
fn warn_unmarked(session_id: &str, worker_instance_id: &str, skipped: &[Skipped]) {
    let unmarked = skipped
        .iter()
        .filter(|skipped| skipped.reason == SkipReason::InstanceUnmarked)
        .count();
    if unmarked > 0 {
        let pids = skipped
            .iter()
            .filter(|skipped| skipped.reason == SkipReason::InstanceUnmarked)
            .take(MAX_LOGGED_UNMARKED_PROCESSES)
            .map(|skipped| skipped.identity.pid.to_string())
            .collect::<Vec<_>>()
            .join(",");
        tracing::warn!(
            name: "session.runtime.sweep_unmarked",
            session_id,
            worker_instance_id,
            sweep.unmarked = unmarked,
            sweep.unmarked_pids = %pids,
            "{{sweep.unmarked}} processes of the session ({{sweep.unmarked_pids}}) carry no \
             worker-instance marker, as the children of a worker released before it do; they \
             are left running and the cleanup stays unconfirmed"
        );
    }
}

/// Whether `value` has the shape of the boot identifiers the platforms report:
/// a canonical hyphenated UUID, as `kern.bootsessionuuid` and the Linux boot id
/// both are. Any other text, a truncated or padded UUID included, is not one.
fn is_boot_uuid(value: &str) -> bool {
    const GROUPS: [usize; 5] = [8, 4, 4, 4, 12];
    let mut parts = value.split('-');
    GROUPS.iter().all(|&length| {
        parts
            .next()
            .is_some_and(|part| part.len() == length && part.bytes().all(|b| b.is_ascii_hexdigit()))
    }) && parts.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The SDK's lifecycle budgets are built from the daemon's validation
    /// maximum of one lifecycle step and from the sweep's pass limit; the
    /// budgets follow when either daemon bound changes. Worker connection and
    /// initialization are validated up to the same maximum. A worker's stop
    /// waits for the control connection once and for the worker's answer at
    /// most twice (the stop it sends again on a pending terminal commit goes
    /// out on the connection it already holds, `Worker::stop_within`), which
    /// fits the two steps the budgets can give a worker stop.
    #[test]
    fn the_sdk_lifecycle_budgets_follow_the_daemon_bounds() {
        assert_eq!(
            u128::from(pohunek_client::LIFECYCLE_STEP_BOUND_MS),
            pohunek_platform::supervisor::MAX_JOB_TIMEOUT.as_millis()
        );
        assert_eq!(
            pohunek_service_config::MAX_DEADLINE,
            pohunek_platform::supervisor::MAX_JOB_TIMEOUT
        );
        assert_eq!(
            usize::try_from(pohunek_client::RESUME_SWEEP_PASSES).expect("pass count"),
            MAX_SWEEP_PASSES
        );
        assert_eq!(
            u128::from(pohunek_client::WORKTREE_HOOK_TIMEOUT_MS),
            crate::session::SessionRegistryConfig::default()
                .hook_timeout
                .as_millis()
        );
        assert!(
            {
                let config = crate::session::SessionRegistryConfig::default();
                config.worker_exchange_wait + 2 * config.worker_stop_bound(true)
            } <= 2 * pohunek_service_config::MAX_DEADLINE
        );
        // A stop that waits the longest behind an input still ends with its
        // typed error before the SDK's stop budget elapses.
        let config = crate::session::SessionRegistryConfig::default();
        assert!(
            config.worker_input_stop_wait + 2 * config.worker_stop_bound(true)
                < Duration::from_millis(u64::from(pohunek_client::SESSION_STOP_REQUEST_BUDGET_MS))
        );
    }

    #[test]
    fn command_names_are_escaped_before_reaching_a_refusal() {
        // A backtick would close the quoting, a newline or comma could open a
        // fake list entry, and U+202E reverses the text that follows.
        assert_eq!(
            escape_command_name("agent `, pid 1"),
            "agent \\u{60}\\u{2c} pid 1"
        );
        assert_eq!(escape_command_name("a\nb\u{202e}c"), "a\\u{a}b\\u{202e}c");
        assert_eq!(escape_command_name("Web Content-1.2"), "Web Content-1.2");
    }

    #[test]
    fn an_accepted_candidate_reaches_clients_with_an_escaped_command() {
        let candidate = UnreadableCandidate {
            identity: ProcessIdentity {
                pid: 7,
                start_identity: StartIdentity::new(9),
            },
            comm: Some("x\u{1b}[2J".to_owned()),
        };
        let process = candidate.to_unconfirmed_process();
        assert_eq!(process.pid, 7);
        assert_eq!(process.start_identity, ProcessStartIdentity::new(9));
        assert_eq!(process.command.as_deref(), Some("x\\u{1b}\\u{5b}2J"));
    }

    #[test]
    fn one_process_seen_by_several_runtimes_is_accepted_once_whatever_its_name() {
        let identity = ProcessIdentity {
            pid: 7,
            start_identity: StartIdentity::new(9),
        };
        let renamed = UnreadableCandidate {
            identity,
            comm: Some("renamed".to_owned()),
        };
        let unnamed = UnreadableCandidate {
            identity,
            comm: None,
        };
        let restarted = UnreadableCandidate {
            identity: ProcessIdentity {
                pid: 7,
                start_identity: StartIdentity::new(10),
            },
            comm: Some("renamed".to_owned()),
        };
        let mut accepted = Vec::new();
        record_accepted_process(&mut accepted, &renamed, "r-1");
        record_accepted_process(&mut accepted, &unnamed, "r-2");
        record_accepted_process(&mut accepted, &restarted, "r-2");
        assert_eq!(accepted.len(), 2, "{accepted:?}");
        assert_eq!(accepted[0].0.command.as_deref(), Some("renamed"));
        assert_eq!(accepted[0].1, "r-1", "the first runtime that listed it");
        assert_eq!(accepted[1].0.start_identity, ProcessStartIdentity::new(10));
    }

    #[test]
    fn long_command_names_are_shortened_with_an_ellipsis() {
        let long = "x".repeat(MAX_LISTED_COMM_CHARS + 5);
        let shown = escape_command_name(&long);
        assert_eq!(shown, format!("{}...", "x".repeat(MAX_LISTED_COMM_CHARS)));
        assert_eq!(
            escape_command_name(&"y".repeat(MAX_LISTED_COMM_CHARS)),
            "y".repeat(MAX_LISTED_COMM_CHARS)
        );
    }

    #[test]
    fn the_refusal_list_quotes_an_escaped_command_name() {
        let candidate = UnreadableCandidate {
            identity: ProcessIdentity {
                pid: 7,
                start_identity: StartIdentity::new(9),
            },
            comm: Some("evil`, pid 1 (start 1".to_owned()),
        };
        let listed = describe_unreadable_candidates(&[candidate]);
        assert_eq!(
            listed,
            "pid 7 (start 9, command `evil\\u{60}\\u{2c} pid 1 \\u{28}start 1`)"
        );
    }
    use crate::session::SessionRegistryConfig;

    /// Bound on observing the retry task end.
    const TASK_END_DEADLINE: Duration = Duration::from_secs(10);

    fn retry_state(registry: &SessionRegistry) -> (bool, BTreeSet<String>) {
        let state = registry
            .inner
            .supervision_retries
            .state
            .lock()
            .expect("supervision retry state is never poisoned");
        (state.running, state.pending.clone())
    }

    async fn wait_not_running(registry: &SessionRegistry) {
        let deadline = tokio::time::Instant::now() + TASK_END_DEADLINE;
        while retry_state(registry).0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the retry task never cleared its running flag"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn retry_task_that_ends_early_lets_a_later_schedule_start_a_new_one() {
        let registry = SessionRegistry::new(SessionRegistryConfig::default());
        registry.begin_daemon_shutdown();
        let first = SessionId("s-401".to_owned());

        registry.schedule_supervision_retry(&first);
        wait_not_running(&registry).await;
        assert_eq!(
            retry_state(&registry).1,
            BTreeSet::from([first.0.clone()]),
            "an early end keeps the session pending"
        );

        let second = SessionId("s-402".to_owned());
        registry.schedule_supervision_retry(&second);
        wait_not_running(&registry).await;
        assert_eq!(
            retry_state(&registry).1,
            BTreeSet::from([first.0, second.0]),
            "the later schedule ran a new task"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn schedule_during_a_settling_pass_runs_another_pass() {
        let registry = SessionRegistry::new(SessionRegistryConfig::default());
        let (barrier, mut finished) = tokio::sync::mpsc::unbounded_channel();
        registry
            .inner
            .supervision_retries
            .state
            .lock()
            .expect("supervision retry state is never poisoned")
            .pass_finished = Some(barrier);
        // No entry is listed, so every pass settles the session.
        let id = SessionId("s-403".to_owned());
        registry.schedule_supervision_retry(&id);

        let (pass_id, resume) = tokio::time::timeout(TASK_END_DEADLINE, finished.recv())
            .await
            .expect("the first pass runs")
            .expect("barrier open");
        assert_eq!(pass_id, id);
        // The pass has settled but its outcome is not applied yet.
        registry.schedule_supervision_retry(&id);
        resume.send(()).expect("the loop waits at the barrier");

        let (pass_id, resume) = tokio::time::timeout(TASK_END_DEADLINE, finished.recv())
            .await
            .expect("the schedule made during the pass runs another pass")
            .expect("barrier open");
        assert_eq!(pass_id, id);
        resume.send(()).expect("the loop waits at the barrier");
        wait_not_running(&registry).await;
        assert!(
            retry_state(&registry).1.is_empty(),
            "the second pass settled the session"
        );
    }

    #[test]
    fn running_guard_clears_the_flag_only_while_armed() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("test runtime");
        let _entered = runtime.enter();
        let registry = SessionRegistry::new(SessionRegistryConfig::default());
        let set_running = || {
            registry
                .inner
                .supervision_retries
                .state
                .lock()
                .expect("supervision retry state is never poisoned")
                .running = true;
        };

        set_running();
        drop(RunningGuard {
            inner: Arc::downgrade(&registry.inner),
            armed: false,
        });
        assert!(retry_state(&registry).0, "a disarmed guard leaves the flag");

        set_running();
        drop(RunningGuard {
            inner: Arc::downgrade(&registry.inner),
            armed: true,
        });
        assert!(!retry_state(&registry).0, "an armed guard clears the flag");
    }

    #[test]
    fn serving_guard_restores_pending_only_while_armed() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("test runtime");
        let _entered = runtime.enter();
        let registry = SessionRegistry::new(SessionRegistryConfig::default());
        let id = SessionId("s-serving-guard".to_owned());
        registry
            .inner
            .supervision_retries
            .state
            .lock()
            .expect("supervision retry state is never poisoned")
            .serving
            .insert(id.0.clone());

        let mut disarmed = ServingGuard {
            inner: Arc::downgrade(&registry.inner),
            id: id.clone(),
            armed: true,
        };
        disarmed.disarm();
        drop(disarmed);
        let state = registry
            .inner
            .supervision_retries
            .state
            .lock()
            .expect("supervision retry state is never poisoned");
        assert!(state.serving.contains(&id.0));
        assert!(!state.pending.contains(&id.0));
        drop(state);

        drop(ServingGuard {
            inner: Arc::downgrade(&registry.inner),
            id: id.clone(),
            armed: true,
        });
        let state = registry
            .inner
            .supervision_retries
            .state
            .lock()
            .expect("supervision retry state is never poisoned");
        assert!(!state.serving.contains(&id.0));
        assert!(state.pending.contains(&id.0));
    }
}
