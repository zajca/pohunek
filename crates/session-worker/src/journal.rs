//! Persists the worker-owned runtime journal atomically.

// Rust guideline compliant 2026-10-12

use std::fmt::{Debug, Formatter};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::task::JoinHandle;
use tokio_util::task::TaskTracker;

use pohunek_platform::filesystem::{AtomicReplaceError, TrustedDir};
use pohunek_worker_protocol::{BackgroundSnapshot, ClaimOrigin, ReportedSession};
use serde::{Deserialize, Serialize};

/// Process that reported a background snapshot.
///
/// The pid and start identity name the reporting process, so a release or a
/// session start can be matched to the owner. A snapshot from any process of
/// the managed PTY tree belongs to that process alone. `Debug` redacts both
/// fields, so the owner reaches no log or debug output.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundOwner {
    /// Reporting process identifier.
    pub pid: u32,
    /// Reporting process start identity, as the decimal string the journal stores.
    pub start_identity: String,
}

impl Debug for BackgroundOwner {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackgroundOwner")
            .field("pid", &"[REDACTED]")
            .field("start_identity", &"[REDACTED]")
            .finish()
    }
}

/// The service-manager process that held the worker, as the worker saw it at
/// initialization.
///
/// Valid only within the journal's `boot_identity`. A daemon that finds this
/// process gone while the boot is unchanged knows the manager that held the
/// worker is lost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerManager {
    /// Service-manager process identifier.
    pub pid: u32,
    /// Service-manager process start identity, as the decimal string the
    /// journal stores.
    pub start_identity: String,
}

/// Worker journal schema this crate writes and the daemon reads as current.
pub const JOURNAL_SCHEMA_VERSION: u32 = 4;
/// Owner-only directory permissions.
const PRIVATE_DIR_MODE: u32 = 0o700;
/// Owner-only journal permissions.
const PRIVATE_FILE_MODE: u32 = 0o600;
/// Maximum serialized journal size accepted from disk.
///
/// Runtime journals contain bounded session metadata; one MiB leaves ample
/// schema growth room while preventing unbounded allocation from a replaced file.
const MAX_JOURNAL_BYTES: usize = 1024 * 1024;

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Durable worker-journal failure.
#[derive(Debug, thiserror::Error)]
pub enum JournalError {
    /// A journal path has no parent.
    #[error("journal path has no parent: {}", path.display())]
    MissingParent {
        /// Invalid path.
        path: PathBuf,
    },
    /// A path has an unsafe filesystem type or owner/mode.
    #[error("unsafe worker journal path {}: {reason}", path.display())]
    UnsafePath {
        /// Rejected path.
        path: PathBuf,
        /// Rejection reason.
        reason: &'static str,
    },
    /// A journal filesystem operation failed.
    #[error("journal filesystem operation failed for {}: {source}", path.display())]
    Io {
        /// Affected path.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Journal JSON is invalid.
    #[error("worker journal {} is corrupt: {source}", path.display())]
    Corrupt {
        /// Corrupt journal path.
        path: PathBuf,
        /// JSON parsing error.
        source: serde_json::Error,
    },
    /// The journal was written under a schema this build does not read.
    #[error(
        "worker journal {} has schema {found}; this build reads schema {supported}",
        path.display()
    )]
    UnsupportedSchema {
        /// Journal path.
        path: PathBuf,
        /// Schema version recorded in the journal.
        found: u32,
        /// Schema version this build reads.
        supported: u32,
    },
    /// Journal serialization failed.
    #[error("worker journal serialization failed: {0}")]
    Serialize(serde_json::Error),
    /// A trusted descriptor-relative filesystem operation failed.
    #[error("trusted worker journal operation failed: {0}")]
    TrustedFilesystem(#[from] pohunek_platform::filesystem::FsError),
    /// Atomic journal replacement failed before or after its commit point.
    #[error("atomic worker journal replacement failed: {0}")]
    AtomicReplace(#[from] AtomicReplaceError),
}

impl JournalError {
    /// Reports whether the journal rename committed before durability failed.
    #[must_use]
    pub fn committed_durability_uncertain(&self) -> bool {
        matches!(
            self,
            Self::AtomicReplace(AtomicReplaceError::CommittedDurabilityUncertain(_))
        )
    }
}

/// Durable worker runtime phase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimePhase {
    /// Socket is ready but no initialization was accepted.
    Bootstrap,
    /// Initialization was accepted and PTY setup is running.
    Starting,
    /// PTY and child are live.
    Live,
    /// Child exited and final state is retained.
    Terminal,
    /// Initialization was never received before the deadline.
    NeverInitialized,
    /// Runtime failed after bootstrap.
    Faulted,
}

/// Retained OS process identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildIdentity {
    /// Numeric process identifier.
    pub pid: u32,
    /// Process group leader.
    pub process_group: i32,
    /// Platform process start identity.
    pub start_identity: String,
}

/// Terminal child outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeOutcome {
    /// Process exit code when available.
    pub exit_code: Option<i32>,
    /// Signal name when available.
    pub signal: Option<String>,
    /// Whether the process succeeded.
    pub success: bool,
    /// RFC 3339 terminal timestamp.
    pub exited_at: String,
    /// Worker-classified terminal reason.
    pub reason: String,
    /// Whether the PTY output was force-closed before it reached EOF.
    ///
    /// A journal without the field, as a previous release's worker writes
    /// it, reads as `false`. A previous release's daemon ignores the field:
    /// its journal reader rejects only an unknown schema version, never an
    /// unknown field.
    #[serde(default)]
    pub output_forced_closed: bool,
}

