//! Shared lifecycle engine for durable worker generations.
//!
//! Create, native recovery, stop, and remove drive every worker job through
//! this module, so the durable-worker commit points hold on every native
//! supervisor:
//!
//! 1. the caller validates its intent and persists the preparing record with a
//!    freshly minted [`Generation`] before anything is registered;
//! 2. [`Lifecycle::launch`] registers exactly that generation;
//! 3. it waits for the authenticated worker whose journal names that
//!    generation;
//! 4. the caller initializes that worker, or [`Lifecycle::abandon`] retires
//!    the exact generation;
//! 5. the caller exposes the session only after its runtime commit succeeded.
//!
//! A failure or timeout after registration never retries blindly. The job is
//! inspected: a live worker of the right generation is adopted, a present job
//! that is not ready is watched until its own initialization deadline has
//! provably elapsed and then retired, and an absent job has its definition
//! cleaned up. An inspection failure kills nothing and reports
//! [`SUPERVISION_UNAVAILABLE`] so reconciliation can retry.
//!
//! [`SessionLocks`] serializes every lifecycle operation of one session.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use pohunek_platform::filesystem::TrustedDir;
use pohunek_platform::paths::Platform;
use pohunek_platform::process::{ProcessIdentity, ProcessInspector, StartIdentity};
use pohunek_platform::supervisor::{
    Error as SupervisorError, ExitEvidence, JobDefinition, JobExit, JobLogs, JobSpec, MemoryLimits,
    Namespace, RestartPolicy, ServiceId, ServiceObservation, ServiceState, WorkerKey,
};
use protocol::{ErrorClass, ProtocolError, RuntimeExit};
use serde::Deserialize;
use tokio::sync::OwnedMutexGuard;
use tokio::time::Instant;

use futures::FutureExt as _;
use pohunek_worker_protocol::ControlCode;
use tokio_util::sync::CancellationToken;

use super::retirement::{retirement_timed_out, within_startup_retire_budget};
use super::{Worker, WorkerError, WorkerLauncher};
use crate::session::background::BackgroundTasks;
use crate::store::RuntimeRecord;

// Rust guideline compliant 2026-09-28

/// Reason recorded while the native supervisor cannot be inspected.
///
/// The runtime stays `Reconnecting`; nothing is killed and reconciliation
/// retries the inspection.
pub const SUPERVISION_UNAVAILABLE: &str = "runtime_supervision_unavailable";

/// Reason recorded when a job is present but its worker cannot be proven
/// ended or adopted; the runtime is `Conflict` and nothing is killed.
pub const SUPERVISION_AMBIGUOUS: &str = "runtime_supervision_ambiguous";

/// Reason recorded when a job or worker names another generation or
/// executable than the durable record; the runtime is `Conflict`.
pub const IDENTITY_MISMATCH: &str = "runtime_identity_mismatch";

/// Error code for a session whose worker socket could never be bound.
///
/// The worker binds its socket through a longer staged name before
/// publishing it; when either pathname exceeds the platform's `sun_path`
/// limit the create is refused before any worker is launched.
pub const WORKER_SOCKET_PATH_INVALID: &str = "worker_socket_path_invalid";

/// Error code for a new generation whose job ended before its worker
/// accepted connections.
///
/// The message carries the exit status where the supervisor retains it
/// (subprocess mode) and the job's final state otherwise.
pub const WORKER_EXITED_BEFORE_READY: &str = "worker_exited_before_ready";

/// Worker socket negotiation bound of the dev/test subprocess contract.
///
/// Mirrors the `worker_connect_ms` value `pohunek service install` writes; a
/// direct child binds its socket within milliseconds, so ten seconds only
/// matters on a heavily loaded test runner.
pub const DEV_WORKER_CONNECT: Duration = Duration::from_secs(10);

/// Worker initialization bound of the dev/test subprocess contract.
///
/// Mirrors the `worker_initialize_ms` value `pohunek service install` writes
/// and stays above the worker's own 30 s bootstrap window, so the engine only
/// retires a job whose worker has provably given up.
pub const DEV_WORKER_INITIALIZE: Duration = Duration::from_secs(45);

/// Worker stop grace of the dev/test subprocess contract.
///
/// Mirrors `worker_exit_timeout_ms` of an installed service (systemd's
/// `TimeoutStopSec=30s` and launchd's `ExitTimeOut`).
pub const DEV_WORKER_EXIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Orphan-sweep grace of the dev/test subprocess contract.
///
/// Mirrors `sweep.grace_ms` of an installed service.
pub const DEV_SWEEP_GRACE: Duration = Duration::from_secs(5);

/// Open-file limit of the dev/test subprocess contract.
///
/// Mirrors `limits.open_files` of an installed service; the subprocess
/// launcher records it in the definition but inherits the caller's limit.
pub const DEV_OPEN_FILES: u64 = 8_192;

/// Durable worker journal schema written by `pohunek-sessiond`.
///
/// The daemon does not link the worker crate, so a test ties this value to
/// the worker's `JOURNAL_SCHEMA_VERSION`.
pub(crate) const WORKER_JOURNAL_SCHEMA_VERSION: u32 = 4;

/// Journal schemas read as generation evidence, each decoded by the
/// [`JournalFacts`] reader.
///
/// A schema is listed only when its layout names the worker generation: a
/// generation is never inferred from the journal path, the persisted record
/// or the supervisor job, because callers compare the journal's generation
/// with those very sources and a substituted value would make that check
/// vacuous. Schema 3 (never released) lacks `generation`, `executable` and
/// `version` and is therefore unreadable. A schema bump keeps the previous
/// schema (N-1) readable by listing it here once the reader decodes its
/// layout; a layout the reader cannot decode needs its own reader first.
pub(crate) const WORKER_JOURNAL_READABLE_SCHEMAS: &[u32] = &[WORKER_JOURNAL_SCHEMA_VERSION];

/// A worker journal names a schema this daemon does not read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "worker journal schema {found} is unsupported (readable: {WORKER_JOURNAL_READABLE_SCHEMAS:?})"
)]
pub(crate) struct UnsupportedJournalSchema {
    /// Schema the journal declares.
    pub(crate) found: u32,
}

/// Whether `found` is `current` or its predecessor and listed in `readable`.
pub(crate) fn schema_in_window(found: u32, current: u32, readable: &[u32]) -> bool {
    readable.contains(&found) && found <= current && current - found <= 1
}

/// Whether a journal of `schema_version` is read as generation evidence.
pub(crate) fn journal_schema_supported(schema_version: u32) -> bool {
    schema_in_window(
        schema_version,
        WORKER_JOURNAL_SCHEMA_VERSION,
        WORKER_JOURNAL_READABLE_SCHEMAS,
    )
}

/// Refuses a journal whose declared schema this daemon does not read.
///
/// Only the schema number is decoded, so a schema whose other fields differ
/// is still named instead of surfacing as a missing-field error. An
/// unsupported schema is logged: its journal is evidence the daemon cannot
/// use, never an absence of evidence. The warning is logged once per
/// `journal` file and schema; every later read logs at debug level, because
/// each scan rereads the journals of every stored session.
///
/// # Errors
///
/// Returns `InvalidData` carrying [`UnsupportedJournalSchema`] for an
/// unsupported schema, or the decoding error when no schema is declared.
pub(crate) fn require_supported_journal_schema(
    bytes: &[u8],
    journal: &Path,
    session_id: &str,
    worker_id: &str,
) -> std::io::Result<()> {
    #[derive(Deserialize)]
    struct SchemaProbe {
        schema_version: u32,
    }
    let SchemaProbe { schema_version } = serde_json::from_slice(bytes)?;
    if journal_schema_supported(schema_version) {
        return Ok(());
    }
    let reason = UnsupportedJournalSchema {
        found: schema_version,
    };
    let first_report = WARNED_UNSUPPORTED_JOURNALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert((journal.to_path_buf(), schema_version));
    if first_report {
        tracing::warn!(
            session_id,
            worker.id = worker_id,
            journal.schema_version = schema_version,
            error = %reason,
            "worker journal schema is unsupported; it is not used as generation evidence"
        );
    } else {
        tracing::debug!(
            session_id,
            worker.id = worker_id,
            journal.schema_version = schema_version,
            error = %reason,
            "worker journal schema is unsupported; it is not used as generation evidence"
        );
    }
    Err(std::io::Error::new(std::io::ErrorKind::InvalidData, reason))
}