/// Immutable launch provider identity.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchIdentity {
    /// Provider base.
    pub provider: String,
    /// Designated launch process.
    pub process: ChildIdentity,
    /// Resume-reference kind.
    pub reference_kind: String,
    /// Provider-native recovery reference.
    pub native_reference: String,
}

impl Debug for LaunchIdentity {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchIdentity")
            .field("provider", &self.provider)
            .field("process", &self.process)
            .field("reference_kind", &self.reference_kind)
            .field("native_reference", &"[REDACTED]")
            .finish()
    }
}

/// Latest native reference the verified launch process reported.
///
/// Unlike [`ActiveIdentity`] it has no lease and survives an explicit release:
/// it is the durable fact a daemon that was absent reads to learn a
/// conversation switch.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeReferenceClaim {
    /// Provider base.
    pub provider: String,
    /// Verified launch process that reported it.
    pub process: ChildIdentity,
    /// Monotonic hook sequence of the report.
    pub sequence: u64,
    /// Native recovery reference kind.
    pub reference_kind: String,
    /// Provider-native recovery reference.
    pub native_reference: String,
}

impl Debug for NativeReferenceClaim {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeReferenceClaim")
            .field("provider", &self.provider)
            .field("process", &self.process)
            .field("sequence", &self.sequence)
            .field("reference_kind", &self.reference_kind)
            .field("native_reference", &"[REDACTED]")
            .finish()
    }
}

/// Latest sanitized active provider claim.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveIdentity {
    /// Provider base.
    pub provider: String,
    /// Claiming process.
    pub process: ChildIdentity,
    /// Monotonic claim sequence.
    pub sequence: u64,
    /// RFC 3339 claim expiry.
    pub expires_at: String,
    /// Native-reference kind reported by the active provider.
    pub reference_kind: Option<String>,
    /// Native reference for the active provider.
    pub native_reference: Option<String>,
    /// Opaque profile label of a forwarded claim.
    #[serde(default)]
    pub agent: Option<String>,
    /// How the worker came to hold the claim; absent means a hook reported it.
    #[serde(default)]
    pub origin: Option<ClaimOrigin>,
    /// Public session annotation of a forwarded claim.
    #[serde(default)]
    pub reported_session: Option<ReportedSession>,
}

impl Debug for ActiveIdentity {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActiveIdentity")
            .field("provider", &self.provider)
            .field("process", &self.process)
            .field("sequence", &self.sequence)
            .field("expires_at", &self.expires_at)
            .field("reference_kind", &self.reference_kind)
            .field("native_reference", &"[REDACTED]")
            .field("agent", &self.agent)
            .field("origin", &self.origin)
            .field("reported_session", &self.reported_session)
            .finish()
    }
}

/// Worker-owned launch claim awaiting a coherent process-tree observation.
///
/// Runtime, root and reporting-process generations are immutable, as is the
/// first native reference reported by that process. The original hook expiry
/// bounds retries independently of subsequent active reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingLaunchClaim {
    /// Whether verification may still be retried. Rejected records fence later
    /// reports from replacing the original native reference during this runtime.
    pub retry_pending: bool,
    /// Runtime generation that accepted this claim.
    /// The persisted key stays `runtime_id`.
    #[serde(rename = "runtime_id")]
    pub worker_instance_id: String,
    /// Exact PTY root generation authorizing the claim.
    pub root: ChildIdentity,
    /// Unverified immutable launch reference; never exposed as verified state.
    pub identity: LaunchIdentity,
    /// Original hook claim's RFC 3339 expiry.
    pub expires_at: String,
    /// Hook sequence of the original claim; zero for a claim journaled before
    /// the field existed.
    #[serde(default)]
    pub sequence: u64,
    /// Latest reference the same process reported while verification was
    /// pending; promoted with the claim when verification succeeds.
    #[serde(default)]
    pub latest_reference: Option<NativeReferenceClaim>,
}

impl PendingLaunchClaim {
    /// The reference this claim journals as the launch process's latest once
    /// it is verified.
    #[must_use]
    pub fn promoted_reference(&self) -> NativeReferenceClaim {
        self.latest_reference
            .clone()
            .unwrap_or_else(|| NativeReferenceClaim {
                provider: self.identity.provider.clone(),
                process: self.identity.process.clone(),
                sequence: self.sequence,
                reference_kind: self.identity.reference_kind.clone(),
                native_reference: self.identity.native_reference.clone(),
            })
    }

    /// Records `reported` as the latest reference of this claim's process when
    /// it is newer than the one held.
    pub fn note_report(&mut self, reported: NativeReferenceClaim) {
        let held = self
            .latest_reference
            .as_ref()
            .map_or(self.sequence, |latest| latest.sequence);
        if reported.sequence > held {
            self.latest_reference = Some(reported);
        }
    }
}

/// Durable ordering tombstone for an accepted active-identity release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleasedIdentity {
    /// Provider base released by the hook.
    pub provider: String,
    /// Released process identity.
    pub process: ChildIdentity,
    /// Monotonic release sequence.
    pub sequence: u64,
}

/// Durable lifecycle of one provider-managed subagent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentPhase {
    /// The subagent is running.
    Running,
    /// The subagent completed successfully.
    Completed,
    /// The subagent failed.
    Failed,
    /// The subagent was cancelled.
    Cancelled,
    /// The owning runtime ended before completion was reported.
    Lost,
}

/// Sanitized lifecycle state retained by the PTY-owning worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentRecord {
    /// Provider-native lifecycle correlation identifier.
    pub id: String,
    /// Parent subagent identifier, when reported.
    pub parent_id: Option<String>,
    /// Provider base name.
    pub provider: String,
    /// Provider-defined subagent type, when reported.
    pub agent_type: Option<String>,
    /// Current lifecycle phase.
    pub phase: SubagentPhase,
    /// Latest provider-supplied ordering sequence.
    pub sequence: u64,
    /// Worker-owned monotonic revision.
    pub revision: u64,
    /// First accepted start timestamp.
    pub started_at_ms: u64,
    /// Latest accepted transition timestamp.
    pub updated_at_ms: u64,
    /// Terminal transition timestamp, when terminal.
    pub finished_at_ms: Option<u64>,
}

/// Identifies the worker binary and daemon-issued generation behind a journal.
///
/// Reconciliation compares these facts with the service manager's definition
/// of the job, so a journal proves which executable and generation wrote it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerOrigin {
    /// Absolute path of the running worker executable.
    pub executable: PathBuf,
    /// Package version of the running worker.
    pub version: String,
    /// Daemon-issued worker generation token.
    pub generation: String,
}

/// The sandbox a generation runs in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxRecord {
    /// The instance a daemon ends if this worker is lost.
    pub instance: String,
    /// What the worker checked of a hook report.
    pub attestation: Attestation,
}

/// What a worker can vouch for about who sent a hook report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Attestation {
    /// The report came through the supervisor of the sandbox this worker
    /// started; which process in the guest sent it is not known.
    Channel,
}

/// Durable non-secret worker state.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalRecord {
    /// Journal schema version.
    pub schema_version: u32,
    /// Logical session identifier.
    pub session_id: String,
    /// Stable worker identifier.
    pub worker_id: String,
    /// Worker executable, version, and generation, stored as top-level keys.
    #[serde(flatten)]
    pub origin: WorkerOrigin,
    /// Runtime generation identifier after initialization.
    /// The persisted key stays `runtime_id`.
    #[serde(rename = "runtime_id")]
    pub worker_instance_id: Option<String>,
    /// Lowest supported private-protocol version.
    pub protocol_minimum: u16,
    /// Highest supported private-protocol version.
    pub protocol_maximum: u16,
    /// Worker process identifier.
    pub worker_pid: u32,
    /// Worker process start identity.
    pub worker_start_identity: String,
    /// Operating-system boot identity that scopes process start identities,
    /// the worker's spawn id, its coalitions and its control group.
    pub boot_identity: String,
    /// Kernel creation number of the worker process, as a decimal string, valid
    /// only within the boot named by `boot_identity`. Absent when the host
    /// reports no process lineage or the worker could not read it.
    #[serde(default)]
    pub worker_spawn_id: Option<String>,
    /// Kernel coalitions of the worker process as `<resource>:<jetsam>` decimal
    /// numbers, valid only within the boot named by `boot_identity`. Absent when
    /// the host has no coalitions or the worker could not read them.
    #[serde(default)]
    pub worker_coalitions: Option<String>,
    /// Unified control-group path of the worker process (the `0::` line of
    /// `/proc/self/cgroup`), read at initialization before the PTY child starts
    /// and valid only within the boot named by `boot_identity`. Absent when the
    /// host reports no unified control group or the worker could not read it.
    #[serde(default)]
    pub worker_control_group: Option<String>,
    /// The service-manager process that started the worker as its unit, valid
    /// only within the boot named by `boot_identity`. Absent when the worker
    /// was not started by a user service manager (launchd, a direct child, a
    /// separate process-id namespace) or the manager could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_manager: Option<WorkerManager>,
    /// Identifier of the boot the worker ran in, which changes at every reboot
    /// and at no other time (the boot session UUID on macOS, the kernel boot id
    /// on Linux). A daemon that finds another one on its host knows no process
    /// of the worker's runtime survived. Absent when the host cannot name it or
    /// for a worker of an earlier release.
    #[serde(default)]
    pub boot_session_id: Option<String>,
    /// Managed PTY root identity.
    pub child: Option<ChildIdentity>,
    /// PTY creation timestamp.
    pub pty_created_at: Option<String>,
    /// Current terminal columns.
    pub cols: Option<u16>,
    /// Current terminal rows.
    pub rows: Option<u16>,
    /// Current runtime phase.
    pub phase: RuntimePhase,
    /// Terminal outcome.
    pub outcome: Option<RuntimeOutcome>,
    /// Immutable launch recovery identity.
    pub launch_identity: Option<LaunchIdentity>,
    /// Deferred claims and rejection fences, not verified recovery identities.
    pub pending_launch_claims: Vec<PendingLaunchClaim>,
    /// Latest sanitized active identity.
    pub active_identity: Option<ActiveIdentity>,
    /// Latest accepted release, distinguishing explicit release from no report.
    #[serde(default)]
    pub active_identity_release: Option<ReleasedIdentity>,
    /// Number of changes journaled to `active_identity` or
    /// `active_identity_release`; read as 0 in a journal that predates it.
    #[serde(default)]
    pub active_identity_revision: u64,
    /// Latest native reference of the verified launch process, independent of
    /// the active claim's lease and release.
    #[serde(default)]
    pub native_reference_claim: Option<NativeReferenceClaim>,
    /// Worker-owned revision assigned to the next subagent mutation.
    #[serde(default)]
    pub subagent_revision: u64,
    /// Active subagents plus bounded recent terminal history.
    #[serde(default)]
    pub subagents: Vec<SubagentRecord>,
    /// Latest background-work snapshot of the session, absent when none was
    /// applied or the last one was cleared.
    #[serde(default)]
    pub background: Option<BackgroundSnapshot>,
    /// Process that reported the stored background snapshot. Set and cleared
    /// with `background`, and never part of the inspect snapshot or the logs.
    #[serde(default)]
    pub background_owner: Option<BackgroundOwner>,
    /// Highest sequence the background has taken effect at: applied snapshots
    /// and clears (a release, a session start, a changed owner, or an exited
    /// owner). A claim ordered at or before it is stale.
    #[serde(default)]
    pub background_sequence: u64,
    /// Worker-owned counter from which each background revision is taken.
    #[serde(default)]
    pub background_revision: u64,
    /// Id of the hook schema the worker validates reports with, delivered at
    /// initialization. Absent when the runtime has no integration.
    #[serde(default)]
    pub hook_schema: Option<String>,
    /// The sandbox of a sandboxed generation, absent for one on the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxRecord>,
    /// Next raw-output byte offset.
    pub next_output_offset: u64,
    /// Whether a daemon durably imported terminal state.
    pub terminal_acknowledged: bool,
    /// RFC 3339 last-update timestamp.
    pub updated_at: String,
}