/// Journal files and schemas whose unsupported schema was already logged at
/// warning level. Entries are never removed, so it grows with every distinct
/// unsupported journal file and schema this process reads, bounded in practice
/// by the old journals a host keeps.
static WARNED_UNSUPPORTED_JOURNALS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<(PathBuf, u32)>>,
> = std::sync::LazyLock::new(Default::default);

/// Largest worker journal read as lifecycle evidence.
///
/// Journals hold bounded identity and subagent metadata far below this; the
/// cap keeps a corrupted file from exhausting daemon memory.
const MAX_WORKER_JOURNAL_BYTES: usize = 1024 * 1024;

/// Interval between socket connection attempts and job inspections.
///
/// Workers bind their socket within milliseconds of starting; 100 ms keeps
/// session creation responsive without busy-polling the service manager.
const SUPERVISION_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Consecutive `Race` answers tolerated from one inspection before the
/// supervisor is treated as unavailable.
///
/// A race means the job changed between two reads; three attempts absorb a
/// job that is still settling while never mistaking a moving job for an
/// absent one.
const MAX_INSPECT_RACES: usize = 3;

/// Names the stdout and stderr files of one worker job.
///
/// The native backend owns the naming (launchd rejects definitions naming other
/// files, so retirement removes exactly what it wrote); backends that keep job
/// output elsewhere, such as the systemd journal, have no naming.
#[derive(Clone)]
pub struct LogNaming(Arc<dyn Fn(&WorkerKey) -> JobLogs + Send + Sync>);

impl LogNaming {
    /// Wraps the backend's naming function.
    pub fn new(naming: impl Fn(&WorkerKey) -> JobLogs + Send + Sync + 'static) -> Self {
        Self(Arc::new(naming))
    }

    /// Returns the log files of `key`'s job.
    #[must_use]
    pub fn logs(&self, key: &WorkerKey) -> JobLogs {
        (self.0)(key)
    }
}

impl std::fmt::Debug for LogNaming {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LogNaming(..)")
    }
}

impl PartialEq for LogNaming {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for LogNaming {}

/// Supervision inputs shared by every worker generation of one daemon.
///
/// Production builds it from `service.toml`; the dev/test subprocess mode
/// builds it from the `DEV_*` constants of this module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisionConfig {
    /// Installation namespace embedded in native job names.
    pub namespace: Namespace,
    /// Absolute (versioned) `pohunek-sessiond` every new generation runs.
    pub worker_executable: PathBuf,
    /// `service.toml` passed to workers as `--service-config`, when installed.
    pub service_config: Option<PathBuf>,
    /// Daemon control socket passed to workers as `--daemon-socket-path`.
    pub daemon_socket: PathBuf,
    /// Upper bound on a worker's own initialization window; a present job is
    /// retired only after this much time since its process was first seen.
    pub worker_initialize: Duration,
    /// Grace between `SIGTERM` and `SIGKILL` when a worker job is stopped.
    pub worker_exit_timeout: Duration,
    /// Daemon environment names or trailing-`*` prefixes forwarded to agents.
    pub environment_allowlist: Vec<String>,
    /// Variables the allowlist is applied to: the daemon's own environment in
    /// production, an explicit set in hermetic tests.
    pub environment_source: super::environment::EnvironmentSource,
    /// Delay between `SIGTERM` and `SIGKILL` when sweeping orphaned processes.
    pub sweep_grace: Duration,
    /// Open-file limit applied to worker jobs.
    pub open_files: u64,
    /// Non-secret XDG roots and `HOME` that make the worker resolve the
    /// daemon's own paths.
    pub bootstrap_environment: BTreeMap<String, String>,
    /// Absolute working directory of worker jobs (the user's home).
    pub working_directory: PathBuf,
    /// Backend naming of worker stdout and stderr files; `None` when the
    /// backend keeps job output elsewhere (systemd journal, dev/test children).
    pub worker_logs: Option<LogNaming>,
    /// The service manager whose `PATH` the daemon follows; `None` keeps the
    /// `PATH` the daemon process started with.
    pub manager_path: Option<super::manager_path::ManagerPath>,
    /// Memory bounds of each new worker generation, in bytes; a live worker
    /// keeps the bounds it started with.
    pub memory: MemoryLimits,
    /// What `daemon.doctor` reports about memory; `None` omits the checks.
    pub memory_diagnostics: Option<Arc<crate::memory_doctor::MemoryDiagnostics>>,
}

impl SupervisionConfig {
    /// Makes the daemon follow the service manager's `PATH`.
    #[must_use]
    pub fn with_manager_path(mut self, manager_path: super::manager_path::ManagerPath) -> Self {
        self.manager_path = Some(manager_path);
        self
    }

    /// Replaces the variables the environment allowlist is applied to.
    ///
    /// Hermetic tests pass the environment of their fixture so agent children
    /// never inherit the developer's `HOME` or credentials.
    #[must_use]
    pub fn with_environment_source(
        mut self,
        source: super::environment::EnvironmentSource,
    ) -> Self {
        self.environment_source = source;
        self
    }
}

/// Describes an isolated dev/test worker tree for [`super::SubprocessWorkerLauncher`].
///
/// Every base is passed to workers as its XDG variable, so a worker resolves
/// exactly the tree the daemon under test uses.
#[derive(Debug, Clone)]
pub struct SubprocessWorkerEnvironment {
    /// Base for `$XDG_RUNTIME_DIR`.
    pub runtime_home: PathBuf,
    /// Base for `$XDG_STATE_HOME`.
    pub state_home: PathBuf,
    /// Base for `$XDG_DATA_HOME`.
    pub data_home: PathBuf,
    /// Base for `$XDG_CONFIG_HOME`.
    pub config_home: PathBuf,
    /// Base for `$XDG_CACHE_HOME`.
    pub cache_home: PathBuf,
    /// `$HOME` and working directory of the worker.
    pub home: PathBuf,
    /// Actual daemon control socket used by worker-installed hooks.
    pub daemon_socket: PathBuf,
}