impl Debug for JournalRecord {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JournalRecord")
            .field("schema_version", &self.schema_version)
            .field("session_id", &self.session_id)
            .field("worker_id", &self.worker_id)
            .field("origin", &self.origin)
            .field("worker_instance_id", &self.worker_instance_id)
            .field("protocol_minimum", &self.protocol_minimum)
            .field("protocol_maximum", &self.protocol_maximum)
            .field("worker_pid", &self.worker_pid)
            .field("worker_start_identity", &self.worker_start_identity)
            .field("boot_identity", &self.boot_identity)
            .field("worker_spawn_id", &self.worker_spawn_id)
            .field("worker_coalitions", &self.worker_coalitions)
            .field("worker_control_group", &self.worker_control_group)
            .field("worker_manager", &self.worker_manager)
            .field("boot_session_id", &self.boot_session_id)
            .field("child", &self.child)
            .field("pty_created_at", &self.pty_created_at)
            .field("cols", &self.cols)
            .field("rows", &self.rows)
            .field("phase", &self.phase)
            .field("outcome", &self.outcome)
            .field("launch_identity", &self.launch_identity)
            .field("pending_launch_claims", &self.pending_launch_claims)
            .field("active_identity", &self.active_identity)
            .field("active_identity_release", &self.active_identity_release)
            .field("active_identity_revision", &self.active_identity_revision)
            .field("native_reference_claim", &self.native_reference_claim)
            .field("subagent_revision", &self.subagent_revision)
            .field("subagents", &self.subagents)
            .field("background", &self.background)
            .field(
                "background_owner",
                &self.background_owner.as_ref().map(|_| "[REDACTED]"),
            )
            .field("background_sequence", &self.background_sequence)
            .field("background_revision", &self.background_revision)
            .field("hook_schema", &self.hook_schema)
            .field("sandbox", &self.sandbox)
            .field("next_output_offset", &self.next_output_offset)
            .field("terminal_acknowledged", &self.terminal_acknowledged)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

impl JournalRecord {
    /// Creates a bootstrap journal record.
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is an independent bootstrap fact with its own source"
    )]
    pub fn bootstrap(
        session_id: String,
        worker_id: String,
        origin: WorkerOrigin,
        process_id: u32,
        worker_start_identity: String,
        boot_identity: String,
        protocol_range: (u16, u16),
        updated_at: String,
    ) -> Self {
        Self {
            schema_version: JOURNAL_SCHEMA_VERSION,
            session_id,
            worker_id,
            origin,
            worker_instance_id: None,
            protocol_minimum: protocol_range.0,
            protocol_maximum: protocol_range.1,
            worker_pid: process_id,
            worker_start_identity,
            boot_identity,
            worker_spawn_id: None,
            worker_coalitions: None,
            worker_control_group: None,
            worker_manager: None,
            boot_session_id: None,
            child: None,
            pty_created_at: None,
            cols: None,
            rows: None,
            phase: RuntimePhase::Bootstrap,
            outcome: None,
            launch_identity: None,
            pending_launch_claims: Vec::new(),
            active_identity: None,
            active_identity_release: None,
            active_identity_revision: 0,
            native_reference_claim: None,
            subagent_revision: 0,
            subagents: Vec::new(),
            background: None,
            background_owner: None,
            background_sequence: 0,
            background_revision: 0,
            hook_schema: None,
            sandbox: None,
            next_output_offset: 0,
            terminal_acknowledged: false,
            updated_at,
        }
    }

    /// Makes `claim` the active identity, replacing any release tombstone.
    ///
    /// Every change to the active identity goes through this method or
    /// [`Self::release_active_identity`], so the revision counts them all.
    pub fn record_active_identity(&mut self, claim: ActiveIdentity) {
        self.active_identity = Some(claim);
        self.active_identity_release = None;
        self.active_identity_revision = self.active_identity_revision.saturating_add(1);
    }

    /// Ends the active identity and records `release` as its tombstone.
    pub fn release_active_identity(&mut self, release: ReleasedIdentity) {
        self.active_identity = None;
        self.active_identity_release = Some(release);
        self.active_identity_revision = self.active_identity_revision.saturating_add(1);
    }
}