impl SubprocessWorkerEnvironment {
    /// Builds the dev/test supervision contract for this tree.
    ///
    /// Uses the `DEV_*` constants,
    /// [`pohunek_worker_protocol::DEFAULT_ENVIRONMENT_ALLOWLIST`] and the daemon
    /// process environment as the allowlist source (see
    /// [`SupervisionConfig::with_environment_source`]); no `service.toml` is
    /// passed to workers.
    #[must_use]
    pub fn supervision(&self, worker_executable: PathBuf) -> SupervisionConfig {
        let uid = nix::unistd::Uid::effective().as_raw();
        let bootstrap_environment = [
            ("XDG_RUNTIME_DIR", &self.runtime_home),
            ("XDG_STATE_HOME", &self.state_home),
            ("XDG_DATA_HOME", &self.data_home),
            ("XDG_CONFIG_HOME", &self.config_home),
            ("XDG_CACHE_HOME", &self.cache_home),
            ("HOME", &self.home),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_string_lossy().into_owned()))
        .collect();
        SupervisionConfig {
            namespace: Namespace::derive(
                uid,
                &self.state_home.join(pohunek_platform::paths::APP_DIR),
                &self.runtime_home.join(pohunek_platform::paths::APP_DIR),
            ),
            worker_executable,
            service_config: None,
            daemon_socket: self.daemon_socket.clone(),
            worker_initialize: DEV_WORKER_INITIALIZE,
            worker_exit_timeout: DEV_WORKER_EXIT_TIMEOUT,
            environment_allowlist: pohunek_worker_protocol::DEFAULT_ENVIRONMENT_ALLOWLIST
                .iter()
                .map(|pattern| (*pattern).to_owned())
                .collect(),
            environment_source: super::environment::EnvironmentSource::Process,
            sweep_grace: DEV_SWEEP_GRACE,
            open_files: DEV_OPEN_FILES,
            bootstrap_environment,
            working_directory: self.home.clone(),
            worker_logs: None,
            manager_path: None,
            memory: MemoryLimits::NONE,
            memory_diagnostics: None,
        }
    }
}

/// One worker generation: its native job key and the executable it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generation {
    key: WorkerKey,
    executable: PathBuf,
}

impl Generation {
    /// Draws a fresh daemon-issued generation for `session_id`.
    ///
    /// # Errors
    ///
    /// Returns `invalid_worker_identity` for a session ID that cannot name a
    /// worker, or `worker_generation_failed` when the OS entropy source fails.
    pub fn mint(session_id: &str, executable: PathBuf) -> Result<Self, ProtocolError> {
        let mut entropy = [0_u8; pohunek_platform::paths::WORKER_GENERATION_ENTROPY_BYTES];
        getrandom::getrandom(&mut entropy).map_err(|error| {
            lifecycle_error(
                "worker_generation_failed",
                format!("failed to draw a worker generation: {error}"),
            )
        })?;
        let key = WorkerKey::new(
            session_id,
            pohunek_platform::paths::encode_worker_generation(entropy),
        )
        .map_err(|error| lifecycle_error("invalid_worker_identity", error.to_string()))?;
        Ok(Self { key, executable })
    }

    /// Reads the generation a durable runtime record names.
    ///
    /// Returns `Ok(None)` when the record names no job.
    ///
    /// # Errors
    ///
    /// Returns [`IDENTITY_MISMATCH`] when the fields are partial, malformed, or
    /// disagree with each other or with `session_id`.
    pub fn from_record(
        session_id: &str,
        record: &RuntimeRecord,
    ) -> Result<Option<Self>, ProtocolError> {
        let (service_id, generation, executable) = match (
            record.service_id.as_deref(),
            record.generation.as_deref(),
            record.executable.as_ref(),
        ) {
            (None, None, None) => return Ok(None),
            (Some(service_id), Some(generation), Some(executable)) => {
                (service_id, generation, executable)
            }
            _ => {
                return Err(lifecycle_error(
                    IDENTITY_MISMATCH,
                    format!("session {session_id} records a partial worker generation"),
                ))
            }
        };
        let key = ServiceId::parse(service_id)
            .and_then(|id| WorkerKey::from_service_id(&id))
            .map_err(|error| lifecycle_error(IDENTITY_MISMATCH, error.to_string()))?;
        if key.session_id() != session_id || key.generation() != generation {
            return Err(lifecycle_error(
                IDENTITY_MISMATCH,
                format!("session {session_id} records a foreign worker service {service_id}"),
            ));
        }
        Ok(Some(Self {
            key,
            executable: executable.clone(),
        }))
    }

    /// Writes this generation into a durable runtime record.
    pub fn record_into(&self, record: &mut RuntimeRecord) {
        record.service_id = Some(self.key.service_id().to_string());
        record.generation = Some(self.key.generation().to_owned());
        record.executable = Some(self.executable.clone());
    }

    /// Returns the managed session ID.
    #[must_use]
    pub fn session_id(&self) -> &str {
        self.key.session_id()
    }

    /// Returns the generation token.
    #[must_use]
    pub fn generation(&self) -> &str {
        self.key.generation()
    }

    /// Returns the backend-neutral service ID `<session-id>.<generation>`.
    #[must_use]
    pub fn service_id(&self) -> ServiceId {
        self.key.service_id()
    }

    /// Returns the executable the job definition names.
    #[must_use]
    pub fn executable(&self) -> &Path {
        &self.executable
    }

    /// Returns the native job key.
    #[must_use]
    pub fn key(&self) -> &WorkerKey {
        &self.key
    }
}

/// Builds the explicit job definition of one worker generation.
///
/// # Errors
///
/// Returns [`SupervisorError::InvalidDefinition`] when a configured path or
/// bound violates the target-neutral job contract.
pub fn job_definition(
    config: &SupervisionConfig,
    generation: &Generation,
) -> Result<JobDefinition, SupervisorError> {
    let mut arguments = vec![
        "--session-id".to_owned(),
        generation.session_id().to_owned(),
        "--worker-generation".to_owned(),
        generation.generation().to_owned(),
    ];
    if let Some(service_config) = &config.service_config {
        arguments.push("--service-config".to_owned());
        arguments.push(path_argument(service_config)?);
    }
    arguments.push("--daemon-socket-path".to_owned());
    arguments.push(path_argument(&config.daemon_socket)?);
    JobDefinition::new(JobSpec {
        executable: generation.executable.clone(),
        arguments,
        environment: config.bootstrap_environment.clone(),
        working_directory: config.working_directory.clone(),
        logs: config
            .worker_logs
            .as_ref()
            .map(|naming| naming.logs(generation.key())),
        start_timeout: config.worker_initialize,
        exit_timeout: config.worker_exit_timeout,
        restart: RestartPolicy::Never,
        open_files: config.open_files,
    })?
    .with_memory(config.memory)
}

fn path_argument(path: &Path) -> Result<String, SupervisorError> {
    path.to_str()
        .map(ToOwned::to_owned)
        .ok_or_else(|| SupervisorError::InvalidDefinition {
            detail: format!("path {} is not valid UTF-8", path.display()),
        })
}

/// Serializes lifecycle operations per session.
///
/// Create, recover, stop, and remove of one session hold its lock for their
/// whole transaction; different sessions never contend. Entries are weak, so
/// the map only holds sessions with an operation in flight.
#[derive(Debug, Default)]
pub(crate) struct SessionLocks {
    locks: std::sync::Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
}

/// Exclusive lifecycle authority over one session until dropped.
#[derive(Debug)]
pub(crate) struct LifecycleGuard {
    _guard: OwnedMutexGuard<()>,
}

impl SessionLocks {
    /// Waits for exclusive lifecycle authority over `session_id`.
    pub(crate) async fn acquire(&self, session_id: &str) -> LifecycleGuard {
        let lock = {
            let mut locks = self
                .locks
                .lock()
                .expect("session lifecycle lock map is never poisoned");
            locks.retain(|_, lock| lock.strong_count() > 0);
            if let Some(lock) = locks.get(session_id).and_then(Weak::upgrade) {
                lock
            } else {
                let lock = Arc::new(tokio::sync::Mutex::new(()));
                locks.insert(session_id.to_owned(), Arc::downgrade(&lock));
                lock
            }
        };
        LifecycleGuard {
            _guard: lock.lock_owned().await,
        }
    }

    /// Returns how many callers hold or wait for the lock of `session_id`.
    #[cfg(feature = "test-util")]
    pub(crate) fn claims(&self, session_id: &str) -> usize {
        self.locks
            .lock()
            .expect("session lifecycle lock map is never poisoned")
            .get(session_id)
            .map_or(0, Weak::strong_count)
    }

    /// Returns how many sessions currently have a lock entry.
    #[cfg(test)]
    pub(crate) fn tracked(&self) -> usize {
        let mut locks = self
            .locks
            .lock()
            .expect("session lifecycle lock map is never poisoned");
        locks.retain(|_, lock| lock.strong_count() > 0);
        locks.len()
    }
}

/// Outcome of a lifecycle step that could not produce a usable worker.
#[derive(Debug)]
pub enum LaunchFailure {
    /// Nothing of the generation is left: the job was never registered, is
    /// proven absent, or was retired by exact generation.
    Cleaned(ProtocolError),
    /// The supervisor could not be inspected or asked to retire the job, so
    /// the job was left untouched for reconciliation.
    Unavailable(ProtocolError),
}

impl LaunchFailure {
    /// Returns the error reported to the caller.
    #[must_use]
    pub fn error(&self) -> &ProtocolError {
        match self {
            Self::Cleaned(error) | Self::Unavailable(error) => error,
        }
    }

    /// Consumes the failure and returns its error.
    #[must_use]
    pub fn into_error(self) -> ProtocolError {
        match self {
            Self::Cleaned(error) | Self::Unavailable(error) => error,
        }
    }
}

/// Why a previous generation could not be proven ended.
#[derive(Debug)]
pub enum PreviousLive {
    /// The supervisor could not be inspected; nothing was touched.
    Unavailable(ProtocolError),
    /// The previous generation may still own a live PTY.
    Ambiguous(ProtocolError),
}

impl PreviousLive {
    /// Consumes the refusal and returns its error.
    #[must_use]
    pub fn into_error(self) -> ProtocolError {
        match self {
            Self::Unavailable(error) | Self::Ambiguous(error) => error,
        }
    }
}

/// Evidence the durable record holds about a generation being replaced.
#[derive(Debug, Clone)]
pub struct PreviousGeneration {
    /// Session whose generation is being replaced.
    pub session_id: String,
    /// Job of the previous generation, when the record names one.
    pub generation: Option<Generation>,
    /// Worker identifier whose journal belongs to that generation.
    pub worker_id: Option<String>,
}

/// Lifecycle engine bound to one registry's supervisor and paths.
#[derive(Debug, Clone, Copy)]
pub struct Lifecycle<'a> {
    /// Native (or dev/test) supervisor.
    pub supervisor: &'a Arc<dyn WorkerLauncher>,
    /// Tracks the retirements a startup pass may stop waiting for.
    pub(crate) tasks: &'a BackgroundTasks,
    /// Supervision inputs.
    pub config: &'a SupervisionConfig,
    /// Root of the per-session worker sockets.
    pub runtime_root: &'a Path,
    /// Root of the per-session worker journals.
    pub state_root: &'a Path,
    /// Daemon instance that claims the controller lease.
    pub daemon_instance_id: &'a str,
    /// Bound on waiting for a new generation's authenticated socket.
    pub connect_deadline: Duration,
    /// Deadlines applied to every exchange on the workers this engine connects.
    pub exchange_deadlines: super::ExchangeDeadlines,
    /// Process observer used to prove a previous worker ended.
    pub inspector: &'a dyn ProcessInspector,
    /// Connector selecting real Unix sockets or a simulated network.
    pub dialer: &'a super::WorkerDialer,
}