/// Worker-liveness facts of a journal written under an older schema.
///
/// Only the fields that decide whether the worker behind the journal may
/// still run are read. Each is `None` when that schema lacks it or records
/// it in a form this build cannot interpret, and a caller must then assume
/// the worker may still run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutdatedJournal {
    /// Schema version recorded in the journal.
    pub schema_version: u32,
    /// Logical session identifier.
    pub session_id: Option<String>,
    /// Worker process identifier.
    pub worker_pid: Option<u32>,
    /// Worker process start identity.
    pub worker_start_identity: Option<String>,
    /// Recorded runtime phase.
    pub phase: Option<RuntimePhase>,
}

impl OutdatedJournal {
    /// Reads the liveness facts of a journal an older build wrote.
    ///
    /// Returns `None` for bytes that are not a JSON object with a
    /// `schema_version` below this build's, so a current or newer journal is
    /// never mistaken for an outdated one.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        let schema_version = u32::try_from(value.get("schema_version")?.as_u64()?).ok()?;
        (schema_version < JOURNAL_SCHEMA_VERSION).then(|| Self::from_value(schema_version, &value))
    }

    fn from_value(schema_version: u32, value: &serde_json::Value) -> Self {
        Self {
            schema_version,
            session_id: value
                .get("session_id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            worker_pid: value
                .get("worker_pid")
                .and_then(serde_json::Value::as_u64)
                .and_then(|pid| u32::try_from(pid).ok()),
            worker_start_identity: value
                .get("worker_start_identity")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            phase: value
                .get("phase")
                .and_then(|phase| RuntimePhase::deserialize(phase).ok()),
        }
    }
}

/// A journal as found on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadedJournal {
    /// A journal of the schema this build writes.
    Current(Box<JournalRecord>),
    /// A journal an older build wrote, reduced to its liveness facts.
    Outdated(OutdatedJournal),
}

/// The part of every journal schema that names the schema.
#[derive(Deserialize)]
struct SchemaProbe {
    schema_version: u32,
}

/// Sole-writer handle for one worker journal.
///
/// Clones share one seal, the terminal record this worker process committed,
/// and one tracker of the blocking writes started through
/// [`Self::write_tracked`].
#[derive(Debug, Clone)]
pub struct Journal {
    path: PathBuf,
    sealed: Arc<Mutex<Option<JournalRecord>>>,
    writes: TaskTracker,
}

/// Why [`Journal::check_seal`] refused a record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealRefusal {
    /// Phase of the refused record.
    pub attempted_phase: RuntimePhase,
    /// Top-level journal fields in which the refused record differs from the
    /// sealed terminal record.
    pub changed_fields: Vec<String>,
}