impl Lifecycle<'_> {
    /// Registers `generation` and returns its authenticated worker.
    ///
    /// Commit points 2 and 3: the job is started, then the worker is accepted
    /// only when its journal names exactly this generation. On failure the job
    /// is reconciled as described in the module documentation, so an `Err`
    /// never leaves an untracked live job behind unless it is
    /// [`LaunchFailure::Unavailable`].
    ///
    /// # Errors
    ///
    /// Returns [`LaunchFailure`] classifying what is left of the generation.
    pub async fn launch(&self, generation: &Generation) -> Result<Worker, LaunchFailure> {
        self.launch_stopping(generation, None).await
    }

    /// [`Self::launch`] of a worker that has to stop its program itself when
    /// the manager stops its job, which it is given `main_first` to do.
    ///
    /// # Errors
    ///
    /// Returns the [`Self::launch`] errors.
    pub async fn launch_stopping(
        &self,
        generation: &Generation,
        main_first: Option<Duration>,
    ) -> Result<Worker, LaunchFailure> {
        worker_socket(self.runtime_root, generation.session_id())
            .map_err(LaunchFailure::Cleaned)?;
        let mut definition = job_definition(self.config, generation).map_err(|error| {
            LaunchFailure::Cleaned(lifecycle_error(
                "worker_definition_invalid",
                error.to_string(),
            ))
        })?;
        if let Some(exit_timeout) = main_first {
            definition = definition.stopping_main_first(exit_timeout);
        }
        let id = generation.service_id();
        let started = Instant::now();
        let failure = match self.supervisor.start(&id, &definition).await {
            Ok(()) => {
                let deadline = started + self.connect_deadline;
                match self.connect_until(generation, deadline).await {
                    Ok(worker) => return Ok(worker),
                    Err(NotReady::Elapsed) => lifecycle_error(
                        "worker_connect_failed",
                        format!(
                            "worker generation {id} did not accept connections within {:?}",
                            self.connect_deadline
                        ),
                    ),
                    Err(NotReady::Ended(end)) => self.exited_before_ready(&id, end).await,
                }
            }
            Err(
                error @ (SupervisorError::InvalidDefinition { .. }
                | SupervisorError::InvalidServiceId(_)),
            ) => {
                return Err(LaunchFailure::Cleaned(lifecycle_error(
                    "worker_definition_invalid",
                    error.to_string(),
                )));
            }
            Err(error) => lifecycle_error(
                "worker_manager_unavailable",
                format!("failed to start worker generation {id}: {error}"),
            ),
        };
        tracing::warn!(
            session_id = generation.session_id(),
            worker.generation = generation.generation(),
            error = %failure,
            "worker generation is not ready; reconciling its job"
        );
        self.settle(generation, started, failure).await
    }

    /// Retires a generation whose worker connected but could not be used.
    ///
    /// # Errors
    ///
    /// Returns [`LaunchFailure::Unavailable`] carrying `cause` when the
    /// supervisor could not retire the job; otherwise
    /// [`LaunchFailure::Cleaned`] with `cause`.
    pub async fn abandon(&self, generation: &Generation, cause: ProtocolError) -> LaunchFailure {
        match self.retire(generation).await {
            Ok(()) => LaunchFailure::Cleaned(cause),
            Err(error) => {
                tracing::warn!(
                    session_id = generation.session_id(),
                    worker.generation = generation.generation(),
                    error = %error,
                    "failed to retire an abandoned worker generation"
                );
                LaunchFailure::Unavailable(supervision_unavailable(generation, &error))
            }
        }
    }

    /// Stops and unregisters exactly `generation`; an absent job is success.
    ///
    /// # Errors
    ///
    /// Returns the supervisor error for any other failure.
    pub async fn retire(&self, generation: &Generation) -> Result<(), SupervisorError> {
        match self.retire_job(&generation.service_id()).await {
            Ok(()) | Err(SupervisorError::NotFound(_)) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Reads how the service manager saw the generation's job end.
    ///
    /// Must run before [`Self::retire`]: retirement resets the failed job
    /// and with it the evidence. `None` when the manager holds none (the job
    /// is gone or did not fail); a failed read is logged and also `None`,
    /// because the evidence is diagnostic and never blocks a classification.
    pub async fn exit_evidence(&self, generation: &Generation) -> Option<RuntimeExit> {
        let id = generation.service_id();
        match self.supervisor.exit_evidence(&id).await {
            Ok(evidence) => evidence.as_ref().map(runtime_exit),
            Err(error) => {
                tracing::debug!(
                    service_id = %id,
                    error = %error,
                    "exit evidence of an ended worker job is unavailable"
                );
                None
            }
        }
    }

    /// Proves the previous generation ended, then retires its job.
    ///
    /// A previous worker whose journal is terminal only retains its final
    /// output, so it is retired first. Otherwise the job must be absent or
    /// ended without a process, or have no process in a state that proves
    /// nothing while a journal exists, and the journal's worker process must
    /// not be running. Native recovery calls this before minting a new generation, so
    /// two generations of one session never run at once (they would also
    /// contend for the per-session socket).
    ///
    /// A missing journal means the previous worker never journaled, so there
    /// is no process to cross-check. A journal that exists but cannot be read,
    /// decoded, or matched to its path proves nothing about that process and
    /// is refused as ambiguous.
    ///
    /// A present job is retired only when it is provably the previous
    /// generation's ([`job_identity_mismatch`]): retirement acts on the service
    /// ID, which a foreign or rewritten job can hold even when the journal
    /// proves the previous runtime ended.
    ///
    /// # Errors
    ///
    /// Returns [`PreviousLive`] when the previous generation cannot be proven
    /// ended, with [`IDENTITY_MISMATCH`] when its journal or job is not the
    /// previous generation's; nothing is started or killed in that case.
    pub async fn retire_previous(&self, previous: &PreviousGeneration) -> Result<(), PreviousLive> {
        let journal = match previous.worker_id.as_deref() {
            None => None,
            Some(worker_id) => match read_journal(self.state_root, &previous.session_id, worker_id)
            {
                Ok(journal) => Some(journal),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => {
                    tracing::warn!(
                        session_id = %previous.session_id,
                        worker.id = worker_id,
                        error = %error,
                        "previous worker journal is unreadable; recovery is refused"
                    );
                    return Err(PreviousLive::Ambiguous(lifecycle_error(
                        SUPERVISION_AMBIGUOUS,
                        format!(
                            "previous worker {worker_id} of session {} has an unreadable journal: {error}",
                            previous.session_id
                        ),
                    )));
                }
            },
        };
        let runtime_ended = journal.as_ref().is_some_and(JournalFacts::runtime_ended);
        let Some(generation) = &previous.generation else {
            return self.prove_worker_process_ended(journal.as_ref(), runtime_ended);
        };
        if let Some(journal) = &journal {
            if journal.generation != generation.generation() {
                return Err(PreviousLive::Ambiguous(lifecycle_error(
                    IDENTITY_MISMATCH,
                    format!(
                        "previous worker journal names generation {} instead of {}",
                        journal.generation,
                        generation.generation()
                    ),
                )));
            }
        }
        let observation = self.inspect(generation).await.map_err(|error| {
            PreviousLive::Unavailable(supervision_unavailable(generation, &error))
        })?;
        // Retirement stops whatever job holds the service ID, so a job that is
        // not provably this generation's is refused rather than retired.
        if let Some(observation) = &observation {
            let worker = journal.as_ref().map(JournalFacts::worker_identity);
            if let Some(detail) = job_identity_mismatch(observation, generation, worker) {
                return Err(PreviousLive::Ambiguous(lifecycle_error(
                    IDENTITY_MISMATCH,
                    detail,
                )));
            }
        }
        let job_live = observation.as_ref().is_some_and(observation_live);
        // A job that only lacks a process proves nothing either way, so the
        // journaled worker process decides.
        let decided_by_journal =
            journal.is_some() && observation.as_ref().is_some_and(observation_unproven);
        if job_live && !runtime_ended && !decided_by_journal {
            return Err(PreviousLive::Ambiguous(lifecycle_error(
                SUPERVISION_AMBIGUOUS,
                format!(
                    "previous worker generation {} is still running",
                    generation.service_id()
                ),
            )));
        }
        if !job_live || decided_by_journal {
            self.prove_worker_process_ended(journal.as_ref(), runtime_ended)?;
        }
        self.retire(generation)
            .await
            .map_err(|error| PreviousLive::Unavailable(supervision_unavailable(generation, &error)))
    }

    /// Retires `generation` for the removal of its session and proves its
    /// workers gone.
    ///
    /// Removal deletes the only record of the generation, so success must
    /// mean no worker of it can still own a PTY. `workers` are the processes
    /// of every journal naming the generation whose runtime has not ended;
    /// the caller collects them from a complete journal scan. After the job
    /// is retired each of them must be gone: a retired job gets the worker
    /// exit timeout to take them down, while an absent job cannot, so a
    /// worker still running beside it is refused at once.
    ///
    /// # Errors
    ///
    /// Returns [`PreviousLive::Unavailable`] when the supervisor cannot
    /// retire the job or the startup retirement budget ran out before the
    /// workers were proven gone, and [`PreviousLive::Ambiguous`] when a worker
    /// process still runs, or cannot be inspected, after the retirement.
    pub async fn retire_for_removal(
        &self,
        generation: &Generation,
        workers: &[ProcessIdentity],
    ) -> Result<(), PreviousLive> {
        let retired_job = match self.retire_job(&generation.service_id()).await {
            Ok(()) => true,
            Err(SupervisorError::NotFound(_)) => false,
            Err(error) => {
                return Err(PreviousLive::Unavailable(supervision_unavailable(
                    generation, &error,
                )))
            }
        };
        let give_up_at = Instant::now()
            + if retired_job {
                self.config.worker_exit_timeout
            } else {
                Duration::ZERO
            };
        within_startup_retire_budget(async {
            loop {
                let proof = self.prove_processes_ended(generation, workers);
                let now = Instant::now();
                if proof.is_ok() || now >= give_up_at {
                    return proof;
                }
                tokio::time::sleep(SUPERVISION_POLL_INTERVAL.min(give_up_at - now)).await;
            }
        })
        .await
        .unwrap_or_else(|| {
            Err(PreviousLive::Unavailable(supervision_unavailable(
                generation,
                &retirement_timed_out(),
            )))
        })
    }

    /// Proves that none of `workers` of `generation` is running.
    fn prove_processes_ended(
        &self,
        generation: &Generation,
        workers: &[ProcessIdentity],
    ) -> Result<(), PreviousLive> {
        for worker in workers {
            match self.inspector.is_running(*worker) {
                Ok(false) => {}
                Ok(true) => {
                    return Err(PreviousLive::Ambiguous(lifecycle_error(
                        SUPERVISION_AMBIGUOUS,
                        format!(
                            "worker process {} of generation {} is still running",
                            worker.pid,
                            generation.service_id()
                        ),
                    )));
                }
                Err(error) => {
                    return Err(PreviousLive::Ambiguous(lifecycle_error(
                        SUPERVISION_AMBIGUOUS,
                        format!("worker process {} cannot be inspected: {error}", worker.pid),
                    )));
                }
            }
        }
        Ok(())
    }

    fn prove_worker_process_ended(
        &self,
        journal: Option<&JournalFacts>,
        runtime_ended: bool,
    ) -> Result<(), PreviousLive> {
        if runtime_ended {
            return Ok(());
        }
        let Some(journal) = journal else {
            return Ok(());
        };
        let identity = journal.worker_identity().map_err(|detail| {
            PreviousLive::Ambiguous(lifecycle_error(IDENTITY_MISMATCH, detail))
        })?;
        match self.inspector.is_running(identity) {
            Ok(false) => Ok(()),
            Ok(true) => Err(PreviousLive::Ambiguous(lifecycle_error(
                SUPERVISION_AMBIGUOUS,
                format!(
                    "previous worker process {} of session {} is still running",
                    journal.worker_pid, journal.session_id
                ),
            ))),
            Err(error) => Err(PreviousLive::Ambiguous(lifecycle_error(
                SUPERVISION_AMBIGUOUS,
                format!("previous worker process cannot be inspected: {error}"),
            ))),
        }
    }

    /// Connects to the generation's socket until `deadline`.
    ///
    /// Socket attempts and job inspections run concurrently, each bounded by
    /// `deadline`, so a slow or unavailable supervisor never delays an
    /// attempt and never extends the wait. A job that provably ended (absent,
    /// or no process in a state that cannot produce one) stops further
    /// attempts, but an attempt already in flight always runs to completion:
    /// cancelling it could leave the controller lease held by a connection
    /// the worker has not yet seen close. Outcomes rank as a worker that
    /// answered, then a proven end, then the elapsed deadline, also when they
    /// coincide.
    async fn connect_until(
        &self,
        generation: &Generation,
        deadline: Instant,
    ) -> Result<Worker, NotReady> {
        let stop = CancellationToken::new();
        let attempts = self.connect_attempts(generation, deadline, &stop);
        let watch = self.watch_end(generation, deadline);
        tokio::pin!(attempts, watch);
        let mut end = None;
        loop {
            tokio::select! {
                biased;
                worker = &mut attempts => {
                    if let Some(worker) = worker {
                        return Ok(worker);
                    }
                    // An end reported at the same instant as the deadline
                    // still outranks the deadline.
                    let end = end.or_else(|| (&mut watch).now_or_never());
                    return Err(end.map_or(NotReady::Elapsed, NotReady::Ended));
                }
                reported = &mut watch, if end.is_none() => {
                    end = Some(reported);
                    stop.cancel();
                }
            }
        }
    }

    /// Retries the generation's socket every poll interval until `deadline`
    /// or until `stop` is cancelled.
    ///
    /// Every attempt is bounded by `deadline` and never interrupted by
    /// `stop`; the last one starts no later than `deadline`, so a worker that
    /// became ready just before it is adopted.
    async fn connect_attempts(
        &self,
        generation: &Generation,
        deadline: Instant,
        stop: &CancellationToken,
    ) -> Option<Worker> {
        loop {
            if let Some(worker) = self.try_connect(generation, deadline, Some(stop)).await {
                return Some(worker);
            }
            let now = Instant::now();
            if now >= deadline || stop.is_cancelled() {
                return None;
            }
            tokio::select! {
                () = tokio::time::sleep_until((now + SUPERVISION_POLL_INTERVAL).min(deadline)) => {}
                () = stop.cancelled() => return None,
            }
        }
    }

    /// Inspects the generation's job every poll interval and returns once it
    /// provably ended.
    ///
    /// Each inspection is cut off at `deadline`; after it, this never
    /// completes, so the socket attempts alone decide the outcome.
    async fn watch_end(&self, generation: &Generation, deadline: Instant) -> JobEnd {
        loop {
            match tokio::time::timeout_at(deadline, self.job_end(generation)).await {
                Ok(Some(end)) => return end,
                Ok(None) => {}
                Err(_elapsed) => {
                    tracing::debug!(
                        session_id = generation.session_id(),
                        worker.generation = generation.generation(),
                        "worker job inspection did not finish before the connect deadline"
                    );
                    break;
                }
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            tokio::time::sleep_until((now + SUPERVISION_POLL_INTERVAL).min(deadline)).await;
        }
        std::future::pending().await
    }

    /// Returns how the generation's job ended, or `None` while it may still
    /// produce a worker or cannot be inspected.
    async fn job_end(&self, generation: &Generation) -> Option<JobEnd> {
        match self.inspect(generation).await {
            Ok(None) => Some(JobEnd::Absent),
            Ok(Some(observation)) if !observation_live(&observation) => {
                Some(JobEnd::Ended(observation.state))
            }
            Ok(Some(_)) => None,
            Err(error) => {
                tracing::debug!(
                    session_id = generation.session_id(),
                    worker.generation = generation.generation(),
                    error = %error,
                    "worker job cannot be inspected while its socket is awaited"
                );
                None
            }
        }
    }

    /// Builds the error of a job that ended before its worker was ready,
    /// with the exit status where the supervisor retains it.
    async fn exited_before_ready(&self, id: &ServiceId, end: JobEnd) -> ProtocolError {
        let exit = match self.supervisor.exit_status(id).await {
            Ok(exit) => exit,
            Err(error) => {
                tracing::debug!(
                    service_id = %id,
                    error = %error,
                    "exit status of an ended worker job is unavailable"
                );
                None
            }
        };
        lifecycle_error(
            WORKER_EXITED_BEFORE_READY,
            format!(
                "worker generation {id} ended before accepting connections ({})",
                end.describe(exit)
            ),
        )
    }

    /// Makes one attempt to adopt the generation's worker, abandoned at
    /// `until`.
    ///
    /// A `ControllerBusy` rejection is retried every poll interval until
    /// `until`: the worker releases a lease only once it has processed the
    /// previous controller connection's close. A cancelled `stop` ends the
    /// retries after a completed rejection; it never interrupts a connect in
    /// flight.
    async fn try_connect(
        &self,
        generation: &Generation,
        until: Instant,
        stop: Option<&CancellationToken>,
    ) -> Option<Worker> {
        let socket = self
            .runtime_root
            .join(generation.session_id())
            .join(pohunek_platform::paths::WORKER_SOCKET_NAME);
        let worker = loop {
            let attempt = tokio::time::timeout_at(
                until,
                Worker::connect_via(
                    self.dialer.clone(),
                    &socket,
                    generation.session_id(),
                    self.daemon_instance_id,
                ),
            )
            .await
            .inspect(|connected| {
                if let Ok(worker) = connected {
                    worker.set_exchange_deadlines(self.exchange_deadlines);
                }
            });
            match attempt {
                Ok(Err(
                    error @ WorkerError::Rejected {
                        code: ControlCode::ControllerBusy,
                        ..
                    },
                )) => {
                    let now = Instant::now();
                    if now >= until {
                        tracing::debug!(
                            session_id = generation.session_id(),
                            error = %error,
                            "worker controller lease stayed busy until the attempt deadline"
                        );
                        return None;
                    }
                    if stop.is_some_and(CancellationToken::is_cancelled) {
                        tracing::debug!(
                            session_id = generation.session_id(),
                            error = %error,
                            "worker job ended while its controller lease was busy"
                        );
                        return None;
                    }
                    tracing::debug!(
                        session_id = generation.session_id(),
                        error = %error,
                        "waiting for the previous controller lease to close"
                    );
                    let retry =
                        tokio::time::sleep_until((now + SUPERVISION_POLL_INTERVAL).min(until));
                    match stop {
                        Some(stop) => {
                            tokio::select! {
                                () = retry => {}
                                () = stop.cancelled() => return None,
                            }
                        }
                        None => retry.await,
                    }
                }
                other => break other,
            }
        };
        let worker = match worker {
            Ok(Ok(worker)) => worker,
            Ok(Err(error)) => {
                tracing::debug!(
                    session_id = generation.session_id(),
                    error = %error,
                    "worker socket not ready yet"
                );
                return None;
            }
            Err(_elapsed) => return None,
        };
        self.accept_worker(generation, worker).await
    }

    /// Accepts a connected worker only when its journal names exactly this
    /// generation, then arms the exit watch for its process.
    ///
    /// Boxed so the connection attempt's own state does not hold the worker
    /// across these awaits.
    fn accept_worker<'a>(
        &'a self,
        generation: &'a Generation,
        worker: Worker,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Worker>> + Send + 'a>> {
        Box::pin(async move {
            let worker_id = worker.worker_id().await;
            match read_journal(self.state_root, generation.session_id(), worker_id.as_str()) {
                Ok(journal) if journal.generation == generation.generation() => {
                    let process = journal.worker_identity();
                    drop(journal);
                    self.watch_exit(generation, process).await;
                    Some(worker)
                }
                Ok(journal) => {
                    tracing::warn!(
                        session_id = generation.session_id(),
                        worker.generation = generation.generation(),
                        journal.generation = %journal.generation,
                        "worker socket is served by another generation"
                    );
                    None
                }
                Err(error) => {
                    tracing::warn!(
                        session_id = generation.session_id(),
                        error = %error,
                        "connected worker has no readable journal"
                    );
                    None
                }
            }
        })
    }

    /// Asks the supervisor to record how the connected worker's process ends,
    /// for a manager that keeps no exit verdict itself.
    ///
    /// The exit evidence is diagnostic, so a journal identity that cannot be
    /// read or a watch that cannot be armed is logged and never fails the
    /// connection.
    async fn watch_exit(&self, generation: &Generation, process: Result<ProcessIdentity, String>) {
        let id = generation.service_id();
        let process = match process {
            Ok(process) => process,
            Err(detail) => {
                tracing::debug!(service_id = %id, detail, "worker exit watch needs a process identity");
                return;
            }
        };
        if let Err(error) = self.supervisor.watch_exit(&id, process).await {
            tracing::debug!(
                service_id = %id,
                error = %error,
                "worker exit watch could not be armed"
            );
        }
    }

    /// Reconciles a generation after a failed or timed-out start.
    async fn settle(
        &self,
        generation: &Generation,
        started: Instant,
        cause: ProtocolError,
    ) -> Result<Worker, LaunchFailure> {
        let mut first_process: Option<(ProcessIdentity, Instant)> = None;
        loop {
            let observation = match self.inspect(generation).await {
                Ok(observation) => observation,
                Err(error) => {
                    return Err(LaunchFailure::Unavailable(supervision_unavailable(
                        generation, &error,
                    )));
                }
            };
            let Some(observation) = observation.filter(observation_live) else {
                // Absent, or ended without a process: nothing can become ready,
                // so only the definition is left to clean up.
                return Err(self.abandon(generation, cause).await);
            };
            let now = Instant::now();
            let give_up_at = match observation.process {
                Some(process) => {
                    let seen = match first_process {
                        Some((identity, seen)) if identity == process => seen,
                        _ => {
                            first_process = Some((process, now));
                            now
                        }
                    };
                    seen + self.config.worker_initialize
                }
                None => started + self.config.worker_initialize,
            };
            if observation.process.is_some() {
                // Every settle attempt gets at least one poll interval, even
                // at the initialization deadline.
                let until = give_up_at.max(Instant::now() + SUPERVISION_POLL_INTERVAL);
                if let Some(worker) = self.try_connect(generation, until, None).await {
                    tracing::info!(
                        session_id = generation.session_id(),
                        worker.generation = generation.generation(),
                        "adopted a late worker generation"
                    );
                    return Ok(worker);
                }
            }
            let now = Instant::now();
            if now >= give_up_at {
                return Err(self.abandon(generation, cause).await);
            }
            tokio::time::sleep(SUPERVISION_POLL_INTERVAL.min(give_up_at - now)).await;
        }
    }

    /// Inspects the generation's job; `Ok(None)` means proven absent.
    ///
    /// A `Race` is retried a bounded number of times and never read as absent.
    ///
    /// # Errors
    ///
    /// Returns the supervisor error for anything but a proven absence,
    /// including a `Race` that persisted through every retry.
    pub(crate) async fn inspect(
        &self,
        generation: &Generation,
    ) -> Result<Option<ServiceObservation>, SupervisorError> {
        self.inspect_service(&generation.service_id()).await
    }

    /// Inspects the job named `id`; `Ok(None)` means proven absent.
    ///
    /// A `Race` is retried a bounded number of times and never read as absent.
    ///
    /// # Errors
    ///
    /// Returns the supervisor error for anything but a proven absence,
    /// including a `Race` that persisted through every retry.
    pub(crate) async fn inspect_service(
        &self,
        id: &ServiceId,
    ) -> Result<Option<ServiceObservation>, SupervisorError> {
        let mut races = 0;
        loop {
            match self.supervisor.inspect(id).await {
                Ok(observation) => return Ok(Some(observation)),
                Err(SupervisorError::NotFound(_)) => return Ok(None),
                Err(SupervisorError::Race { operation }) if races < MAX_INSPECT_RACES => {
                    races += 1;
                    tracing::debug!(
                        service_id = %id,
                        operation,
                        races,
                        "worker job changed during inspection; retrying"
                    );
                    tokio::time::sleep(SUPERVISION_POLL_INTERVAL).await;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

/// Why waiting for a new generation's socket produced no worker.
#[derive(Debug)]
enum NotReady {
    /// The connect deadline elapsed while the job could still produce one.
    Elapsed,
    /// The job provably ended first.
    Ended(JobEnd),
}

/// Evidence that a started job ended before its worker was ready.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobEnd {
    /// The supervisor no longer knows the job.
    Absent,
    /// The job has no process in a state that cannot produce one.
    Ended(ServiceState),
}

impl JobEnd {
    /// Describes the end, preferring the process's exit status.
    fn describe(self, exit: Option<JobExit>) -> String {
        match (exit, self) {
            (Some(exit), _) => format!("worker process ended with {exit}"),
            (None, Self::Absent) => "its job is no longer registered".to_owned(),
            (None, Self::Ended(state)) => {
                format!("its job ended in state {state:?} without a process")
            }
        }
    }
}

/// Resolves a session's worker control socket below `runtime_root`.
///
/// Refuses a socket the worker could never bind: the published path and the
/// longest staged bind path beside it must both fit the platform limit
/// ([`pohunek_platform::paths::worker_socket_path`]).
///
/// # Errors
///
/// Returns [`WORKER_SOCKET_PATH_INVALID`] naming the path and the limit, or
/// `invalid_worker_identity` for a session ID that cannot name a worker.
pub(crate) fn worker_socket(
    runtime_root: &Path,
    session_id: &str,
) -> Result<PathBuf, ProtocolError> {
    let platform = Platform::current().map_err(|error| {
        ProtocolError::new(
            ErrorClass::Configuration,
            WORKER_SOCKET_PATH_INVALID,
            error.to_string(),
            None,
        )
    })?;
    match pohunek_platform::paths::worker_socket_path(runtime_root, session_id, platform) {
        Ok(Some(socket)) => Ok(socket),
        Ok(None) => Err(lifecycle_error(
            "invalid_worker_identity",
            format!("session {session_id} cannot name a worker"),
        )),
        Err(error) => Err(ProtocolError::new(
            ErrorClass::Configuration,
            WORKER_SOCKET_PATH_INVALID,
            format!("session {session_id} cannot bind its worker socket: {error}"),
            Some(WORKER_SOCKET_RECOVERY.to_owned()),
        )),
    }
}

/// Recovery hint of [`WORKER_SOCKET_PATH_INVALID`].
///
/// Worker sockets live below the daemon's runtime directory, which
/// `XDG_RUNTIME_DIR` selects; nothing else in the path is operator-chosen.
const WORKER_SOCKET_RECOVERY: &str =
    "start pohunekd with a shorter XDG_RUNTIME_DIR so worker socket paths fit the platform limit";

/// Returns why a present job is not exactly `generation`'s job, if it is not.
///
/// The backend's recorded definition must run the generation's executable
/// with its `--session-id` and `--worker-generation` arguments, and a main
/// process must be the journaled worker `worker` (its parsed identity, or why
/// the journaled identity is malformed). Facts the backend or journal lacks
/// are not compared.
pub(crate) fn job_identity_mismatch(
    observation: &ServiceObservation,
    generation: &Generation,
    worker: Option<Result<ProcessIdentity, String>>,
) -> Option<String> {
    if let Some(definition) = &observation.definition {
        if definition.executable != generation.executable() {
            return Some(format!(
                "job {} runs {} instead of {}",
                observation.id,
                definition.executable.display(),
                generation.executable().display()
            ));
        }
        let names = |flag: &str, value: &str| {
            definition
                .arguments
                .windows(2)
                .any(|pair| pair[0] == flag && pair[1] == value)
        };
        if !names("--session-id", generation.session_id())
            || !names("--worker-generation", generation.generation())
        {
            return Some(format!(
                "job {} does not name session {} generation {}",
                observation.id,
                generation.session_id(),
                generation.generation()
            ));
        }
    }
    match (observation.process, worker) {
        (Some(_), Some(Err(detail))) => Some(detail),
        (Some(process), Some(Ok(journal))) if process != journal => Some(format!(
            "job {} main process {} is not the journaled worker {}",
            observation.id, process.pid, journal.pid
        )),
        _ => None,
    }
}

/// Whether an observed job may still have or produce a worker process.
pub(crate) fn observation_live(observation: &ServiceObservation) -> bool {
    observation.process.is_some()
        || matches!(
            observation.state,
            ServiceState::Starting | ServiceState::Running | ServiceState::Unknown
        )
}

/// Whether a live-looking job has neither a process nor a state that proves
/// one.
///
/// launchd reports a loaded label without a matching process this way; it
/// cannot tell a job that has not spawned yet from one whose process exited.
/// Such a job counts as ended only when its journaled worker process is
/// proven not running; without a journal it is bounded by the worker
/// initialization deadline instead.
pub(crate) fn observation_unproven(observation: &ServiceObservation) -> bool {
    observation.process.is_none() && observation.state == ServiceState::Unknown
}

fn supervision_unavailable(generation: &Generation, error: &SupervisorError) -> ProtocolError {
    lifecycle_error(
        SUPERVISION_UNAVAILABLE,
        format!(
            "worker generation {} cannot be supervised: {error}",
            generation.service_id()
        ),
    )
}

fn lifecycle_error(code: &str, message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ErrorClass::Runtime, code, message, None)
}

/// Worker journal facts the lifecycle engine relies on.
#[derive(Debug, Clone, Deserialize)]
struct JournalFacts {
    schema_version: u32,
    session_id: String,
    worker_id: String,
    generation: String,
    worker_pid: u32,
    worker_start_identity: String,
    phase: JournalPhase,
}

impl JournalFacts {
    /// Parses the journaled worker process identity.
    fn worker_identity(&self) -> Result<ProcessIdentity, String> {
        let start_identity = self
            .worker_start_identity
            .parse::<StartIdentity>()
            .map_err(|error| format!("worker journal start identity is malformed: {error}"))?;
        Ok(ProcessIdentity {
            pid: self.worker_pid,
            start_identity,
        })
    }

    /// Whether the journal proves the PTY runtime is no longer running.
    fn runtime_ended(&self) -> bool {
        matches!(
            self.phase,
            JournalPhase::Terminal | JournalPhase::NeverInitialized
        )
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

/// Reads one worker journal through the owner-private state tree.
fn read_journal(
    state_root: &Path,
    session_id: &str,
    worker_id: &str,
) -> std::io::Result<JournalFacts> {
    if pohunek_platform::paths::valid_worker_session_id(session_id).is_none()
        || pohunek_platform::paths::valid_worker_id(worker_id).is_none()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "worker journal identity is malformed",
        ));
    }
    let bytes = TrustedDir::open_absolute(state_root, 0o700)
        .and_then(|root| root.open_child(session_id, 0o700))
        .and_then(|session| {
            session.read_file(format!("{worker_id}.json"), 0o600, MAX_WORKER_JOURNAL_BYTES)
        })
        // The OS error kind is kept so a missing journal stays `NotFound`.
        .map_err(|error| {
            std::io::Error::new(error.io_kind().unwrap_or(std::io::ErrorKind::Other), error)
        })?;
    let journal_path = state_root
        .join(session_id)
        .join(format!("{worker_id}.json"));
    require_supported_journal_schema(&bytes, &journal_path, session_id, worker_id)?;
    let journal = serde_json::from_slice::<JournalFacts>(&bytes)?;
    if !journal_schema_supported(journal.schema_version)
        || journal.session_id != session_id
        || journal.worker_id != worker_id
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "worker journal identity does not match its path",
        ));
    }
    Ok(journal)
}

/// Maps the service manager's verdict on a job to the wire exit.
///
/// The cause comes from the manager's `Result` token and never from the
/// signal, because an OOM kill reports the stop signal as the main status.
/// A token outside the documented set is `other`. The killer is named only
/// for an `oom_kill` and only when the counters evidence exactly one: a
/// systemd-oomd kill also ends the unit with `Result=oom-kill`, so the
/// counters, not the result, tell the killers apart.
pub(crate) fn runtime_exit(evidence: &ExitEvidence) -> RuntimeExit {
    let cause = match evidence.result() {
        "oom-kill" => "oom_kill",
        "signal" => "signal",
        "exit-code" => "exit_code",
        "core-dump" => "core_dump",
        "timeout" => "timeout",
        "watchdog" => "watchdog",
        "resources" => "resources",
        _ => "other",
    };
    let (signal, code) = match evidence.exit() {
        Some(JobExit::Signal(signal)) => (Some(signal), None),
        Some(JobExit::Code(code)) => (None, Some(code)),
        _ => (None, None),
    };
    RuntimeExit {
        cause: cause.to_owned(),
        signal,
        code,
        oom_killer: (cause == "oom_kill")
            .then(|| oom_killer(evidence))
            .flatten()
            .map(str::to_owned),
        memory_peak_bytes: evidence.memory_peak(),
        ended_at: evidence.exited_at().and_then(format_rfc3339),
    }
}

/// The memory killer the kill counters evidence: the one whose counter is
/// positive while the other reads zero. A counter the manager does not report
/// leaves the killer unnamed.
fn oom_killer(evidence: &ExitEvidence) -> Option<&'static str> {
    match (evidence.oom_kills(), evidence.managed_oom_kills()) {
        (Some(kernel), Some(0)) if kernel > 0 => Some("kernel"),
        (Some(0), Some(managed)) if managed > 0 => Some("systemd_oomd"),
        _ => None,
    }
}

/// Formats a wall-clock time as an RFC 3339 UTC string.
fn format_rfc3339(time: std::time::SystemTime) -> Option<String> {
    time::OffsetDateTime::from(time)
        .format(&time::format_description::well_known::Rfc3339)
        .ok()
}

#[cfg(test)]
#[path = "lifecycle_tests.rs"]
pub(crate) mod tests;