impl Journal {
    /// Creates a journal handle without touching disk.
    #[must_use]
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
            sealed: Arc::new(Mutex::new(None)),
            writes: TaskTracker::new(),
        }
    }

    /// Starts [`Self::write`] on the blocking pool, tracked so that
    /// [`Self::wait_for_writes`] covers it even when the awaiting task is gone.
    #[must_use]
    pub fn write_tracked(&self, record: JournalRecord) -> JoinHandle<Result<(), JournalError>> {
        let journal = self.clone();
        self.writes.spawn_blocking(move || journal.write(&record))
    }

    /// Waits until every write started through [`Self::write_tracked`] has
    /// returned. Writes started afterwards are not covered.
    pub async fn wait_for_writes(&self) {
        self.writes.close();
        self.writes.wait().await;
    }

    /// Seals `record`, the terminal record this worker just committed.
    ///
    /// From now on [`Self::check_seal`] refuses every replacement except the
    /// terminal acknowledgement.
    pub fn seal(&self, record: &JournalRecord) {
        *self
            .sealed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(record.clone());
    }

    /// Checks `record` against the sealed terminal record, when there is one.
    ///
    /// A committed terminal record is final: the runtime has exited and its
    /// outcome, output offset and subagent fates are recorded. The only
    /// replacement allowed is the terminal acknowledgement, which sets
    /// `terminal_acknowledged` (and refreshes `updated_at`) on an otherwise
    /// identical record. The seal lives in this process, not on disk, so a
    /// later worker generation that opens the same path starts unsealed.
    ///
    /// # Errors
    ///
    /// Returns the [`SealRefusal`] naming the fields that differ.
    pub fn check_seal(&self, record: &JournalRecord) -> Result<(), SealRefusal> {
        let guard = self
            .sealed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(sealed) = guard.as_ref() else {
            return Ok(());
        };
        let mut normalized = record.clone();
        normalized.terminal_acknowledged = sealed.terminal_acknowledged;
        normalized.updated_at.clone_from(&sealed.updated_at);
        let acknowledgement_only = normalized == *sealed
            && (record.terminal_acknowledged || !sealed.terminal_acknowledged);
        if acknowledgement_only {
            return Ok(());
        }
        Err(SealRefusal {
            attempted_phase: record.phase.clone(),
            changed_fields: changed_fields(sealed, record),
        })
    }

    /// Returns the exact journal path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Atomically replaces the journal with `record`.
    ///
    /// The temporary file is owner-only from creation, is flushed before
    /// rename, and the containing directory is flushed afterwards.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] for unsafe paths, I/O, or serialization failure.
    pub fn write(&self, record: &JournalRecord) -> Result<(), JournalError> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| JournalError::MissingParent {
                path: self.path.clone(),
            })?;
        let directory = TrustedDir::open_or_create_absolute(parent, PRIVATE_DIR_MODE)?;

        let mut bytes = serde_json::to_vec_pretty(record).map_err(JournalError::Serialize)?;
        bytes.push(b'\n');
        let temp = temp_path(&self.path);
        let destination = self
            .path
            .file_name()
            .ok_or_else(|| JournalError::MissingParent {
                path: self.path.clone(),
            })?;
        let temporary = temp
            .file_name()
            .ok_or_else(|| JournalError::MissingParent { path: temp.clone() })?;
        directory.replace_file(destination, temporary, &bytes, PRIVATE_FILE_MODE)?;
        Ok(())
    }

    /// Loads and validates the current journal.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError::UnsupportedSchema`] for a journal of any other
    /// schema, and [`JournalError`] for unsafe paths, I/O, or malformed JSON.
    pub fn load(&self) -> Result<JournalRecord, JournalError> {
        match self.load_any()? {
            LoadedJournal::Current(record) => Ok(*record),
            LoadedJournal::Outdated(outdated) => Err(JournalError::UnsupportedSchema {
                path: self.path.clone(),
                found: outdated.schema_version,
                supported: JOURNAL_SCHEMA_VERSION,
            }),
        }
    }

    /// Loads the journal, reducing one of an older schema to its liveness facts.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError::UnsupportedSchema`] for a schema newer than
    /// this build's, whose fields it cannot interpret, and [`JournalError`]
    /// for unsafe paths, I/O, or malformed JSON.
    pub fn load_any(&self) -> Result<LoadedJournal, JournalError> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| JournalError::MissingParent {
                path: self.path.clone(),
            })?;
        let name = self
            .path
            .file_name()
            .ok_or_else(|| JournalError::MissingParent {
                path: self.path.clone(),
            })?;
        let directory = TrustedDir::open_absolute(parent, PRIVATE_DIR_MODE)?;
        let bytes = directory.read_file(name, PRIVATE_FILE_MODE, MAX_JOURNAL_BYTES)?;
        let corrupt = |source| JournalError::Corrupt {
            path: self.path.clone(),
            source,
        };
        let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(corrupt)?;
        let schema_version = SchemaProbe::deserialize(&value)
            .map_err(corrupt)?
            .schema_version;
        match schema_version.cmp(&JOURNAL_SCHEMA_VERSION) {
            std::cmp::Ordering::Equal => JournalRecord::deserialize(value)
                .map(|record| LoadedJournal::Current(Box::new(record)))
                .map_err(corrupt),
            std::cmp::Ordering::Less => Ok(LoadedJournal::Outdated(OutdatedJournal::from_value(
                schema_version,
                &value,
            ))),
            std::cmp::Ordering::Greater => Err(JournalError::UnsupportedSchema {
                path: self.path.clone(),
                found: schema_version,
                supported: JOURNAL_SCHEMA_VERSION,
            }),
        }
    }
}

fn temp_path(path: &Path) -> PathBuf {
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("journal");
    path.with_file_name(format!(".{name}.{}.{}.tmp", std::process::id(), sequence))
}

/// Top-level fields in which two records serialize differently.
fn changed_fields(sealed: &JournalRecord, attempted: &JournalRecord) -> Vec<String> {
    let (Ok(serde_json::Value::Object(sealed)), Ok(serde_json::Value::Object(attempted))) = (
        serde_json::to_value(sealed),
        serde_json::to_value(attempted),
    ) else {
        return Vec::new();
    };
    let mut keys: Vec<&String> = sealed.keys().chain(attempted.keys()).collect();
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .filter(|key| sealed.get(*key) != attempted.get(*key))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use pohunek_platform::filesystem::AtomicReplaceError;

    use super::{
        Journal, JournalError, JournalRecord, LaunchIdentity, LoadedJournal, OutdatedJournal,
        ReleasedIdentity, RuntimePhase, SubagentPhase, SubagentRecord, WorkerOrigin,
    };
    use crate::ChildIdentity;
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::PathBuf;

    /// Returns a private fixture directory and a not-yet-created child path of it.
    ///
    /// The guard removes the directory when it drops, also when a test fails.
    fn test_dir(tag: &str) -> (tempfile::TempDir, PathBuf) {
        let guard = pohunek_test_support::tempdir().expect("create fixture directory");
        let root = guard.path().join(tag);
        (guard, root)
    }

    fn record(secret: &str) -> JournalRecord {
        let mut record = JournalRecord::bootstrap(
            "s-1".to_owned(),
            "worker-1".to_owned(),
            WorkerOrigin {
                executable: PathBuf::from("/opt/pohunek/libexec/pohunek/0.1.0/pohunek-sessiond"),
                version: "0.1.0".to_owned(),
                generation: "abcd2345".to_owned(),
            },
            10,
            "start-1".to_owned(),
            "boot-test".to_owned(),
            (1, 2),
            "2026-07-23T00:00:00Z".to_owned(),
        );
        record.launch_identity = Some(LaunchIdentity {
            provider: "codex".to_owned(),
            process: ChildIdentity {
                pid: 11,
                process_group: 11,
                start_identity: "start-2".to_owned(),
            },
            reference_kind: "thread_id".to_owned(),
            native_reference: secret.to_owned(),
        });
        record
            .pending_launch_claims
            .push(super::PendingLaunchClaim {
                retry_pending: true,
                worker_instance_id: "runtime-1".to_owned(),
                root: record.launch_identity.as_ref().unwrap().process.clone(),
                identity: record.launch_identity.as_ref().unwrap().clone(),
                expires_at: "2026-07-23T00:01:00Z".to_owned(),
                sequence: 0,
                latest_reference: None,
            });
        record.active_identity_release = Some(ReleasedIdentity {
            provider: "claude".to_owned(),
            process: ChildIdentity {
                pid: 12,
                process_group: 12,
                start_identity: "start-3".to_owned(),
            },
            sequence: 8,
        });
        record.subagent_revision = 1;
        record.subagents.push(SubagentRecord {
            id: "child-1".to_owned(),
            parent_id: None,
            provider: "codex".to_owned(),
            agent_type: Some("explore".to_owned()),
            phase: SubagentPhase::Running,
            sequence: 9,
            revision: 1,
            started_at_ms: 100,
            updated_at_ms: 100,
            finished_at_ms: None,
        });
        record
    }

    #[test]
    fn a_sealed_terminal_journal_accepts_only_the_acknowledgement() {
        let journal = Journal::new("/nonexistent/s-1/worker-1.json");
        let mut terminal = record("native-reference");
        terminal.phase = RuntimePhase::Terminal;
        assert_eq!(journal.check_seal(&terminal), Ok(()), "unsealed accepts");
        journal.seal(&terminal);

        let mut acknowledged = terminal.clone();
        acknowledged.terminal_acknowledged = true;
        acknowledged.updated_at = "2026-07-23T00:00:09Z".to_owned();
        assert_eq!(
            journal.check_seal(&terminal),
            Ok(()),
            "an identical rewrite"
        );
        assert_eq!(journal.check_seal(&acknowledged), Ok(()), "acknowledgement");
        journal.seal(&acknowledged);
        assert_eq!(
            journal.check_seal(&acknowledged),
            Ok(()),
            "repeated acknowledgement"
        );

        let mut revoked = acknowledged.clone();
        revoked.terminal_acknowledged = false;
        assert!(
            journal.check_seal(&revoked).is_err(),
            "acknowledgement is final"
        );

        let mut changed = acknowledged;
        changed.subagents.clear();
        changed.phase = RuntimePhase::Faulted;
        let refusal = journal.check_seal(&changed).expect_err("sealed");
        assert_eq!(refusal.attempted_phase, RuntimePhase::Faulted);
        assert_eq!(refusal.changed_fields, ["phase", "subagents"]);

        let clone = journal.clone();
        assert!(clone.check_seal(&changed).is_err(), "clones share the seal");
        assert!(
            journal.check_seal(&changed).is_err(),
            "original keeps the seal"
        );
        assert_eq!(
            Journal::new("/nonexistent/s-1/worker-2.json").check_seal(&changed),
            Ok(()),
            "another handle starts unsealed"
        );
    }

    #[test]
    fn atomic_round_trip_is_owner_private() {
        let (_guard, root) = test_dir("round-trip");
        let path = root.join("s-1").join("worker-1.json");
        let journal = Journal::new(&path);
        let record = record("native-reference");

        journal.write(&record).expect("write");
        assert_eq!(journal.load().expect("load"), record);
        assert_eq!(
            fs::metadata(&path).expect("metadata").permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(path.parent().expect("parent"))
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

    /// Journals are read across worker and daemon builds, so the worker
    /// instance identifier keeps its `runtime_id` key.
    #[test]
    fn journal_keeps_the_runtime_id_key_for_the_worker_instance() {
        let mut record = record("native-reference");
        record.worker_instance_id = Some("instance-1".to_owned());
        let json = serde_json::to_value(&record).expect("serialize journal");

        assert_eq!(json["runtime_id"], "instance-1");
        assert!(json.get("worker_instance_id").is_none());
        assert_eq!(json["pending_launch_claims"][0]["runtime_id"], "runtime-1");
        assert!(json["pending_launch_claims"][0]
            .get("worker_instance_id")
            .is_none());
        assert_eq!(
            serde_json::from_value::<JournalRecord>(json).expect("deserialize journal"),
            record
        );
    }

    /// The hook schema id is persisted, and a journal written before the field
    /// existed still loads as "no schema delivered".
    #[test]
    fn journal_persists_the_hook_schema_and_reads_a_journal_without_it() {
        let mut record = record("native-reference");
        record.hook_schema = Some("identity-subagent-v1".to_owned());
        let mut json = serde_json::to_value(&record).expect("serialize journal");

        assert_eq!(json["hook_schema"], "identity-subagent-v1");
        assert_eq!(
            serde_json::from_value::<JournalRecord>(json.clone()).expect("round trip"),
            record
        );

        json.as_object_mut()
            .expect("journal object")
            .remove("hook_schema");
        let older = serde_json::from_value::<JournalRecord>(json).expect("older layout");
        assert_eq!(older.hook_schema, None);
    }

    #[test]
    fn journal_records_executable_version_and_generation_as_top_level_keys() {
        let record = record("native-reference");
        let json = serde_json::to_value(&record).expect("serialize journal");

        assert_eq!(
            json["executable"],
            "/opt/pohunek/libexec/pohunek/0.1.0/pohunek-sessiond"
        );
        assert_eq!(json["version"], "0.1.0");
        assert_eq!(json["generation"], "abcd2345");
        assert!(json.get("origin").is_none());
        assert_eq!(
            serde_json::from_value::<JournalRecord>(json).expect("deserialize journal"),
            record
        );
    }

    #[test]
    fn journal_without_origin_is_rejected() {
        let mut json = serde_json::to_value(record("native-reference")).expect("serialize");
        json.as_object_mut()
            .expect("journal object")
            .remove("generation");

        serde_json::from_value::<JournalRecord>(json).expect_err("generation is required");
    }

    #[test]
    fn debug_redacts_native_reference() {
        let secret = "seeded-private-native-reference";
        let rendered = format!("{:?}", record(secret));

        assert!(rendered.contains("[REDACTED]"));
        assert!(!rendered.contains(secret));
    }

    #[test]
    fn corrupt_journal_returns_typed_error() {
        let (_guard, root) = test_dir("corrupt");
        fs::create_dir_all(&root).expect("create");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("chmod");
        let path = root.join("record.json");
        fs::write(&path, b"{").expect("write");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("chmod");

        assert!(matches!(
            Journal::new(&path).load(),
            Err(JournalError::Corrupt { .. })
        ));
    }

    /// Writes `json` as an owner-private journal file and returns its path.
    fn write_raw(root: &std::path::Path, json: &serde_json::Value) -> PathBuf {
        fs::create_dir_all(root).expect("create");
        fs::set_permissions(root, fs::Permissions::from_mode(0o700)).expect("chmod");
        let path = root.join("worker-1.json");
        fs::write(&path, serde_json::to_vec(json).expect("encode")).expect("write");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("chmod");
        path
    }

    /// A schema-3 journal: the current layout without the worker origin.
    fn schema_three_json() -> serde_json::Value {
        let mut json = serde_json::to_value(record("native-reference")).expect("serialize");
        let object = json.as_object_mut().expect("journal object");
        for key in ["executable", "version", "generation"] {
            object.remove(key);
        }
        object.insert("schema_version".to_owned(), 3.into());
        object.insert("phase".to_owned(), "live".into());
        json
    }

    #[test]
    fn schema_three_journal_is_outdated_not_corrupt() {
        let (_guard, root) = test_dir("schema-three");
        let path = write_raw(&root, &schema_three_json());
        let journal = Journal::new(&path);

        assert_eq!(
            journal.load_any().expect("outdated journals load"),
            LoadedJournal::Outdated(OutdatedJournal {
                schema_version: 3,
                session_id: Some("s-1".to_owned()),
                worker_pid: Some(10),
                worker_start_identity: Some("start-1".to_owned()),
                phase: Some(RuntimePhase::Live),
            })
        );
        assert!(matches!(
            journal.load(),
            Err(JournalError::UnsupportedSchema {
                found: 3,
                supported: 4,
                ..
            })
        ));
    }

    #[test]
    fn outdated_journal_without_liveness_fields_reports_them_unknown() {
        let (_guard, root) = test_dir("schema-one");
        let path = write_raw(
            &root,
            &serde_json::json!({ "schema_version": 1, "phase": "someday", "worker_pid": -1 }),
        );

        assert_eq!(
            Journal::new(&path)
                .load_any()
                .expect("outdated journals load"),
            LoadedJournal::Outdated(OutdatedJournal {
                schema_version: 1,
                session_id: None,
                worker_pid: None,
                worker_start_identity: None,
                phase: None,
            })
        );
    }

    #[test]
    fn newer_or_unversioned_journals_are_refused() {
        let (_guard, root) = test_dir("schema-newer");
        let mut json = serde_json::to_value(record("native-reference")).expect("serialize");
        json["schema_version"] = 5.into();
        let path = write_raw(&root, &json);
        assert!(matches!(
            Journal::new(&path).load_any(),
            Err(JournalError::UnsupportedSchema { found: 5, .. })
        ));

        json.as_object_mut()
            .expect("journal object")
            .remove("schema_version");
        let path = write_raw(&root, &json);
        assert!(matches!(
            Journal::new(&path).load_any(),
            Err(JournalError::Corrupt { .. })
        ));
    }

    #[test]
    fn symlink_target_is_rejected() {
        let (_guard, root) = test_dir("symlink");
        fs::create_dir_all(&root).expect("create");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("chmod");
        let target = root.join("target");
        fs::write(&target, b"{}").expect("write target");
        let path = root.join("record.json");
        symlink(&target, &path).expect("symlink");

        assert!(matches!(
            Journal::new(&path).write(&record("secret")),
            Err(JournalError::AtomicReplace(
                AtomicReplaceError::BeforeCommit(_)
            ))
        ));
    }
}
