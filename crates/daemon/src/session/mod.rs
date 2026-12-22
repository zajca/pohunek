//! Logical session registry and durable-worker supervisor.
//!
//! Production sessions delegate PTY ownership to per-session workers. The
//! daemon retains logical metadata and reconstructible semantic observers.
//!
//! ## Lock order
//!
//! Registry locks are taken from an outer level to an inner one, never the
//! reverse; a guard of one level may be held while a lock of a later level is
//! taken.
//!
//! 1. The retention `sweep_lock` serializes sweeps and is the outermost lock:
//!    a sweep holds it across whole removals, each of which takes the removed
//!    session's lifecycle lock (`sweep_retention_at` into `remove_with`).
//! 2. `lifecycle_locks` holds one lifecycle authority per session id for
//!    create, recover, stop, remove, terminal acknowledgement, and the
//!    reconciliation of one session.
//! 3. `identity_commit`, per entry, serializes a session's active-identity
//!    commits and is held across their record and binding writes (the
//!    forwarded-report send task and `apply_worker_metadata_snapshot`).
//! 4. `persist_lock` serializes the unconditional session-record and
//!    resume-binding writes. A writer holds it across the blocking store
//!    I/O and re-reads the session under `sessions` instead of holding
//!    `sessions` across the write.
//! 5. `sessions`, a tokio `RwLock`, maps session ids to entries. A lookup that
//!    only copies out of entries reads it; every read-mutate-commit of
//!    in-memory state writes it. `set_metadata` holds the write guard across
//!    the blocking metadata store write, inside `persist_lock`, so a record
//!    writer cannot replace the merged metadata with an older snapshot.
//!
//! The `std::sync` locks are never held across `.await` (clippy-enforced);
//! tokio locks may be.
//!
//! `input_gate` and `procwatch_scan`, per entry, serialize one complete input
//! transaction and one procwatch scan. No level 1-4 lock is held when one is
//! taken, and none is taken under one: a transaction takes only the worker
//! control mutex, `sessions`, leaves, and background admission, and the scan
//! takes only `sessions` and leaves. Each gate is taken before `sessions`
//! and never while holding it or `identity_commit`. The worker control mutex
//! (`runtime::client`, taken by `reserve_write` and every worker request)
//! precedes `sessions`: a reservation is taken first, then `sessions` is
//! locked under it (`write_delayed_input`, `run_delayed_submit`). The control
//! mutex is held until the worker's acknowledgement is read; an input
//! transaction releases `sessions` in the send-start callback. For a
//! forwarded report `identity_commit` precedes the control mutex: the send
//! task holds it across the worker round trip.
//!
//! The remaining locks are leaves, except for two nested pairs: the hook
//! task slot is held across background admission, which is held across the
//! background `live` map (`spawn_agent_state_hooks` into
//! `BackgroundTasks::spawn`), and the `TurnEvents` journal is held across the
//! per-session `TurnProgress` table (`observe_state` into `abandon_all`).
//! Otherwise each leaf guards one map, slot or task handle, each may be taken
//! while `sessions` is held (the classification flags, the evidence-waiter
//! lookup, and the `TurnEvents` table do), and no other lock is taken while
//! one of them is held: the attach maps, the waiter counters, the
//! classification maps, `launching`, `create_claims`, the create-task
//! `admission`, the settle gates and session maps, the `TurnEvents` mutexes,
//! the retention policy `RwLock`, `runtime_inventory`, `event_log_task`,
//! `agent_state_hook_task`, background `admission` with the `live` map, and
//! trusted-checkout slots.
//!
//! One lock outside the registry bounds this order: the package authority's
//! launch hold (`crate::packages`) precedes the lifecycle lock.
//!
//! A new lock use follows this order or updates this section in the same
//! change.

use custody::CustodyUse;
pub use custody::{ClaimAnswer, OwnerClaim, PendingNotice, SourceMoveRequest, SourceProgress};
pub(crate) use move_stream::{content_error, OpenStream, MOVE_STREAM_PREFIX};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use time::{format_description::well_known::Rfc3339, OffsetDateTime};

use pohunek_service_config::preflight::CODE_WORKER_MARKER_LEGACY;
use pohunek_worker_protocol::LaunchProcess;
use protocol::{
    event, ActivityRevision, AgentActivity, AgentErrorCondition, AgentStateEvent, AttachEvent,
    BackgroundStateEvent, BlockedKind, CwdSource, ErrorClass, Event, ProgramStatusFallback,
    ProjectRemoveResult, ProtocolError, RuntimeId, RuntimeInventoryEntry, RuntimeRef, RuntimeState,
    SessionAttachParams, SessionId, SessionInfo, SessionInputParams, SessionInputResult,
    SessionInputWait, SessionListFilter, SessionNewParams, SessionReleaseAgentParams,
    SessionReleaseAgentResult, SessionRemoveResult, SessionReportAgentParams,
    SessionReportAgentResult, SessionReportNativeIdParams, SessionReportNativeIdResult,
    SessionRuntime, SessionRuntimeIdentity, SessionSetMetadataResult, SessionState,
    SessionStopResult, SessionWarning, StateSource, SubagentInfo, SubagentLifecycle,
    SubagentRevision, UnconfirmedProcess, WorktreeRemoveResult, ATTENTION_CHILDREN_ISOLATE,
    ATTENTION_CHILDREN_METADATA_KEY, PROTOCOL_VERSION,
};
use serde_json::Value;
#[cfg(test)]
use tokio::sync::Notify;
use tokio::sync::{broadcast, mpsc, oneshot, watch, Mutex, RwLock};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, info, warn};
use ulid::Ulid;

use crate::agent::host::{self, InputReadiness, RuntimeDefinition, RuntimeHost};
use crate::agent::profile::options::is_option_id;
use crate::agent::profile::rights::ProfileRights;
use crate::agent::{
    agent_not_resumable, build_pty_command, resume_pty_command_from_launch, InputRules,
    LaunchCommand, LaunchEnv, LaunchOpts, NativeReferenceProvenance, NativeSessionLaunch,
    ProfileRegistry, ResolvedAgent, SessionRef, SessionRefKind, ValidatedLaunchProgram,
};
use crate::catalog_anchor::CatalogTrust;
use crate::detect::{identify_agent, ActivityTransition, Detector, DetectorConfig, Manifest};
use crate::events::{EventOrigin, ProducedEvent};
use crate::external::{
    external_session_id, ExternalSessionChange, ExternalSessions, TranscriptCandidate,
    TranscriptIndex, EXTERNAL_TERMINAL_COLS, EXTERNAL_TERMINAL_ROWS,
};
use crate::integration::launch_input::LaunchKind;
use crate::integration::{
    ENV_DAEMON_ID, ENV_FLAG, ENV_PROTOCOL_VERSION, ENV_SESSION_ID, ENV_SOCKET_PATH,
};
use crate::procwatch::{ExitWatch, Pid, ProcessFact, ProcessIdentity, ProcessInspector};
use crate::project::detect::{project_id, DetectedProject};
use crate::project::{detect_at, ProjectManager};
use crate::runtime::lifecycle::{Generation, LifecycleGuard, SessionLocks};
use crate::runtime::{
    DimensionUpdate, StopWaits, SupervisionConfig, Worker, WorkerError, WorkerLauncher,
};
use crate::store::{
    ActiveAgentOrigin, CreateRequest, DesiredState, LaunchCheckout, ProjectRecord, ReportTransport,
    ResumeBinding, RuntimeRecord, SessionRecord, SessionTransaction, SessionWriteOutcome, Store,
    TransactionKind, WorktreeStatus,
};
use crate::time::now_rfc3339;
use crate::worktree::{
    canonical_or_original, note_backup, run_hook, HookContext, HookEvent, HookStderrCapture,
    HookStderrTail, WorktreeCleanup, WorktreeManager, WorktreeRequest,
};
use native_attestation::{attest_report_caller, unattested, NativeReportRefusal};
use reconcile::LossClassification;

mod agent_label;
mod attach;
pub(crate) mod attention_isolation;
mod background;
mod claim;
mod conflict_stop;
use conflict_stop::CommittedStop;
mod create_request;
mod custody;
mod detector;
mod move_import;
mod move_preflight;
mod move_record;
mod move_stream;
use detector::DetectionSnapshot;
mod diff;
mod forward;
mod handoff;
mod hooks;
mod input;
mod journal_gc;
mod lag;
mod launch_input;
mod loss_group;
use launch_input::LaunchSubject;
mod native_attestation;
mod native_repair;
mod observation;
mod package_pins;
#[cfg(test)]
mod package_scenarios;
mod placement;
mod procwatch;
#[cfg(test)]
mod profile_freeze_tests;
#[cfg(test)]
mod profile_pin_tests;
#[cfg(test)]
mod profile_secret_env_tests;
mod profile_use;
mod read;
mod reconcile;
mod recovery_note;
mod recovery_preflight;
mod search;
#[cfg(all(test, target_os = "linux"))]
pub(crate) use reconcile::worker_import_probe;
mod rejected_lines;
use claim::{ClaimKey, ClaimOrigin, PendingActivity, PendingRelease};
use forward::Forwarded;
pub use native_attestation::ControlPeer;
pub(crate) use native_attestation::PeerStanding;
pub use reconcile::upgrade_preflight;
pub(crate) use rejected_lines::RejectedLinesState;
pub(crate) mod adopt;
pub(crate) mod remove_tree;
mod resume;
mod retention;
pub(crate) mod rights;
mod settle;
mod supervision;
mod target;
mod terminal_ack;
mod tmpdir;
mod turn_events;
mod turn_wait;

pub use crate::packages::ensure::{
    detect_official_runtimes, ensure_official_runtimes, plan_official_runtimes, EnsureError,
    EnsureInputs, OfficialPlan, PlannedProfile,
};
pub use crate::packages::HostTrustAnchor;
pub use attach::{RedeemedAttach, RedeemedRuntime};
pub use background::ShutdownReport;
pub use retention::{spawn_session_retention, POLICY_FILE_NAME as RETENTION_POLICY_NAME};

pub(crate) use observation::{observation_worker_error, runtime_identity};

/// Test-only seam (M-TEST-UTIL): the `session.screen` result the daemon
/// builds from a worker wire snapshot, so an integration scenario can drive
/// the wire-to-public mapping (issue #2538 P3a) without a live PTY. Declared
/// here, in the public module and behind the `test-util` feature like every
/// other seam, so a non-test build never sees a `pub` item it cannot reach.
#[cfg(feature = "test-util")]
pub fn screen_result(
    session_id: &SessionId,
    worker_id: String,
    runtime: protocol::SessionRuntimeIdentity,
    snapshot: &pohunek_worker_protocol::TerminalSnapshot,
) -> Result<protocol::SessionScreenResult, protocol::ProtocolError> {
    observation::screen_result(session_id, worker_id, runtime, snapshot)
}

use attach::{generate_daemon_instance_id, ActiveAttach, PendingAttach};
use hooks::SessionHookRequest;
#[cfg(test)]
use hooks::{parse_agent_activity, spawn_agent_state_hook_dispatcher};
#[cfg(test)]
use input::{build_input_writes, InputSubmission};
use input::{input_rules_for_agent, input_rules_for_definition, plan_initial_input_delivery};
use lag::{log_lag_warn, LagWarnThrottle};
pub use resume::ProfileChange;
use resume::ResumeSnapshot;
pub(crate) use target::ActiveSupervision;
use target::{build_launch_command, LaunchCommandPlan, PtySessionSpec, TargetResolution};
pub use tmpdir::{session_tmp_base_problem, store_session_tmp_root};
pub(crate) use turn_events::{TurnActivity, TurnEdge, TurnEvents, TurnId, TurnOwner, TurnVerdict};

const DEFAULT_ATTACH_TOKEN_TTL: Duration = Duration::from_secs(10);
/// How long a disconnected attach owner keeps its ownership before it lapses.
///
/// A brief reconnect (a dropped TCP connection, a slow client restart) keeps its
/// role without a takeover fight; after this window an `auto` attach claims the
/// session. In-memory only, never persisted.
const DEFAULT_ATTACH_OWNER_GRACE: Duration = Duration::from_secs(30);
/// Time to retain a failed raw attach outcome for one control-plane lookup.
///
/// Clients query the outcome immediately after observing raw EOF. One minute
/// tolerates scheduler stalls without retaining stale stream errors indefinitely.
const DEFAULT_ATTACH_RESULT_TTL: Duration = Duration::from_mins(1);
/// Maximum number of failed raw attach outcomes retained between EOF and detach.
///
/// Attach failures are exceptional and consumed once. This bound prevents a
/// disconnected or malicious client from accumulating daemon memory.
const DEFAULT_ATTACH_RESULT_CAPACITY: usize = 128;
/// Maximum time to wait for a newly activated worker bootstrap socket.
const DEFAULT_WORKER_CONNECT_DEADLINE: Duration = Duration::from_secs(10);
/// Initial retry interval while a systemd worker binds its bootstrap socket.
const WORKER_CONNECT_RETRY: Duration = Duration::from_millis(100);
/// Reason of a runtime whose worker control connection dropped and is being
/// re-established.
const WORKER_CONNECTION_LOST: &str = "worker_connection_lost";
/// Bounds optimistic terminal-state CAS retries before surfacing contention.
const MAX_RUNTIME_TRANSITION_COMMIT_ATTEMPTS: usize = 8;
/// Caps retry load while preserving eventual recovery of unchanged metadata.
const MAX_WORKER_METADATA_RETRY_DELAY: Duration = Duration::from_secs(5);
/// Prevents a persistent retryable failure from flooding daemon logs.
const WORKER_METADATA_RETRY_WARN_INTERVAL: Duration = Duration::from_secs(30);
/// Per-subscriber worker output queue. It absorbs repaint bursts without
/// duplicating the larger raw-history budget for every subscriber.
const DEFAULT_WORKER_SUBSCRIBER_BYTES: u64 = 1_000_000;
/// Number of completed input plans retained by a worker for deduplication.
const DEFAULT_WORKER_WRITE_DEDUP_ENTRIES: u32 = 4_096;
/// Maximum number of recent activity observations retained per session.
///
/// The time window is authoritative for ordinary report rates; the hard cap
/// prevents a misbehaving local hook from growing daemon memory without bound.
const MAX_ACTIVITY_EVIDENCE_HISTORY: usize = 4_096;
/// Keeps evidence through the longest public input-wait deadline.
const ACTIVITY_EVIDENCE_RETENTION: Duration =
    Duration::from_millis(protocol::MAX_SESSION_WAIT_MS as u64);
/// Cadence of a worker's placement escape check.
///
/// Each run reads the whole same-user process table, so it is spaced well
/// apart; a daemon an agent prewarmed lives far longer than one interval, and
/// the stop runs the check once more.
const DEFAULT_PLACEMENT_CHECK_INTERVAL: Duration = Duration::from_secs(30);
/// Longest run of the login check a move asks of the agent program.
const MOVE_LOGIN_CHECK_TIMEOUT: Duration = Duration::from_secs(20);
/// Longest cadence a worker accepts for its placement escape check.
const MAX_PLACEMENT_CHECK_INTERVAL: Duration = Duration::from_hours(1);
/// Final runtime retention while no daemon is present.
const DEFAULT_WORKER_TERMINAL_RETENTION: Duration = Duration::from_hours(24);
/// Durable logical-session record schema; every persisted record kind shares the
/// store-wide schema version.
const SESSION_RECORD_SCHEMA_VERSION: u32 = crate::store::STORE_SCHEMA_VERSION;
/// Bound on how long a graceful shutdown waits for the event-log drain to flush
/// its backlog, so a wedged log write can never hang shutdown.
const EVENT_LOG_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

/// Default per-session raw-output history cap (10 MB), replayed on attach.
///
/// Matches herdr's `DEFAULT_SCROLLBACK_LIMIT_BYTES`; overridable via
/// [`SessionRegistryConfig::output_history_limit_bytes`].
const DEFAULT_OUTPUT_HISTORY_LIMIT_BYTES: usize = 10_000_000;

/// Default wall-clock bound on a per-repository worktree setup script
/// (`.pohunek/setup`). It is a safety cap on a *hang*, not a tight budget — a
/// legitimate script may install dependencies — so it is generous; a script that
/// exceeds it is terminated and surfaced as a non-fatal `setup_script` warning.
/// Overridable via [`SessionRegistryConfig::hook_timeout`].
const DEFAULT_HOOK_TIMEOUT: Duration = Duration::from_mins(5);

/// Bytes of a failing worktree-create hook's stderr kept for the `session.new`
/// warning of a daemon without `service.toml`; the installed default of
/// `hooks.stderr_tail_bytes`.
const DEFAULT_HOOK_STDERR_TAIL_BYTES: u32 = pohunek_service_config::DEFAULT_HOOK_STDERR_TAIL_BYTES;

/// Default for [`SessionRegistryConfig::hook_stderr_release_grace`].
///
/// A hook's short-lived trailing children (a `git` helper, a backgrounded
/// cleanup) close its stderr within moments of the hook's exit; a process that
/// still holds it after two seconds is a long-lived background process, whose
/// stderr the daemon then hands to a drain process so it survives a daemon
/// restart. Raising it widens the window in which a restart still gives that
/// process `SIGPIPE`; lowering it may start a drain for a child that was about
/// to exit.
const DEFAULT_HOOK_STDERR_RELEASE_GRACE: Duration = Duration::from_secs(2);

/// Default upper bound for a freshly spawned agent to expose an input-ready
/// prompt or enable bracketed paste before `session.new --input` is injected.
/// Silent agents use this fallback. It must cover ordinary TUI startup without
/// delaying agents that publish readiness immediately. Overridable via
/// [`SessionRegistryConfig::initial_input_startup_grace`].
const DEFAULT_INITIAL_INPUT_STARTUP_GRACE: Duration =
    pohunek_service_config::DEFAULT_INPUT_TIMING.initial_startup_grace;

/// Default longest time one control input write may wait without the child
/// reading a byte. Overridable via
/// [`SessionRegistryConfig::input_write_stall_timeout`].
const DEFAULT_INPUT_WRITE_STALL_TIMEOUT: Duration =
    pohunek_service_config::DEFAULT_INPUT_TIMING.write_stall_timeout;

/// Default minimum interval between detector "PTY output lag" WARN logs per
/// session. The first lag in a window logs immediately; further lags are counted
/// and folded into one summary WARN once the window elapses. A runaway session
/// (e.g. a self-feeding attach loop) overflows the detector's broadcast channel
/// continuously, so unthrottled logging would flood the log; the detector still
/// resyncs on every lag — only the logging is rate-limited. Overridable via
/// [`SessionRegistryConfig::detector_lag_warn_interval`].
const DEFAULT_DETECTOR_LAG_WARN_INTERVAL: Duration = Duration::from_secs(5);
/// Default process-observer poll interval.
///
/// Polling is only the discovery and fallback path; pidfd exit watches provide
/// immediate stop detection after a process has been observed. One second keeps
/// launch detection responsive without continuously scanning procfs.
const DEFAULT_PROCWATCH_POLL: Duration = Duration::from_secs(1);
/// Backoff ceiling for a quiet session with a stable process tree: a scan
/// every 5 s keeps new children visible within seconds while cutting the idle
/// scan rate fivefold.
const DEFAULT_PROCWATCH_IDLE_POLL_MAX: Duration = Duration::from_secs(5);
/// Default maximum age for an unbound active-agent hook claim.
///
/// Hooks are rich but lossy claims. Thirty seconds gives procwatch enough time
/// to observe a legitimate live process while ensuring a stale claim cannot pin
/// `active_agent` forever.
const DEFAULT_ACTIVE_AGENT_CLAIM_TTL: Duration = Duration::from_secs(30);

/// Short observation waits bound abandoned dedicated connections.
pub const DEFAULT_OBSERVATION_WAIT: Duration =
    Duration::from_millis(protocol::MAX_SESSION_WAIT_MS as u64);
/// Default maximum number of concurrent bounded waits across the daemon.
pub const DEFAULT_GLOBAL_WAITERS: usize = 128;
/// Default maximum number of concurrent bounded waits for one session.
pub const DEFAULT_SESSION_WAITERS: usize = 8;
/// Default `session.wait_turn` duration when a request omits `timeout_ms`.
///
/// The `service.toml` default (see `pohunek_service_config::DEFAULT_WAIT_TIMING`)
/// applies to a daemon started without a service file too. Overridable via
/// [`SessionRegistryConfig::turn_wait_default`].
pub const DEFAULT_TURN_WAIT: Duration = pohunek_service_config::DEFAULT_WAIT_TIMING.turn_default;
/// Default ceiling on a requested `session.wait_turn` duration.
///
/// The `service.toml` default ceiling; it must not exceed
/// `protocol::MAX_SESSION_WAIT_TURN_MS`. Overridable via
/// [`SessionRegistryConfig::turn_wait_max`].
pub const DEFAULT_TURN_WAIT_MAX: Duration = pohunek_service_config::DEFAULT_WAIT_TIMING.turn_max;
/// Default maximum number of concurrent `session.wait_turn` requests.
///
/// Turn waits hold a dedicated connection for minutes; 128 matches the
/// observation pool and leaves room for many manager agents on one host.
pub const DEFAULT_TURN_GLOBAL_WAITERS: usize = 128;
/// Default maximum number of concurrent turn waits targeting one session.
///
/// A session usually has one manager; eight leaves room for observers and a
/// manager restarting its wait while the old connection drains.
pub const DEFAULT_TURN_SESSION_WAITERS: usize = 8;
/// Default number of turn events the in-memory journal retains.
///
/// Turn events arrive at human interaction rate, so 1,024 entries (about
/// 100 KB) cover hours of chained waits across many sessions. A cursor older
/// than the retained window yields `cursor_reset`, never a silent gap.
pub const DEFAULT_TURN_EVENT_CAPACITY: usize = 1_024;
/// Default maximum rendered terminal row count accepted by the daemon.
pub const DEFAULT_SCREEN_ROWS: u16 = 200;
/// Default maximum rendered terminal column count accepted by the daemon.
pub const DEFAULT_SCREEN_COLS: u16 = 500;
/// Default maximum number of links one `session.screen` result carries.
///
/// A dev-server banner or a build log holds a handful of URLs; 64 covers a
/// busy screen without letting a URL-filled one dominate the response.
pub const DEFAULT_SCREEN_LINKS: usize = 64;
/// Default maximum UTF-8 bytes of one reported link URL.
///
/// Longer than any URL a person types or a dev server prints, and half the
/// worker's hard bound; a longer URL is omitted, never truncated.
pub const DEFAULT_SCREEN_LINK_BYTES: usize = 2_048;

const MAX_SESSION_METADATA_KEYS: usize = 32;
const MAX_SESSION_METADATA_KEY_BYTES: usize = 64;
const MAX_SESSION_METADATA_VALUE_BYTES: usize = 4096;
const MAX_SESSION_METADATA_SERIALIZED_BYTES: usize = 16 * 1024;

/// Upper bound on a session display name, in bytes. Generous enough for a short
/// human label (it renders in a single client row and one CLI table cell) while
/// bounding the per-session state the daemon stores and persists in the resume
/// binding. The limit also bounds the longest `[naming]` launch-argument prefix
/// a runtime descriptor may declare (`agent::host::naming`), so raising it
/// refuses descriptors whose prefix validates today.
pub(crate) const MAX_SESSION_NAME_BYTES: usize = 128;

/// Shell command configuration used for the shell runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellCommand {
    program: String,
    args: Vec<String>,
}

impl ShellCommand {
    /// Build a shell command from a program and arguments.
    pub fn new<P, I, A>(program: P, args: I) -> Self
    where
        P: Into<String>,
        I: IntoIterator<Item = A>,
        A: Into<String>,
    {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
        }
    }
}

impl ShellCommand {
    /// The program the shell runtime launches.
    pub(crate) fn program(&self) -> &str {
        &self.program
    }

    /// The arguments the shell runtime launches its program with.
    pub(crate) fn args(&self) -> &[String] {
        &self.args
    }
}

impl Default for ShellCommand {
    fn default() -> Self {
        Self::from_login_shell(std::env::var("SHELL").ok())
    }
}

impl ShellCommand {
    /// Build the login-shell command from a raw `$SHELL` value, falling back
    /// to the daemon's default shell when it is unusable.
    pub(crate) fn from_login_shell(raw: Option<String>) -> Self {
        Self::new(
            crate::agent::resolve_login_shell(raw),
            std::iter::empty::<String>(),
        )
    }
}

/// Runtime configuration for the in-memory registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRegistryConfig {
    /// Command used for the shell runtime.
    pub shell_command: ShellCommand,
    /// Grace period after SIGTERM before falling back to a hard kill.
    pub stop_grace: Duration,
    /// How long after the hard kill a worker waits for the root's death before
    /// the stop fails; never shorter than [`Self::stop_grace`].
    pub kill_reap_deadline: Duration,
    /// How long a worker waits for the durable commit of a stopped session
    /// before it refuses the stop as retryable. The daemon then sends the same
    /// stop once more, so a stop waits at most twice this long for the commit.
    /// A worker fixes its own value
    /// at [`pohunek_service_config::DEFAULT_TERMINAL_COMMIT_WAIT`], so this
    /// field only differs from it in tests that run a worker with another
    /// wait.
    pub terminal_commit_wait: Duration,
    /// Margin added to the worker's own stop bounds before the daemon gives up
    /// on a worker that has not answered a stop.
    pub worker_stop_headroom: Duration,
    /// How long a stop waits for an earlier exchange on the worker's control
    /// connection to finish. Every such exchange is bounded by the worker's
    /// own limits, the longest being [`pohunek_service_config::MAX_DEADLINE`].
    pub worker_exchange_wait: Duration,
    /// How long a stop waits behind an input write that holds the worker's
    /// control connection; an input exchange may legitimately outlast
    /// [`Self::worker_exchange_wait`].
    pub worker_input_stop_wait: Duration,
    /// How long a one-shot attach token may remain pending before redemption.
    pub attach_token_ttl: Duration,
    /// How long a disconnected attach owner keeps ownership before it lapses.
    pub attach_owner_grace: Duration,
    /// Role a new attach asks for when the client names none, from `[attach]
    /// ownership`; [`SessionRegistry::attach_default_ownership`] reports it and
    /// the registry never applies it, because a request that asks for `auto`
    /// cannot be told apart from an automatic reconnect.
    pub attach_ownership: pohunek_service_config::AttachOwnershipPolicy,
    /// How long a failed attach outcome remains available to `session.detach`.
    pub attach_result_ttl: Duration,
    /// Maximum failed attach outcomes retained for one-shot retrieval.
    pub attach_result_capacity: usize,
    /// Per-session cap on the raw-output history buffer replayed on attach.
    pub output_history_limit_bytes: usize,
    /// Maximum raw bytes returned by one `session.output` response.
    pub observation_output_bytes: usize,
    /// Maximum bounded wait accepted by `session.output`.
    pub observation_output_wait: Duration,
    /// Interval between the placement escape checks a worker runs for a
    /// runtime that declares `[placement]`.
    pub placement_check_interval: Duration,
    /// Maximum bounded wait accepted by `session.wait`.
    pub session_wait: Duration,
    /// Maximum terminal rows accepted in a screen snapshot.
    pub observation_screen_rows: u16,
    /// Maximum terminal columns accepted in a screen snapshot.
    pub observation_screen_cols: u16,
    /// Maximum serialized `session.screen` result size.
    pub observation_screen_bytes: usize,
    /// Maximum links in a `session.screen` result.
    pub observation_screen_links: usize,
    /// Maximum URL bytes of one link in a `session.screen` result.
    pub observation_screen_link_bytes: usize,
    /// Maximum concurrent bounded observation waiters.
    pub observation_global_waiters: usize,
    /// Maximum concurrent bounded waiters for one session.
    pub observation_session_waiters: usize,
    /// `session.wait_turn` duration applied when a request omits `timeout_ms`.
    pub turn_wait_default: Duration,
    /// Ceiling on a requested `session.wait_turn` duration; a longer request
    /// fails with `session_wait_limit_exceeded`.
    pub turn_wait_max: Duration,
    /// Maximum concurrent `session.wait_turn` requests.
    pub turn_global_waiters: usize,
    /// Maximum concurrent `session.wait_turn` requests targeting one session.
    pub turn_session_waiters: usize,
    /// Number of turn events the in-memory journal retains.
    pub turn_event_capacity: usize,
    /// Submit delay per runtime id, replacing the host setting and the
    /// descriptor's delay for runtimes whose descriptor marks it
    /// configurable. Production leaves this empty: the host setting below
    /// applies provider-neutrally, and the overrides stay the explicit
    /// per-runtime extension point.
    pub submit_delay_overrides: BTreeMap<RuntimeId, Duration>,
    /// Submit delay of the host configuration, applied to every runtime
    /// whose descriptor marks its submit delay configurable (see
    /// `definition.submit_delay_configurable()`); a per-runtime override
    /// above wins, and a runtime configured by neither keeps the value its
    /// descriptor records. `None` leaves the setting out.
    pub host_submit_delay: Option<Duration>,
    /// Upper bound on how long [`SessionRegistry::create`] waits for a freshly
    /// spawned agent to show an editable prompt or enable bracketed paste
    /// before injecting a `session.new --input` prompt. The wait short-circuits
    /// on that readiness evidence; a silent agent receives input after this
    /// bound. `Duration::ZERO` injects immediately. For a client that opts
    /// into the extended wait, a runtime that declares a longer
    /// `[input] startup_grace_ms` waits that long instead.
    pub initial_input_startup_grace: Duration,
    /// Longest time one control input write (`session.input` or initial
    /// input) may wait without the child reading a byte. A write that exceeds
    /// it fails with `session_input_stalled` and the rest of its plan is not
    /// written. Attached terminal input is not bounded. Sent to each worker in
    /// `Initialize`, so a worker below the input-stall protocol version
    /// keeps unbounded writes.
    pub input_write_stall_timeout: Duration,
    /// Control socket path injected into session PTYs so direct or nested agent
    /// hooks can call home. `None` disables hook-handshake env injection (e.g.
    /// in unit tests that do not exercise the hook).
    pub socket_path: Option<PathBuf>,
    /// Backing file for the unified metadata store (resume + worktree bindings).
    /// `None` disables persistence (sessions are then not resumable across a
    /// restart, and worktree binding is unavailable).
    pub store_path: Option<PathBuf>,
    /// Root directory under which per-session worktrees are created
    /// (`<data_dir>/worktrees`). Must be set together with [`Self::store_path`]
    /// to enable worktree binding; when unset, a `session.new` carrying a
    /// repo+branch fails (no silent default).
    pub worktree_root: Option<PathBuf>,
    /// Root of the sessions' private temporary directories
    /// (`<namespace.session_tmp_root>/<store key>`, see
    /// [`store_session_tmp_root`]); each launch exports its session's
    /// directory below it as `TMPDIR`. The configured root above the store
    /// key must exist: the registry never creates it. `None` launches sessions
    /// with the `TMPDIR` of their profile or of the forwarded daemon
    /// environment.
    pub session_tmp_root: Option<PathBuf>,
    /// Wall-clock bound on each worktree/session lifecycle hook. A hook that
    /// exceeds it is terminated and recorded/logged as a non-fatal hook warning,
    /// so a hanging hook can never wedge a session operation. Defaults to
    /// [`DEFAULT_HOOK_TIMEOUT`].
    pub hook_timeout: Duration,
    /// Bytes of a failing `pre-create`/`post-create` hook's stderr kept for the
    /// `session.new` warning (`hooks.stderr_tail_bytes`); 0 discards it.
    /// Defaults to [`DEFAULT_HOOK_STDERR_TAIL_BYTES`].
    pub hook_stderr_tail_bytes: u32,
    /// Hook events whose failure aborts the operation (`hooks.required`);
    /// empty requires nothing.
    pub hook_required: Vec<pohunek_service_config::RequiredHook>,
    /// GitHub repositories (`owner/repo`, lower-case) whose checkouts a runtime
    /// may launch with its trusted-checkout arguments (`checkout_trust`); empty
    /// trusts none.
    pub trusted_repositories: Vec<String>,
    /// How long a background process may keep a captured hook's stderr open
    /// after the hook ended before the daemon hands the stderr to a drain
    /// process.
    /// Defaults to [`DEFAULT_HOOK_STDERR_RELEASE_GRACE`].
    pub hook_stderr_release_grace: Duration,
    /// Directory for the append-only event log (`<data_dir>/events`). `None`
    /// disables event logging. Started via [`SessionRegistry::spawn_event_log`].
    pub event_log_dir: Option<PathBuf>,
    /// Size, count and age bounds of the event journal under
    /// [`Self::event_log_dir`].
    pub event_retention: pohunek_service_config::EventRetention,
    /// TCP keepalive applied to every accepted overlay control connection.
    pub remote_keepalive: pohunek_service_config::KeepaliveTiming,
    /// Lifetime, size and parallelism of the version-probe cache behind
    /// `host.inspect` (`[inventory]` of `service.toml`). Defaults to
    /// [`pohunek_service_config::DEFAULT_INVENTORY_PROBE`].
    pub inventory_probe: pohunek_service_config::InventoryProbe,
    /// The clock the doctor's version-probe deadlines and the shared budget
    /// they are measured against are read from. Defaults to the system clock.
    pub probe_clock: crate::capabilities::ProbeClock,
    /// The time the doctor's version probes share, counted from the start of
    /// the doctor's profile checks, before the configured profiles are
    /// resolved. Defaults to [`hostcheck::AGENT_RUNTIME_PROBE_BUDGET`].
    pub doctor_probe_budget: Duration,
    /// Age after which the startup collection may delete the journal
    /// directory of a session that no longer exists (`[worker_journals]` of
    /// `service.toml`). Defaults to
    /// [`pohunek_service_config::DEFAULT_WORKER_JOURNAL_MAX_AGE`].
    pub worker_journal_max_age: std::time::Duration,
    /// How close in time two live losses must be detected to share a loss
    /// group (`[recovery] loss_group_window_ms` of `service.toml`). Defaults to
    /// [`pohunek_service_config::DEFAULT_LOSS_GROUP_WINDOW`].
    pub loss_group_window: std::time::Duration,
    /// The host default of the crash-recovery note a session resumed after a
    /// runtime loss receives (`[recovery_note]` of `service.toml`); a session's
    /// agent profile overrides it and a `session.resume` caller may opt out.
    /// Defaults to [`pohunek_service_config::DEFAULT_RECOVERY_NOTE`].
    pub recovery_note: pohunek_service_config::RecoveryNoteSettings,
    /// Debounce, dedupe window and record lifetime of the notification inbox
    /// (`[notifications]` of `service.toml`). Defaults to
    /// [`pohunek_service_config::DEFAULT_NOTIFICATION_SETTINGS`].
    pub notification_settings: pohunek_service_config::NotificationSettings,
    /// Event channel capacities and heartbeat bounds of `subscribe` streams
    /// (`[subscriptions]` of `service.toml`). Defaults to
    /// [`pohunek_service_config::DEFAULT_SUBSCRIPTION_SETTINGS`].
    pub subscriptions: pohunek_service_config::SubscriptionSettings,
    /// Durable session policy document (`<data_dir>/session-policy.json`).
    /// `None` keeps the default retention policy, which is what registries
    /// that never read a policy file use.
    pub retention_policy_path: Option<PathBuf>,
    /// Directory containing bounded structured logs. When set, removing a
    /// stopped session also removes its owner-private worker log family.
    pub log_dir: Option<PathBuf>,
    /// Host config directory (`<config_dir>` = `$XDG_CONFIG_HOME/pohunek` or
    /// `~/.config/pohunek`). The host-default layer for templates/actions/prompts
    /// (Part A), lifecycle hooks (Part B), and agent profiles (Part C). `None`
    /// disables the host-default layer (e.g. unit tests that exercise only the
    /// in-repo layer). Read through [`SessionRegistry::config_dir`].
    pub config_dir: Option<PathBuf>,
    /// Bounds and path filters of `project.candidates` scans.
    pub candidates: crate::project::candidates::CandidateConfig,
    /// Directory holding host agent profiles (`<config_dir>/agents`). `None`
    /// disables host profiles (a bare installed runtime id still resolves).
    /// Part C: a profile extends a base kind with program/args/env/input-rules.
    pub agents_dir: Option<PathBuf>,
    /// Application state directory whose host-state subdirectory holds the
    /// secret that keys profile revisions. `None` makes revisions unavailable.
    pub host_state_dir: Option<PathBuf>,
    /// Owner-private runtime package store (`<state>/plugins`). `None` serves
    /// the built-in runtimes only, with no package store to reload or verify.
    pub plugins_dir: Option<PathBuf>,
    /// What the host trusts to authorize official packages through a signed
    /// catalog. An absent anchor fails every catalog install closed with
    /// `official_trust_unavailable`; an anchor that cannot be trusted fails
    /// them with `official_trust_anchor_invalid`.
    pub catalog_trust: CatalogTrust,
    /// Minimum interval between per-session "PTY output lag" WARN logs. The first
    /// lag in each window logs immediately; further lags are folded into one
    /// summary WARN when the window elapses, so a runaway session cannot flood the
    /// log. Defaults to [`DEFAULT_DETECTOR_LAG_WARN_INTERVAL`].
    pub detector_lag_warn_interval: Duration,
    /// Poll interval for per-session process discovery and fallback cleanup.
    pub procwatch_poll: Duration,
    /// Longest poll interval of a quiet session whose process tree has not
    /// changed. A rescan trigger (a working transition, a hook, an exit watch)
    /// or a changed tree returns the session to [`Self::procwatch_poll`], so
    /// this also bounds how long a new child of a quiet session goes unseen.
    pub procwatch_idle_poll_max: Duration,
    /// Maximum age for an active-agent claim with no backing observed process.
    pub active_agent_claim_ttl: Duration,
    /// Whether to observe same-user agents started outside pohunek-owned PTYs.
    pub observe_external_agents: bool,
    /// Root containing fixed per-session worker sockets.
    ///
    /// Production and tests both require this path; there is no daemon-owned
    /// PTY fallback.
    pub worker_runtime_root: Option<PathBuf>,
    /// Root containing durable per-worker journals.
    pub worker_state_root: Option<PathBuf>,
    /// Bound on a worker generation's socket negotiation, on reconnecting to
    /// a live worker, and on startup discovery.
    pub worker_connect_deadline: Duration,
    /// Deadlines of the transport phases of one exchange on a worker's control
    /// connection; the connection is closed when one is exceeded.
    pub worker_exchange_deadlines: crate::runtime::ExchangeDeadlines,
    /// Bound on the wait for a worker's hook schema when a hook report opted
    /// into the retryable `hook_schema_unavailable` answer.
    pub hook_admission_wait: Duration,
    /// Worker job supervision (definition inputs and deadlines).
    ///
    /// `None` disables session launch with `worker_backend_required`; there is
    /// no daemon-owned PTY fallback.
    pub supervision: Option<SupervisionConfig>,
    /// First delay before re-reconciling sessions whose native supervisor was
    /// unavailable. The delay doubles per pass up to the retry bound, and
    /// restarts from this value whenever a session newly joins the retry.
    pub supervision_retry_initial: Duration,
    /// Bound on how long [`SessionRegistry::drain_creates`] waits for the
    /// create transactions still running when daemon shutdown starts.
    /// The daemon reads it from `deadlines.create_drain_ms` of `service.toml`;
    /// it defaults to [`pohunek_service_config::DEFAULT_CREATE_DRAIN`]. A create
    /// still running at the deadline is recovered by startup reconciliation from
    /// its durable record.
    pub create_drain_timeout: Duration,
    /// Limits of session moves (`[move]` in `service.toml`).
    pub move_limits: pohunek_service_config::MoveLimits,
    /// Longest run of the login check a move asks of the agent program.
    pub move_login_check_timeout: Duration,
    /// Directory of the data of session moves; `None` stages nothing.
    pub move_staging_root: Option<PathBuf>,
    /// Bound on how long [`SessionRegistry::shutdown`] waits for background
    /// tasks and in-flight store writes after cancelling them.
    /// The daemon reads it from `deadlines.registry_shutdown_ms` of
    /// `service.toml`; it defaults to
    /// [`pohunek_service_config::DEFAULT_REGISTRY_SHUTDOWN`].
    pub shutdown_timeout: Duration,
    /// Test-only hold parking a create before its initial-input readiness
    /// deadline starts (M-TEST-UTIL). `None` in production and in every
    /// test that does not arm it: the deadline starts at once. A test arms
    /// it, waits for the readiness verdict on real time while no deadline
    /// runs, then releases the hold once so the parked deadline decides.
    /// Only the first create with an initial input parks; later creates
    /// skip the hold. Never read from `service.toml`.
    #[cfg(feature = "test-util")]
    pub readiness_deadline_hold: Option<ReadinessDeadlineHold>,
    /// Test-only override of the detector's startup grace (M-TEST-UTIL).
    ///
    /// The detector suppresses the first idle/blocked publication for
    /// [`crate::detect::DetectionConfig::startup_grace`] (3 s in production)
    /// so an unsettled terminal cannot surface a spurious classification. A
    /// test that waits for the first classification pays that window once per
    /// created session, so it may shorten it here; `None` keeps the production
    /// value. Never read from `service.toml`.
    #[cfg(feature = "test-util")]
    pub detection_startup_grace: Option<Duration>,
}

/// Test-only hold on the start of the initial-input readiness deadline
/// (M-TEST-UTIL). Take-once: only the first create with a pending initial
/// input parks and waits for [`Self::release`]; later creates skip the
/// hold, so a second session in an armed registry can never wedge on it.
/// The test waits for the readiness verdict while no deadline runs, then
/// releases the hold so the parked deadline decides. Equality is by shared
/// gate: two holds are equal while they park the same create.
#[cfg(feature = "test-util")]
#[derive(Debug, Clone)]
pub struct ReadinessDeadlineHold {
    gate: std::sync::Arc<tokio::sync::Notify>,
    taken: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(feature = "test-util")]
impl ReadinessDeadlineHold {
    /// Arms the hold: only the first create with a pending initial input
    /// parks, until [`Self::release`] is called.
    #[must_use]
    pub fn armed() -> Self {
        Self {
            gate: std::sync::Arc::new(tokio::sync::Notify::new()),
            taken: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// Marks the hold taken; only the first create wins the park.
    fn take(&self) -> bool {
        !self.taken.swap(true, std::sync::atomic::Ordering::AcqRel)
    }

    /// Releases the parked create, so its readiness deadline starts.
    pub fn release(&self) {
        self.gate.notify_one();
    }
}

#[cfg(feature = "test-util")]
impl PartialEq for ReadinessDeadlineHold {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.gate, &other.gate)
    }
}

#[cfg(feature = "test-util")]
impl Eq for ReadinessDeadlineHold {}

impl SessionRegistryConfig {
    /// Longest the daemon waits for a worker to answer a stop.
    ///
    /// A worker's stop waits one grace for the process group after `SIGTERM`
    /// and, up to the kill reap deadline, for the root after `SIGKILL`. Its
    /// marker sweep then waits a grace after `SIGTERM`, a grace after
    /// `SIGKILL` and up to a grace re-reading unreadable markers, before the
    /// terminal-commit wait. A worker silent past all of them and the headroom
    /// is frozen; the bound is deliberately generous because only a frozen
    /// worker ever reaches it.
    pub(crate) fn worker_stop_bound(&self) -> Duration {
        self.stop_grace
            .saturating_mul(4)
            .saturating_add(self.kill_reap_deadline)
            .saturating_add(self.terminal_commit_wait)
            .saturating_add(self.worker_stop_headroom)
    }
}

impl Default for SessionRegistryConfig {
    fn default() -> Self {
        Self {
            shell_command: ShellCommand::default(),
            stop_grace: pohunek_service_config::DEFAULT_STOP_GRACE,
            kill_reap_deadline: pohunek_service_config::DEFAULT_KILL_REAP_DEADLINE,
            terminal_commit_wait: pohunek_service_config::DEFAULT_TERMINAL_COMMIT_WAIT,
            worker_stop_headroom: pohunek_service_config::DEFAULT_WORKER_STOP_HEADROOM,
            worker_exchange_wait: pohunek_service_config::MAX_DEADLINE,
            worker_input_stop_wait: pohunek_service_config::DEFAULT_WORKER_INPUT_STOP_WAIT,
            attach_token_ttl: DEFAULT_ATTACH_TOKEN_TTL,
            attach_owner_grace: DEFAULT_ATTACH_OWNER_GRACE,
            attach_ownership: pohunek_service_config::DEFAULT_ATTACH_OWNERSHIP,
            attach_result_ttl: DEFAULT_ATTACH_RESULT_TTL,
            attach_result_capacity: DEFAULT_ATTACH_RESULT_CAPACITY,
            output_history_limit_bytes: DEFAULT_OUTPUT_HISTORY_LIMIT_BYTES,
            observation_output_bytes: protocol::MAX_SESSION_OUTPUT_BYTES,
            observation_output_wait: DEFAULT_OBSERVATION_WAIT,
            placement_check_interval: DEFAULT_PLACEMENT_CHECK_INTERVAL,
            session_wait: DEFAULT_OBSERVATION_WAIT,
            observation_screen_rows: DEFAULT_SCREEN_ROWS,
            observation_screen_cols: DEFAULT_SCREEN_COLS,
            observation_screen_bytes: protocol::MAX_SESSION_SCREEN_RESPONSE_BYTES,
            observation_screen_links: DEFAULT_SCREEN_LINKS,
            observation_screen_link_bytes: DEFAULT_SCREEN_LINK_BYTES,
            observation_global_waiters: DEFAULT_GLOBAL_WAITERS,
            observation_session_waiters: DEFAULT_SESSION_WAITERS,
            turn_wait_default: DEFAULT_TURN_WAIT,
            turn_wait_max: DEFAULT_TURN_WAIT_MAX,
            turn_global_waiters: DEFAULT_TURN_GLOBAL_WAITERS,
            turn_session_waiters: DEFAULT_TURN_SESSION_WAITERS,
            turn_event_capacity: DEFAULT_TURN_EVENT_CAPACITY,
            submit_delay_overrides: BTreeMap::new(),
            host_submit_delay: None,
            initial_input_startup_grace: DEFAULT_INITIAL_INPUT_STARTUP_GRACE,
            input_write_stall_timeout: DEFAULT_INPUT_WRITE_STALL_TIMEOUT,
            socket_path: None,
            store_path: None,
            worktree_root: None,
            session_tmp_root: None,
            hook_timeout: DEFAULT_HOOK_TIMEOUT,
            hook_stderr_tail_bytes: DEFAULT_HOOK_STDERR_TAIL_BYTES,
            hook_required: Vec::new(),
            trusted_repositories: Vec::new(),
            hook_stderr_release_grace: DEFAULT_HOOK_STDERR_RELEASE_GRACE,
            event_log_dir: None,
            event_retention: pohunek_service_config::DEFAULT_EVENT_RETENTION,
            remote_keepalive: pohunek_service_config::DEFAULT_KEEPALIVE_TIMING,
            inventory_probe: pohunek_service_config::DEFAULT_INVENTORY_PROBE,
            probe_clock: crate::capabilities::ProbeClock::default(),
            doctor_probe_budget: hostcheck::AGENT_RUNTIME_PROBE_BUDGET,
            worker_journal_max_age: pohunek_service_config::DEFAULT_WORKER_JOURNAL_MAX_AGE,
            loss_group_window: pohunek_service_config::DEFAULT_LOSS_GROUP_WINDOW,
            recovery_note: pohunek_service_config::DEFAULT_RECOVERY_NOTE,
            notification_settings: pohunek_service_config::DEFAULT_NOTIFICATION_SETTINGS,
            subscriptions: pohunek_service_config::DEFAULT_SUBSCRIPTION_SETTINGS,
            retention_policy_path: None,
            log_dir: None,
            config_dir: None,
            candidates: crate::project::candidates::CandidateConfig::default(),
            agents_dir: None,
            // Unit tests launch profile-backed sessions, which need a revision
            // key; every default configuration of a test shares one directory.
            #[cfg(test)]
            host_state_dir: Some(crate::test_support::thread_host_state_dir()),
            #[cfg(not(test))]
            host_state_dir: None,
            plugins_dir: None,
            catalog_trust: CatalogTrust::Absent,
            detector_lag_warn_interval: DEFAULT_DETECTOR_LAG_WARN_INTERVAL,
            procwatch_poll: DEFAULT_PROCWATCH_POLL,
            procwatch_idle_poll_max: DEFAULT_PROCWATCH_IDLE_POLL_MAX,
            active_agent_claim_ttl: DEFAULT_ACTIVE_AGENT_CLAIM_TTL,
            observe_external_agents: false,
            worker_runtime_root: None,
            worker_state_root: None,
            worker_connect_deadline: DEFAULT_WORKER_CONNECT_DEADLINE,
            worker_exchange_deadlines: crate::runtime::ExchangeDeadlines::default(),
            hook_admission_wait: pohunek_service_config::DEFAULT_HOOK_ADMISSION_WAIT,
            supervision: None,
            supervision_retry_initial: supervision::SUPERVISION_RETRY_INITIAL,
            create_drain_timeout: pohunek_service_config::DEFAULT_CREATE_DRAIN,
            move_limits: pohunek_service_config::DEFAULT_MOVE_LIMITS,
            move_login_check_timeout: MOVE_LOGIN_CHECK_TIMEOUT,
            move_staging_root: None,
            shutdown_timeout: pohunek_service_config::DEFAULT_REGISTRY_SHUTDOWN,
            #[cfg(feature = "test-util")]
            readiness_deadline_hold: None,
            #[cfg(feature = "test-util")]
            detection_startup_grace: None,
        }
    }
}

/// In-memory registry shared by control-connection tasks.
#[derive(Debug, Clone)]
pub struct SessionRegistry {
    inner: Arc<SessionRegistryInner>,
}

#[derive(Debug)]
struct SessionRegistryInner {
    sessions: RwLock<HashMap<SessionId, SessionEntry>>,
    runtime_inventory: Mutex<Vec<RuntimeInventoryEntry>>,
    /// Idempotency keys whose `session.new` is running.
    create_claims: create_request::CreateClaims,
    /// Sessions shown only by an in-memory placeholder because the write of
    /// their classification failed, with the state and reason shown.
    unpersisted_classifications: std::sync::Mutex<HashMap<String, (RuntimeState, String)>>,
    /// Stamps every runtime that becomes lost with its detection time and group.
    loss_groups: loss_group::LossGroups,
    /// Where an approval notice on a session's terminal becomes attention;
    /// bound once by the daemon after the notification components exist.
    approval_notice_sink: std::sync::OnceLock<crate::notifications::ApprovalNoticeSink>,
    /// The verdict read from the failed job of a session's worker whose `Lost`
    /// classification is not committed yet. Retiring the job destroys the
    /// service manager's copy, so a repeated classification takes it from here.
    unrecorded_exits: std::sync::Mutex<
        HashMap<
            String,
            (
                pohunek_platform::supervisor::ServiceId,
                protocol::RuntimeExit,
            ),
        >,
    >,
    pending_attaches: Mutex<HashMap<String, PendingAttach>>,
    active_attaches: Mutex<HashMap<String, ActiveAttach>>,
    recent_attach_failures: Mutex<VecDeque<attach::RecentAttachFailure>>,
    /// Per-session attach ownership: current owner and attached clients.
    /// In-memory only; a daemon restart forgets every attach.
    attach_ownership: std::sync::Mutex<HashMap<SessionId, attach::OwnershipState>>,
    next_write_id: AtomicU64,
    next_resize_sequence: AtomicU64,
    /// Number of active bounded observation waits across all sessions.
    observation_waiters: AtomicUsize,
    /// Per-session active bounded observation waits.
    observation_session_waiters: std::sync::Mutex<HashMap<SessionId, usize>>,
    /// Sessions with a bounded input wait, which needs unchanged activity
    /// restated as evidence newer than its submit boundary.
    activity_evidence_waiters: std::sync::Mutex<HashMap<SessionId, usize>>,
    /// Counter bumped whenever a prompt acceptance is imported, so a bounded
    /// input wait re-reads its evidence without waiting for a public event.
    prompt_wake: tokio::sync::watch::Sender<u64>,
    /// Turn-event journal, per-session turn progress, and turn waiter pool.
    turns: TurnEvents,
    /// Set when daemon process shutdown starts. Natural PTY exits observed after
    /// this point are treated as restart fallout, not terminal session state.
    daemon_shutdown_started: AtomicBool,
    /// Cancellation signal fired when production daemon shutdown starts.
    ///
    /// Bounded input operations use this token instead of the event-log drain
    /// token so shutdown cancellation does not depend on later flush ordering.
    daemon_shutdown: CancellationToken,
    /// Opaque id unique to this daemon process instance. A worker receives it
    /// at launch and injects it into its PTY as `POHUNEK_DAEMON_ID`.
    /// Regenerated each start; never persisted.
    daemon_instance_id: String,
    config: SessionRegistryConfig,
    /// Worker job supervisor; `None` when the registry cannot launch workers.
    launcher: Option<Arc<dyn WorkerLauncher>>,
    /// Resolves the free-string `agent` name to a base kind + optional host-profile
    /// overrides (Part C). Built from `config.agents_dir` at construction.
    profiles: ProfileRegistry,
    /// Version-probe results shared by every `host.inspect`.
    probe_cache: crate::capabilities::ProbeCache,
    /// Session lifecycle events. Every subscriber shares one allocation per event.
    events: broadcast::Sender<Arc<Event>>,
    /// The same events with the instant each was published, for the consumers
    /// that order an event against other producers' records.
    produced_events: broadcast::Sender<ProducedEvent>,
    /// Unified metadata store (resume + worktree bindings), present when
    /// persistence is configured. Shared (`Arc`) with [`Self::worktree`] so both
    /// record kinds live in one file behind one serialization point.
    store: Option<Arc<Store>>,
    /// Serializes resume-binding persistence so a resize and a native-id capture
    /// (or two resizes) racing on the same session cannot leave a stale binding:
    /// each persister re-reads current state under this lock, so the last writer
    /// wins with the freshest size. Held across the (blocking) store I/O instead
    /// of the sessions lock, keeping that hot lock free of binding writes. It
    /// also serializes every unconditional session-record write against
    /// [`SessionRegistry::set_metadata`], so a metadata edit is never overwritten
    /// by a record built from an earlier snapshot.
    persist_lock: Mutex<()>,
    /// The part streams of the moves this host receives.
    move_streams: move_stream::MoveStreams,
    /// The roots of the `session.remove_tree` cascades in progress, with how
    /// many run on each. A
    /// `session.adopt` of a session inside one of those trees is refused, so
    /// a cascade never removes a session the owner just moved elsewhere.
    removing_roots: std::sync::Mutex<HashMap<SessionId, usize>>,
    /// Test hook that drops every resume-binding write, standing for a daemon
    /// that died between the session record and its projection.
    #[cfg(test)]
    resume_writes_blocked: AtomicBool,
    /// Test hook that makes every worker snapshot import retry later, standing
    /// for a daemon that has not read the worker's journal yet.
    #[cfg(test)]
    worker_imports_blocked: AtomicBool,
    /// Test hook that makes the host fail to name its boot, standing for a
    /// transient boot-identity read error on restore.
    #[cfg(test)]
    boot_identity_blocked: AtomicBool,
    /// Owns the package lifecycle lock, the catalog trust and the package store.
    packages: Arc<crate::packages::PackageAuthority>,
    /// Serializes create, native recovery, stop, and remove per session, so
    /// one session never runs two lifecycle transactions at once.
    lifecycle_locks: SessionLocks,
    /// Sessions whose attached terminals may not type, because this host does
    /// not own them; read by the attach input path, which cannot await.
    input_fenced: std::sync::Mutex<HashSet<SessionId>>,
    /// Detached create transactions, drained at daemon shutdown.
    creates: CreateTasks,
    /// Sessions whose launch is in flight and whose entry is not installed
    /// yet, so hook admission can judge their reports.
    launching: std::sync::Mutex<HashMap<SessionId, LaunchReservation>>,
    /// Every other background task of the registry, and the blocking store
    /// writes, awaited by [`SessionRegistry::shutdown`].
    background: background::BackgroundTasks,
    /// Input handed to the watchers of each session and not yet applied, which
    /// `SessionRegistry::settled` waits for.
    settle: settle::SettleRegistry,
    /// Sessions whose native supervisor could not be inspected, re-reconciled
    /// in the background until it answers.
    supervision_retries: supervision::SupervisionRetries,
    /// Per-session worktree binder, present when worktree binding is configured.
    /// Shared into `spawn_blocking` for the (blocking) git subprocesses.
    worktree: Option<Arc<WorktreeManager>>,
    /// Project store glue (auto-registration + reference resolution), present
    /// when the metadata store is configured. Shares the same `Arc<Store>` as the
    /// resume/worktree records, and is shared into `spawn_blocking` for the
    /// (blocking) git detection + store I/O.
    projects: Option<Arc<ProjectManager>>,
    /// Replacement for the GitHub URL the trusted-checkout predicate fetches a
    /// remote `HEAD` from; `None` fetches from GitHub over https.
    checkout_remote_source: std::sync::Mutex<Option<crate::checkout_trust::RemoteSourceResolver>>,
    /// Observer of the trusted-checkout predicate's read of the declared paths;
    /// `None` observes nothing.
    checkout_read_observer: std::sync::Mutex<Option<crate::checkout_trust::ReadObserver>>,
    /// Launch directories whose trusted-checkout evaluation was abandoned at
    /// its deadline and is still blocked; a new evaluation of one is refused
    /// until the blocked one ends.
    stalled_checkouts: Arc<std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>>,
    /// Cancellation signal for the event-log drain, fired by
    /// [`SessionRegistry::shutdown_event_log`] so the drain flushes its backlog
    /// and exits cleanly at shutdown.
    event_log_shutdown: CancellationToken,
    /// Join handle of the spawned event-log drain task, awaited at shutdown.
    event_log_task: std::sync::Mutex<Option<JoinHandle<()>>>,
    /// Cancellation signal for the agent-state hook dispatcher.
    agent_state_hook_shutdown: CancellationToken,
    /// Join handle of the spawned agent-state hook dispatcher.
    agent_state_hook_task: std::sync::Mutex<Option<JoinHandle<()>>>,
    /// OS process inspector used to reconcile hook claims with live processes.
    inspector: Arc<dyn ProcessInspector>,
    /// Monotonic sequence for procwatch-generated active-agent reports.
    ///
    /// It is seeded from wall-clock milliseconds in the constructor so values live
    /// in the same numeric space as hook timestamps, while same-source ordering
    /// remains monotonic if multiple procwatch events happen within one millisecond.
    procwatch_seq: AtomicU64,
    /// Read-only external agent sessions observed outside pohunek-owned PTYs.
    external: ExternalSessions,
    /// Automatic session retention policy and its sweep serialization point.
    retention: retention::RetentionState,
    #[cfg(test)]
    external_association_block: std::sync::Mutex<Option<Arc<ExternalAssociationBlock>>>,
    /// Rendezvous the next waited input write meets at its send boundary.
    #[cfg(test)]
    input_send_hold: std::sync::Mutex<Option<Arc<tokio::sync::Barrier>>>,
    #[cfg(test)]
    input_delay_hold: std::sync::Mutex<Option<Arc<tokio::sync::Barrier>>>,
    /// Rendezvous the next plain delayed input meets after its Enter failed
    /// and before it reads the session state.
    #[cfg(test)]
    input_enter_failure_hold: std::sync::Mutex<Option<Arc<tokio::sync::Barrier>>>,
    #[cfg(test)]
    input_sent_hold: std::sync::Mutex<Option<Arc<tokio::sync::Barrier>>>,
    /// Holds the next create once its target is bound, before its launch.
    #[cfg(test)]
    bound_create_hold: std::sync::Mutex<Option<crate::runtime::lifecycle::tests::StartGate>>,
    /// Holds the next create once its agent resolved, before it takes the
    /// package launch guard.
    #[cfg(test)]
    resolved_create_hold: std::sync::Mutex<Option<crate::runtime::lifecycle::tests::StartGate>>,
    /// Holds the next resume once its profile is resolved and verified,
    /// before it launches.
    #[cfg(test)]
    recovery_hold: std::sync::Mutex<Option<crate::runtime::lifecycle::tests::StartGate>>,
    /// Holds the next resume once its recovery definition is resolved,
    /// before it plans the relaunch.
    #[cfg(test)]
    definition_hold: std::sync::Mutex<Option<crate::runtime::lifecycle::tests::StartGate>>,
    #[cfg(test)]
    entry_record_hold: std::sync::Mutex<Option<crate::runtime::lifecycle::tests::StartGate>>,
    /// Holds the next launch once its worker runs, before its entry is
    /// installed.
    #[cfg(test)]
    launch_commit_hold: std::sync::Mutex<Option<crate::runtime::lifecycle::tests::StartGate>>,
    #[cfg(test)]
    snapshot_window_hold: std::sync::Mutex<Option<crate::runtime::lifecycle::tests::StartGate>>,
    #[cfg(test)]
    first_store_write_hold: std::sync::Mutex<Option<crate::runtime::lifecycle::tests::StartGate>>,
    /// Parks an adopted detector refresh between resolving the runtime sources
    /// and applying them.
    #[cfg(test)]
    refresh_hold: std::sync::Mutex<Option<crate::runtime::lifecycle::tests::StartGate>>,
    /// While armed, parks every active-agent report resolution between
    /// resolving its agent and committing it.
    #[cfg(test)]
    report_hold: std::sync::Mutex<Option<crate::runtime::lifecycle::tests::StartGate>>,
    /// Parks the next unacknowledged forwarded operation between its forward
    /// and its attachment to the session.
    #[cfg(test)]
    attach_hold: std::sync::Mutex<Option<crate::runtime::lifecycle::tests::StartGate>>,
    /// Replaces the bound of a forward to the worker while armed.
    #[cfg(test)]
    forward_bound: std::sync::Mutex<Option<Duration>>,
    /// Parks the next worker metadata projection of a reported agent between
    /// resolving its detector configuration and committing it.
    #[cfg(test)]
    metadata_apply_hold: std::sync::Mutex<Option<crate::runtime::lifecycle::tests::StartGate>>,
    /// Holds the next committed create before its initial input.
    #[cfg(test)]
    initial_input_hold: std::sync::Mutex<Option<crate::runtime::lifecycle::tests::StartGate>>,
    /// Holds the next create once its readiness wait has ended, before the
    /// wait's outcome decides the create.
    #[cfg(test)]
    initial_input_outcome_hold:
        std::sync::Mutex<Option<crate::runtime::lifecycle::tests::StartGate>>,
    /// Holds the next committed exit before it is announced.
    #[cfg(test)]
    exit_announce_hold: std::sync::Mutex<Option<crate::runtime::lifecycle::tests::StartGate>>,
    /// Holds the next exit transition between its in-memory derivation and
    /// its commit.
    #[cfg(test)]
    exit_commit_hold: std::sync::Mutex<Option<crate::runtime::lifecycle::tests::StartGate>>,
    /// Set by a test that models a daemon lost before it acknowledged a
    /// committed terminal outcome.
    #[cfg(test)]
    terminal_acknowledgement_suppressed: AtomicBool,
    /// Makes the next terminal acknowledgement fail as if its answer was lost.
    #[cfg(test)]
    terminal_acknowledgement_fails: AtomicBool,
    /// Makes the inspected worker report no stream drain, as a worker of a
    /// release that exits at once on the acknowledgement does.
    #[cfg(test)]
    terminal_acknowledgement_old_worker: AtomicBool,
    /// Parks the next terminal acknowledgement before it takes the lifecycle
    /// lock.
    #[cfg(test)]
    terminal_acknowledgement_hold:
        std::sync::Mutex<Option<crate::runtime::lifecycle::tests::StartGate>>,
    /// Holds the next stop between its in-memory intent and its durable
    /// intent commit.
    #[cfg(test)]
    stop_intent_hold: std::sync::Mutex<Option<crate::runtime::lifecycle::tests::StartGate>>,
    /// Holds the next input a watcher received, after it was counted as pending
    /// and before it is applied, together with the name of the watcher.
    #[cfg(test)]
    input_hold:
        std::sync::Mutex<Option<(&'static str, crate::runtime::lifecycle::tests::StartGate)>>,
    /// Holds the next native-id report at the named point of its commit.
    #[cfg(test)]
    native_id_hold:
        std::sync::Mutex<Option<(NativeIdHold, crate::runtime::lifecycle::tests::StartGate)>>,
    /// Holds the next create between its delivered input and the commit.
    #[cfg(test)]
    initial_input_commit_hold:
        std::sync::Mutex<Option<crate::runtime::lifecycle::tests::StartGate>>,
    /// Holds the next undelivered-create conversion before its write.
    #[cfg(test)]
    undelivered_conversion_hold:
        std::sync::Mutex<Option<crate::runtime::lifecycle::tests::StartGate>>,
    /// Default worker roots of a test registry, removed when the last clone
    /// of the registry drops.
    #[cfg(test)]
    test_dirs: std::sync::Mutex<Vec<tempfile::TempDir>>,
}

/// The detached create transactions of one registry.
///
/// Admission and closing share one lock, so a create is either tracked
/// before [`SessionRegistry::begin_daemon_shutdown`] closes the tracker, and
/// so drained, or refused.
#[derive(Debug, Default)]
struct CreateTasks {
    tracker: TaskTracker,
    admission: std::sync::Mutex<()>,
    /// Where the first drain stops waiting; later drains share it, so the
    /// create drain costs its bound once however often it is called.
    drain_deadline: std::sync::Mutex<Option<tokio::time::Instant>>,
}

#[cfg(test)]
#[derive(Debug, Default)]
struct ExternalAssociationBlock {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

/// The runtime generation in which a provider hook spoke for a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HookSpoke {
    generation: Option<protocol::RuntimeGeneration>,
}

#[derive(Debug, Clone)]
struct SessionEntry {
    info: SessionInfo,
    /// Monotonic in-memory cursor advanced for every emitted activity report.
    activity_revision: u64,
    /// Distinguishes this entry from every other the registry built for the
    /// session, so a turn run under a replaced entry is known to have left.
    entry_incarnation: u64,
    /// Bumped whenever the agent the entry presents leaves or changes.
    agent_incarnation: u64,
    /// Bounded runtime-scoped activity history for input-wait evidence.
    activity_evidence: VecDeque<ActivityEvidence>,
    /// Provider error a hook reported for the current turn. It is kept until the
    /// next `working` edge clears it, even when a detector transition to `idle`
    /// or `blocked` follows or the current `working` is restated, and is never
    /// written to the session record. It is cleared when the agent incarnation
    /// that reported it changes. A provider record that reports an error of its
    /// own takes precedence.
    hook_agent_error: Option<AgentErrorCondition>,
    /// Bounded runtime-scoped prompt acceptances for input-wait evidence.
    prompt_acceptances: VecDeque<PromptAcceptance>,
    /// Newest prompt-acceptance sequence imported for the live runtime, so a
    /// sequence already imported is never imported again with a fresh clock.
    prompt_sequence_seen: Option<(SessionRuntimeIdentity, u64)>,
    /// Serializes complete input framing transactions for this logical session.
    input_gate: Arc<Mutex<()>>,
    /// Serializes the commits of the active identity: a worker metadata
    /// projection and the commit of a forwarded report or release. It is held
    /// across the store write, so the order of two commits is the order in
    /// which they take it.
    identity_commit: Arc<Mutex<()>>,
    /// Newest worker identity revision this daemon committed, with the worker
    /// instance that counted it. A snapshot read before that commit carries a
    /// smaller revision and cannot replace the identity.
    identity_fence: Option<IdentityFence>,
    /// Newest snapshot of the worker's identity this daemon read, applied or
    /// not; it tells a forwarded request the worker rejected from one it has
    /// not handled yet.
    identity_observed: Option<claim::IdentityObservation>,
    /// Public order and activity of an accepted forwarded report whose
    /// identity the daemon has not committed yet; the claim counts as held.
    pending_activity: Option<Box<PendingActivity>>,
    /// The public order of a forwarded release the worker journaled and the
    /// daemon has not adopted yet.
    pending_release: Option<Box<PendingRelease>>,
    /// Unacknowledged forwarded operations that lost their slot to a later one;
    /// the worker may hold them.
    displaced_pending: Vec<claim::Unacknowledged>,
    /// Reasons already logged for reports that stay memory-only.
    not_durable_logged: HashSet<NotDurableCause>,
    runtime: RuntimeHandle,
    /// Worker job of the current runtime, when the record names one.
    job: Option<Generation>,
    /// Whether the record named a partial, malformed or foreign worker
    /// generation when the entry was classified. Such a runtime has no job to
    /// prove, yet it is not one that names no generation. In memory only.
    generation_malformed: bool,
    desired_state: DesiredState,
    detector_cancel: CancellationToken,
    detector_resize: watch::Sender<(u16, u16)>,
    detector_config: watch::Sender<DetectorConfigUpdate>,
    detector_preview: mpsc::Sender<DetectionPreviewRequest>,
    input_ready: watch::Receiver<bool>,
    /// Cancelled as soon as the initial-input readiness wait ends.
    initial_input_done: CancellationToken,
    default_detector_config: DetectorConfig,
    /// The name the runtime generation was launched with through `[naming]`,
    /// carried by every detector configuration the session runs. A rename does
    /// not relaunch, so the agent keeps the name it was launched with.
    launch_name: Option<Arc<str>>,
    /// The release the launch of this runtime generation probed; `None` for an
    /// unprobed program or a session re-attached after a daemon restart.
    runtime_version: Option<package::version_probe::ProbeVersion>,
    /// The runtime generation in which a provider hook last spoke for this
    /// session (an activity report or an admitted notification). An approval
    /// notice on the terminal is ignored while it equals the current
    /// generation, because the hook already covers the session there.
    hook_spoke: Option<HookSpoke>,
    /// Whether the session worker answers the program's OSC 7501 probe, as set
    /// when the generation launched.
    probe_answered: bool,
    /// Definition of the session's launch pin, fixed when this daemon
    /// launched or adopted the session: the verified installed package, or the
    /// built-in runtime of the same package identity. A session launched by
    /// this daemon keeps it while an official package takes its id over.
    /// Callbacks and observation of the session's own runtime use it instead
    /// of whatever the registry serves now, and without it nothing is
    /// attributed to that runtime until a restart adopts the session again.
    /// `None` when the pin was not served at adoption: a built-in an official
    /// package served in place of, a built-in this daemon does not ship, a
    /// package digest that is not installed, or a package that did not verify.
    pinned: Option<Arc<RuntimeDefinition>>,
    procwatch_cancel: CancellationToken,
    runtime_watch_cancel: CancellationToken,
    /// Asks this session's procwatch loop to scan; every request is counted
    /// for `SessionRegistry::settled`.
    procwatch_rescan: Arc<settle::RescanSignal>,
    /// Serializes this session's procwatch scans: a scan collects, then applies
    /// against the state the previous scan left.
    procwatch_scan: Arc<Mutex<()>>,
    stopping: bool,
    stop_transaction_id: Option<String>,
    /// Resolved input-framing rules (base-kind defaults, profile-overridden), used
    /// by `session.input` so a profile's `[input_rules]` is honored on every write.
    input_rules: InputRules,
    /// Frozen structural relaunch snapshot (C.4), set once at register time and
    /// copied verbatim into every persisted [`ResumeBinding`] — so a resize-driven
    /// re-persist can never overwrite the launch-time program/args/resume shape.
    snapshot: ResumeSnapshot,
    active_agent: Option<ActiveAgentReport>,
    foreground_process_group: Option<Pid>,
    last_agent_report: Option<ActiveAgentReport>,
    last_native_report: Option<NativeIdentityReport>,
    observed_agents: Vec<ObservedAgent>,
    /// The reporter of the reported claim, once a scan proved it below a
    /// same-runtime anchor. It lives beside the claim so that a rebuilt claim
    /// of the same process (hook refresh, journal projection) keeps matching
    /// it; see [`procwatch::BoundReporter`].
    bound_reporter: Option<procwatch::BoundReporter>,
    /// When the evidence that set `info.cwd` was observed. Older cwd evidence
    /// never replaces it, so a scan that read a process before a newer OSC 7
    /// hint landed cannot move the session back.
    cwd_observed_at: Instant,
    /// The association a session created by `project`/`repo` in a directory
    /// outside every repository starts with. Held in memory only, so a session
    /// adopted after a daemon restart has none.
    reference_launch: Option<Box<CwdAssociation>>,
    /// Daemon instance holding the create's undelivered initial input; the
    /// running session's record then carries the `initial_input` marker
    /// naming that instance.
    initial_input_owner: Option<String>,
    /// Deferred initial prompt of a kept create: the text held in daemon
    /// memory after the readiness wait timed out while the agent was
    /// `blocked`. Delivered exactly once on the session's `input_ready`
    /// signal, then cleared. Never persisted at rest: a daemon restart
    /// drops it with a recorded reason, a stop or exit discards it with a
    /// recorded reason.
    deferred_initial_input: Option<DeferredInitialInput>,
    /// Crash-recovery note of a session relaunched by `session.resume`: the
    /// state its delivery reached. `None` for a session that no resume
    /// relaunched and for one whose note was never planned. Held in memory
    /// only, like `deferred_initial_input`: the note text is never stored, and
    /// a daemon restart simply ends the note of the session.
    recovery_note: Option<protocol::RecoveryNoteState>,
    /// The idempotency key and fingerprint of the creating `session.new`,
    /// written to every record of the session and never reported to clients.
    create_request: Option<Box<CreateRequest>>,
    /// The process the runtime's PTY launched, with its start identity. The
    /// rights classifier matches a caller's ancestry against it; `None` while
    /// the runtime has no live root the daemon observed.
    root_process: Option<ProcessIdentity>,
    /// The session worker process, which the daemon started or reattached with
    /// a verified identity. Every process of the session descends from it, so
    /// the classifier places a caller below it in this session even before the
    /// PTY root is known.
    worker_root: Option<ProcessIdentity>,
    /// What the record said about a worker `worker_root` does not name.
    recorded_worker: RecordedWorker,
    /// Which host owns the session; `None` while it never moved. Changed only
    /// through [`SessionRegistry::set_entry_custody`], and carried into every
    /// record built from this entry.
    custody: Option<Box<crate::store::Custody>>,
    /// The `[rights]` of the session's profile at launch. A record written
    /// before the field existed has none, and the session takes the profile
    /// file as it reads at its first use.
    launch_rights: Option<Box<ProfileRights>>,
    /// Test-only detector startup grace this session's detector configurations
    /// carry, including every reconfigure (M-TEST-UTIL); `None` keeps the
    /// production value. Never read from `service.toml`.
    #[cfg(feature = "test-util")]
    detection_startup_grace: Option<Duration>,
}

/// Discovery inventory as the session tests read it.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct RuntimeInventorySnapshot {
    /// Authenticated endpoints and quarantined discovery failures.
    pub(crate) entries: Vec<RuntimeInventoryEntry>,
}

/// Source of [`SessionEntry::entry_incarnation`]; never repeats in a process.
static NEXT_ENTRY_INCARNATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Deferred initial prompt of a kept `session.new` create.
///
/// The readiness wait timed out while the agent was `blocked`, so the
/// session was kept and the prompt text stays in daemon memory until the
/// `input_ready` signal the watcher waits on delivers it exactly once.
/// Never persisted at rest: a restart drops it, a stop or exit discards
/// it, each with a recorded drop reason.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DeferredInitialInput {
    /// The prompt text held in memory, never written to the store.
    text: String,
    /// Whether `input_ack_timeout_ms` asked for acknowledgement.
    ack_timeout_ms: Option<u32>,
    /// How the deferred prompt ended; `None` while still pending.
    outcome: Option<DeferredInitialInputOutcome>,
    /// Whether a delivery owns the write. Set under the sessions lock
    /// before the write starts; the claim resolves the outcome itself, so
    /// a delivery that ends in any way never leaves the prompt `pending`.
    delivering: bool,
    /// A stop or exit that landed while a delivery owned the write. The
    /// claim records it instead of `delivered` or `delivery_failed`.
    ended_by: Option<DeferredInitialInputOutcome>,
}

/// How a deferred initial prompt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeferredInitialInputOutcome {
    /// Delivered through the readiness trigger.
    Delivered,
    /// Dropped on daemon restart (text was memory-only).
    DaemonRestart,
    /// Discarded because the session stopped before readiness.
    SessionStopped,
    /// Discarded because the session exited before readiness.
    SessionExited,
    /// The deferred write failed while the session was still running.
    DeliveryFailed,
}

/// Whether a restored session's record named a worker its entry does not carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordedWorker {
    /// The record named none, or the entry carries the one it named.
    Unrecorded,
    /// The record named a worker of another boot, so the session's tree is
    /// gone and nothing is left to place. This is not a missing root.
    OtherBoot,
}

/// The persisted form of a worker process identity.
///
/// `None` when the host cannot name its boot, because an identity without a
/// boot could be matched after a reboot.
fn worker_process_record(identity: ProcessIdentity) -> Option<crate::store::WorkerProcess> {
    Some(crate::store::WorkerProcess {
        pid: identity.pid,
        start_identity: identity.start_identity.get(),
        boot_identity: host_boot_id()?,
    })
}

/// The identity of the running boot, if the host names it.
///
/// `None` when the host cannot name its boot. Callers treat an unreadable
/// boot as no placement: an identity without a boot could match after a
/// reboot, so a transient read error must not pass for a stale record.
fn host_boot_id() -> Option<String> {
    pohunek_platform::process::HostInspector::new()
        .boot_identity()
        .ok()
        .map(|boot| boot.as_str().to_owned())
}

/// The worker the record persisted, seen against the running boot.
/// An identity of another boot names no process, and a host that cannot
/// name its boot names none either: the comparison stays explicit so a
/// transient boot-identity read error cannot pass for a stale record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordedProcess {
    /// The record named no worker, or the entry carries the one it named.
    Current(Option<ProcessIdentity>),
    /// The record named a worker of another boot; its tree is gone.
    OtherBoot,
    /// The host cannot name its boot, so no recorded worker is placed.
    BootUnknown,
}

fn recorded_worker_process(record: &SessionRecord, current_boot: Option<&str>) -> RecordedProcess {
    let Some(worker) = record.worker_process.as_ref() else {
        return RecordedProcess::Current(None);
    };
    let Some(current) = current_boot else {
        return RecordedProcess::BootUnknown;
    };
    if current == worker.boot_identity.as_str() {
        RecordedProcess::Current(Some(ProcessIdentity {
            pid: worker.pid,
            start_identity: crate::procwatch::StartIdentity::new(worker.start_identity),
        }))
    } else {
        RecordedProcess::OtherBoot
    }
}

fn next_entry_incarnation() -> u64 {
    NEXT_ENTRY_INCARNATION.fetch_add(1, Ordering::Relaxed)
}

impl SessionEntry {
    /// The entry's [`SessionInfo`] as the daemon publishes it: a `conflict`
    /// runtime reports whether the record names the worker generation that
    /// stop and removal prove. The value comes from [`Self::job`], which is
    /// fixed when the entry is built, and is never written to `self.info`, so
    /// no stored record carries it.
    fn published_info(&self) -> SessionInfo {
        let mut info = self.info.clone();
        if let Some(runtime) = info
            .runtime
            .as_mut()
            .filter(|runtime| runtime.state == RuntimeState::Conflict)
        {
            runtime.generation_recorded = Some(self.job.is_some());
        }
        info.initial_input = self.deferred_initial_input.as_ref().map(|deferred| {
            use protocol::{
                SessionInitialInput, SessionInitialInputDrop, SessionInitialInputState,
            };
            match deferred.outcome {
                None => SessionInitialInput::pending(),
                Some(DeferredInitialInputOutcome::Delivered) => SessionInitialInput {
                    state: SessionInitialInputState::Delivered,
                    reason: None,
                },
                Some(DeferredInitialInputOutcome::DaemonRestart) => SessionInitialInput {
                    state: SessionInitialInputState::Dropped,
                    reason: Some(SessionInitialInputDrop::DaemonRestart),
                },
                Some(DeferredInitialInputOutcome::SessionStopped) => SessionInitialInput {
                    state: SessionInitialInputState::Dropped,
                    reason: Some(SessionInitialInputDrop::SessionStopped),
                },
                Some(DeferredInitialInputOutcome::SessionExited) => SessionInitialInput {
                    state: SessionInitialInputState::Dropped,
                    reason: Some(SessionInitialInputDrop::SessionExited),
                },
                Some(DeferredInitialInputOutcome::DeliveryFailed) => SessionInitialInput {
                    state: SessionInitialInputState::Dropped,
                    reason: Some(SessionInitialInputDrop::DeliveryFailed),
                },
            }
        });
        // The note state is in-memory like the deferred prompt above: the
        // record never carries it, so it is reported from the entry.
        info.recovery_note = self.recovery_note;
        info
    }

    /// The entry's [`SessionInfo`] as `session.list` and `session.inspect`
    /// return it: [`Self::published_info`] plus the activity cursor of the
    /// same snapshot, so a client can order buffered `agent_state` events
    /// against it.
    fn listed_info(&self, activity_epoch: &str) -> SessionInfo {
        let mut info = self.published_info();
        if self.activity_revision > 0 {
            info.activity_epoch = Some(activity_epoch.to_owned());
            info.activity_revision = Some(ActivityRevision::new(self.activity_revision));
        }
        info
    }

    /// Who runs the session's turns now.
    fn turn_owner(&self) -> TurnOwner {
        TurnOwner {
            entry: self.entry_incarnation,
            agent: self.agent_incarnation,
        }
    }

    /// Sets the published activity, what a blocked one waits for and the
    /// provider error of a failed turn (absent on every other transition, which
    /// is what clears it).
    fn set_activity(
        &mut self,
        activity: AgentActivity,
        blocked_kind: Option<BlockedKind>,
        error: Option<AgentErrorCondition>,
    ) {
        let previous = self.info.activity;
        self.info.activity = Some(activity);
        self.info.blocked_kind = blocked_kind.filter(|_| activity == AgentActivity::Blocked);
        self.apply_agent_error(previous, activity, error);
    }

    /// The provider error an activity transition will leave published.
    ///
    /// A provider's own error record wins while it is reported. A hook report
    /// survives `idle` or `blocked` transitions that follow the failed turn, and
    /// it also survives a restatement of the current `working` state: only an
    /// actual transition into `working` from another state starts the turn that
    /// clears it.
    fn effective_agent_error(
        &self,
        previous: Option<AgentActivity>,
        activity: AgentActivity,
        error: Option<AgentErrorCondition>,
    ) -> Option<AgentErrorCondition> {
        if error.is_some() {
            error
        } else if activity == AgentActivity::Working && previous != Some(AgentActivity::Working) {
            None
        } else {
            self.hook_agent_error
        }
    }

    /// Applies the provider error an activity transition carries and keeps a
    /// hook-reported one until the next `working` edge.
    fn apply_agent_error(
        &mut self,
        previous: Option<AgentActivity>,
        activity: AgentActivity,
        error: Option<AgentErrorCondition>,
    ) {
        let effective = self.effective_agent_error(previous, activity, error);
        if error.is_some()
            || (activity == AgentActivity::Working && previous != Some(AgentActivity::Working))
        {
            self.hook_agent_error = None;
        }
        self.info.agent_error = effective;
    }

    /// Records a provider error a hook reported for this session and returns
    /// the condition to publish, or `None` when the report restates the
    /// condition already held. A restated class keeps its first time so
    /// `agent_error_age` does not reset.
    fn record_hook_agent_error(
        &mut self,
        class: protocol::AgentErrorClass,
    ) -> Option<AgentErrorCondition> {
        let at_ms = self
            .hook_agent_error
            .or(self.info.agent_error)
            .filter(|error| error.class == class)
            .map_or_else(
                || {
                    let nanos = ::time::OffsetDateTime::now_utc().unix_timestamp_nanos();
                    u64::try_from(nanos / 1_000_000).unwrap_or_default()
                },
                |error| error.at_ms,
            );
        let condition = AgentErrorCondition { class, at_ms };
        if self.hook_agent_error == Some(condition) && self.info.agent_error == Some(condition) {
            return None;
        }
        self.hook_agent_error = Some(condition);
        self.info.agent_error = Some(condition);
        Some(condition)
    }

    /// Notes that the agent the entry presents left or changed, so the turn it
    /// ran departs and the failure it reported leaves with it.
    fn agent_left(&mut self, turns: &TurnEvents) {
        self.agent_incarnation += 1;
        self.hook_agent_error = None;
        self.info.agent_error = None;
        turns.depart(&self.info.id, self.turn_owner());
    }

    /// Stops the detector, process watcher, and worker exit watcher of this
    /// entry's runtime.
    ///
    /// All three watch the same runtime identity, so a re-adopted runtime
    /// would otherwise run beside them; stopping them keeps at most one
    /// watcher set applying updates to a session.
    fn cancel_runtime_watchers(&self) {
        self.detector_cancel.cancel();
        self.procwatch_cancel.cancel();
        self.runtime_watch_cancel.cancel();
    }
}

/// The newest worker identity revision committed for a session.
#[derive(Debug, Clone, PartialEq, Eq)]
struct IdentityFence {
    worker_instance_id: String,
    revision: u64,
}

/// Why an agent report is kept in memory only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum NotDurableCause {
    /// The report names no process or no monotonic sequence.
    Unbound,
    /// Forwarding to the worker failed.
    ForwardFailed,
}

impl NotDurableCause {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Unbound => "unbound",
            Self::ForwardFailed => "forward_failed",
        }
    }
}

#[derive(Debug, Clone)]
struct DetectorConfigUpdate {
    generation: u64,
    config: DetectorConfig,
}

#[derive(Debug)]
struct DetectionPreviewRequest {
    minimum_config_generation: u64,
    reply: oneshot::Sender<Result<DetectionSnapshot, protocol::ProtocolError>>,
}

struct DetectorInputs {
    scope: DetectorScope,
    output: detector::DetectorOutput,
    initial_size: (u16, u16),
    cancel: CancellationToken,
    resize: watch::Receiver<(u16, u16)>,
    config: watch::Receiver<DetectorConfigUpdate>,
    preview: mpsc::Receiver<DetectionPreviewRequest>,
    input_ready: watch::Sender<bool>,
    initial_input_done: CancellationToken,
}

/// One report from the agent's prompt-submit hook that the worker applied, as
/// the daemon imported it. It is delivery evidence for a waited input only: it
/// never becomes activity, a revision, or a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PromptAcceptance {
    runtime: SessionRuntimeIdentity,
    activity_epoch: String,
    /// The hook's `CLOCK_MONOTONIC` start time, comparable with a submit mark.
    sequence: u64,
    received_at: tokio::time::Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActivityEvidence {
    activity: AgentActivity,
    source: StateSource,
    blocked_kind: Option<BlockedKind>,
    /// The provider error that ended the turn this evidence describes, when the
    /// program reported one; it never changes the activity.
    error: Option<AgentErrorCondition>,
    fallback: Option<ProgramStatusFallback>,
    runtime: SessionRuntimeIdentity,
    activity_epoch: String,
    revision: ActivityRevision,
    observed_at: tokio::time::Instant,
}

impl ActivityEvidence {
    fn event(&self, session_id: SessionId) -> AgentStateEvent {
        AgentStateEvent {
            session_id,
            activity: self.activity,
            source: self.source,
            blocked_kind: self.blocked_kind,
            agent_error: self.error,
            runtime: Some(self.runtime.clone()),
            activity_epoch: Some(self.activity_epoch.clone()),
            revision: Some(self.revision),
            fallback: self.fallback.clone(),
        }
    }
}

/// Whether `event` names a session other than `id`.
///
/// Session events carry the id as `session_id` or as `session.id`. An event
/// naming no session (notifications, inventory) is not claimed to concern
/// another session, so a waiter still re-checks its own state for it.
fn event_concerns_other_session(event: &protocol::Event, id: &SessionId) -> bool {
    let payload = event.payload();
    let named = payload
        .get("session_id")
        .or_else(|| payload.get("session").and_then(|session| session.get("id")))
        .and_then(serde_json::Value::as_str);
    named.is_some_and(|named| named != id.0)
}

fn live_runtime_identity(entry: &SessionEntry) -> Option<SessionRuntimeIdentity> {
    entry.info.runtime.as_ref().and_then(|runtime| {
        if runtime.state != RuntimeState::Live {
            return None;
        }
        SessionRuntimeIdentity::new(
            runtime.worker_instance_id.clone()?,
            runtime.runtime_generation,
        )
        .ok()
    })
}

/// Whether the newest activity evidence of the live runtime already states
/// `activity` from `source` with the same blocked kind and provider error.
fn activity_already_recorded(
    entry: &SessionEntry,
    activity: AgentActivity,
    source: StateSource,
    blocked_kind: Option<BlockedKind>,
    error: Option<AgentErrorCondition>,
) -> bool {
    let Some(runtime) = live_runtime_identity(entry) else {
        return false;
    };
    entry.activity_evidence.back().is_some_and(|latest| {
        latest.activity == activity
            && latest.source == source
            && latest.blocked_kind == blocked_kind
            && latest.error == error
            && latest.runtime == runtime
    })
}

fn record_activity_evidence(
    entry: &mut SessionEntry,
    activity: AgentActivity,
    source: StateSource,
    blocked_kind: Option<BlockedKind>,
    error: Option<AgentErrorCondition>,
    fallback: Option<ProgramStatusFallback>,
    activity_epoch: &str,
) -> Option<ActivityEvidence> {
    entry.activity_revision = entry
        .activity_revision
        .checked_add(1)
        .expect("session activity revision overflowed");
    let runtime = live_runtime_identity(entry)?;
    let evidence = ActivityEvidence {
        activity,
        source,
        blocked_kind,
        error,
        fallback,
        runtime,
        activity_epoch: activity_epoch.to_owned(),
        revision: ActivityRevision::new(entry.activity_revision),
        observed_at: tokio::time::Instant::now(),
    };
    if let Some(cutoff) = evidence
        .observed_at
        .checked_sub(ACTIVITY_EVIDENCE_RETENTION)
    {
        while entry
            .activity_evidence
            .front()
            .is_some_and(|previous| previous.observed_at < cutoff)
        {
            entry.activity_evidence.pop_front();
        }
    }
    entry.activity_evidence.push_back(evidence.clone());
    while entry.activity_evidence.len() > MAX_ACTIVITY_EVIDENCE_HISTORY {
        entry.activity_evidence.pop_front();
    }
    Some(evidence)
}

/// Runtime transport selected for one logical session.
#[derive(Debug, Clone)]
enum RuntimeHandle {
    Worker(Worker),
    Unavailable(RuntimeState),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveAgentReport {
    /// Names the caller of a memory claim; a journaled claim is named by its origin.
    source: String,
    agent: String,
    seq: Option<u64>,
    pid: Option<Pid>,
    start_identity: Option<u64>,
    reported_at: Instant,
    activity_reported: bool,
    /// Whether procwatch observed this agent from its process rather than a
    /// client reported it: an observed agent runs the pinned definition as
    /// observed, never a host profile of the same name.
    observed: bool,
    /// Where the claim came from and what orders it.
    origin: ClaimOrigin,
}

impl ActiveAgentReport {
    /// Whether `self` comes from another agent than `held`: another source or
    /// runtime, or another process of the same one. A pid or start identity
    /// the held report did not know yet is a binding, not a replacement.
    fn replaces(&self, held: &ActiveAgentReport) -> bool {
        let differs = |a: Option<u64>, b: Option<u64>| a.zip(b).is_some_and(|(a, b)| a != b);
        held.source != self.source
            || held.agent != self.agent
            || differs(held.pid.map(u64::from), self.pid.map(u64::from))
            || differs(held.start_identity, self.start_identity)
    }
}

type NativeIdentityReport = crate::store::NativeIdentityOrdering;

/// The definition whose process matchers recognized an observed process.
/// Two are equal when they carry the same binding.
#[derive(Debug, Clone)]
struct MatchedDefinition(Arc<RuntimeDefinition>);

impl PartialEq for MatchedDefinition {
    fn eq(&self, other: &Self) -> bool {
        self.0.binding() == other.0.binding()
    }
}

impl Eq for MatchedDefinition {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ObservedAgent {
    pid: Pid,
    pgid: Pid,
    start_identity: u64,
    agent_base: RuntimeRef,
    /// The definition the process matched; its rules, not those of another
    /// definition with the same runtime id, apply to the process.
    definition: MatchedDefinition,
    first_seen: Instant,
    cwd: Option<PathBuf>,
}

impl ObservedAgent {
    /// Replaces every per-process field with the ones of a fresh match of the
    /// same pid, so no field describes the previous occupant of the pid.
    /// `first_seen` is kept while the process identity and runtime are the
    /// same. Returns whether the start identity changed.
    fn refresh_from(&mut self, observation: Self) -> bool {
        let identity_changed = self.start_identity != observation.start_identity;
        let base_changed = self.agent_base != observation.agent_base;
        let first_seen = self.first_seen;
        *self = observation;
        if !(identity_changed || base_changed) {
            self.first_seen = first_seen;
        }
        identity_changed
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RuntimeExit {
    exit_code: Option<i32>,
    success: bool,
}

/// A runtime exit together with how the PTY output ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ObservedExit {
    exit: RuntimeExit,
    /// The worker force-closed the PTY output before it reached EOF.
    output_forced_closed: bool,
}

impl From<RuntimeExit> for ObservedExit {
    fn from(exit: RuntimeExit) -> Self {
        Self {
            exit,
            output_forced_closed: false,
        }
    }
}

impl ObservedExit {
    /// Builds the exit from a worker's terminal status.
    fn from_status(status: &pohunek_worker_protocol::ExitStatus) -> Self {
        Self {
            exit: RuntimeExit {
                exit_code: status.code,
                success: status.code == Some(0) && status.signal.is_none(),
            },
            output_forced_closed: status.output_forced_closed,
        }
    }
}

/// Marks a terminal session whose PTY output was force-closed.
///
/// The flag rides on the session so a client can tell that the final output
/// was cut off even though the session ended with its exit.
pub(super) fn note_output_force_closed(info: &mut protocol::SessionInfo) {
    info.output_force_closed = true;
}

/// Whether a removal may proceed when its marker sweep is unconfirmed only
/// because same-user processes with unreadable environments may belong to the
/// removed runtimes.
///
/// Only an explicit caller request selects [`Self::Accept`], and it covers a
/// single removal: nothing stores it, so a retried removal, the
/// reconciliation finalizer, and the retention sweep all use
/// [`Self::Refuse`]. Every other reason a sweep is unconfirmed refuses under
/// both variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnconfirmedCleanup {
    /// Refuse the removal whenever a sweep cannot prove its runtime gone.
    Refuse,
    /// Proceed past unreadable-marker candidates, never signalling them, and
    /// report them to the caller.
    Accept,
}

impl From<bool> for UnconfirmedCleanup {
    fn from(accept: bool) -> Self {
        if accept {
            Self::Accept
        } else {
            Self::Refuse
        }
    }
}

/// What a stop does when its worker does not answer within the stop bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnansweredStop {
    /// End the worker through its supervisor and commit a lost runtime.
    Escalate,
    /// Return the typed `worker_operation_failed` and keep the session listed.
    Refuse,
}

/// What [`SessionRegistry::release_removed_session`] cleaned up.
#[derive(Debug)]
struct ReleasedSession {
    /// Whether a listed entry left the registry.
    evicted: bool,
    /// The owned worktrees the removal deleted or left behind.
    worktrees: WorktreeCleanup,
    /// Unreadable-marker processes the removal accepted without proving
    /// them gone.
    accepted_unconfirmed: Vec<UnconfirmedProcess>,
    /// Warnings the worktree cleanup raised, such as a failing remove hook.
    warnings: Vec<SessionWarning>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RuntimeWatchIdentity {
    worker_id: String,
    worker_instance_id: String,
    generation: protocol::RuntimeGeneration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DetectorScope {
    id: SessionId,
    runtime: RuntimeWatchIdentity,
}

impl RuntimeWatchIdentity {
    fn from_info(info: &SessionInfo) -> Option<Self> {
        let runtime = info.runtime.as_ref()?;
        Some(Self {
            worker_id: runtime.worker_id.clone()?,
            worker_instance_id: runtime.worker_instance_id.clone()?,
            generation: runtime.runtime_generation,
        })
    }

    fn matches(&self, entry: &SessionEntry) -> bool {
        entry.info.runtime.as_ref().is_some_and(|runtime| {
            runtime.worker_id.as_deref() == Some(self.worker_id.as_str())
                && runtime.worker_instance_id.as_deref() == Some(self.worker_instance_id.as_str())
                && runtime.runtime_generation == self.generation
        })
    }
}

/// A point of a native-id report where a test can hold it.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NativeIdHold {
    /// Validated against its worker, before its commit.
    Validated,
    /// Inside its commit, with the entry updated and the sessions lock held,
    /// before the durable write.
    Write,
    /// Committed, before it is announced.
    Announce,
}

/// Outcome of [`SessionRegistry::commit_intent`].
#[derive(Debug)]
enum IntentCommit {
    /// The intent was written over `previous`, the durable record it replaced.
    Committed {
        intent: Box<SessionRecord>,
        previous: Box<SessionRecord>,
    },
    /// A runtime transition ended the session in `state` first, so nothing
    /// was written.
    Ended(SessionState),
}

#[derive(Debug)]
enum RuntimeTransitionOutcome {
    Applied(Box<SessionInfo>),
    IdentityMismatch,
    RetryablePersistenceFailure(ProtocolError),
    RetryableConcurrentChange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuntimeMetadataPolicy {
    Live,
    Terminal,
}

/// What the caller proved about the end of a runtime it classifies `Lost`.
///
/// Passed explicitly by every call site; it is never derived from the loss
/// reason, because the same reason string is written by proven and unproven
/// sites.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LossProof {
    /// The job of the runtime's generation was observed ended and retired, or
    /// the worker answered and has no child process after it started.
    Ended,
    /// The worker may still run: nothing proves the session's process ended.
    Unproven,
}

/// Why a runtime was lost when no service-manager verdict exists.
///
/// The wire carries the string as the open `loss_cause`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LossCause {
    /// The user service manager that held the worker is gone within the boot
    /// the worker recorded.
    UserManagerLost,
    /// The host booted again after the worker was started.
    HostRestarted,
}

impl LossCause {
    /// The stable wire string.
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::UserManagerLost => "user_manager_lost",
            Self::HostRestarted => "host_restarted",
        }
    }
}

/// A runtime classification committed by the unavailable-runtime funnels.
///
/// A `Lost` classification cannot be built without its [`LossProof`]. The
/// exit the service manager recorded for the worker rides with it: it is a
/// fact about the worker's job, independent of the proof. The loss cause is
/// the journal's explanation for a loss that has no such exit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Unavailability {
    Lost {
        proof: LossProof,
        exit: Option<protocol::RuntimeExit>,
        loss_cause: Option<LossCause>,
    },
    Other(RuntimeState),
}

impl Unavailability {
    /// A `Lost` classification with what the caller proved and observed.
    pub(super) const fn lost(proof: LossProof, exit: Option<protocol::RuntimeExit>) -> Self {
        Self::Lost {
            proof,
            exit,
            loss_cause: None,
        }
    }

    /// Adds the journal's explanation of a loss. It applies only while the
    /// classification carries no exit, because a manager verdict already
    /// explains the loss.
    pub(super) fn with_loss_cause(mut self, cause: Option<LossCause>) -> Self {
        if let Self::Lost {
            exit: None,
            loss_cause,
            ..
        } = &mut self
        {
            *loss_cause = cause;
        }
        self
    }

    /// A classification other than `Lost`.
    ///
    /// # Panics
    ///
    /// Panics in debug builds when `state` is `Lost`, which needs a proof.
    pub(super) fn other(state: RuntimeState) -> Self {
        debug_assert!(state != RuntimeState::Lost, "a lost runtime needs a proof");
        Self::Other(state)
    }

    pub(super) const fn state(&self) -> RuntimeState {
        match self {
            Self::Lost { .. } => RuntimeState::Lost,
            Self::Other(state) => *state,
        }
    }

    pub(super) const fn proof(&self) -> Option<LossProof> {
        match self {
            Self::Lost { proof, .. } => Some(*proof),
            Self::Other(_) => None,
        }
    }

    /// Records this classification in `runtime`, which still names the
    /// state it had before.
    ///
    /// A `Lost` classification carries either an exit or a loss cause, never
    /// both. A runtime that was already lost keeps what it holds unless a new
    /// exit arrives, because the cause belongs to the loss that was first
    /// classified and the journal would explain a later restart as another
    /// loss; every other classification drops both.
    pub(super) fn apply_exit(&self, runtime: &mut SessionRuntime) {
        match self {
            Self::Lost {
                exit: Some(exit), ..
            } => {
                runtime.exit = Some(exit.clone());
                runtime.loss_cause = None;
            }
            Self::Lost { exit: None, .. } if runtime.state == RuntimeState::Lost => {}
            Self::Lost {
                exit: None,
                loss_cause: Some(cause),
                ..
            } => {
                runtime.exit = None;
                runtime.loss_cause = Some(cause.as_str().to_owned());
            }
            Self::Lost { .. } | Self::Other(_) => {
                runtime.exit = None;
                runtime.loss_cause = None;
            }
        }
    }
}

/// Clears the published activity together with the blocked kind it carried.
fn clear_activity(info: &mut SessionInfo) {
    info.activity = None;
    info.blocked_kind = None;
}

/// Clears what a session shows about a running agent: the activity and the
/// active-agent identity.
fn clear_agent_presentation(info: &mut SessionInfo) {
    clear_activity(info);
    info.active_agent = None;
    info.active_agent_base = None;
    info.active_agent_pid = None;
    info.active_agent_session_id = None;
    info.active_agent_session_path = None;
}

/// Clears the agent presentation of `info` and the entry-side agent state.
fn clear_entry_agent(entry: &mut SessionEntry) {
    entry.agent_incarnation += 1;
    entry.hook_agent_error = None;
    entry.info.agent_error = None;
    clear_agent_presentation(&mut entry.info);
    entry.active_agent = None;
    entry.last_agent_report = None;
    entry.observed_agents.clear();
    entry.bound_reporter = None;
}

/// Keeps `ended_at` in step with the session state.
///
/// A session that is terminal and has no end time yet ends at `now`; a session
/// that is not terminal has not ended. An end time already recorded is never
/// moved, so later record updates and restarts leave the retention clock alone.
fn settle_ended_at(info: &mut SessionInfo, now: &str) {
    if !info.state.is_terminal() {
        info.ended_at = None;
    } else if info.ended_at.is_none() {
        info.ended_at = Some(now.to_owned());
    }
}

/// Applies the session presentation of a `Lost` classification to `info`.
///
/// No detector is attached to a lost runtime, so the activity is always
/// cleared. A proven-ended loss also ends the session: `failed`, or `stopped`
/// when a stop or removal was requested, and the agent presentation is
/// cleared. An unproven loss keeps the session state. A session that is
/// already terminal keeps it. Returns whether the session ended.
fn present_lost_runtime(
    info: &mut SessionInfo,
    proof: LossProof,
    desired_state: DesiredState,
) -> bool {
    clear_activity(info);
    if proof != LossProof::Ended || info.state.is_terminal() {
        return false;
    }
    clear_agent_presentation(info);
    info.state = if desired_state == DesiredState::Running {
        SessionState::Failed
    } else {
        SessionState::Stopped
    };
    info.state_source = StateSource::Process;
    true
}

struct ExitTransition {
    event: &'static str,
    stop_reason: &'static str,
    cancel_attaches: bool,
    detector_cancel: CancellationToken,
    procwatch_cancel: CancellationToken,
    expected: RuntimeWatchIdentity,
    base: SessionRecord,
    candidate: SessionEntry,
    /// Set when this commit makes a worker runtime terminal and no removal
    /// owns its retirement.
    acknowledge: Option<terminal_ack::TerminalAcknowledgement>,
}

fn exit_transition(
    id: &SessionId,
    entry: &SessionEntry,
    expected: RuntimeWatchIdentity,
    observed: ObservedExit,
    stopped_by_user: bool,
) -> ExitTransition {
    let exit = observed.exit;
    let base = SessionRegistry::session_record(id, entry, entry.desired_state, None);
    let mut candidate = entry.clone();
    // A durable stop or remove intent decides the outcome even when the stop
    // request gave up waiting (clearing `stopping`) before the exit landed.
    let stopped = stopped_by_user
        || candidate.stopping
        || candidate.desired_state != DesiredState::Running
        || candidate.info.state == SessionState::Stopped;
    candidate.stopping = false;
    candidate.stop_transaction_id = None;
    let stop_reason = if stopped {
        candidate.info.state = SessionState::Stopped;
        "stopped"
    } else if exit.success {
        candidate.info.state = SessionState::Done;
        "done"
    } else {
        candidate.info.state = SessionState::Failed;
        "failed"
    };
    candidate.info.state_source = StateSource::Process;
    terminalize_running_subagents(&mut candidate.info.subagents, current_time_millis());
    candidate.info.background = None;
    // The watch task ends with `procwatch_cancel`; the live entry keeps it
    // until the transition commits.
    clear_entry_agent(&mut candidate);
    candidate.info.exit_code = exit.exit_code;
    if observed.output_forced_closed {
        note_output_force_closed(&mut candidate.info);
    }
    if let Some(runtime) = candidate.info.runtime.as_mut() {
        runtime.state = RuntimeState::Terminal;
        runtime.loss_reason = None;
        runtime.exit = None;
        runtime.loss_cause = None;
        runtime.loss_detected_at = None;
        runtime.loss_group = None;
    }
    // A runtime that was unavailable ends as the terminal runtime it is.
    if matches!(candidate.runtime, RuntimeHandle::Unavailable(_)) {
        candidate.runtime = RuntimeHandle::Unavailable(RuntimeState::Terminal);
    }
    let now = timestamp_now();
    settle_ended_at(&mut candidate.info, &now);
    candidate.info.updated_at = now;
    let acknowledge = match &candidate.runtime {
        RuntimeHandle::Worker(worker) if candidate.desired_state != DesiredState::Removed => {
            Some(terminal_ack::TerminalAcknowledgement {
                worker: worker.clone(),
                expected: expected.clone(),
                generation: candidate.job.clone(),
            })
        }
        _ => None,
    };
    ExitTransition {
        event: if stopped {
            event::SESSION_STOPPED
        } else {
            event::SESSION_UPDATED
        },
        stop_reason,
        cancel_attaches: stopped,
        detector_cancel: candidate.detector_cancel.clone(),
        procwatch_cancel: candidate.procwatch_cancel.clone(),
        expected,
        base,
        candidate,
        acknowledge,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct CwdAssociation {
    project_id: Option<String>,
    is_linked_worktree: Option<bool>,
    repo: Option<PathBuf>,
    branch: Option<String>,
    worktree_path: Option<PathBuf>,
}

impl Default for SessionRegistry {
    fn default() -> Self {
        Self::new(SessionRegistryConfig::default())
    }
}

/// What a committed `session.new` reports.
#[derive(Debug)]
pub struct CreateOutcome {
    /// The created session.
    pub session: SessionInfo,
    /// The commit a `branch_source: remote` worktree was built from.
    pub worktree_source: Option<protocol::WorktreeSource>,
    /// The extra ref a `fetch_ref` request pinned. Only on the first
    /// response: a replay reports nothing was created, and the stored session
    /// never carries it.
    pub fetched_ref: Option<protocol::FetchedRef>,
    /// Whether the initial input was acknowledged, when asked for.
    pub prompt_delivered: Option<bool>,
    /// Whether the request's key named a session an earlier request created;
    /// nothing was created.
    pub replayed: bool,
}

impl CreateOutcome {
    /// The outcome of a keyed request that named `session`: nothing was
    /// created, so the facts of the first response are absent.
    fn replay(session: SessionInfo) -> Self {
        Self {
            session,
            worktree_source: None,
            fetched_ref: None,
            prompt_delivered: None,
            replayed: true,
        }
    }
}

impl SessionRegistry {
    /// Reports whether inherited origin markers target the named session.
    ///
    /// A live worker retains its launch daemon ID across daemon restarts. Its
    /// root process markers identify that launch ID and runtime generation.
    /// Missing or inconsistent process evidence denies a same-session mutation.
    pub(crate) async fn is_origin_session(
        &self,
        origin_session_id: Option<&SessionId>,
        origin_daemon_id: Option<&str>,
        target: &str,
    ) -> bool {
        if origin_session_id.is_none_or(|origin| origin.0 != target) {
            return false;
        }
        let Some(origin_daemon_id) = origin_daemon_id else {
            return false;
        };
        if origin_daemon_id == self.inner.daemon_instance_id {
            return true;
        }

        let (pid, worker_instance_id) = {
            let sessions = self.inner.sessions.write().await;
            let Some(entry) = sessions.get(&SessionId(target.to_owned())) else {
                return false;
            };
            let worker_instance_id = entry
                .info
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.worker_instance_id.clone());
            (entry.info.pid, worker_instance_id)
        };
        let Some(worker_instance_id) = worker_instance_id else {
            return true;
        };
        let Ok(markers) = self.inner.inspector.ownership_markers(pid) else {
            return true;
        };
        let matching_runtime = markers.session_id.as_deref() == Some(target)
            && markers.worker_instance_id.as_deref() == Some(worker_instance_id.as_str());
        if !matching_runtime {
            return true;
        }
        let sessions = self.inner.sessions.write().await;
        let same_runtime = sessions
            .get(&SessionId(target.to_owned()))
            .is_some_and(|entry| {
                entry.info.pid == pid
                    && entry
                        .info
                        .runtime
                        .as_ref()
                        .and_then(|runtime| runtime.worker_instance_id.as_deref())
                        == Some(worker_instance_id.as_str())
            });
        if !same_runtime {
            return true;
        }
        markers.daemon_id.as_deref() == Some(origin_daemon_id) || markers.daemon_id.is_none()
    }

    /// The latest fail-closed durable-worker discovery inventory, for tests
    /// that assert what discovery quarantined.
    #[cfg(test)]
    pub(crate) async fn runtime_inventory(&self) -> RuntimeInventorySnapshot {
        RuntimeInventorySnapshot {
            entries: self.inner.runtime_inventory.lock().await.clone(),
        }
    }

    /// Writes `record` to the store as it is. Callers hold `persist_lock`.
    async fn store_session_record(&self, record: SessionRecord) -> Result<(), ProtocolError> {
        let Some(store) = self.store_for_write()? else {
            return Ok(());
        };
        let session_id = record.session_id.clone();
        self.inner
            .background
            .spawn_blocking("record_session", move || store.record_session(&record))
            .await
            .map_err(|_join_error| {
                runtime_error(
                    "session_store_failed",
                    format!("session record write task panicked for {session_id}"),
                )
            })?
            .map_err(|error| {
                runtime_error(
                    "session_store_failed",
                    format!("failed to write session record {session_id}: {error}"),
                )
            })
            .and_then(|outcome| match outcome {
                SessionWriteOutcome::Applied => Ok(()),
                SessionWriteOutcome::AppliedDurabilityUncertain { error } => {
                    warn!(
                        session_id,
                        durability_error = %error,
                        "session record commit is visible but directory durability is uncertain"
                    );
                    Ok(())
                }
                SessionWriteOutcome::StaleRuntime => Err(runtime_error(
                    "session_runtime_commit_stale",
                    format!("session record {session_id} was superseded by another runtime commit"),
                )),
                SessionWriteOutcome::StaleSnapshot => Err(runtime_error(
                    "session_record_commit_stale",
                    format!("session record {session_id} changed before its conditional commit"),
                )),
            })
    }

    /// Writes `record` under `persist_lock`, carrying the metadata of the
    /// session's registered entry into it (see [`Self::carry_registered_metadata`]).
    ///
    /// Every unconditional record write goes through here or through
    /// [`Self::write_record_and_install`] or [`Self::write_entry_record`]; a
    /// write conditional on the durable record is a compare-and-swap in the
    /// store and needs none of them; the worker metadata projection, whose
    /// candidate starts from a memory snapshot, takes the owner's metadata from
    /// the durable base it compares against.
    async fn write_session_record(&self, mut record: SessionRecord) -> Result<(), ProtocolError> {
        let _persist = self.inner.persist_lock.lock().await;
        self.carry_registered_metadata(&mut record, None).await;
        self.store_session_record(record).await
    }

    /// Writes `record` and installs `entry` for `id`, with `persist_lock` held
    /// across both and the metadata of the entry being replaced carried into
    /// the record and the new entry.
    ///
    /// Returns the metadata the installed entry holds, which a caller that
    /// already built a `SessionInfo` from `entry` must use in place of the
    /// metadata it read.
    ///
    /// # Errors
    ///
    /// Returns the store error of [`Self::store_session_record`]; the entry is
    /// not installed then.
    async fn write_record_and_install(
        &self,
        id: &SessionId,
        mut record: SessionRecord,
        mut entry: SessionEntry,
    ) -> Result<BTreeMap<String, String>, ProtocolError> {
        let _persist = self.inner.persist_lock.lock().await;
        self.carry_registered_metadata(&mut record, Some(&mut entry))
            .await;
        self.store_session_record(record).await?;
        let installed = entry.info.metadata.clone();
        self.install_session_entry(id, entry).await;
        Ok(installed)
    }

    /// Replaces the metadata of `record` (and of `entry`, when given) with the
    /// metadata of the entry registered for the same session, if any.
    ///
    /// A record rebuilt from an earlier snapshot (a relaunch, a supervision
    /// retry) would otherwise carry the metadata of that snapshot over an edit
    /// [`Self::set_metadata`] committed meanwhile. Callers hold `persist_lock`,
    /// which `set_metadata` holds from its merge through its store write.
    async fn carry_registered_metadata(
        &self,
        record: &mut SessionRecord,
        entry: Option<&mut SessionEntry>,
    ) {
        let sessions = self.inner.sessions.write().await;
        let Some(registered) = sessions.get(&SessionId(record.session_id.clone())) else {
            return;
        };
        record.info.metadata.clone_from(&registered.info.metadata);
        // A record rebuilt from an earlier snapshot keeps the current custody.
        record.custody.clone_from(&registered.custody);
        if let Some(recovery) = record.recovery.as_mut() {
            recovery.metadata.clone_from(&registered.info.metadata);
        }
        if let Some(entry) = entry {
            entry.info.metadata.clone_from(&registered.info.metadata);
            entry.info.custody.clone_from(&registered.info.custody);
            entry.custody.clone_from(&registered.custody);
        }
    }

    /// Builds the record of the registered session `id` and writes it, with
    /// `persist_lock` held from before the snapshot until the write returns.
    ///
    /// [`Self::set_metadata`] holds the same lock from its merge through its
    /// store write, so a metadata edit lands either before the snapshot (and
    /// the record carries it) or after the write (and replaces the record's
    /// metadata); it never lands in between and loses to the older snapshot.
    /// The removal intent and the recovery rollback write through here.
    ///
    /// # Errors
    ///
    /// Returns `session_not_found` when `id` is not registered, or the store
    /// error of [`Self::store_session_record`].
    async fn write_entry_record(
        &self,
        id: &SessionId,
        build: impl FnOnce(&mut SessionEntry) -> SessionRecord,
    ) -> Result<(), ProtocolError> {
        let _persist = self.inner.persist_lock.lock().await;
        let record = {
            let mut sessions = self.inner.sessions.write().await;
            let entry = sessions
                .get_mut(id)
                .ok_or_else(|| session_not_found(&id.0))?;
            build(entry)
        };
        #[cfg(test)]
        self.hold_entry_record_write().await;
        self.store_session_record(record).await
    }

    async fn write_session_record_if_current(
        &self,
        expected: SessionRecord,
        record: SessionRecord,
    ) -> Result<(), ProtocolError> {
        let Some(store) = self.store_for_write()? else {
            return Ok(());
        };
        let session_id = record.session_id.clone();
        let outcome = self
            .inner
            .background
            .spawn_blocking("record_session_if_current", move || {
                store.record_session_if_current(&expected, &record)
            })
            .await
            .map_err(|_join_error| {
                runtime_error(
                    "session_store_failed",
                    format!("conditional session write task panicked for {session_id}"),
                )
            })?
            .map_err(|error| {
                runtime_error(
                    "session_store_failed",
                    format!("failed to conditionally write session record {session_id}: {error}"),
                )
            })?;
        match outcome {
            SessionWriteOutcome::Applied => Ok(()),
            SessionWriteOutcome::AppliedDurabilityUncertain { error } => {
                warn!(
                    session_id,
                    durability_error = %error,
                    "conditional session commit is visible but directory durability is uncertain"
                );
                Ok(())
            }
            SessionWriteOutcome::StaleRuntime => Err(runtime_error(
                "session_runtime_commit_stale",
                format!("session record {session_id} was superseded by another runtime commit"),
            )),
            SessionWriteOutcome::StaleSnapshot => Err(runtime_error(
                "session_record_commit_stale",
                format!("session record {session_id} changed before its conditional commit"),
            )),
        }
    }

    async fn load_durable_session_record(
        &self,
        id: &SessionId,
    ) -> Result<Option<SessionRecord>, ProtocolError> {
        let Some(store) = self.inner.store.clone() else {
            return Ok(None);
        };
        let session_id = id.0.clone();
        tokio::task::spawn_blocking(move || store.load_session(&session_id))
            .await
            .map_err(|_join_error| {
                runtime_error(
                    "session_store_failed",
                    format!("session record read task panicked for {}", id.0),
                )
            })?
            .map_err(|error| {
                runtime_error(
                    "session_store_failed",
                    format!("failed to read session record {}: {error}", id.0),
                )
            })
    }

    async fn delete_session_record(&self, id: &SessionId) -> Result<(), ProtocolError> {
        self.delete_session_record_durably(id).await.map(|_| ())
    }

    /// Removes the record and reports whether the removal is durable: `false`
    /// means it is visible but a crash may bring the record back.
    async fn delete_session_record_durably(&self, id: &SessionId) -> Result<bool, ProtocolError> {
        let Some(store) = self.store_for_write()? else {
            return Ok(true);
        };
        let session_id = id.0.clone();
        self.inner
            .background
            .spawn_blocking("remove_session", move || store.remove_session(&session_id))
            .await
            .map_err(|_join_error| {
                runtime_error(
                    "session_store_failed",
                    format!("session record removal task panicked for {}", id.0),
                )
            })?
            .map(|mutation| matches!(mutation, crate::store::StoreMutation::Synced(_)))
            .map_err(|error| {
                runtime_error(
                    "session_store_failed",
                    format!("failed to remove session record {}: {error}", id.0),
                )
            })
    }

    async fn delete_session_logs(&self, id: &SessionId) -> Result<(), ProtocolError> {
        let Some(log_dir) = self.inner.config.log_dir.clone() else {
            return Ok(());
        };
        let session_id = id.0.clone();
        tokio::task::spawn_blocking(move || {
            let files = pohunek_platform::logging::config::worker_files(&session_id)?;
            pohunek_platform::logging::remove_family(&log_dir, &files)
        })
        .await
        .map_err(|_join_error| {
            runtime_error(
                "session_log_cleanup_failed",
                format!("session log cleanup task panicked for {}", id.0),
            )
        })?
        .map_err(|error| {
            runtime_error(
                "session_log_cleanup_failed",
                format!("failed to clean worker logs for {}: {error}", id.0),
            )
        })
    }

    /// Clean the worktrees owned by `id`, returning the setup warnings and how
    /// many checkouts are really gone.
    ///
    /// A `git worktree remove` failure is non-fatal, so the count is what
    /// [`SessionRegistry::remove`] reports rather than the number of bindings it
    /// processed.
    async fn cleanup_owned_worktrees_for_removal(
        &self,
        id: &SessionId,
    ) -> Result<(Vec<SessionWarning>, WorktreeCleanup), ProtocolError> {
        let Some(worktree) = self.inner.worktree.clone() else {
            return Ok((Vec::new(), WorktreeCleanup::default()));
        };
        let session_id = id.0.clone();
        let search_path = self.search_path_snapshot();
        self.store_for_write()?;
        self.inner
            .background
            .spawn_blocking("cleanup_session_worktrees", move || {
                let mut warnings = Vec::new();
                let cleanup = worktree.cleanup_session(&session_id, &search_path, &mut warnings)?;
                Ok((warnings, cleanup))
            })
            .await
            .map_err(|_join_error| {
                runtime_error(
                    "worktree_cleanup_failed",
                    format!("worktree cleanup task panicked for {}", id.0),
                )
            })?
    }

    /// Builds the durable record of the registered session `id` from its
    /// in-memory entry: a finished classification keeps no create marker
    /// behind (a kept create whose worker is gone either dropped its
    /// deferred prompt on restart or finished its delivering one with the
    /// worker). A marker survives only while its entry still owns it: an
    /// unclaimed deferred outcome, or an unclaimed delivering owner.
    fn session_record(
        id: &SessionId,
        entry: &SessionEntry,
        desired_state: DesiredState,
        transaction: Option<SessionTransaction>,
    ) -> SessionRecord {
        let mut runtime = entry.info.runtime.as_ref().map_or(
            RuntimeRecord {
                state: RuntimeState::Live,
                worker_id: None,
                worker_instance_id: None,
                service_id: None,
                generation: None,
                executable: None,
                reason: None,
            },
            |runtime| RuntimeRecord {
                state: runtime.state,
                worker_id: runtime.worker_id.clone(),
                worker_instance_id: runtime.worker_instance_id.clone(),
                service_id: None,
                generation: None,
                executable: None,
                reason: runtime.loss_reason.clone(),
            },
        );
        if let Some(job) = &entry.job {
            job.record_into(&mut runtime);
        }
        let transaction = transaction.or_else(|| {
            let phase = if entry
                .deferred_initial_input
                .as_ref()
                .is_some_and(|deferred| deferred.outcome.is_none())
            {
                Some(crate::store::DEFERRED_INITIAL_INPUT_PHASE)
            } else {
                (entry.initial_input_owner.is_some() && entry.deferred_initial_input.is_none())
                    .then_some(crate::store::INITIAL_INPUT_PHASE)
            };
            let (phase, owner) = match phase {
                Some(phase) => (
                    phase,
                    entry
                        .initial_input_owner
                        .as_ref()
                        .filter(|_| desired_state == DesiredState::Running)?,
                ),
                None => return None,
            };
            (desired_state == DesiredState::Running).then(|| SessionTransaction {
                id: format!("create-{}", id.0),
                kind: TransactionKind::Create,
                phase: phase.to_owned(),
                previous_worker_id: None,
                previous_worker_instance_id: None,
                daemon_instance_id: Some(owner.clone()),
            })
        });
        SessionRecord {
            schema_version: SESSION_RECORD_SCHEMA_VERSION,
            session_id: id.0.clone(),
            desired_state,
            transaction,
            info: SessionInfo {
                blocked_kind: None,
                agent_error: None,
                attention_isolated_by: None,
                initial_input: None,
                // The note state is live-only, like the deferred prompt: it
                // describes the runtime this daemon is delivering into, never
                // the record of a session that is restored elsewhere.
                recovery_note: None,
                custody: None,
                ..entry.info.clone()
            },
            // A deferred prompt lives in daemon memory only; the durable
            // marker (`create/initial_input_deferred`) is authoritative and
            // the entry's computed `initial_input` must never reach the store.
            recovery: Some(Self::resume_binding_from_entry(id, entry)),
            native_identity_ordering: entry.last_native_report.clone(),
            runtime,
            active_agent_origin: active_agent_origin(entry),
            create_request: entry.create_request.clone(),
            launch_rights: entry.launch_rights.as_deref().map(ProfileRights::to_record),
            worker_process: entry.worker_root.and_then(worker_process_record),
            custody: entry.custody.clone(),
        }
    }

    /// Create a registry.
    ///
    /// Production callers must use [`Self::new_production`]. Unit tests inject
    /// the real worker server through a test-only launcher; other builds get a
    /// registry without a worker supervisor, whose launches fail with
    /// `worker_backend_required`. No constructor falls back to daemon-owned
    /// PTYs.
    ///
    /// Unit tests observe the host through the test-only `ReadableHost` view,
    /// so an unrelated process of the test host whose ownership markers cannot
    /// be read never makes a removal sweep unconfirmed. A unit test that exercises
    /// unreadable markers injects its inspector through
    /// [`Self::new_with_inspector`].
    #[must_use]
    pub fn new(config: SessionRegistryConfig) -> Self {
        #[cfg(test)]
        let inspector: Arc<dyn ProcessInspector> =
            Arc::new(crate::procwatch::readable_host::ReadableHost::new());
        #[cfg(not(test))]
        let inspector: Arc<dyn ProcessInspector> = Arc::new(crate::procwatch::HostInspector::new());
        Self::new_with_inspector(config, inspector)
    }

    /// Create a production registry with a mandatory durable-worker backend.
    ///
    /// # Errors
    ///
    /// Returns `worker_backend_required` when the per-session worker roots or
    /// the supervision configuration are absent. Production never falls back
    /// to daemon-owned PTYs.
    pub fn new_production(
        config: SessionRegistryConfig,
        supervisor: Arc<dyn WorkerLauncher>,
    ) -> Result<Self, ProtocolError> {
        Self::new_production_with_inspector(config, supervisor, crate::procwatch::production_host())
    }

    /// [`Self::new_production`] with an injected process inspector.
    ///
    /// Integration tests that serve installed runtime packages need the
    /// production registry (it opens the plugin root) and a host view that
    /// keeps removal sweeps hermetic: a same-user process of the test host
    /// whose ownership markers cannot be read never makes a removal refuse.
    /// Production passes [`crate::procwatch::HostInspector`] through
    /// [`Self::new_production`].
    ///
    /// # Errors
    ///
    /// Returns `worker_backend_required` when the per-session worker roots or
    /// the supervision configuration are absent.
    pub fn new_production_with_inspector(
        config: SessionRegistryConfig,
        supervisor: Arc<dyn WorkerLauncher>,
        inspector: Arc<dyn ProcessInspector>,
    ) -> Result<Self, ProtocolError> {
        validate_observation_config(&config)?;
        if config.worker_runtime_root.is_none()
            || config.worker_state_root.is_none()
            || config.supervision.is_none()
        {
            return Err(runtime_error(
                "worker_backend_required",
                "production session registry requires durable worker roots and supervision",
            ));
        }
        let runtimes = config
            .plugins_dir
            .as_deref()
            .map(open_runtime_host)
            .transpose()?;
        if let Some(state_root) = config.worker_state_root.as_deref() {
            launch_input::sweep_checkout_trust_scratch(state_root);
        }
        Ok(Self::build(config, Some(supervisor), inspector, runtimes))
    }

    /// Create a registry with an injected process inspector.
    ///
    /// Production uses [`crate::procwatch::HostInspector`]. Tests use this to
    /// drive process facts and exit events deterministically without touching the
    /// host process table.
    #[must_use]
    pub fn new_with_inspector(
        config: SessionRegistryConfig,
        inspector: Arc<dyn ProcessInspector>,
    ) -> Self {
        #[cfg(test)]
        {
            Self::new_for_test(config, inspector, None, None)
        }
        #[cfg(not(test))]
        {
            Self::build(config, None, inspector, None)
        }
    }

    /// Creates a unit-test registry over in-process workers serving
    /// `runtimes`, or by default the host's built-in runtimes with Codex and
    /// Claude served by their official packages
    /// ([`host::fixture::official_host_over`]).
    #[cfg(test)]
    fn new_for_test(
        config: SessionRegistryConfig,
        inspector: Arc<dyn ProcessInspector>,
        runtimes: Option<RuntimeHost>,
        environment: Option<(crate::runtime::EnvironmentSource, Vec<String>)>,
    ) -> Self {
        let mut config = config;
        let (runtime_root, state_root, test_dirs) = owned_test_worker_roots(&config);
        config.worker_runtime_root = Some(runtime_root.clone());
        config.worker_state_root = Some(state_root.clone());
        if config.supervision.is_none() {
            config.supervision = Some(test_supervision(&runtime_root, &state_root));
        }
        if let (Some((source, allowlist)), Some(supervision)) =
            (environment, config.supervision.as_mut())
        {
            supervision.environment_source = source;
            supervision.environment_allowlist = allowlist;
        }
        let launcher = Arc::new(crate::runtime::InProcessWorkerLauncher::new(
            runtime_root,
            state_root,
        ));
        let runtimes = runtimes.unwrap_or_else(|| {
            host::fixture::official_host_over(&host::BuiltinSource::from_host_environment())
        });
        let registry = Self::build(config, Some(launcher), inspector, Some(runtimes));
        *registry
            .inner
            .test_dirs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = test_dirs;
        registry
    }

    /// Creates a unit-test registry that serves exactly the runtimes of
    /// `runtimes`.
    #[cfg(test)]
    pub(crate) fn new_with_runtimes(config: SessionRegistryConfig, runtimes: RuntimeHost) -> Self {
        Self::new_for_test(
            config,
            Arc::new(crate::procwatch::readable_host::ReadableHost::new()),
            Some(runtimes),
            None,
        )
    }

    /// [`Self::new_with_runtimes`] with the base-environment source and
    /// allowlist workers launch their agents with.
    #[cfg(test)]
    pub(crate) fn new_with_runtimes_and_environment(
        config: SessionRegistryConfig,
        runtimes: RuntimeHost,
        source: crate::runtime::EnvironmentSource,
        allowlist: Vec<String>,
    ) -> Self {
        Self::new_for_test(
            config,
            Arc::new(crate::procwatch::readable_host::ReadableHost::new()),
            Some(runtimes),
            Some((source, allowlist)),
        )
    }

    /// [`Self::new_with_runtimes`] over a caller-owned worker launcher, so a
    /// second registry built over the same launcher, roots and store adopts the
    /// first one's live workers like a restarted daemon.
    #[cfg(test)]
    pub(crate) fn new_with_runtimes_and_launcher(
        config: SessionRegistryConfig,
        runtimes: RuntimeHost,
        launcher: Arc<dyn WorkerLauncher>,
        inspector: Arc<dyn ProcessInspector>,
    ) -> Self {
        Self::build(config, Some(launcher), inspector, Some(runtimes))
    }

    /// Creates a registry with explicit worker and process-observer backends.
    ///
    /// Integration tests use this surface with a separate-process worker
    /// launcher. Production uses [`Self::new_production`].
    #[must_use]
    pub fn new_with_launcher_and_inspector(
        config: SessionRegistryConfig,
        launcher: Arc<dyn WorkerLauncher>,
        inspector: Arc<dyn ProcessInspector>,
    ) -> Self {
        Self::build(config, Some(launcher), inspector, None)
    }

    #[expect(clippy::too_many_lines, reason = "one literal initializes every field")]
    fn build(
        config: SessionRegistryConfig,
        launcher: Option<Arc<dyn WorkerLauncher>>,
        inspector: Arc<dyn ProcessInspector>,
        runtimes: Option<RuntimeHost>,
    ) -> Self {
        let external = ExternalSessions::new();
        let external_observer = config
            .observe_external_agents
            .then(|| ExternalSessions::observer_config(config.procwatch_poll));
        let (events, _) = broadcast::channel(config.subscriptions.session_channel_size());
        let (produced_events, _) = broadcast::channel(config.subscriptions.session_channel_size());
        // One unified store instance, shared (`Arc`) with the worktree manager so
        // resume and worktree records live in one file behind one serialization
        // point.
        let store = config
            .store_path
            .clone()
            .map(|path| Arc::new(Store::new(path)));
        // Worktree binding needs both a root for the trees and the shared store;
        // it is enabled only when both are configured (no silent default path).
        let worktree = match (&config.worktree_root, &store) {
            (Some(root), Some(store)) => Some(Arc::new(
                WorktreeManager::new(
                    root.clone(),
                    Arc::clone(store),
                    config.hook_timeout,
                    usize::try_from(config.hook_stderr_tail_bytes)
                        .ok()
                        .and_then(NonZeroUsize::new)
                        .map(|tail| HookStderrCapture {
                            tail,
                            release_grace: config.hook_stderr_release_grace,
                        }),
                    config.config_dir.clone(),
                )
                .with_required_hooks(&config.hook_required),
            )),
            _ => None,
        };
        // The project manager shares the same store as resume/worktree records, so
        // it is enabled exactly when persistence is. Projects need no worktree root.
        let projects = store
            .clone()
            .map(|store| Arc::new(ProjectManager::new(store)));
        // Host agent profiles resolve the free-string `agent` name; built from the
        // configured agents dir (a bare base kind still resolves when it is unset).
        // The configured shell command decides what a bare shell session launches.
        let runtimes = runtimes
            .unwrap_or_else(RuntimeHost::from_host_environment)
            .with_shell_command(
                config.shell_command.program(),
                config.shell_command.args().to_vec(),
            );
        let profiles = ProfileRegistry::with_runtimes(config.agents_dir.clone(), runtimes)
            .with_revision_state_dir(config.host_state_dir.clone());
        let probe_cache = crate::capabilities::ProbeCache::new(config.inventory_probe);
        let retention = retention::RetentionState::new(config.retention_policy_path.clone());
        let daemon_instance_id = generate_daemon_instance_id();
        let turns = TurnEvents::new(daemon_instance_id.clone(), config.turn_event_capacity);
        let packages = Arc::new(crate::packages::PackageAuthority::new(
            config.catalog_trust.clone(),
            profiles.runtimes().clone(),
        ));
        let registry = Self {
            inner: Arc::new(SessionRegistryInner {
                sessions: RwLock::new(HashMap::new()),
                runtime_inventory: Mutex::new(Vec::new()),
                create_claims: std::sync::Mutex::new(HashMap::new()),
                unpersisted_classifications: std::sync::Mutex::new(HashMap::new()),
                loss_groups: loss_group::LossGroups::new(config.loss_group_window),
                approval_notice_sink: std::sync::OnceLock::new(),
                unrecorded_exits: std::sync::Mutex::new(HashMap::new()),
                pending_attaches: Mutex::new(HashMap::new()),
                active_attaches: Mutex::new(HashMap::new()),
                recent_attach_failures: Mutex::new(VecDeque::new()),
                attach_ownership: std::sync::Mutex::new(HashMap::new()),
                next_write_id: AtomicU64::new(1),
                prompt_wake: tokio::sync::watch::channel(0).0,
                next_resize_sequence: AtomicU64::new(1),
                observation_waiters: AtomicUsize::new(0),
                observation_session_waiters: std::sync::Mutex::new(HashMap::new()),
                activity_evidence_waiters: std::sync::Mutex::new(HashMap::new()),
                turns,
                daemon_shutdown_started: AtomicBool::new(false),
                daemon_shutdown: CancellationToken::new(),
                daemon_instance_id,
                config,
                launcher,
                profiles,
                probe_cache,
                events,
                produced_events,
                store,
                persist_lock: Mutex::new(()),
                move_streams: move_stream::MoveStreams::default(),
                removing_roots: std::sync::Mutex::new(HashMap::new()),
                #[cfg(test)]
                resume_writes_blocked: AtomicBool::new(false),
                #[cfg(test)]
                worker_imports_blocked: AtomicBool::new(false),
                #[cfg(test)]
                boot_identity_blocked: AtomicBool::new(false),
                packages,
                lifecycle_locks: SessionLocks::default(),
                input_fenced: std::sync::Mutex::new(HashSet::new()),
                creates: CreateTasks::default(),
                launching: std::sync::Mutex::new(HashMap::new()),
                background: background::BackgroundTasks::default(),
                settle: settle::SettleRegistry::default(),
                supervision_retries: supervision::SupervisionRetries::default(),
                worktree,
                projects,
                checkout_remote_source: std::sync::Mutex::new(None),
                checkout_read_observer: std::sync::Mutex::new(None),
                stalled_checkouts: Arc::default(),
                event_log_shutdown: CancellationToken::new(),
                event_log_task: std::sync::Mutex::new(None),
                agent_state_hook_shutdown: CancellationToken::new(),
                agent_state_hook_task: std::sync::Mutex::new(None),
                inspector,
                procwatch_seq: AtomicU64::new(current_time_millis()),
                external: external.clone(),
                retention,
                #[cfg(test)]
                external_association_block: std::sync::Mutex::new(None),
                #[cfg(test)]
                input_send_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                input_delay_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                input_enter_failure_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                input_sent_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                bound_create_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                resolved_create_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                recovery_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                definition_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                entry_record_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                launch_commit_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                snapshot_window_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                first_store_write_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                refresh_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                report_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                attach_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                forward_bound: std::sync::Mutex::new(None),
                #[cfg(test)]
                metadata_apply_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                initial_input_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                initial_input_outcome_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                exit_announce_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                exit_commit_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                terminal_acknowledgement_suppressed: AtomicBool::new(false),
                #[cfg(test)]
                terminal_acknowledgement_fails: AtomicBool::new(false),
                #[cfg(test)]
                terminal_acknowledgement_old_worker: AtomicBool::new(false),
                #[cfg(test)]
                terminal_acknowledgement_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                stop_intent_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                input_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                native_id_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                initial_input_commit_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                undelivered_conversion_hold: std::sync::Mutex::new(None),
                #[cfg(test)]
                test_dirs: std::sync::Mutex::new(Vec::new()),
            }),
        };
        if let Some(config) = external_observer {
            external.spawn_observer(registry.clone(), config);
        }
        registry
    }

    /// Subscribe to session lifecycle events.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<Arc<Event>> {
        self.inner.events.subscribe()
    }

    /// Subscribe to the session lifecycle events, each with the instant it was
    /// published.
    #[must_use]
    pub(crate) fn subscribe_produced(&self) -> broadcast::Receiver<ProducedEvent> {
        self.inner.produced_events.subscribe()
    }

    /// Publishes `event` to every subscriber, stamping the moment it is
    /// produced, before any subscriber's queue holds it.
    fn publish(&self, event: Event) {
        let event = Arc::new(event);
        let produced = std::time::Instant::now();
        let _ = self.inner.produced_events.send(ProducedEvent {
            event: Arc::clone(&event),
            produced,
            origin: EventOrigin::Live,
        });
        let _ = self.inner.events.send(event);
    }

    /// The host config directory (`$XDG_CONFIG_HOME/pohunek` or `~/.config/pohunek`),
    /// or `None` when the host-default layer is disabled. The single read API for the
    /// host-default layer used by Part A's `project.*` handlers, Part B's host-global
    /// hooks, and Part C's agent profiles — no consumer re-derives the path.
    #[must_use]
    pub fn config_dir(&self) -> Option<&Path> {
        self.inner.config.config_dir.as_deref()
    }

    /// Bounds and path filters of `project.candidates` scans.
    #[must_use]
    pub(crate) fn candidate_config(&self) -> &crate::project::candidates::CandidateConfig {
        &self.inner.config.candidates
    }

    /// Debounce, dedupe window and record lifetime the notification inbox runs
    /// with.
    #[must_use]
    pub fn notification_settings(&self) -> pohunek_service_config::NotificationSettings {
        self.inner.config.notification_settings
    }

    /// Event channel capacities and `heartbeat_ms` bounds of `subscribe` streams.
    #[must_use]
    pub fn subscription_settings(&self) -> pohunek_service_config::SubscriptionSettings {
        self.inner.config.subscriptions
    }

    /// Size, count and age bounds the event journal is opened with.
    #[must_use]
    pub fn event_retention(&self) -> pohunek_service_config::EventRetention {
        self.inner.config.event_retention
    }

    /// TCP keepalive the remote control server sets on each accepted connection.
    #[must_use]
    pub fn remote_keepalive(&self) -> pohunek_service_config::KeepaliveTiming {
        self.inner.config.remote_keepalive
    }

    /// The resolved host agent-profile registry (Part C), for `host.inspect` to
    /// enumerate the launchable agent names + probe each profile's program.
    #[must_use]
    pub(crate) fn profiles(&self) -> &ProfileRegistry {
        &self.inner.profiles
    }

    /// The time the doctor's version probes share.
    #[must_use]
    pub(crate) fn doctor_probe_budget(&self) -> Duration {
        self.inner.config.doctor_probe_budget
    }

    /// The clock the doctor's version probes read their deadlines from.
    #[must_use]
    pub(crate) fn probe_clock(&self) -> &crate::capabilities::ProbeClock {
        &self.inner.config.probe_clock
    }

    /// The version-probe cache `host.inspect` reads through.
    #[must_use]
    pub(crate) fn probe_cache(&self) -> &crate::capabilities::ProbeCache {
        &self.inner.probe_cache
    }

    /// This daemon process instance's opaque controller id.
    ///
    /// Durable workers use it for controller leases and expose it for
    /// diagnostics. The self-feeding attach guard uses the stable worker id,
    /// because daemon instance ids intentionally change across restarts.
    #[must_use]
    pub fn daemon_instance_id(&self) -> &str {
        &self.inner.daemon_instance_id
    }

    /// The turn-event journal of this registry.
    ///
    /// The notification debounce coordinator records the turn events it
    /// flushes here, whether or not the inbox policy keeps a record.
    #[must_use]
    pub(crate) fn turn_events(&self) -> TurnEvents {
        self.inner.turns.clone()
    }

    fn allocate_session_id() -> SessionId {
        // A ULID keeps identifiers time-sortable while its 80 random bits avoid
        // reusing a retained durable worker slot after metadata removal.
        SessionId(format!("s-{}", Ulid::new()))
    }

    /// Mark that the daemon process is shutting down.
    ///
    /// Production worker runtimes remain alive and are reconciled by the next
    /// daemon. The workerless test harness can still observe synthetic PTY exits
    /// while its daemon shuts down; those observations must not rewrite logical
    /// lifecycle state.
    pub fn begin_daemon_shutdown(&self) {
        let already_started = self
            .inner
            .daemon_shutdown_started
            .swap(true, Ordering::Relaxed);
        self.inner.daemon_shutdown.cancel();
        self.close_creates();
        if !already_started {
            info!("daemon shutdown started; preserving durable worker runtimes");
        }
        self.inner.external.shutdown();
    }

    /// Refuses every later create; the ones already admitted stay tracked.
    fn close_creates(&self) {
        let _admission = self
            .inner
            .creates
            .admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.inner.creates.tracker.close();
    }

    /// Refuses new creates and waits for the ones still running, bounded by
    /// [`SessionRegistryConfig::create_drain_timeout`].
    ///
    /// Each create commits its session or compensates what it bound before
    /// the runtime stops, instead of being dropped mid-transaction. Daemon
    /// shutdown calls it after [`Self::begin_daemon_shutdown`]. Returns
    /// whether every create finished; one still running at the deadline is
    /// logged and left to startup reconciliation, which compensates it from
    /// its durable create record.
    pub async fn drain_creates(&self) -> bool {
        self.close_creates();
        let creates = &self.inner.creates.tracker;
        let timeout = self.inner.config.create_drain_timeout;
        let deadline = *self
            .inner
            .creates
            .drain_deadline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert_with(|| tokio::time::Instant::now() + timeout);
        if tokio::time::timeout_at(deadline, creates.wait())
            .await
            .is_ok()
        {
            return true;
        }
        warn!(
            session.creates_in_flight = creates.len(),
            timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            "create transactions did not finish within the shutdown drain timeout; startup reconciliation settles them"
        );
        false
    }

    /// Runs `transaction` detached from the caller and tracked for the
    /// shutdown drain.
    ///
    /// # Errors
    ///
    /// Returns `daemon_shutting_down` once daemon shutdown started, before
    /// anything of the create is written.
    fn spawn_create<F>(&self, transaction: F) -> Result<JoinHandle<F::Output>, ProtocolError>
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let _admission = self
            .inner
            .creates
            .admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.inner.creates.tracker.is_closed() {
            return Err(ProtocolError::new(
                ErrorClass::Daemon,
                "daemon_shutting_down",
                "the daemon is shutting down and accepts no new sessions",
                Some("retry once the daemon is running again".to_owned()),
            ));
        }
        Ok(self.inner.creates.tracker.spawn(transaction))
    }

    /// Spawns a background task of the registry that shutdown aborts.
    ///
    /// `name` identifies the task in the [`ShutdownReport`]. After shutdown
    /// started the task is refused: the returned handle is already aborted and
    /// the future never runs.
    pub(super) fn spawn_background<F>(&self, name: &'static str, task: F) -> JoinHandle<F::Output>
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.inner
            .background
            .spawn(name, background::OnShutdown::Abort, task)
    }

    /// Spawns a task that watches a token [`Self::shutdown`] cancels and ends
    /// by itself; shutdown waits for it instead of aborting it.
    pub(super) fn spawn_cooperative<F>(&self, name: &'static str, task: F) -> JoinHandle<F::Output>
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.inner
            .background
            .spawn(name, background::OnShutdown::Cooperative, task)
    }

    /// Spawns a finite transaction with the worker or the store that shutdown
    /// waits for instead of aborting.
    ///
    /// Work a caller `.await`s (such as a deferred input's delayed submit,
    /// where the watcher needs the outcome) uses this, never a
    /// one-detached-`tokio::spawn`: shutdown then waits for the outcome
    /// instead of racing it, and the `detached_spawn` ratchet stays clean.
    pub(crate) fn spawn_transaction<F>(&self, name: &'static str, task: F) -> JoinHandle<F::Output>
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.inner
            .background
            .spawn(name, background::OnShutdown::Transaction, task)
    }

    /// Waits until no transaction (a terminal acknowledgement, a package
    /// transaction, a launch registration) and no blocking store write is in
    /// flight, and leaves the registry running.
    ///
    /// A test calls it after a lifecycle call whose background consequences it
    /// is about to observe, such as the acknowledgement a stop schedules.
    #[cfg(test)]
    pub(crate) async fn settle_transactions(&self) {
        self.inner.background.settle().await;
    }

    /// Waits until the watchers of session `id` have applied everything they
    /// were handed, and no transaction is in flight, and leaves the registry
    /// running.
    ///
    /// A test calls it before it reads a live snapshot, counts events or
    /// asserts that nothing else happened. The wait parks on the counters, never
    /// on a timer, so a paused clock does not move on its account. It covers
    /// input the daemon already received or was asked to process (see
    /// `settle.rs`); input still on its way from a worker or the OS is not
    /// visible to it, so the test awaits a positive signal for that first.
    /// Applying an input can hand work to another watcher or start a
    /// transaction, so the wait repeats until both counts were zero together
    /// and no input was counted meanwhile.
    #[cfg(test)]
    pub(crate) async fn settled(&self, id: &SessionId) {
        loop {
            let counts = self.inner.settle.counts_for(id);
            let generations: Vec<u64> = counts.iter().map(|count| count.generation()).collect();
            self.inner.background.settle().await;
            for count in &counts {
                count.idle().await;
            }
            let quiet = self.inner.background.is_settled()
                && counts.iter().all(|count| count.is_idle())
                && counts
                    .iter()
                    .map(|count| count.generation())
                    .eq(generations.iter().copied());
            if quiet {
                return;
            }
        }
    }

    /// A cancellation token that [`Self::shutdown`] cancels, for a task
    /// bound to one session or runtime.
    pub(super) fn background_token(&self) -> CancellationToken {
        self.inner.background.child_token()
    }

    /// Stops every background task of the registry and waits until none is
    /// left, bounded by [`SessionRegistryConfig::shutdown_timeout`].
    ///
    /// Creates in flight are drained first (see [`Self::drain_creates`],
    /// bounded by [`SessionRegistryConfig::create_drain_timeout`]), so each
    /// commits or compensates before the registry stops writing. Shutdown
    /// refuses new tasks, cancels the per-session tokens, aborts the
    /// tasks that do not watch one, and awaits them together with the blocking
    /// store writes still in flight. When it returns the registry writes
    /// nothing more: a store write through it is refused with
    /// `registry_shut_down` (and aborts the process in test builds, where it is
    /// always a defect). The external session observer and its watcher are
    /// stopped and awaited concurrently, within the same deadline. A task that outlived the deadline is
    /// named in the report and logged. Daemon shutdown calls it, then hands the worker controller leases
    /// over; a test calls it and leaves them to the registry it opens next.
    pub async fn shutdown(&self) -> ShutdownReport {
        self.begin_daemon_shutdown();
        self.drain_creates().await;
        let timeout = self.inner.config.shutdown_timeout;
        let deadline = tokio::time::Instant::now() + timeout;
        let (observer, mut report) = tokio::join!(
            tokio::time::timeout_at(deadline, self.inner.external.stopped()),
            self.inner.background.shutdown(timeout),
        );
        if observer.is_err() {
            report.still_running.push("external_observer");
            report.outstanding += self.inner.external.tasks_running().max(1);
        }
        if report.is_quiescent() {
            debug!("session registry background tasks stopped");
        } else {
            warn!(
                tasks = ?report.still_running,
                outstanding = report.outstanding,
                timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                "session registry background work did not stop within the shutdown timeout; its later store writes are refused"
            );
        }
        report
    }

    /// Starts a transaction that runs until the returned sender is dropped or
    /// used, standing for a store write that does not return.
    #[cfg(test)]
    pub(crate) fn hold_transaction_for_test(
        &self,
        name: &'static str,
    ) -> tokio::sync::oneshot::Sender<()> {
        let (release, held) = tokio::sync::oneshot::channel();
        drop(self.spawn_transaction(name, async move {
            let _ = held.await;
        }));
        release
    }

    /// Holds the registry's session table until the returned value drops, so a
    /// task that needs the table waits.
    #[cfg(test)]
    pub(crate) async fn hold_sessions_for_test(&self) -> impl Drop + '_ {
        self.inner.sessions.write().await
    }
    /// The registry's external session store and observer tasks.
    #[cfg(test)]
    pub(crate) fn external_for_test(&self) -> &ExternalSessions {
        &self.inner.external
    }

    /// Whether [`Self::shutdown`] has waited for the registry's tracked work.
    #[cfg(test)]
    pub(crate) fn is_quiescent_for_test(&self) -> bool {
        self.inner.background.is_quiescent()
    }

    /// Aborts the process in test builds; a late write there is always a defect.
    fn abort_in_tests(location: &std::panic::Location<'_>) {
        #[cfg(test)]
        {
            eprintln!(
                "session registry store write after shutdown completed, at {location}\n{}",
                std::backtrace::Backtrace::force_capture()
            );
            std::process::abort();
        }
        #[cfg(not(test))]
        let _ = location;
    }

    /// The store, for a write, or `None` when persistence is not configured.
    ///
    /// Every durable write of the registry takes its store here. Once
    /// [`Self::shutdown`] has completed the registry is quiescent and a write
    /// is a late writer: it is refused with `registry_shut_down`, logged at
    /// ERROR with its location, and aborts the process in test builds, where
    /// tokio would only print a panic of a spawned task and the test would
    /// stay green.
    ///
    /// # Errors
    ///
    /// Returns `registry_shut_down` after [`Self::shutdown`] completed.
    #[track_caller]
    fn store_for_write(&self) -> Result<Option<Arc<Store>>, ProtocolError> {
        if self.inner.background.is_quiescent() {
            let location = std::panic::Location::caller();
            tracing::error!(
                location = %location,
                backtrace = %std::backtrace::Backtrace::force_capture(),
                "session registry store write after shutdown completed"
            );
            Self::abort_in_tests(location);
            return Err(runtime_error(
                "registry_shut_down",
                format!("the session registry has shut down; refused a store write at {location}"),
            ));
        }
        Ok(self.inner.store.clone())
    }

    /// The project manager, when the metadata store is configured. Exposed for
    /// the `project.*` control handlers, which share the same store the session
    /// registry writes resume/worktree records through.
    #[must_use]
    pub fn projects(&self) -> Option<Arc<ProjectManager>> {
        self.inner.projects.clone()
    }

    /// Forget a project (`project rm`), optionally pruning the worktrees pohunek
    /// created for it (`--prune-worktrees`). Orchestrates the two subsystems this
    /// registry owns — the project store and the worktree manager — on a blocking
    /// thread: resolve the reference, prune owned worktrees (only those with a
    /// binding for the project; never the main checkout or unowned trees), then
    /// remove the record — **unless** a worktree was skipped because a live session
    /// is still using it, in which case the record is kept (`removed: false`) so its
    /// surviving bindings keep pointing at a real project; a later `rm` succeeds
    /// once those sessions stop. A plain `rm` (no prune) only forgets the record.
    #[expect(
        clippy::map_err_ignore,
        reason = "spawn_blocking JoinError has no meaningful source to surface in ProtocolError"
    )]
    pub async fn remove_project(
        &self,
        reference: &str,
        prune_worktrees: bool,
    ) -> Result<ProjectRemoveResult, ProtocolError> {
        let Some(projects) = self.inner.projects.clone() else {
            return Err(runtime_error(
                "projects_not_configured",
                "the daemon is not configured for projects (no metadata store)",
            ));
        };
        let worktree = self.inner.worktree.clone();
        // Gather the worktree paths of LIVE sessions up front (the session map is
        // an async lock we cannot take inside `spawn_blocking`). The prune skips a
        // worktree a live session is still using, so its checkout is not pulled out
        // from under it; an in-place session (no worktree path) never blocks a
        // prune. "Live" is the non-terminal set (`Starting`/`Running`) — a session
        // still starting up holds its worktree too — matching `project show`'s own
        // live-session filter. Keyed canonical so it matches the binder's paths.
        let live: Vec<(PathBuf, String)> = if prune_worktrees {
            self.list_raw()
                .await
                .into_iter()
                .filter(custody::holds_worktree)
                .filter_map(|session| {
                    session
                        .worktree_path
                        .map(|path| (canonical_or_original(&path), session.id.0))
                })
                .collect()
        } else {
            Vec::new()
        };
        let reference = reference.to_owned();
        let search_path = self.search_path_snapshot();
        self.store_for_write()?;
        self.inner
            .background
            .spawn_blocking(
                "remove_project",
                move || -> Result<ProjectRemoveResult, ProtocolError> {
                    // Resolve first so a missing/ambiguous reference errors before any
                    // worktree is touched, and so we have the id to scope the prune.
                    let record = projects.resolve(&reference)?;
                    let (pruned_count, skipped_worktrees) = if prune_worktrees {
                        match &worktree {
                            Some(manager) => {
                                let skip: HashSet<PathBuf> =
                                    live.iter().map(|(path, _)| path.clone()).collect();
                                // Remove-hook warnings have no field on the prune response, so
                                // log them: the prune is a fire-and-forget admin action.
                                let mut hook_warnings = Vec::new();
                                let prune = manager.cleanup_project(
                                    &record.id(),
                                    &skip,
                                    &search_path,
                                    &mut hook_warnings,
                                )?;
                                for warning in &hook_warnings {
                                    warn!(
                                        project_id = %record.id(),
                                        warning = %warning.message,
                                        detail = ?warning.detail,
                                        "remove hook warning during project prune"
                                    );
                                }
                                // Map each skipped worktree path back to its live session id.
                                let skipped = prune
                                    .skipped
                                    .iter()
                                    .filter_map(|path| {
                                        live.iter()
                                            .find(|(live_path, _)| live_path == path)
                                            .map(|(_, id)| id.clone())
                                    })
                                    .collect();
                                (prune.removed, skipped)
                            }
                            // No worktree manager ⇒ no worktrees were ever created.
                            None => (0, Vec::new()),
                        }
                    } else {
                        (0, Vec::new())
                    };
                    // Option (b): a skipped worktree means a live session still depends on
                    // this project, so forgetting the record would leave that worktree's
                    // binding pointing at a project that no longer exists. Keep the record
                    // (removed = false) and report the skips; the operator retries `rm`
                    // once those sessions stop. Only when nothing was skipped is the record
                    // actually forgotten.
                    let removed = if skipped_worktrees.is_empty() {
                        projects.remove(&reference)?
                    } else {
                        false
                    };
                    Ok(ProjectRemoveResult {
                        removed,
                        pruned_worktrees: pruned_count,
                        skipped_worktrees,
                    })
                },
            )
            .await
            .map_err(|_| runtime_error("project_remove_failed", "project remove task panicked"))?
    }

    /// Remove a single pohunek-owned worktree by path, dropping its binding.
    ///
    /// Fail-closed in two ways: a worktree a non-terminal (`Starting`/`Running`)
    /// session still uses is refused (`worktree_in_use`) so its checkout is not
    /// pulled out from under a live session; a path with no matching binding is
    /// an external worktree pohunek never created and is refused
    /// (`worktree_not_owned`) rather than touched.
    ///
    /// # Errors
    ///
    /// Returns a [`ProtocolError`] when worktrees are not configured, the
    /// worktree is in use, the worktree is not owned, the binding store fails, or
    /// the blocking task panics.
    pub async fn remove_worktree(
        &self,
        path: &Path,
    ) -> Result<WorktreeRemoveResult, ProtocolError> {
        let Some(manager) = self.inner.worktree.clone() else {
            return Err(runtime_error(
                "worktrees_not_configured",
                "the daemon is not configured for worktrees",
            ));
        };
        let target = canonical_or_original(path);
        // Refuse to remove a worktree a live (non-terminal) session still uses —
        // matching the prune's live-session skip, but surfaced as a hard error
        // for a targeted single-worktree removal instead of a silent skip.
        let in_use = self
            .list_raw()
            .await
            .into_iter()
            .filter(custody::holds_worktree)
            .filter_map(|session| session.worktree_path)
            .any(|worktree_path| canonical_or_original(&worktree_path) == target);
        if in_use {
            return Err(ProtocolError::worktree_in_use());
        }
        let path = path.to_owned();
        let search_path = self.search_path_snapshot();
        self.store_for_write()?;
        self.inner
            .background
            .spawn_blocking(
                "remove_worktree",
                move || -> Result<WorktreeRemoveResult, ProtocolError> {
                    let mut warnings = Vec::new();
                    let removed = manager.remove_one(&path, &search_path, &mut warnings)?;
                    if !removed {
                        return Err(runtime_error(
                            "worktree_not_owned",
                            "pohunek did not create this worktree; remove it manually with git",
                        ));
                    }
                    for warning in &warnings {
                        warn!(
                            warning = %warning.message,
                            detail = ?warning.detail,
                            "remove hook warning during worktree remove"
                        );
                    }
                    Ok(WorktreeRemoveResult { removed: true })
                },
            )
            .await
            .map_err(|err| {
                runtime_error(
                    "worktree_remove_failed",
                    format!("worktree remove task panicked: {err}"),
                )
            })?
    }

    /// Start the append-only event log, if [`SessionRegistryConfig::event_log_dir`]
    /// is configured.
    ///
    /// Opens the log (creating the events directory `0700` and the file `0600`)
    /// and spawns a background task draining this registry's event broadcast into
    /// it. Call once at startup, **before** any session is created or resumed, so
    /// every lifecycle event is captured. A no-op when no event-log dir is set.
    ///
    /// # Errors
    ///
    /// Returns the open error so the daemon can fail fast on a misconfigured log
    /// location.
    pub fn spawn_event_log(&self) -> std::io::Result<()> {
        let Some(dir) = &self.inner.config.event_log_dir else {
            return Ok(());
        };
        let log = Arc::new(crate::events::EventLog::open(
            dir,
            self.inner.config.event_retention,
        )?);
        let handle = crate::events::spawn_drain(
            log,
            self.subscribe(),
            self.inner.event_log_shutdown.clone(),
        );
        *self
            .inner
            .event_log_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(handle);
        Ok(())
    }

    /// Flush and stop the event-log drain at shutdown.
    ///
    /// Cancels the drain so it makes a final pass over any buffered events, then
    /// awaits the task (bounded by [`EVENT_LOG_FLUSH_TIMEOUT`]) so the process
    /// does not exit while audit lines are still unwritten. A no-op when no event
    /// log was started.
    pub async fn shutdown_event_log(&self) {
        self.inner.event_log_shutdown.cancel();
        let handle = self
            .inner
            .event_log_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            if tokio::time::timeout(EVENT_LOG_FLUSH_TIMEOUT, handle)
                .await
                .is_err()
            {
                warn!("event-log drain did not finish flushing within the shutdown timeout");
            }
        }
    }

    /// Create a new PTY-backed session.
    ///
    /// Resolves the session's **target** (design Decisions 1 & 3): which project
    /// it belongs to (a `--project` reference, else auto-detected from `--repo`/
    /// `--cwd`) and where the agent runs — **in-place** in the project's checkout
    /// (no `--branch`) or in a **dedicated worktree** bound for `(session, repo,
    /// branch)` (with `--branch`). A non-git directory yields a plain shell with
    /// no project. The session records `project_id`/`is_linked_worktree`, and any
    /// non-fatal worktree warnings ride along on the returned [`SessionInfo`].
    ///
    /// # Errors
    ///
    /// Returns `daemon_shutting_down` once shutdown started, before anything is
    /// written, and otherwise the validation, target, or launch error. A
    /// failed create whose compensation cannot finish stays listed as
    /// `create_compensation_pending` for the supervision retry.
    pub async fn create(&self, params: SessionNewParams) -> Result<SessionInfo, ProtocolError> {
        self.create_outcome(params)
            .await
            .map(|outcome| outcome.session)
    }

    /// [`Self::create`] with everything `session.new` reports besides the
    /// session: the commit a `branch_source: remote` worktree was built from
    /// and the acknowledgement of the initial input.
    ///
    /// # Errors
    ///
    /// As [`Self::create`].
    pub async fn create_outcome(
        &self,
        params: SessionNewParams,
    ) -> Result<CreateOutcome, ProtocolError> {
        self.create_outcome_spawned_by(params, None).await
    }

    /// The program a create of `resolved` launches, resolved on the search
    /// path its profile env `profile_env` gives it and accepted by its
    /// version probe, once every selected option choice's `min_runtime` is
    /// met by the probed release.
    ///
    /// Floors are checked at create only: a resume relaunches the launch the
    /// session recorded.
    ///
    /// # Errors
    ///
    /// The launch validation errors and `agent_option_choice_unavailable`.
    fn validated_create_program(
        &self,
        resolved: &ResolvedAgent,
        profile_env: &[(String, String)],
        search_path: &crate::runtime::SearchPath,
    ) -> Result<Option<ValidatedLaunchProgram>, ProtocolError> {
        // A runtime without a version probe resolves the same way so a
        // missing program fails before the target is bound; its environment
        // only matters when a probe runs, so floors still fail closed
        // without a probed release: a runtime that reports no version cannot
        // meet any `min_runtime`.
        let base = self.launch_base_environment(search_path)?;
        let environment =
            host::ProbeEnvironment::for_launch(&base, profile_env, search_path.as_os_str());
        let program =
            host::validate_launch_runtime(&resolved.definition, resolved.spawn(), &environment)?;
        resolved.check_option_floors(program.as_ref().and_then(ValidatedLaunchProgram::version))?;
        Ok(program)
    }

    /// [`Self::create_outcome`] recording `spawned_by`, the origin of the
    /// creating request, on the new session.
    ///
    /// # Errors
    ///
    /// As [`Self::create`].
    #[expect(
        clippy::too_many_lines,
        reason = "one ordered create: validate, claim, resolve, probe, then the detached transaction on one search path snapshot"
    )]
    pub async fn create_outcome_spawned_by(
        &self,
        mut params: SessionNewParams,
        spawned_by: Option<protocol::SpawnedBy>,
    ) -> Result<CreateOutcome, ProtocolError> {
        // The create resolves and launches on the `PATH` the manager holds now,
        // and every step of it runs on this one snapshot.
        let search_path = self.refreshed_search_path().await;
        // Taken before the secret values are removed, so the fingerprint covers
        // the slot names and never a value.
        let fingerprint = create_request::request_fingerprint(&params)?;
        // Taken before anything clones the params, so the secret values live
        // only in the launch carrier and never reach a record, hook or event.
        let secret_env = std::mem::take(&mut params.secret_env);
        validate_new_params(&params)?;
        let id = Self::allocate_session_id();
        // Claimed before agent resolution and the executable probe, so an exact
        // replay never fails because a profile changed or a binary went missing.
        let (claim, create_request) = match self
            .claim_create_request(params.client_request_id.as_deref(), fingerprint, &id)
            .await?
        {
            create_request::KeyedCreate::Unkeyed => (None, None),
            create_request::KeyedCreate::Fresh { claim, request } => (Some(claim), Some(request)),
            create_request::KeyedCreate::Replay(session) => {
                return Ok(CreateOutcome::replay(*session));
            }
        };
        // Resolve and validate the runtime before resolving a target: target
        // resolution may bind a git worktree.
        let resolved = host::LaunchSource::OwnerLocal {
            name: params.agent.clone(),
            options: params.agent_options.clone(),
        }
        .resolve(&self.inner.profiles)?;
        // Frozen into the session so a later resume can tell whether the
        // profile still is the one the session launched under. A host that
        // cannot key revisions launches no profile-backed session.
        let profile_revision = self.inner.profiles.revision_of(&resolved)?;
        let secret_env = LaunchEnv::new(resolved.bind_secret_env(secret_env)?);
        let profile_env = resolved
            .profile
            .as_ref()
            .map_or(&[][..], |profile| profile.env.as_slice());
        let validated_program =
            self.validated_create_program(&resolved, profile_env, &search_path)?;
        // Fallback launch dir for a no-project (plain shell) session: the CLI's
        // own cwd for a local session, else the daemon's. A resolved project
        // overrides this with its checkout (or worktree) path.
        let fallback_cwd = match params.cwd.clone() {
            Some(cwd) => cwd,
            None => std::env::current_dir().map_err(|source| {
                ProtocolError::new(
                    ErrorClass::Runtime,
                    "cwd_failed",
                    format!("failed to resolve daemon current directory: {source}"),
                    None,
                )
            })?,
        };

        // Refused before the worker socket, the record or any worktree exists.
        if !secret_env.is_empty() {
            let contributed = self.contributed_env_names(
                &resolved.definition,
                profile_env,
                RuntimeRef::from(resolved.base.clone()),
                &id,
                LaunchKind::Create,
                &resolved.snapshot_args(),
                &search_path,
            )?;
            if let Some((slot, _)) = secret_env
                .iter()
                .find(|(slot, _)| contributed.contains(slot))
            {
                return Err(secret_slot_collision(&resolved.name, slot));
            }
        }
        self.ensure_worker_socket(&id)?;
        // The durable intent, target binding, registration, initial input, and
        // every compensation run as one detached task, so a client dropped
        // after the worktree was bound cannot strand it: the task still
        // commits the session or compensates exactly what it created, and
        // daemon shutdown drains it.
        let registry = self.clone();
        self.spawn_create(async move {
            // Released when the create has committed its session or compensated
            // what it made.
            let _claim = claim;
            let extended_input_ready_wait = params.extended_input_ready_wait.unwrap_or(false);
            let branch = params.branch.clone();
            let input_ack_timeout = params.input_ack_timeout_ms;
            let (info, pending_initial_input, source, fetched_ref) =
                Box::pin(registry.create_transaction(
                    id,
                    params,
                    resolved,
                    profile_revision,
                    validated_program,
                    fallback_cwd,
                    secret_env,
                    spawned_by,
                    create_request,
                    &search_path,
                ))
                .await?;
            let (session, prompt_delivered) = registry
                .complete_create(
                    info,
                    pending_initial_input,
                    extended_input_ready_wait,
                    input_ack_timeout,
                    search_path,
                )
                .await
                .map_err(|err| note_kept_backup(err, branch.as_deref(), source.as_ref()))?;
            Ok(CreateOutcome {
                session,
                worktree_source: source,
                fetched_ref,
                prompt_delivered,
                replayed: false,
            })
        })?
        .await
        .map_err(|_join_error| {
            runtime_error("session_launch_failed", "session create task panicked")
        })?
    }

    /// Finishes a committed create: fires its `SessionStart` hook and
    /// delivers its initial input.
    ///
    /// Until the input is delivered, the session's record carries the
    /// `initial_input` marker, so a daemon that stops or dies first leaves a
    /// create that reconciliation rolls back instead of a session running
    /// without its prompt. Delivery clears the marker durably; a failed
    /// delivery or clearing removes the session ([`Self::remove`]), whose
    /// durable removal intent reconciliation finishes as well.
    ///
    /// When the readiness wait times out while the agent is `blocked`,
    /// the session is kept instead of rolled back: the prompt text is held
    /// in daemon memory (never persisted at rest) and a watcher on the
    /// session's `input_ready` signal delivers it exactly once. `session.new` then
    /// succeeds with `prompt_delivered: Some(false)` and an additive
    /// `initial_input: pending` on the returned `SessionInfo`; a stop or
    /// exit before readiness discards the text with a recorded reason, and
    /// a restart drops it with a recorded `daemon_restart` reason.
    ///
    /// # Errors
    ///
    /// Returns the readiness error when the agent declared readiness did not
    /// show before the deadline (except the kept `blocked` case), or the
    /// delivery or persistence error, after the rollback.
    async fn complete_create(
        &self,
        info: SessionInfo,
        pending_initial_input: Option<String>,
        extended_input_ready_wait: bool,
        input_ack_timeout_ms: Option<u32>,
        search_path: crate::runtime::SearchPath,
    ) -> Result<(SessionInfo, Option<bool>), ProtocolError> {
        // A reference assigned at launch makes the session resumable at once.
        if info.native_session_id.is_some() {
            self.persist_resume_binding(&info.id).await;
        }
        self.spawn_session_hook(
            SessionHookRequest::of(HookEvent::SessionStart, &info).on(search_path),
        );
        // An empty initial prompt is a no-op (like no prompt): there is
        // nothing to defer, so a blocked dialog rolls back instead of being
        // kept with an empty deferred prompt.
        let Some(input) = pending_initial_input.filter(|input| !input.is_empty()) else {
            return Ok((info, None));
        };
        #[cfg(test)]
        self.hold_initial_input(&info.id).await;
        // Wait for the agent to come up before injecting the first prompt so
        // the bytes are not delivered to a stdin reader that has not yet
        // entered raw/bracketed-paste mode (and would drop or mis-frame
        // them). Bounded, so a silent agent can never wedge `session.new`.
        match self
            .await_initial_input_readiness(&info.id, extended_input_ready_wait)
            .await
        {
            InitialInputReadiness::Ready => {}
            // The trust-dialog case: the agent waits on a dialog that needs
            // an answer, so the session is kept and the prompt is deferred
            // until the operator answers and readiness shows. Scoped to
            // hook-handshake runtimes declaring the native existence check
            // (claude); codex and hermes roll back.
            InitialInputReadiness::Blocked => {
                if self
                    .pinned_definition(&info.id)
                    .await
                    .is_some_and(|definition| {
                        definition.native_reference_strategy()
                            == crate::agent::NativeReferenceStrategy::Hook
                            && definition.hook_existence().is_some()
                    })
                {
                    return self
                        .keep_blocked_create(&info, input, input_ack_timeout_ms)
                        .await;
                }
                let error = blocked_readiness_error();
                self.rollback_failed_initial_input(&info.id).await;
                return Err(error);
            }
            InitialInputReadiness::NotReady(error) | InitialInputReadiness::ShutDown(error) => {
                self.rollback_failed_initial_input(&info.id).await;
                return Err(error);
            }
        }
        let mut prompt_delivered = None;
        let delivered = match input_ack_timeout_ms {
            None => match self.write_input_to_session(&info.id, &input).await {
                Ok(()) => self.commit_initial_input(&info.id).await,
                Err(error) => Err(error),
            },
            Some(timeout_ms) => {
                match self
                    .deliver_acknowledged_initial_input(&info.id, &input, timeout_ms)
                    .await
                {
                    Ok(acknowledged) => {
                        prompt_delivered = Some(acknowledged);
                        Ok(())
                    }
                    Err(error) => Err(error),
                }
            }
        };
        if let Err(error) = delivered {
            self.rollback_failed_initial_input(&info.id).await;
            return Err(error);
        }
        Ok((info, prompt_delivered))
    }

    /// Keeps a create whose readiness wait timed out while the agent is
    /// `blocked`: rewrites the durable `initial_input` marker into the kept
    /// `initial_input_deferred` marker, holds the prompt text in daemon
    /// memory, and spawns a watcher that delivers it exactly once on the
    /// session's `input_ready` signal.
    ///
    /// `session.new` succeeds with `prompt_delivered: Some(false)` and the
    /// returned session carries `initial_input: pending`; the prompt bytes
    /// are never written to the store. A stop or exit before readiness
    /// discards the text with a recorded reason; a restart drops it with
    /// a recorded `daemon_restart` reason.
    async fn keep_blocked_create(
        &self,
        info: &SessionInfo,
        input: String,
        ack_timeout_ms: Option<u32>,
    ) -> Result<(SessionInfo, Option<bool>), ProtocolError> {
        let id = info.id.clone();
        // A keep that cannot persist its marker is a failed create like any
        // other persistence failure: the session is rolled back so no live
        // session outlives its `session.new` error.
        if let Err(error) = self.persist_deferred_initial_input(&id).await {
            self.rollback_failed_initial_input(&id).await;
            return Err(error);
        }
        {
            let mut sessions = self.inner.sessions.write().await;
            let Some(entry) = sessions.get_mut(&id) else {
                self.rollback_failed_initial_input(&id).await;
                return Err(runtime_error(
                    "session_launch_failed",
                    format!(
                        "kept session {} vanished before its deferred prompt was stored",
                        id.0
                    ),
                ));
            };
            entry.deferred_initial_input = Some(DeferredInitialInput {
                text: input,
                ack_timeout_ms,
                outcome: None,
                delivering: false,
                ended_by: None,
            });
        };
        self.spawn_deferred_initial_input_watcher(id.clone());
        let session = self.inspect(&id).await?;
        Ok((session, Some(false)))
    }

    /// Rewrites the durable `initial_input` marker of a kept create into the
    /// kept `initial_input_deferred` marker, owned by this daemon instance.
    ///
    /// The deferred text itself is never persisted at rest.
    /// A record that no longer carries the delivering marker (a concurrent
    /// stop, removal, or exit persisted meanwhile) leaves the deferred text
    /// with nowhere to go, so the keep is refused and the caller rolls back.
    /// With no store configured the marker step is skipped and the deferred
    /// prompt lives in daemon memory only.
    async fn persist_deferred_initial_input(&self, id: &SessionId) -> Result<(), ProtocolError> {
        let Some(store) = self.store_for_write()? else {
            return Ok(());
        };
        let instance = self.daemon_instance_id().to_owned();
        let session_id = id.0.clone();
        let marked = self
            .inner
            .background
            .spawn_blocking("defer_initial_input", move || {
                store.mark_initial_input_deferred(&session_id, &instance)
            })
            .await
            .map_err(|_join_error| {
                runtime_error(
                    "session_store_failed",
                    format!("deferred prompt task panicked for {}", id.0),
                )
            })?
            .map_err(|error| {
                runtime_error(
                    "session_store_failed",
                    format!("failed to keep the deferred prompt of {}: {error}", id.0),
                )
            })?;
        if !marked.into_value() {
            return Err(runtime_error(
                "session_input_not_ready",
                format!(
                    "session {} ended before its deferred prompt could be kept; nothing was sent",
                    id.0
                ),
            ));
        }
        Ok(())
    }

    /// Watches the session's `input_ready` until it fires, the session ends,
    /// or the daemon shuts down, then delivers the deferred prompt exactly
    /// once through the same path as the normal initial input.
    ///
    /// A stop or exit before readiness discards the held text with a
    /// recorded `session_stopped`/`session_exited` reason; the daemon
    /// shutdown path drops the in-memory text and reconciliation records
    /// `daemon_restart`. The one-shot flag on the entry guarantees the
    /// prompt is never written twice, even if readiness flaps.
    fn spawn_deferred_initial_input_watcher(&self, id: SessionId) {
        let registry = self.clone();
        let task_registry = registry.clone();
        registry.spawn_cooperative("deferred_initial_input", async move {
            task_registry.deliver_deferred_initial_input(&id).await;
        });
    }

    /// Delivers a kept create's deferred prompt once the agent leaves the
    /// blocking dialog.
    ///
    /// The kept create left the initial observation open, so the detector
    /// keeps publishing `input_ready` for the session. The watcher waits on
    /// that watch, then waits on the published events until the recorded
    /// activity is no longer `blocked` (the detector publishes readiness
    /// before it records the activity, and a waited write refuses a
    /// `blocked` one; this is a gate on events, not a poll of the
    /// activity), and then delivers exactly once: it claims the deferred
    /// prompt under the sessions lock before the write, mirrors the
    /// one-write choice of the normal path (an acknowledged initial input
    /// goes through the acknowledged write only, never through a plain
    /// write first), and resolves the outcome itself from that claim. A
    /// stop or exit that lands during the write is recorded on the claim
    /// and wins over `delivered` and `delivery_failed`. A settled
    /// (stop/exit/restart) entry seen before the claim discards with the
    /// stored outcome; a missing entry ends the watcher. A write failure
    /// on a session that is still running records `delivery_failed`.
    async fn deliver_deferred_initial_input(&self, id: &SessionId) {
        if !self.await_deferred_readiness(id).await {
            return;
        }
        let (initial_input_done, ack_timeout_ms, text) = {
            let mut sessions = self.inner.sessions.write().await;
            let Some(entry) = sessions.get_mut(id) else {
                return;
            };
            let Some(deferred) = entry.deferred_initial_input.as_mut() else {
                return;
            };
            // The claim owns the write: a stop recorded during it resolves
            // against the claim instead of overwriting the delivery.
            if deferred.outcome.is_some() || deferred.delivering {
                return;
            }
            deferred.delivering = true;
            (
                entry.initial_input_done.clone(),
                deferred.ack_timeout_ms,
                deferred.text.clone(),
            )
        };
        let _finish_observation = initial_input_done.clone().drop_guard();
        let delivered = match ack_timeout_ms {
            None => match self.write_input_to_session(id, &text).await {
                Ok(()) => self.commit_initial_input(id).await,
                Err(error) => Err(error),
            },
            Some(timeout_ms) => match self
                .deliver_acknowledged_initial_input(id, &text, timeout_ms)
                .await
            {
                Ok(_) => Ok(()),
                Err(error) => Err(error),
            },
        };
        self.finish_deferred_delivery(id, delivered).await;
    }

    /// Waits until a kept create's deferred prompt may be written: the
    /// session published `input_ready` and its recorded activity is no
    /// longer `blocked`. Returns `false` when the prompt will never be
    /// written (settled, claimed, stopped, exited, or the daemon shut down).
    async fn await_deferred_readiness(&self, id: &SessionId) -> bool {
        let shutdown = self.inner.daemon_shutdown.clone();
        let (mut input_ready, observation) = {
            let sessions = self.inner.sessions.write().await;
            let Some(entry) = sessions.get(id) else {
                return false;
            };
            (entry.input_ready.clone(), entry.initial_input_done.clone())
        };
        loop {
            // A missing entry is gone for good: the watcher that still
            // waits would otherwise wake every poll until shutdown.
            let entry_outcome = {
                self.inner.sessions.write().await.get(id).and_then(|entry| {
                    entry
                        .deferred_initial_input
                        .as_ref()
                        .map(|deferred| (deferred.outcome, deferred.delivering))
                })
            };
            let Some((outcome, delivering)) = entry_outcome else {
                return false;
            };
            if outcome.is_some() || delivering {
                return false;
            }
            if self.inspect_state(id).await.is_some_and(is_terminal) {
                self.discard_deferred_initial_input(id, DeferredInitialInputOutcome::SessionExited)
                    .await;
                return false;
            }
            if *input_ready.borrow_and_update() {
                break;
            }
            tokio::select! {
                () = shutdown.cancelled() => return false,
                // A delivered or discarded prompt ends the observation, and
                // whoever ended it recorded the outcome.
                () = observation.cancelled() => return false,
                changed = input_ready.changed() => {
                    // The detector ended with the session; the exit path
                    // records the outcome.
                    if changed.is_err() {
                        return false;
                    }
                }
            }
        }
        // The detector publishes `input_ready` before it records the
        // matching activity, and a waited write refuses a `blocked` one, so
        // the claim waits until the record shows the dialog is gone.
        let mut events = self.subscribe();
        while self.current_activity(id).await == Some(AgentActivity::Blocked) {
            tokio::select! {
                () = shutdown.cancelled() => return false,
                () = observation.cancelled() => return false,
                received = events.recv() => {
                    if matches!(received, Err(broadcast::error::RecvError::Closed)) {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Records how a claimed delivery ended: `delivered` when the write
    /// succeeded, otherwise the failure outcome, with the durable marker
    /// cleared. A stop or exit recorded on the claim wins either way.
    async fn finish_deferred_delivery(&self, id: &SessionId, delivered: Result<(), ProtocolError>) {
        match delivered {
            Ok(()) => {
                self.resolve_claimed_delivery(id, DeferredInitialInputOutcome::Delivered)
                    .await;
            }
            Err(error) => {
                let terminal = self.inspect_state(id).await.is_some_and(is_terminal);
                let written = if terminal {
                    DeferredInitialInputOutcome::SessionExited
                } else {
                    DeferredInitialInputOutcome::DeliveryFailed
                };
                warn!(session_id = %id.0, error = %error, "deferred initial prompt delivery failed; discarding");
                if let Err(error) = self.clear_deferred_initial_input_marker(id).await {
                    warn!(session_id = %id.0, error = %error, "failed to clear the deferred prompt marker");
                }
                self.resolve_claimed_delivery(id, written).await;
            }
        }
    }

    /// Resolves the outcome of a claimed delivery under the sessions lock:
    /// `written` is how the write ended, and a stop or exit recorded on the
    /// claim while it ran takes precedence. The claim is released and the
    /// text cleared, so the prompt never stays `pending`.
    async fn resolve_claimed_delivery(&self, id: &SessionId, written: DeferredInitialInputOutcome) {
        let mut sessions = self.inner.sessions.write().await;
        if let Some(entry) = sessions.get_mut(id) {
            if let Some(deferred) = entry.deferred_initial_input.as_mut() {
                if deferred.outcome.is_none() && deferred.delivering {
                    deferred.text.clear();
                    deferred.outcome = Some(deferred.ended_by.take().unwrap_or(written));
                    deferred.delivering = false;
                    entry.initial_input_done.cancel();
                }
            }
        }
    }

    /// Discards a deferred prompt the session will never receive, recording
    /// why. The durable marker is cleared so a restart never replays it.
    /// A terminal session must not resurrect on the next daemon restart:
    /// resume is for sessions whose live PTY a restart killed, not for ones
    /// the user stopped or that exited. The session is now terminal, so
    /// `persist_resume_binding` re-reads it as terminal and removes its
    /// binding (serialized against any racing resize/capture write).
    ///
    /// A user stop discards the deferred prompt as `session_stopped`, any
    /// other exit as `session_exited`. The delayed watcher that may still
    /// wait sees the recorded outcome and delivers nothing.
    async fn discard_ended_deferred_prompt(&self, id: &SessionId, stopped_by_user: bool) {
        let outcome = if stopped_by_user {
            DeferredInitialInputOutcome::SessionStopped
        } else {
            DeferredInitialInputOutcome::SessionExited
        };
        Box::pin(self.discard_deferred_initial_input(id, outcome)).await;
    }

    async fn discard_deferred_initial_input(
        &self,
        id: &SessionId,
        outcome: DeferredInitialInputOutcome,
    ) {
        let reason = match outcome {
            DeferredInitialInputOutcome::Delivered => "delivered",
            DeferredInitialInputOutcome::DaemonRestart => "daemon_restart",
            DeferredInitialInputOutcome::SessionStopped => "session_stopped",
            DeferredInitialInputOutcome::SessionExited => "session_exited",
            DeferredInitialInputOutcome::DeliveryFailed => "delivery_failed",
        };
        let has_pending_deferred = self
            .inner
            .sessions
            .write()
            .await
            .get(id)
            .is_some_and(|entry| {
                entry
                    .deferred_initial_input
                    .as_ref()
                    .is_some_and(|deferred| deferred.outcome.is_none())
            });
        // Every exit reports through here, so without a pending deferred
        // prompt there is nothing to log and no marker to clear.
        if !has_pending_deferred {
            return;
        }
        if let Some(entry) = self.inner.sessions.write().await.get(id) {
            entry.initial_input_done.cancel();
        }
        warn!(session_id = %id.0, reason, "discarding a deferred initial prompt");
        if let Err(error) = self.clear_deferred_initial_input_marker(id).await {
            warn!(session_id = %id.0, error = %error, "failed to clear the deferred prompt marker");
        }
        let mut sessions = self.inner.sessions.write().await;
        if let Some(entry) = sessions.get_mut(id) {
            if let Some(deferred) = entry.deferred_initial_input.as_mut() {
                if deferred.outcome.is_none() {
                    if deferred.delivering {
                        // The claimed delivery resolves the outcome when
                        // its write ends.
                        deferred.ended_by.get_or_insert(outcome);
                    } else {
                        deferred.text.clear();
                        deferred.outcome = Some(outcome);
                    }
                }
            }
        }
    }

    /// Clears the durable deferred marker of a kept create.
    ///
    /// Only the deferred marker is cleared: unlike `commit_initial_input`,
    /// a still-delivering normal `initial_input` marker survives, so an
    /// exit of an unrelated create never moves what reconciliation sees.
    async fn clear_deferred_initial_input_marker(
        &self,
        id: &SessionId,
    ) -> Result<(), ProtocolError> {
        if let Some(store) = self.store_for_write()? {
            let session_id = id.0.clone();
            self.inner
                .background
                .spawn_blocking("clear_initial_input", move || {
                    store.clear_initial_input(&session_id)
                })
                .await
                .map_err(|_join_error| {
                    runtime_error(
                        "session_store_failed",
                        format!("deferred prompt clear task panicked for {}", id.0),
                    )
                })?
                .map_err(|error| {
                    runtime_error(
                        "session_store_failed",
                        format!("failed to clear the deferred prompt of {}: {error}", id.0),
                    )
                })?;
        }
        if let Some(entry) = self.inner.sessions.write().await.get_mut(id) {
            entry.initial_input_owner = None;
        }
        Ok(())
    }

    /// The published state of a session, or `None` when it is gone.
    async fn inspect_state(&self, id: &SessionId) -> Option<SessionState> {
        self.inner
            .sessions
            .write()
            .await
            .get(id)
            .map(|entry| entry.info.state)
    }

    /// Clears the `initial_input` marker of a delivered create, durably
    /// first and then in memory.
    ///
    /// The store clears only the marker of the current record
    /// ([`Store::clear_initial_input`]), so a stop, removal, or exit that
    /// persisted meanwhile keeps its state. A writer that still builds the
    /// marker from memory before the flag drops cannot re-add it, since the
    /// store never re-introduces a cleared marker.
    async fn commit_initial_input(&self, id: &SessionId) -> Result<(), ProtocolError> {
        #[cfg(test)]
        self.hold_initial_input_commit(id).await;
        if let Some(store) = self.store_for_write()? {
            let session_id = id.0.clone();
            self.inner
                .background
                .spawn_blocking("clear_initial_input", move || {
                    store.clear_initial_input(&session_id)
                })
                .await
                .map_err(|_join_error| {
                    runtime_error(
                        "session_store_failed",
                        format!("initial input commit task panicked for {}", id.0),
                    )
                })?
                .map_err(|error| {
                    runtime_error(
                        "session_store_failed",
                        format!("failed to commit the initial input of {}: {error}", id.0),
                    )
                })?;
        }
        if let Some(entry) = self.inner.sessions.write().await.get_mut(id) {
            entry.initial_input_owner = None;
            // A delivered deferred prompt keeps its entry: the deferred
            // watcher records the `delivered` outcome right after this
            // commit, so `session list/inspect` keeps reporting it.
        }
        Ok(())
    }

    /// Parks a create between its delivered input and the marker commit
    /// when a test armed the hold.
    #[cfg(test)]
    async fn hold_initial_input_commit(&self, id: &SessionId) {
        let gate = self
            .inner
            .initial_input_commit_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_if(|gate| gate.session_id.as_deref().is_none_or(|held| held == id.0));
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }

    /// Arms a hold that parks the next committed session exit between the
    /// state commit and its announcement.
    #[cfg(test)]
    pub(crate) fn hold_next_exit_announcement(
        &self,
    ) -> crate::runtime::lifecycle::tests::StartGate {
        let gate = crate::runtime::lifecycle::tests::StartGate {
            session_id: None,
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        };
        *self
            .inner
            .exit_announce_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(gate.clone());
        gate
    }

    /// Parks a committed exit before its announcement when a test armed the hold.
    #[cfg(test)]
    async fn hold_exit_announcement(&self, id: &SessionId) {
        let gate = self
            .inner
            .exit_announce_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_if(|gate| gate.session_id.as_deref().is_none_or(|held| held == id.0));
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }

    /// Arms a hold that parks the next exit transition of session `id`
    /// between its in-memory derivation and its commit.
    #[cfg(test)]
    pub(crate) fn hold_next_exit_commit(
        &self,
        id: &SessionId,
    ) -> crate::runtime::lifecycle::tests::StartGate {
        let gate = crate::runtime::lifecycle::tests::StartGate {
            session_id: Some(id.0.clone()),
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        };
        *self
            .inner
            .exit_commit_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(gate.clone());
        gate
    }

    /// Parks a derived exit transition before its commit when a test armed
    /// the hold.
    #[cfg(test)]
    async fn hold_exit_commit(&self, id: &SessionId) {
        let gate = self
            .inner
            .exit_commit_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_if(|gate| gate.session_id.as_deref().is_none_or(|held| held == id.0));
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }

    /// Arms a hold that parks the next stop of session `id` between its
    /// in-memory intent and its durable intent commit.
    #[cfg(test)]
    pub(crate) fn hold_next_stop_intent(
        &self,
        id: &SessionId,
    ) -> crate::runtime::lifecycle::tests::StartGate {
        let gate = crate::runtime::lifecycle::tests::StartGate {
            session_id: Some(id.0.clone()),
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        };
        *self
            .inner
            .stop_intent_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(gate.clone());
        gate
    }

    /// Arms a hold that parks the next input of session `id` that the watcher
    /// `source` received (`procwatch_scan`, `exit_watch`, `worker_snapshot`,
    /// `detector_output`), after the input was counted as pending and before
    /// it is applied. `observed_watch_open` parks a procwatch scan after it
    /// opened its observed-agent exit watches and before it commits them.
    #[cfg(test)]
    pub(crate) fn hold_next_input(
        &self,
        id: &SessionId,
        source: &'static str,
    ) -> crate::runtime::lifecycle::tests::StartGate {
        let gate = crate::runtime::lifecycle::tests::StartGate {
            session_id: Some(id.0.clone()),
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        };
        *self
            .inner
            .input_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((source, gate.clone()));
        gate
    }

    /// Parks the input a watcher is about to apply when a test armed the hold
    /// for it.
    #[cfg(test)]
    async fn hold_input(&self, id: &SessionId, source: &'static str) {
        let gate = self
            .inner
            .input_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_if(|(held_source, gate)| {
                *held_source == source && gate.session_id.as_deref().is_none_or(|held| held == id.0)
            });
        if let Some((_, gate)) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }

    /// Parks a stop before its durable intent commit when a test armed the
    /// hold.
    #[cfg(test)]
    async fn hold_stop_intent(&self, id: &SessionId) {
        let gate = self
            .inner
            .stop_intent_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_if(|gate| gate.session_id.as_deref().is_none_or(|held| held == id.0));
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }

    /// Arms a hold that parks the next native-id report of session `id` at
    /// `at`.
    #[cfg(test)]
    pub(crate) fn hold_next_native_id(
        &self,
        id: &SessionId,
        at: NativeIdHold,
    ) -> crate::runtime::lifecycle::tests::StartGate {
        let gate = crate::runtime::lifecycle::tests::StartGate {
            session_id: Some(id.0.clone()),
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        };
        *self
            .inner
            .native_id_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((at, gate.clone()));
        gate
    }

    /// Parks a native-id report at `at` when a test armed the hold there.
    #[cfg(test)]
    async fn park_native_id(&self, id: &SessionId, at: NativeIdHold) {
        let held = self
            .inner
            .native_id_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_if(|(point, gate)| {
                *point == at && gate.session_id.as_deref().is_none_or(|held| held == id.0)
            });
        if let Some((_, gate)) = held {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }

    /// Parks a create once its readiness wait ended when a test armed the hold.
    #[cfg(test)]
    async fn hold_initial_input_outcome(&self) {
        let gate = self
            .inner
            .initial_input_outcome_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }

    /// Parks a create before its initial input when a test armed the hold.
    #[cfg(test)]
    async fn hold_initial_input(&self, id: &SessionId) {
        let gate = self
            .inner
            .initial_input_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_if(|gate| gate.session_id.as_deref().is_none_or(|held| held == id.0));
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }

    /// Records the intent of a `session.new`, binds its target, and registers
    /// its first runtime, compensating whatever it created when that fails.
    ///
    /// Runs detached from the caller, under the session's lifecycle lock, in
    /// this order (the phases of RFC section 14):
    ///
    /// 1. persist the create intent: a `create/preparing` record without a
    ///    worker generation ([`create_intent_record`]), so every worktree the
    ///    create binds is reachable from a record;
    /// 2. resolve the project and bind the worktree;
    /// 3. build the launch command;
    /// 4. register the runtime ([`Self::run_pty_registration`]), which
    ///    persists the generation before starting its job and owns every
    ///    later compensation: the worktree and the preparing record are
    ///    removed only once the generation is proven ended, and a generation
    ///    that may still run keeps both for reconciliation.
    ///
    /// A failure in phases 2 or 3 launched nothing, so the create is
    /// compensated at once ([`Self::compensate_abandoned_create`]): worktree
    /// and binding first, record last. A compensation that cannot finish
    /// keeps the record and lists the session `create_compensation_pending`
    /// while the supervision retry repeats it; the create still fails with
    /// its original error. A daemon that dies anywhere after phase 1 leaves
    /// the record for startup reconciliation.
    ///
    /// Returns the committed session and the initial input still to deliver.
    #[expect(
        clippy::too_many_arguments,
        reason = "the create transaction receives the resolved agent, its frozen revision, the validated program and the launch-only secrets as separate owned values"
    )]
    async fn create_transaction(
        &self,
        id: SessionId,
        params: SessionNewParams,
        resolved: ResolvedAgent,
        profile_revision: Option<host::ProfileRevision>,
        validated_program: Option<crate::agent::ValidatedLaunchProgram>,
        fallback_cwd: PathBuf,
        secret_env: LaunchEnv,
        spawned_by: Option<protocol::SpawnedBy>,
        create_request: Option<Box<CreateRequest>>,
        search_path: &crate::runtime::SearchPath,
    ) -> Result<
        (
            SessionInfo,
            Option<String>,
            Option<protocol::WorktreeSource>,
            Option<protocol::FetchedRef>,
        ),
        ProtocolError,
    > {
        #[cfg(test)]
        self.hold_resolved_create().await;
        // Verified and held before anything is persisted, so a package that
        // fails verification launches nothing and leaves no record.
        let _package_launch = self.guard_package_launch(&resolved.definition).await?;
        self.ensure_profile_still_resolves(&params, &resolved)?;
        if let Some(digest) = params.context_package_digest.as_ref() {
            self.verify_context_pin(digest).await?;
        }
        let guard = self.lock_lifecycle(&id).await;
        let intent = create_intent_record(
            &id,
            &params,
            &resolved,
            &fallback_cwd,
            spawned_by.as_ref(),
            create_request.as_deref(),
        )?;
        self.write_session_record(intent).await?;
        let mut hook_stderr_tails = Vec::new();
        let mut worktree_source = None;
        let mut fetched_ref = None;
        let prepared = match self
            .resolve_target(&id, &params, fallback_cwd, search_path)
            .await
        {
            Ok(mut target) => {
                hook_stderr_tails = std::mem::take(&mut target.hook_stderr_tails);
                worktree_source = target.worktree_source.take();
                fetched_ref = target.fetched_ref.take();
                #[cfg(test)]
                self.hold_bound_create(&id).await;
                if let Err(error) = self
                    .check_store_relocation(&resolved, &target.launch_cwd, search_path)
                    .await
                {
                    Err(error)
                } else {
                    let profile = resolved.profile.as_ref().map(|_| resolved.name.clone());
                    target.warnings.extend(
                        self.outdated_integration_warning(
                            RuntimeRef::from(resolved.base.clone()),
                            profile,
                            search_path,
                        )
                        .await,
                    );
                    // A forward-compatible untested release warns once at
                    // launch (#2917) and still launches.
                    if let Some(warning) = untested_version_warning(validated_program.as_ref()) {
                        target.warnings.push(warning);
                    }
                    let trusted_args = self
                        .trusted_checkout_args(
                            &resolved.definition,
                            &target.launch_cwd,
                            target.project_id.as_deref(),
                            search_path,
                        )
                        .await;
                    self.create_spec(
                        &id,
                        &params,
                        &resolved,
                        profile_revision,
                        validated_program,
                        secret_env,
                        target,
                        spawned_by,
                        create_request,
                        &trusted_args,
                        search_path,
                    )
                    .await
                }
            }
            Err(error) => Err(error),
        };
        let (spec, pending_initial_input) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                let mut error =
                    note_kept_backup(error, params.branch.as_deref(), worktree_source.as_ref());
                if !self.compensate_abandoned_create(&id).await {
                    error.msg = unfinished_compensation_message(&error.msg, &id);
                }
                return Err(error);
            }
        };
        let info = Box::pin(self.clone().run_pty_registration(spec, guard))
            .await
            .map_err(|err| {
                note_kept_backup(err, params.branch.as_deref(), worktree_source.as_ref())
            })?;
        Ok((
            with_hook_stderr_tails(info, hook_stderr_tails),
            pending_initial_input,
            worktree_source,
            fetched_ref,
        ))
    }

    /// [`Self::outdated_integration_warning`] for the agent `binding` relaunches
    /// under `relaunch`, as the warnings of the relaunched session.
    ///
    /// A revision is frozen exactly when the relaunch resolved a host profile,
    /// which then names the binding's agent; a profile may carry its runtime's
    /// own name, so the name alone cannot tell.
    async fn outdated_relaunch_warnings(
        &self,
        binding: &ResumeBinding,
        relaunch: &resume::RelaunchPlan,
        search_path: &crate::runtime::SearchPath,
    ) -> Vec<SessionWarning> {
        let profile = relaunch
            .profile
            .revision
            .is_some()
            .then(|| binding.agent.clone());
        self.outdated_integration_warning(binding.agent_base.clone(), profile, search_path)
            .await
            .into_iter()
            .collect()
    }

    /// The warning a launch of `agent` (under host profile `profile`) carries
    /// about its agent's hook integration: the outdated-asset warning of a v1
    /// handler, or the legacy-registration warning of a launch handler.
    ///
    /// The inspection reads a few small files off the async runtime and is best
    /// effort: a home that cannot be resolved or a panicked inspection yields no
    /// warning and never fails the launch.
    async fn outdated_integration_warning(
        &self,
        agent: RuntimeRef,
        profile: Option<String>,
        search_path: &crate::runtime::SearchPath,
    ) -> Option<SessionWarning> {
        let homes = match self.integration_homes(search_path) {
            Ok(homes) => homes,
            Err(error) => {
                debug!(
                    name: "session.hook_assets_outdated.homes_unresolved",
                    error_code = %error.code,
                    "skipped the outdated hook asset check: config homes unresolved"
                );
                return None;
            }
        };
        match tokio::task::spawn_blocking(move || {
            crate::integration::session_hook_warning(&homes, &agent, profile)
        })
        .await
        {
            Ok(warning) => warning,
            Err(_join_error) => {
                warn!(
                    name: "session.hook_assets_outdated.check_panicked",
                    "the outdated hook asset check panicked; the launch carries no warning"
                );
                None
            }
        }
    }

    /// Parks a create at its bound target when a test armed the hold.
    #[cfg(test)]
    async fn hold_bound_create(&self, id: &SessionId) {
        let gate = {
            let mut slot = self
                .inner
                .bound_create_hold
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let held = slot
                .as_ref()
                .is_some_and(|gate| gate.session_id.as_deref().is_none_or(|held| held == id.0));
            if held {
                slot.take()
            } else {
                None
            }
        };
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }

    /// Parks an adopted detector refresh between resolving the runtime sources
    /// and applying them, when a test armed the hold.
    #[cfg(test)]
    async fn hold_refresh(&self) {
        let gate = self
            .inner
            .refresh_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }

    /// How long a forwarded report or release, and the admission that precedes
    /// it, wait for the worker.
    fn forward_bound(&self) -> Duration {
        #[cfg(test)]
        if let Some(bound) = *self
            .inner
            .forward_bound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return bound;
        }
        self.inner.config.worker_connect_deadline
    }

    /// Parks an active-agent report resolution between resolving its agent and
    /// committing it, for as long as a test keeps the hold armed.
    #[cfg(test)]
    async fn hold_report(&self) {
        let gate = self
            .inner
            .report_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(gate) = gate {
            gate.entered.notify_one();
            // Registered before the hold is re-read, so a release that follows
            // a disarm either wakes this wait or finds the hold already gone.
            let released = gate.release.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            if self
                .inner
                .report_hold
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none()
            {
                return;
            }
            released.await;
        }
    }

    /// Parks a report whose forward left an unacknowledged operation before the
    /// operation is attached to its session, when a test armed the hold.
    #[cfg(test)]
    async fn hold_unacknowledged_attach(&self) {
        let gate = self
            .inner
            .attach_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }

    /// Parks a worker metadata projection of a reported agent between
    /// resolving its detector configuration and committing it, when a test
    /// armed the hold.
    #[cfg(test)]
    pub(super) async fn hold_metadata_apply(&self) {
        let gate = self
            .inner
            .metadata_apply_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }

    /// The identity of the running boot, if the host names it.
    ///
    /// Tests arm [`SessionRegistryInner::boot_identity_blocked`] to stand
    /// for a host that transiently cannot name its boot.
    fn current_boot_id(&self) -> Option<String> {
        if self.boot_identity_blocked() {
            return None;
        }
        host_boot_id()
    }

    #[cfg(test)]
    fn boot_identity_blocked(&self) -> bool {
        self.inner
            .boot_identity_blocked
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(not(test))]
    fn boot_identity_blocked(&self) -> bool {
        let _ = self;
        false
    }

    /// Parks a worker metadata projection after it took its memory snapshot
    /// and before it loads the durable record, when a test armed the hold.
    #[cfg(test)]
    pub(super) async fn hold_snapshot_window(&self) {
        let gate = self
            .inner
            .snapshot_window_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }

    /// Parks a worker metadata projection after its first store write and
    /// before it compares memory again, when a test armed the hold.
    #[cfg(test)]
    pub(super) async fn hold_first_store_write(&self) {
        let gate = self
            .inner
            .first_store_write_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }

    /// Arms a hold that parks the next launch between its running worker and
    /// the installation of its session entry.
    #[cfg(test)]
    pub(crate) fn hold_next_launch_commit(&self) -> crate::runtime::lifecycle::tests::StartGate {
        let gate = crate::runtime::lifecycle::tests::StartGate {
            session_id: None,
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        };
        *self
            .inner
            .launch_commit_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(gate.clone());
        gate
    }

    /// The worker the launch of `id` recorded.
    #[cfg(test)]
    pub(crate) fn launch_worker_for_test(&self, id: &SessionId) -> Option<ProcessIdentity> {
        self.inner
            .launching
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .and_then(|reservation| reservation.worker_root)
    }

    /// The sessions whose launch is in flight.
    #[cfg(test)]
    pub(crate) fn launching_for_test(&self) -> Vec<SessionId> {
        self.inner
            .launching
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    /// Parks a launch before its entry is installed when a test armed the
    /// hold.
    #[cfg(test)]
    pub(super) async fn hold_launch_commit(&self) {
        let gate = self
            .inner
            .launch_commit_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }

    /// Parks [`Self::write_entry_record`] between building the record and
    /// writing it, when a test armed the hold.
    #[cfg(test)]
    async fn hold_entry_record_write(&self) {
        let gate = self
            .inner
            .entry_record_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }

    /// Parks a resume after its recovery definition resolved, before
    /// the relaunch is planned, when a test armed the hold.
    #[cfg(test)]
    async fn hold_definition(&self) {
        let gate = self
            .inner
            .definition_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }

    /// Parks a resume after its profile resolved when a test armed the
    /// hold.
    #[cfg(test)]
    async fn hold_recovery(&self, id: &SessionId) {
        let gate = {
            let mut slot = self
                .inner
                .recovery_hold
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let held = slot
                .as_ref()
                .is_some_and(|gate| gate.session_id.as_deref().is_none_or(|held| held == id.0));
            if held {
                slot.take()
            } else {
                None
            }
        };
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }

    /// Refuses a first launch whose agent would keep its conversations where
    /// the existence check of its recovery cannot find them.
    ///
    /// Runs the relocation part of the check recovery will run (the assigned
    /// reference's, else the hook runtime's) against the launch environment,
    /// program arguments and working directory, off the async runtime because
    /// it reads settings files. A runtime without native recovery launches
    /// unchecked.
    ///
    /// # Errors
    ///
    /// Returns `agent_native_store_relocated` with the store variable to set.
    async fn check_store_relocation(
        &self,
        resolved: &ResolvedAgent,
        cwd: &std::path::Path,
        search_path: &crate::runtime::SearchPath,
    ) -> Result<(), ProtocolError> {
        let Some(native) = resolved.native_launch() else {
            return Ok(());
        };
        let existence = match native.assigned() {
            Some(assigned) => assigned.existence().clone(),
            None => match resolved.definition.hook_existence() {
                Some(existence) => existence.clone(),
                None => return Ok(()),
            },
        };
        let base_environment = self.launch_base_environment(search_path)?;
        let profile_env = resolved
            .profile
            .as_ref()
            .map(|profile| profile.env.clone())
            .unwrap_or_default();
        let args = resolved.snapshot_args();
        let cwd = cwd.to_path_buf();
        let checked = existence.clone();
        let verdict = tokio::task::spawn_blocking(move || {
            let lookup = |name: &str| {
                crate::runtime::environment::effective_variable(
                    &base_environment,
                    profile_env.as_slice(),
                    name,
                )
            };
            checked.check_relocation(&crate::agent::LaunchView {
                env: &lookup,
                args: &args,
                cwd: &cwd,
            })
        })
        .await
        .map_err(|_join_error| {
            ProtocolError::new(
                ErrorClass::Daemon,
                "native_store_check_task_panicked",
                "the native session store check of the launch panicked; nothing was launched",
                None,
            )
        })?;
        verdict.map_err(|failure| {
            warn!(
                name: "session.create.store_relocated",
                failure = %failure,
                "the agent would keep its sessions outside its declared store; launch refused"
            );
            existence.refusal(failure, crate::agent::RefusalPhase::Launch)
        })
    }

    /// Builds the first-launch registration of a `session.new` in `target`,
    /// with the initial input its launch command does not carry.
    #[expect(
        clippy::too_many_lines,
        reason = "the create registration freezes the snapshot, composes the launch and builds the spec in one ordered pass"
    )]
    #[expect(
        clippy::too_many_arguments,
        reason = "the registration takes the resolved agent, its frozen revision, the validated program and the launch-only secrets as separate values"
    )]
    async fn create_spec(
        &self,
        id: &SessionId,
        params: &SessionNewParams,
        resolved: &ResolvedAgent,
        profile_revision: Option<host::ProfileRevision>,
        validated_program: Option<crate::agent::ValidatedLaunchProgram>,
        secret_env: LaunchEnv,
        target: TargetResolution,
        spawned_by: Option<protocol::SpawnedBy>,
        create_request: Option<Box<CreateRequest>>,
        trusted_args: &[String],
        search_path: &crate::runtime::SearchPath,
    ) -> Result<(PtySessionSpec, Option<String>), ProtocolError> {
        let reference_launch = target.reference_launch();
        let TargetResolution {
            launch_cwd,
            repo,
            branch,
            worktree_path,
            project_id,
            is_linked_worktree,
            warnings,
            ..
        } = target;
        let base = RuntimeRef::from(resolved.base.clone());
        let native = resolved.native_launch();
        let input_rules = resolved
            .profile
            .as_ref()
            .and_then(|profile| profile.input_rules)
            .unwrap_or_else(|| {
                input_rules_for_definition(&resolved.definition, &self.inner.config)
            });
        // Freeze the structural relaunch snapshot (C.4) from the resolved agent:
        // the launch program/args plus the native-session launch spec (a profile's
        // override, else the base kind's).
        // An assigned runtime gets its reference generated here, before launch,
        // so the durable record written ahead of the spawn already holds it.
        let assigned = match native.as_ref().and_then(NativeSessionLaunch::assigned) {
            Some(assigned) => {
                let reference = crate::agent::generate_assigned_reference(
                    resolved.definition.assigned_prefix(),
                )?;
                let argv = assigned.launch_argv(&reference);
                Some((reference, argv))
            }
            None => None,
        };
        let snapshot = ResumeSnapshot {
            program: resolved.program().to_owned(),
            args: resolved.snapshot_args(),
            native,
            launch_binding: resolved.definition.launch_pin(),
            reference_provenance: if assigned.is_some() {
                NativeReferenceProvenance::Assigned
            } else {
                NativeReferenceProvenance::Reported
            },
            profile_revision,
            agent_options: resolved.agent_options(),
            launch_checkout: Some(Box::new(LaunchCheckout {
                cwd: launch_cwd.clone(),
                project_id: project_id.clone(),
            })),
            context_pin: params.context_package_digest.clone(),
        };
        // The detection-manifest override is consumed only by the detector, on
        // both the launch and resume paths; never persisted (re-resolved by name).
        let manifest_override = resolved
            .profile
            .as_ref()
            .and_then(|profile| profile.manifest.clone());
        let name = validate_session_name(params.name.as_deref())?;
        let inputs = self.launch_inputs(
            &resolved.definition,
            resolved
                .profile
                .as_ref()
                .map_or(&[][..], |profile| profile.env.as_slice()),
            base.clone(),
            id,
            LaunchSubject {
                kind: LaunchKind::Create,
                frozen_args: &snapshot.args,
                name: name.as_deref(),
                trusted_args,
                search_path,
            },
        )?;
        // A slot never replaces a variable an earlier layer (descriptor,
        // `TMPDIR`, profile, contributor, handshake) already set.
        if let Some((slot, _)) = secret_env
            .iter()
            .find(|(slot, _)| inputs.env.iter().any(|(set, _)| set == slot))
        {
            return Err(secret_slot_collision(&resolved.name, slot));
        }
        let mut env_extra = inputs.env;
        env_extra.append(secret_env);
        if params.skip_repo_hooks {
            let base = self.launch_base_environment(search_path)?;
            launch_input::pin_git_hooks_off(&base, &mut env_extra, &launch_cwd, search_path)
                .await?;
        }
        let opts = LaunchOpts {
            cwd: launch_cwd.clone(),
            cols: params.cols,
            rows: params.rows,
            env_extra,
            validated_program,
            search_path: search_path.to_os_string(),
            worker_file: inputs.worker_file,
        };
        let plan = build_launch_command(
            resolved,
            self.inner.profiles.runtimes(),
            &opts,
            &inputs.root_args,
            assigned
                .as_ref()
                .map_or(&[][..], |(_, argv)| argv.as_slice()),
            params.input.clone(),
        )?;
        let spec = PtySessionSpec {
            id: id.clone(),
            registration: target::PtyRegistration::Create,
            name,
            agent: resolved.name.clone(),
            agent_base: base,
            input_rules,
            snapshot,
            manifest_override,
            cwd: launch_cwd,
            cols: params.cols,
            rows: params.rows,
            command: plan.command,
            native_session_id: assigned
                .as_ref()
                .map(|(reference, _)| reference.value().to_owned()),
            native_session_path: None,
            project_id,
            is_linked_worktree,
            repo,
            branch,
            worktree_path,
            metadata: params.metadata.clone(),
            spawned_by,
            skip_repo_hooks: params.skip_repo_hooks,
            create_request,
            warnings,
            reference_launch,
            // A create carries the `--input` prompt when one was requested and
            // never a crash-recovery note: only a resume of a lost runtime
            // recovers a crash.
            follow_up: if plan.pending_initial_input.is_some() {
                target::FollowUpInput::Initial
            } else {
                target::FollowUpInput::None
            },
            prompt_in_argv: plan.prompt_in_argv,
            package_authority: None,
            search_path: search_path.clone(),
        };
        Ok((spec, plan.pending_initial_input))
    }

    /// Wait for a freshly spawned agent to expose its input reader before a
    /// `session.new --input` prompt is injected, capped at
    /// [`SessionRegistryConfig::initial_input_startup_grace`], or, for a
    /// client that opted into the extended wait, at the longer startup grace
    /// the session's runtime declares ([`RuntimeDefinition::startup_grace`]).
    ///
    /// For a [`InputReadiness::BracketedPaste`] session an unobserved
    /// readiness is not an error: the prompt is written once the wait ends,
    /// because a silent agent may still read it. For a strict readiness
    /// ([`InputReadiness::ScreenIdle`] or [`InputReadiness::ManifestIdle`])
    /// the wait gets the full configured grace, since its readiness has no
    /// silent-reader fallback, and only observed readiness releases the
    /// prompt.
    ///
    /// # Errors
    ///
    /// Returns `session_input_not_ready` for a strict-readiness session whose
    /// wait ended by the deadline or by daemon shutdown rather than by
    /// readiness.
    async fn await_initial_input_readiness(
        &self,
        session_id: &SessionId,
        extended_input_ready_wait: bool,
    ) -> InitialInputReadiness {
        let (input_ready, readiness, runtime_grace, initial_input_done) = {
            let sessions = self.inner.sessions.write().await;
            let Some(entry) = sessions.get(session_id) else {
                return InitialInputReadiness::Ready;
            };
            (
                entry.input_ready.clone(),
                entry.default_detector_config.input_readiness,
                entry
                    .pinned
                    .as_ref()
                    .and_then(|definition| definition.startup_grace()),
                entry.initial_input_done.clone(),
            )
        };
        let finish_observation = initial_input_done.clone().drop_guard();
        // A test hold parks the first create before the deadline below
        // starts, so the readiness verdict the test waits for lands while
        // no deadline runs. Production and unarmed tests never see the
        // hold (`None`). Only the first create parks; later creates skip
        // the hold.
        #[cfg(feature = "test-util")]
        if let Some(hold) = self.inner.config.readiness_deadline_hold.clone() {
            if hold.take() {
                hold.gate.notified().await;
            }
        }
        let strict = matches!(
            readiness,
            InputReadiness::ScreenIdle | InputReadiness::ManifestIdle
        );
        let configured = self.inner.config.initial_input_startup_grace;
        // Only a client that opted into the extended wait has a response budget
        // for a runtime's longer declared grace.
        let grace = if extended_input_ready_wait {
            runtime_grace.map_or(configured, |runtime| runtime.max(configured))
        } else if strict {
            configured
        } else {
            configured.min(pohunek_service_config::COMPAT_INITIAL_INPUT_STARTUP_GRACE)
        };
        if grace.is_zero() && !strict {
            return InitialInputReadiness::Ready;
        }
        let outcome = self.wait_for_input_readiness(input_ready, grace).await;
        // Only a strict readiness keeps a blocked create: a non-strict
        // timeout is the compat grace, after which the prompt is written.
        // The activity is read once: the blocked decision and the not-ready
        // label below must agree, so a blocked agent never gets the grace hint.
        let timed_out_activity = if strict && outcome == InitialInputWait::TimedOut {
            self.current_activity(session_id).await
        } else {
            None
        };
        let blocked = timed_out_activity == Some(AgentActivity::Blocked);
        // A kept create leaves the initial observation open: the detector
        // keeps publishing `input_ready` for the session, and the deferred
        // watcher ends the observation when the prompt is delivered or
        // discarded. The blocked-ness travels as the typed outcome below,
        // never as a message string match.
        if blocked {
            finish_observation.disarm();
        } else {
            initial_input_done.cancel();
        }
        #[cfg(test)]
        self.hold_initial_input_outcome().await;
        if blocked {
            return InitialInputReadiness::Blocked;
        }
        match (strict, outcome) {
            (_, InitialInputWait::Ready) | (false, _) => InitialInputReadiness::Ready,
            (true, InitialInputWait::TimedOut) => {
                let label = timed_out_activity.map_or_else(
                    || "none".to_owned(),
                    |activity| format!("{activity:?}").to_lowercase(),
                );
                InitialInputReadiness::NotReady(runtime_error(
                    "session_input_not_ready",
                    format!(
                        "agent did not show an editable prompt within {} ms (last activity: {label}); nothing was sent, raise input.initial_startup_grace_ms if the agent starts slowly",
                        grace.as_millis()
                    ),
                ))
            }
            (true, InitialInputWait::ShutDown) => InitialInputReadiness::ShutDown(runtime_error(
                "session_input_not_ready",
                "the daemon shut down before the agent showed an editable prompt; nothing was sent",
            )),
        }
    }

    /// Waits until `input_ready` turns true, the daemon shuts down, or `grace`
    /// elapses, whichever comes first. The returned outcome is the one that
    /// ended the wait; the watch is not read again afterwards, so an update
    /// that lands after the wait ended cannot change it.
    async fn wait_for_input_readiness(
        &self,
        mut input_ready: watch::Receiver<bool>,
        grace: Duration,
    ) -> InitialInputWait {
        let shutdown = self.inner.daemon_shutdown.clone();
        let wait = async {
            let mut detector_open = true;
            loop {
                if *input_ready.borrow_and_update() {
                    return InitialInputWait::Ready;
                }
                tokio::select! {
                    () = shutdown.cancelled() => return InitialInputWait::ShutDown,
                    changed = input_ready.changed(), if detector_open => {
                        // A stopped detector has no readiness evidence; the
                        // outer deadline still bounds the fallback.
                        detector_open = changed.is_ok();
                    }
                }
            }
        };
        tokio::time::timeout(grace, wait)
            .await
            .unwrap_or(InitialInputWait::TimedOut)
    }

    /// Roll back a session whose initial `--input` could not be delivered or
    /// committed by removing it ([`Self::remove`]): stop the runtime, retire
    /// its job, and free its worktree, so its branch is free for a retry. A
    /// worker that does not answer the implied stop is ended through its
    /// supervisor, as [`Self::stop`] does, because the refused client holds no
    /// session to retry the removal on.
    ///
    /// The removal persists its intent before it acts, and until then the
    /// record keeps the `initial_input` marker, so reconciliation finishes a
    /// rollback this cannot. Best-effort: a failure is logged, never
    /// propagated, so the caller still returns the original input error.
    async fn rollback_failed_initial_input(&self, id: &SessionId) {
        if let Err(err) = self
            .remove_with_unanswered(id, UnconfirmedCleanup::Refuse, UnansweredStop::Escalate)
            .await
        {
            warn!(
                session_id = %id.0,
                error = %err,
                "failed to remove a session whose initial input was not delivered; reconciliation finishes the rollback"
            );
        }
    }

    /// Record an agent's native session id for resume recovery.
    ///
    /// Called from the `session.report_native_id` handler when a `SessionStart`
    /// hook fires. Validates the native id, updates the in-memory session info
    /// (so `inspect`/`list` show it), and persists native recovery metadata.
    /// Reports for an unknown or already-terminal session are ignored, not
    /// errors (the hook fires-and-forgets).
    ///
    /// The caller is attested first, against `peer`, the kernel peer of the
    /// connection that sent the report; `None` for a connection that has none.
    /// A caller that is not the session's PTY root is refused with an error
    /// rather than an ignored report, and so is any report for a session whose
    /// hook schema takes its launch identity only from the worker.
    ///
    /// # Errors
    ///
    /// Returns [`native_report_unattested`](native_attestation::UNATTESTED_CODE)
    /// when the caller fails the attestation.
    #[expect(
        clippy::too_many_lines,
        reason = "ordered identity validation is kept linear so every rejection precedes persistence"
    )]
    pub async fn report_native_id(
        &self,
        params: SessionReportNativeIdParams,
        peer: Option<&ControlPeer>,
    ) -> Result<SessionReportNativeIdResult, ProtocolError> {
        let not_recorded = Ok(SessionReportNativeIdResult { recorded: false });
        let session_id = params.session_id().clone();
        if let Err(refusal) = attest_report_caller(peer, &params) {
            return Err(unattested(&session_id, refusal));
        }
        if !identity_claim_expiry_is_valid(params.expires_at()) {
            debug!(session_id = %session_id.0, "expired or overlong native-id report; ignoring");
            return not_recorded;
        }
        let (expected_agent, expected_base, ref_kind) = {
            let sessions = self.inner.sessions.write().await;
            let Some(entry) = sessions.get(&session_id) else {
                debug!(session_id = %session_id.0, "native-id report for an unknown session; ignoring");
                return not_recorded;
            };
            if is_terminal(entry.info.state) {
                debug!(session_id = %session_id.0, "native-id report for a terminal session; ignoring");
                return not_recorded;
            }
            let Some(ref_kind) = entry.snapshot.native_ref_kind() else {
                debug!(session_id = %session_id.0, "native-id report for a session without recovery support; ignoring");
                return not_recorded;
            };
            (
                entry.info.agent.clone(),
                agent_kind_label(&entry.info.agent_base).to_owned(),
                ref_kind,
            )
        };
        if params.agent() != expected_agent && params.agent() != expected_base {
            debug!(session_id = %session_id.0, "native-id report provider mismatch; ignoring");
            return not_recorded;
        }
        let schema = match self
            .session_hook_admission(
                &session_id,
                pohunek_worker_protocol::HookAction::IdentityReport,
                &expected_base,
                "native-id report",
                params.retryable_admission(),
            )
            .await
        {
            Some(Ok(schema)) => schema,
            Some(Err(refusal @ HookAdmissionError::SchemaUnavailable { .. }))
                if params.retryable_admission() =>
            {
                return Err(refusal.retryable_error());
            }
            Some(Err(_)) | None => return not_recorded,
        };
        if schema.launch_process == LaunchProcess::FrozenRootEntrypoint {
            return Err(unattested(
                &session_id,
                NativeReportRefusal::FrozenRootSchema,
            ));
        }
        // Read after the admission, which may have waited for the worker to
        // reconnect and so replace the session's worker handle.
        let worker = {
            let sessions = self.inner.sessions.write().await;
            match sessions.get(&session_id).map(|entry| &entry.runtime) {
                Some(RuntimeHandle::Worker(worker)) => worker.clone(),
                Some(RuntimeHandle::Unavailable(_)) => {
                    debug!(session_id = %session_id.0, "native-id report for an unavailable runtime; ignoring");
                    return not_recorded;
                }
                None => return not_recorded,
            }
        };
        let worker_snapshot = match worker.inspect().await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                debug!(session_id = %session_id.0, error = %error, "native-id runtime validation failed");
                return not_recorded;
            }
        };
        let runtime_matches = worker_snapshot.session_id.as_str() == session_id.0
            && worker_snapshot
                .worker_instance_id
                .as_ref()
                .is_some_and(|runtime| runtime.as_str() == params.worker_instance_id());
        let process_matches = worker_snapshot
            .child_process
            .as_ref()
            .is_some_and(|process| {
                process.pid == params.pid()
                    && process.start_identity == params.pid_start_identity().get()
            });
        if !runtime_matches || !process_matches {
            debug!(session_id = %session_id.0, "native-id runtime or process identity mismatch; ignoring");
            return not_recorded;
        }

        // The worker claim this daemon has observed is ordered before the public
        // report accepted below, whether or not the claim was imported yet.
        let observed_worker_sequence = worker_snapshot
            .native_reference
            .as_ref()
            .map(|reference| reference.sequence);
        let validated = match ref_kind {
            SessionRefKind::Id => SessionRef::id(params.native_session_id()),
            SessionRefKind::Path => params
                .transcript_path()
                .ok_or_else(|| {
                    runtime_error(
                        "native_reference_missing",
                        "path recovery report omitted its path",
                    )
                })
                .and_then(SessionRef::path),
        };
        let session_ref = match validated {
            Ok(session_ref) => session_ref,
            Err(error) => {
                debug!(session_id = %session_id.0, error = %error, "invalid native-id reference; ignoring");
                return not_recorded;
            }
        };

        #[cfg(test)]
        Box::pin(self.park_native_id(&session_id, NativeIdHold::Validated)).await;
        let mut committed = false;
        for _ in 0..MAX_RUNTIME_TRANSITION_COMMIT_ATTEMPTS {
            let durable_base = match self.load_durable_session_record(&session_id).await {
                Ok(record) => record,
                Err(error) => {
                    debug!(session_id = %session_id.0, error = %error, "failed to read the record of a native-id report; ignoring report");
                    return not_recorded;
                }
            };
            // The entry is checked, updated, and persisted under one sessions
            // lock, so a terminal transition that committed after the report
            // was validated refuses it, and one that commits later starts
            // from the updated entry. An update whose write fails is undone
            // before the lock is released, so it is never observed.
            let mut sessions = self.inner.sessions.write().await;
            // The caller is attested again under the lock, right before the
            // entry changes, so a socket handed over since the first check is refused.
            if let Err(refusal) = attest_report_caller(peer, &params) {
                return Err(unattested(&session_id, refusal));
            }
            // The admission may have waited for the worker to reconnect, so
            // the report's validity is checked again before it changes the entry.
            if !identity_claim_expiry_is_valid(params.expires_at()) {
                debug!(session_id = %session_id.0, "native-id report expired before it was recorded; ignoring");
                return not_recorded;
            }
            let Some(entry) = sessions.get_mut(&session_id) else {
                return not_recorded;
            };
            let current_runtime_matches = entry
                .info
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.worker_instance_id.as_deref())
                == Some(params.worker_instance_id());
            if is_terminal(entry.info.state) || !current_runtime_matches {
                return not_recorded;
            }
            let incoming_sequence = params.sequence().get();
            if !native_report_is_current(
                entry.last_native_report.as_ref(),
                params.worker_instance_id(),
                incoming_sequence,
                ReportTransport::Public,
            ) {
                debug!(session_id = %session_id.0, "stale native-id report; ignoring");
                return not_recorded;
            }
            let previous_ordering = entry.last_native_report.clone();
            let previous_native_id = entry.info.native_session_id.clone();
            let previous_native_path = entry.info.native_session_path.clone();
            let previous_provenance = entry.snapshot.reference_provenance;
            let previous_updated_at = entry.info.updated_at.clone();
            entry.snapshot.reference_provenance = NativeReferenceProvenance::Reported;
            entry.last_native_report = Some(NativeIdentityReport::accepting_public(
                entry.last_native_report.as_ref(),
                params.worker_instance_id(),
                params.pid(),
                params.pid_start_identity().get(),
                incoming_sequence,
                observed_worker_sequence,
            ));
            // Store into the field chosen by kind, clearing the other so a session
            // resumes by exactly one mechanism (the persist literal copies both).
            match ref_kind {
                SessionRefKind::Id => {
                    entry.info.native_session_id = Some(session_ref.value().to_owned());
                    entry.info.native_session_path = None;
                }
                SessionRefKind::Path => {
                    entry.info.native_session_path = Some(session_ref.value().to_owned());
                    entry.info.native_session_id = None;
                }
            }
            entry.info.updated_at = timestamp_now();
            #[cfg(test)]
            Box::pin(self.park_native_id(&session_id, NativeIdHold::Write)).await;
            let record = Self::session_record(&session_id, entry, entry.desired_state, None);
            let durable_base = durable_base.unwrap_or_else(|| record.clone());
            let Err(error) =
                Box::pin(self.write_session_record_if_current(durable_base, record)).await
            else {
                committed = true;
                break;
            };
            entry.last_native_report = previous_ordering;
            entry.info.native_session_id = previous_native_id;
            entry.info.native_session_path = previous_native_path;
            entry.snapshot.reference_provenance = previous_provenance;
            entry.info.updated_at = previous_updated_at;
            drop(sessions);
            if error.code != "session_record_commit_stale" {
                debug!(session_id = %session_id.0, error = %error, "failed to persist native-id ordering; ignoring report");
                return not_recorded;
            }
            tokio::task::yield_now().await;
        }
        if !committed {
            debug!(session_id = %session_id.0, "session kept changing while persisting a native-id report; ignoring report");
            return not_recorded;
        }
        #[cfg(test)]
        Box::pin(self.park_native_id(&session_id, NativeIdHold::Announce)).await;
        // Persist from the now-current in-memory state (a resize that landed
        // first is reflected, not clobbered).
        self.persist_resume_binding(&session_id).await;
        // Announced under the sessions lock, so the update never follows the
        // event of a transition that ended the session after this commit.
        let sessions = self.inner.sessions.write().await;
        if let Some(entry) = sessions
            .get(&session_id)
            .filter(|entry| !is_terminal(entry.info.state))
        {
            let info = entry.published_info();
            self.emit(event::SESSION_UPDATED, &info);
        }
        drop(sessions);
        Ok(SessionReportNativeIdResult { recorded: true })
    }

    /// [`SessionRegistry::report_native_id`] for a caller that is the session's
    /// PTY root: the peer is built from the pid and start identity the report
    /// names, so the production rules run unchanged.
    #[cfg(test)]
    pub(crate) async fn report_as_root(
        &self,
        params: SessionReportNativeIdParams,
    ) -> SessionReportNativeIdResult {
        let root = ControlPeer::for_test(ProcessIdentity {
            pid: params.pid(),
            start_identity: crate::procwatch::StartIdentity::new(params.pid_start_identity().get()),
        });
        self.report_native_id(params, Some(&root))
            .await
            .expect("a report from the session's PTY root is attested")
    }

    /// Checks the process-start identity a hook claims for `pid` against the one
    /// the host reports now, and returns the claimed identity when they agree.
    ///
    /// A hook that sends no identity is not checked and yields `None`.
    ///
    /// # Errors
    ///
    /// Returns a [`StartIdentityRefusal`] when the claim names an identity
    /// without a pid, when the process is gone or unreadable, or when the
    /// process now behind the pid started differently.
    fn attest_start_identity(
        &self,
        id: &SessionId,
        pid: Option<Pid>,
        claimed: Option<protocol::ProcessStartIdentity>,
        report: &str,
    ) -> Result<Option<u64>, StartIdentityRefusal> {
        let Some(claimed) = claimed else {
            return Ok(None);
        };
        let refuse = |refusal: StartIdentityRefusal| {
            debug!(
                session_id = %id.0,
                reason = ?refusal,
                "{report} carries a process start identity the host does not confirm; ignoring"
            );
            Err(refusal)
        };
        let Some(pid) = pid else {
            return refuse(StartIdentityRefusal::MissingPid);
        };
        match self.inner.inspector.identity(pid) {
            Ok(Some(current)) if current.start_identity.get() == claimed.get() => {
                Ok(Some(claimed.get()))
            }
            Ok(Some(_)) => refuse(StartIdentityRefusal::Mismatch),
            Ok(None) => refuse(StartIdentityRefusal::ProcessGone),
            Err(_) => refuse(StartIdentityRefusal::Unreadable),
        }
    }

    /// Resolves the agent a callback of session `id` names. A name that is the
    /// session's own runtime, bare or through a profile based on it, resolves
    /// against the definition the session was launched from, not the
    /// registry's current selection; every other name resolves normally.
    ///
    /// The definition comes from [`SessionEntry::pinned`], derived at launch,
    /// at adoption and again after each package change, so callbacks and
    /// process recognition of one session follow the registry's current
    /// serving source. The resolution carries that definition, so a commit can
    /// refuse a resolution a package change made stale.
    ///
    /// # Errors
    ///
    /// Returns [`CallbackRefusal::UnservedPin`] for a name of the session's
    /// own runtime while the session holds no definition of its launch pin:
    /// whatever serves that runtime id now never stands in for the pinned
    /// source. Returns [`CallbackRefusal::Unresolved`] for a name that
    /// resolves to no agent.
    async fn resolve_session_agent(
        &self,
        id: &SessionId,
        agent: &str,
    ) -> Result<SessionAgentResolution, CallbackRefusal> {
        let registry = self.inner.profiles.runtimes().registry();
        let (pinned, agent_base) = {
            let sessions = self.inner.sessions.write().await;
            let Some(entry) = sessions.get(id) else {
                return self
                    .inner
                    .profiles
                    .resolve_agent(agent)
                    .map(|agent| SessionAgentResolution {
                        agent,
                        pinned: None,
                        registry,
                    })
                    .map_err(CallbackRefusal::Unresolved);
            };
            (entry.pinned.clone(), entry.info.agent_base.clone())
        };
        if let Some(pinned) = pinned {
            return self
                .inner
                .profiles
                .resolve_agent_pinned(agent, &pinned)
                .map(|agent| SessionAgentResolution {
                    agent,
                    pinned: Some(pinned),
                    registry,
                })
                .map_err(CallbackRefusal::Unresolved);
        }
        let resolved = self
            .inner
            .profiles
            .resolve_agent(agent)
            .map_err(CallbackRefusal::Unresolved)?;
        if RuntimeRef::from(resolved.base.clone()) == agent_base {
            return Err(CallbackRefusal::UnservedPin(agent_base));
        }
        Ok(SessionAgentResolution {
            agent: resolved,
            pinned: None,
            registry,
        })
    }

    /// Logs why a callback `report` of session `id` naming `agent` is ignored.
    ///
    /// A callback refused because the session's runtime source is not served
    /// is logged at INFO: it is an operator-visible consequence of a package
    /// takeover, not a malformed report.
    fn log_callback_refusal(id: &SessionId, agent: &str, report: &str, refusal: &CallbackRefusal) {
        match refusal {
            CallbackRefusal::Unresolved(error) => debug!(
                session_id = %id.0,
                agent = %agent,
                error = %error,
                "{report} for an unknown agent; ignoring"
            ),
            CallbackRefusal::UnservedPin(runtime) => info!(
                name: "session.callback.unserved_pin",
                session_id = %id.0,
                agent = %agent,
                runtime = %agent_kind_label(runtime),
                "{report} names the session's runtime, whose launch source is not served now (replaced, missing or failing verification); ignoring until the registry serves it again"
            ),
        }
    }

    /// Applies the activity a report carried to the session and returns the
    /// evidence it recorded.
    fn apply_reported_activity(
        &self,
        entry: &mut SessionEntry,
        session_id: &SessionId,
        activity: AgentActivity,
        activity_epoch: &str,
    ) -> Option<ActivityEvidence> {
        self.inner.turns.note_activity(
            session_id,
            TurnActivity {
                owner: entry.turn_owner(),
                previous: entry.info.activity,
                next: activity,
                metadata: &entry.info.metadata,
                detector_observed: false,
                error: None,
            },
        );
        entry.set_activity(activity, None, None);
        entry.info.state_source = StateSource::Report;
        entry.hook_spoke = Some(HookSpoke {
            generation: entry
                .info
                .runtime
                .as_ref()
                .map(|runtime| runtime.runtime_generation),
        });
        record_activity_evidence(
            entry,
            activity,
            StateSource::Report,
            None,
            entry.info.agent_error,
            None,
            activity_epoch,
        )
    }

    /// Records a provider error an admitted hook reported for `id`.
    ///
    /// The caller resolves the turn the report ends and calls this only for a
    /// live one; a report that names no turn sets no condition. The condition is
    /// the same in-memory `agent_error` the detector derives from a program's own
    /// error record: it never changes the activity, never reaches the store, and
    /// clears on the next `working` edge. A restated class keeps its first time.
    pub(crate) async fn apply_hook_agent_error(
        &self,
        id: &SessionId,
        class: protocol::AgentErrorClass,
    ) {
        let activity_epoch = self.daemon_instance_id().to_owned();
        let evidence = {
            let mut sessions = self.inner.sessions.write().await;
            let Some(entry) = sessions.get_mut(id) else {
                return;
            };
            if entry.stopping || is_terminal(entry.info.state) {
                return;
            }
            let Some(condition) = entry.record_hook_agent_error(class) else {
                return;
            };
            entry.info.updated_at = timestamp_now();
            let Some(activity) = entry.info.activity else {
                return;
            };
            record_activity_evidence(
                entry,
                activity,
                entry.info.state_source,
                entry.info.blocked_kind,
                Some(condition),
                None,
                &activity_epoch,
            )
        };
        let Some(evidence) = evidence else {
            return;
        };
        let event = crate::events::event(
            event::AGENT_STATE,
            event_payload(evidence.event(id.clone())),
        );
        self.publish(event);
    }

    /// Record the active nested agent currently owning a live session.
    ///
    /// A forward whose answer was lost is attached to the session at this one
    /// exit, whatever the attempt returned, so no early return can drop it.
    pub async fn try_report_agent(
        &self,
        params: SessionReportAgentParams,
    ) -> Result<SessionReportAgentResult, ProtocolError> {
        let session_id = params.session_id.clone();
        let mut unacknowledged: Option<claim::Unacknowledged> = None;
        let mut commit_guard: Option<forward::CommitGuard> = None;
        let result = self
            .attempt_report_agent(params, &mut unacknowledged, &mut commit_guard)
            .await;
        if let Some(operation) = unacknowledged.take() {
            if let Some(entry) = self.inner.sessions.write().await.get_mut(&session_id) {
                claim::attach_unacknowledged(entry, operation);
            }
        }
        drop(commit_guard);
        result
    }

    #[expect(
        clippy::too_many_lines,
        reason = "ordered admission, ordering and projection checks stay linear so every rejection precedes mutation"
    )]
    async fn attempt_report_agent(
        &self,
        params: SessionReportAgentParams,
        unacknowledged: &mut Option<claim::Unacknowledged>,
        commit_guard: &mut Option<forward::CommitGuard>,
    ) -> Result<SessionReportAgentResult, ProtocolError> {
        let not_recorded = SessionReportAgentResult { recorded: false };
        let activity_epoch = self.daemon_instance_id().to_owned();
        let valid_session_id =
            validate_agent_session_id(&params.session_id, params.agent_session_id.as_deref());
        let valid_session_path =
            validate_agent_session_path(&params.session_id, params.agent_session_path.as_deref());
        let reported_activity = params.activity;
        let report_sequence = params.seq.map(protocol::ReportSequence::get);
        let Ok(attested_start) = self.attest_start_identity(
            &params.session_id,
            params.pid,
            params.pid_start_identity,
            "active-agent report",
        ) else {
            return Ok(not_recorded);
        };
        // A reporter that names its pid but not its start identity is bound
        // by the one the host reports for the pid now when it contends with a
        // journaled claim.
        let host_start = params
            .pid
            .filter(|_| attested_start.is_none())
            .and_then(|pid| self.inner.inspector.identity(pid).ok().flatten())
            .map(|current| current.start_identity.get());
        let mut stale_resolutions = 0;
        let mut forward_offered = false;
        let (info, rescan, evidence) = loop {
            let resolution = match self
                .resolve_session_agent(&params.session_id, &params.agent)
                .await
            {
                Ok(resolution) => resolution,
                Err(refusal) => {
                    Self::log_callback_refusal(
                        &params.session_id,
                        &params.agent,
                        "active-agent report",
                        &refusal,
                    );
                    return Ok(not_recorded);
                }
            };
            let resolved = &resolution.agent;
            if !self
                .hook_report_admitted(
                    &params.session_id,
                    pohunek_worker_protocol::HookAction::IdentityReport,
                    resolved.base.as_str(),
                    "active-agent report",
                    params.retryable_admission,
                )
                .await?
            {
                return Ok(not_recorded);
            }
            #[cfg(test)]
            self.hold_report().await;
            // One operation decides, forwards and commits a claim change at a
            // time, so its order checks hold until its commit.
            if commit_guard.is_none() {
                *commit_guard = self.lock_identity_commit(&params.session_id).await;
            }
            if !std::mem::replace(&mut forward_offered, true) {
                // The worker never saw a report or release that stayed in this
                // daemon's memory, so the public order against them is
                // checked before the report is offered to it.
                // The same report again (the hook's fallback after a timeout)
                // is the one the worker may journal now.
                let superseded = self
                    .inner
                    .sessions
                    .write()
                    .await
                    .get(&params.session_id)
                    .is_some_and(|entry| {
                        entry.last_agent_report.as_ref().is_some_and(|last| {
                            let repeated = entry.active_agent.is_some()
                                && last.source == params.source
                                && last.agent == resolved.name
                                && last.seq == report_sequence;
                            matches!(last.origin, ClaimOrigin::Memory { .. })
                                && !repeated
                                && !report_is_current(
                                    Some(last),
                                    &params.source,
                                    &resolved.name,
                                    report_sequence,
                                )
                        })
                    });
                if superseded {
                    debug!(
                        session_id = %params.session_id.0,
                        source = %params.source,
                        agent = %resolved.name,
                        seq = ?params.seq,
                        "stale active-agent report; ignoring"
                    );
                    return Ok(not_recorded);
                }
                match self
                    .forward_active_report(
                        &params,
                        resolved,
                        (valid_session_id.as_deref(), valid_session_path.as_deref()),
                        attested_start,
                        reported_activity.map(|activity| (activity, activity_epoch.as_str())),
                        commit_guard,
                    )
                    .await
                {
                    Forwarded::Answered(result) => return Ok(result),
                    Forwarded::Unacknowledged(operation) => {
                        *unacknowledged = Some(operation);
                        #[cfg(test)]
                        self.hold_unacknowledged_attach().await;
                    }
                    Forwarded::MemoryOnly => {}
                }
                if commit_guard.is_none() {
                    *commit_guard = self.lock_identity_commit(&params.session_id).await;
                }
            }
            let active_detector_config = detector_config_for_resolved_agent(resolved);

            let mut sessions = self.inner.sessions.write().await;
            let Some(entry) = sessions.get_mut(&params.session_id) else {
                debug!(
                    session_id = %params.session_id.0,
                    "active-agent report for an unknown session; ignoring"
                );
                return Ok(not_recorded);
            };
            if is_terminal(entry.info.state) {
                debug!(
                    session_id = %params.session_id.0,
                    "active-agent report for a terminal session; ignoring"
                );
                return Ok(not_recorded);
            }
            // A package change replaced a definition the agent resolved
            // against: committing it would restore the previous detector rules.
            if resolution.is_stale(entry, &self.inner.profiles.runtimes().registry()) {
                drop(sessions);
                stale_resolutions += 1;
                if stale_resolutions > MAX_STALE_REPORT_RESOLUTIONS {
                    debug!(
                        session_id = %params.session_id.0,
                        agent = %params.agent,
                        "active-agent report kept resolving against a replaced pin; ignoring"
                    );
                    return Ok(not_recorded);
                }
                continue;
            }
            if !report_is_current(
                entry.last_agent_report.as_ref(),
                &params.source,
                &resolved.name,
                report_sequence,
            ) {
                debug!(
                    session_id = %params.session_id.0,
                    source = %params.source,
                    agent = %resolved.name,
                    seq = ?params.seq,
                    "stale active-agent report; ignoring"
                );
                if let Some(operation) = unacknowledged.take() {
                    claim::attach_unacknowledged(entry, operation);
                }
                return Ok(not_recorded);
            }

            let report_base = RuntimeRef::from(resolved.base.clone());
            let (bound_pid, bound_start) =
                bind_report_process(entry, params.pid, &report_base, attested_start);
            // Against a journaled claim a reporter that names no start identity
            // is bound by the one the host reports now; a cached observation
            // may belong to an earlier process under a reused pid.
            // A report that names no pid has no process to bind.
            let process = if claim::is_journaled(entry) && attested_start.is_none() {
                (params.pid, host_start)
            } else {
                (bound_pid, bound_start)
            };
            if !claim::memory_report_may_replace(
                entry,
                &params.source,
                &resolved.name,
                report_sequence,
                process,
            ) {
                debug!(
                    session_id = %params.session_id.0,
                    source = %params.source,
                    agent = %resolved.name,
                    "active-agent report could not be forwarded and does not replace the worker's claim; ignoring"
                );
                if let Some(operation) = unacknowledged.take() {
                    claim::attach_unacknowledged(entry, operation);
                }
                return Ok(not_recorded);
            }
            let (over, shadow) = claim::memory_floor(entry);
            let (pid, start_identity) = procwatch::keep_bound_reporter(
                entry,
                &params.source,
                &resolved.name,
                &report_base,
                params.pid,
                process,
            );
            let report = ActiveAgentReport {
                source: params.source.clone(),
                agent: resolved.name.clone(),
                seq: report_sequence,
                pid,
                start_identity,
                reported_at: crate::time::now(),
                activity_reported: reported_activity.is_some(),
                observed: false,
                origin: ClaimOrigin::Memory {
                    key: pid.zip(start_identity).zip(params.monotonic_sequence).map(
                        |((pid, start_identity), sequence)| ClaimKey {
                            provider: resolved.base.as_str().to_owned(),
                            pid,
                            start_identity,
                            sequence: sequence.get(),
                        },
                    ),
                    over,
                    shadow,
                },
            };
            if let Some(operation) = unacknowledged.take() {
                claim::attach_unacknowledged(entry, operation);
            }
            if entry
                .active_agent
                .as_ref()
                .is_none_or(|active| report.replaces(active))
            {
                entry.agent_left(&self.inner.turns);
            }
            entry.active_agent = Some(report.clone());
            entry.last_agent_report = Some(report);
            entry.info.active_agent = Some(resolved.name.clone());
            entry.info.active_agent_base = Some(RuntimeRef::from(resolved.base.clone()));
            entry.info.active_agent_pid = pid;
            entry
                .info
                .active_agent_session_id
                .clone_from(&valid_session_id);
            entry
                .info
                .active_agent_session_path
                .clone_from(&valid_session_path);
            let evidence = reported_activity.and_then(|activity| {
                self.apply_reported_activity(entry, &params.session_id, activity, &activity_epoch)
            });
            send_detector_config(entry, active_detector_config);
            entry.info.updated_at = timestamp_now();
            break (
                entry.published_info(),
                Arc::clone(&entry.procwatch_rescan),
                evidence,
            );
        };

        self.emit(event::SESSION_UPDATED, &info);
        rescan.request();
        if let Some(evidence) = evidence {
            let event = crate::events::event(
                event::AGENT_STATE,
                event_payload(evidence.event(params.session_id.clone())),
            );
            self.publish(event);
        }
        Ok(SessionReportAgentResult { recorded: true })
    }

    /// Record the active nested agent currently owning a live session; a
    /// report the daemon cannot admit yet is simply not recorded.
    pub async fn report_agent(&self, params: SessionReportAgentParams) -> SessionReportAgentResult {
        self.try_report_agent(params)
            .await
            .unwrap_or(SessionReportAgentResult { recorded: false })
    }

    /// Release the active nested agent currently owning a live session.
    pub async fn try_release_agent(
        &self,
        params: SessionReleaseAgentParams,
    ) -> Result<SessionReleaseAgentResult, ProtocolError> {
        let not_released = SessionReleaseAgentResult { released: false };
        let report_sequence = params.seq.map(protocol::ReportSequence::get);
        // A releasing process that already exited cannot be checked and does
        // not block its release; any other refusal means the claimed subject is
        // not the process behind the pid.
        let attested_start = match self.attest_start_identity(
            &params.session_id,
            params.pid,
            params.pid_start_identity,
            "active-agent release",
        ) {
            Ok(start) => start,
            Err(StartIdentityRefusal::ProcessGone) => params
                .pid_start_identity
                .map(protocol::ProcessStartIdentity::get),
            Err(_) => return Ok(not_released),
        };
        let resolved = match self
            .resolve_session_agent(&params.session_id, &params.agent)
            .await
        {
            Ok(resolution) => resolution.agent,
            Err(refusal) => {
                Self::log_callback_refusal(
                    &params.session_id,
                    &params.agent,
                    "active-agent release",
                    &refusal,
                );
                return Ok(not_released);
            }
        };
        if !self
            .hook_report_admitted(
                &params.session_id,
                pohunek_worker_protocol::HookAction::IdentityRelease,
                resolved.base.as_str(),
                "active-agent release",
                params.retryable_admission,
            )
            .await?
        {
            return Ok(not_released);
        }
        // One operation decides, forwards and commits a claim change at a time,
        // so its order checks hold until its commit.
        let mut commit_guard = self.lock_identity_commit(&params.session_id).await;
        // The worker never saw a report that stayed in this daemon's memory, so
        // the public order against it is checked before the release is offered.
        let superseded = self
            .inner
            .sessions
            .write()
            .await
            .get(&params.session_id)
            .and_then(|entry| entry.active_agent.as_ref())
            .is_some_and(|active| {
                matches!(active.origin, ClaimOrigin::Memory { .. })
                    && active.source == params.source
                    && active.agent == resolved.name
                    && !release_matches(active, &params.source, &resolved.name, report_sequence)
            });
        if superseded {
            debug!(
                session_id = %params.session_id.0,
                source = %params.source,
                seq = ?params.seq,
                "active-agent release did not match current report; ignoring"
            );
            return Ok(not_released);
        }
        let forwarded = self
            .forward_active_release(&params, &resolved, attested_start, &mut commit_guard)
            .await;
        let unacknowledged = match forwarded.outcome {
            Forwarded::Answered(result) => return Ok(result),
            Forwarded::Unacknowledged(operation) => Some(operation),
            Forwarded::MemoryOnly => None,
        };
        let _commit_guard = match commit_guard {
            Some(guard) => Some(guard),
            None => self.lock_identity_commit(&params.session_id).await,
        };

        let Some(info) = self
            .release_memory_claim(
                &params,
                &resolved.name,
                report_sequence,
                unacknowledged,
                forwarded.failure_logged,
            )
            .await
        else {
            return Ok(not_released);
        };

        self.emit(event::SESSION_UPDATED, &info);
        Ok(SessionReleaseAgentResult { released: true })
    }

    /// Release the active nested agent currently owning a live session; a
    /// release the daemon cannot admit yet is simply not applied.
    pub async fn release_agent(
        &self,
        params: SessionReleaseAgentParams,
    ) -> SessionReleaseAgentResult {
        self.try_release_agent(params)
            .await
            .unwrap_or(SessionReleaseAgentResult { released: false })
    }

    /// Applies a release that was not forwarded to the in-memory claim and
    /// returns the session's info when the claim ended.
    ///
    /// `forward_failure_logged` tells that the forward of this release already
    /// logged its failure.
    async fn release_memory_claim(
        &self,
        params: &SessionReleaseAgentParams,
        agent: &str,
        report_sequence: Option<u64>,
        unacknowledged: Option<claim::Unacknowledged>,
        forward_failure_logged: bool,
    ) -> Option<SessionInfo> {
        let mut sessions = self.inner.sessions.write().await;
        let Some(entry) = sessions.get_mut(&params.session_id) else {
            debug!(
                session_id = %params.session_id.0,
                "active-agent release for an unknown session; ignoring"
            );
            return None;
        };
        if is_terminal(entry.info.state) {
            debug!(
                session_id = %params.session_id.0,
                "active-agent release for a terminal session; ignoring"
            );
            return None;
        }
        let released = Self::end_memory_claim(
            entry,
            params,
            agent,
            report_sequence,
            &self.inner.turns,
            forward_failure_logged,
        );
        if let Some(operation) = unacknowledged {
            claim::attach_unacknowledged(entry, operation);
        }
        released
    }

    /// Ends the in-memory claim of `entry` that a release names, unless the
    /// worker's journal holds it.
    ///
    /// A journaled claim stays and the release is ignored. That logs
    /// `session.active_identity.forward_failed` unless the release's forward
    /// already did (`forward_failure_logged`), so one failed release logs the
    /// event once.
    fn end_memory_claim(
        entry: &mut SessionEntry,
        params: &SessionReleaseAgentParams,
        agent: &str,
        report_sequence: Option<u64>,
        turns: &TurnEvents,
        forward_failure_logged: bool,
    ) -> Option<SessionInfo> {
        let active = entry.active_agent.as_ref()?;
        if claim::is_journaled(entry) {
            if forward_failure_logged {
                debug!(
                    session_id = %params.session_id.0,
                    "a release that could not be forwarded does not end a claim the worker journaled; ignoring"
                );
            } else {
                warn!(
                    name: "session.active_identity.forward_failed",
                    session_id = %params.session_id.0,
                    "a release could not be forwarded and does not end a claim the worker journaled; ignoring"
                );
            }
            return None;
        }
        if !release_matches(active, &params.source, agent, report_sequence) {
            debug!(
                session_id = %params.session_id.0,
                source = %params.source,
                agent = %agent,
                seq = ?params.seq,
                "active-agent release did not match current report; ignoring"
            );
            return None;
        }
        let (over, shadow) = match &active.origin {
            ClaimOrigin::Memory { over, shadow, .. } => (over.clone(), shadow.clone()),
            ClaimOrigin::Journaled { .. } => (None, Vec::new()),
        };
        let tombstone = ActiveAgentReport {
            source: params.source.clone(),
            agent: agent.to_owned(),
            seq: report_sequence,
            pid: None,
            start_identity: None,
            reported_at: crate::time::now(),
            activity_reported: false,
            observed: false,
            origin: ClaimOrigin::Memory {
                key: None,
                over,
                shadow,
            },
        };
        Some(clear_active_agent(entry, tombstone, turns))
    }

    /// List all known sessions, with each session's `project_label` enriched from
    /// the project store (so the switcher and `session list` show the project by
    /// name, and `--filter project=<label>` resolves). Enrichment is best-effort:
    /// a missing store or read error simply leaves labels unset.
    ///
    /// Agent labels arrive in the handler, not here: `list` feeds persisted
    /// records to every caller, and `agent_display_name` is response-only.
    pub async fn list(&self) -> Vec<SessionInfo> {
        let mut sessions = self.list_raw().await;
        self.enrich_project_labels(&mut sessions).await;
        self.flag_revoked_packages(&mut sessions).await;
        attention_isolation::annotate_list(&mut sessions);
        sessions
    }

    pub(crate) async fn list_raw(&self) -> Vec<SessionInfo> {
        let activity_epoch = self.daemon_instance_id().to_owned();
        let mut sessions = self
            .inner
            .sessions
            .read()
            .await
            .values()
            .map(|entry| entry.listed_info(&activity_epoch))
            .collect::<Vec<_>>();
        sessions.extend(self.inner.external.list().await);
        sessions.sort_by(|left, right| left.id.0.cmp(&right.id.0));
        sessions
    }

    /// Set each session's `project_label` from the current store (resolved fresh,
    /// so a rename shows immediately). The blocking store read runs on a blocking
    /// thread; any failure leaves labels unset (the project id is still present).
    async fn enrich_project_labels(&self, sessions: &mut [SessionInfo]) {
        if !sessions.iter().any(|session| session.project_id.is_some()) {
            return;
        }
        let Some(projects) = self.inner.projects.clone() else {
            return;
        };
        let labels = match tokio::task::spawn_blocking(move || projects.label_map()).await {
            Ok(Ok(labels)) => labels,
            Ok(Err(err)) => {
                warn!(error = %err, "failed to load project labels for session list");
                return;
            }
            Err(_) => return,
        };
        for session in sessions.iter_mut() {
            if let Some(id) = &session.project_id {
                session.project_label = labels.get(id).cloned();
            }
        }
    }

    /// Inspect a session by id.
    pub async fn inspect(&self, id: &SessionId) -> Result<SessionInfo, ProtocolError> {
        let activity_epoch = self.daemon_instance_id().to_owned();
        let sessions = self.inner.sessions.read().await;
        if let Some(entry) = sessions.get(id) {
            let mut info = entry.listed_info(&activity_epoch);
            info.attach_ownership = self.attach_ownership_view(id);
            return Ok(info);
        }
        drop(sessions);
        self.inner
            .external
            .inspect(id)
            .await
            .ok_or_else(|| session_not_found(&id.0))
    }

    /// Returns how many input writes of session `id` hold its worker's control
    /// connection, for integration assertions on the order of lifecycle waits.
    pub async fn input_writes_in_flight(&self, id: &SessionId) -> usize {
        match self
            .inner
            .sessions
            .read()
            .await
            .get(id)
            .map(|e| e.runtime.clone())
        {
            Some(RuntimeHandle::Worker(worker)) => worker.input_writes_in_flight(),
            _ => 0,
        }
    }

    /// Whether an exchange holds the control connection of session `id`, for
    /// integration assertions on the order of lifecycle waits.
    pub async fn control_connection_held(&self, id: &SessionId) -> bool {
        match self
            .inner
            .sessions
            .read()
            .await
            .get(id)
            .map(|e| e.runtime.clone())
        {
            Some(RuntimeHandle::Worker(worker)) => worker.connection_is_held(),
            _ => false,
        }
    }

    /// Whether the registry holds a managed session `id`.
    pub(crate) async fn holds(&self, id: &SessionId) -> bool {
        self.inner.sessions.read().await.contains_key(id)
    }

    /// Records that input reached the runtime of session `id`.
    pub(crate) fn note_input(&self, id: &SessionId) {
        self.inner.turns.note_input(id);
    }

    /// Who runs the session's turns now, or `None` when the session is gone.
    pub(crate) async fn turn_owner(&self, id: &SessionId) -> Option<TurnOwner> {
        self.inner
            .sessions
            .read()
            .await
            .get(id)
            .map(SessionEntry::turn_owner)
    }

    /// The turn a provider report with no identity belongs to, when the
    /// session runs one.
    pub(crate) async fn attach_turn_report(&self, id: &SessionId) -> Option<TurnId> {
        let sessions = self.inner.sessions.write().await;
        let owner = sessions.get(id)?.turn_owner();
        self.inner.turns.attach_report(id, owner)
    }

    /// The current activity of managed session `id`, when it has one.
    pub(crate) async fn current_activity(&self, id: &SessionId) -> Option<AgentActivity> {
        self.inner
            .sessions
            .read()
            .await
            .get(id)
            .and_then(|entry| entry.info.activity)
    }

    /// The pinned runtime definition of managed session `id`, when it has one.
    async fn pinned_definition(&self, id: &SessionId) -> Option<Arc<RuntimeDefinition>> {
        self.inner
            .sessions
            .read()
            .await
            .get(id)
            .and_then(|entry| entry.pinned.clone())
    }

    /// Inspect a session by raw id string.
    pub async fn inspect_str(&self, id: &str) -> Result<SessionInfo, ProtocolError> {
        self.inspect(&SessionId(id.to_owned())).await
    }

    pub(crate) async fn ensure_known_agent(&self, id: &str) -> Result<(), ProtocolError> {
        let info = self.inspect_str(id).await?;
        let pin = self
            .inner
            .sessions
            .read()
            .await
            .get(&info.id)
            .map(|entry| entry.snapshot.launch_binding.clone())
            .unwrap_or_default();
        self.ensure_mutable_kinds(&info, &pin)
    }

    /// Records `agent_base` as the session's runtime so a test can make a live
    /// session's runtime unresolvable.
    #[cfg(test)]
    pub(crate) async fn set_agent_base_for_test(&self, id: &SessionId, agent_base: RuntimeRef) {
        let mut sessions = self.inner.sessions.write().await;
        sessions
            .get_mut(id)
            .expect("the session is registered")
            .info
            .agent_base = agent_base;
    }

    #[cfg(test)]
    pub(super) async fn record_cwd_hint(&self, id: &SessionId, path: String) {
        self.record_cwd_hint_scoped(id, path, None).await;
    }

    async fn record_cwd_hint_scoped(
        &self,
        id: &SessionId,
        path: String,
        expected: Option<&RuntimeWatchIdentity>,
    ) {
        let observed_at = crate::time::now();
        let cwd = PathBuf::from(path);
        if !cwd.is_absolute() {
            debug!(
                session_id = %id.0,
                cwd = %cwd.display(),
                "ignoring relative OSC 7 cwd hint"
            );
            return;
        }
        match cwd.try_exists() {
            Ok(true) => {
                self.apply_cwd_change(id, cwd, CwdSource::Osc7, expected, observed_at)
                    .await;
            }
            Ok(false) => {
                debug!(
                    session_id = %id.0,
                    cwd = %cwd.display(),
                    "ignoring OSC 7 cwd hint for a missing path"
                );
            }
            Err(err) => {
                debug!(
                    session_id = %id.0,
                    cwd = %cwd.display(),
                    error = %err,
                    "failed to validate OSC 7 cwd hint"
                );
            }
        }
    }

    /// Moves the session to `cwd` unless the evidence that set its current cwd
    /// is newer.
    ///
    /// `observed_at` is when the evidence was read. Evidence for the current
    /// cwd changes nothing, so the source that established it stays.
    async fn apply_cwd_change(
        &self,
        id: &SessionId,
        cwd: PathBuf,
        source: CwdSource,
        expected: Option<&RuntimeWatchIdentity>,
        observed_at: Instant,
    ) {
        if !self.cwd_update_needed(id, &cwd, observed_at).await {
            return;
        }

        let association = self.resolve_cwd_association(id, cwd.clone()).await;
        let updated = {
            let mut sessions = self.inner.sessions.write().await;
            let Some(entry) = sessions.get_mut(id) else {
                debug!(session_id = %id.0, "cwd update arrived for unknown session");
                return;
            };
            if expected.is_some_and(|expected| !expected.matches(entry)) {
                debug!(session_id = %id.0, "cwd update arrived for a superseded runtime");
                return;
            }
            if !cwd_evidence_moves(entry, &cwd, observed_at) {
                return;
            }
            entry.cwd_observed_at = observed_at;
            // A session created by reference outside every repository returns to
            // the reference's association whenever the applied cwd provably lies
            // outside every repository; unconfirmed evidence follows the cwd.
            let association = association.map(|(resolved, outside)| {
                match (outside, entry.reference_launch.as_ref()) {
                    (true, Some(reference)) => CwdAssociation::clone(reference),
                    _ => resolved,
                }
            });
            Some(apply_cwd_change(entry, cwd, source, association))
        };

        if let Some(info) = updated {
            self.emit(event::SESSION_UPDATED, &info);
        }
    }

    async fn cwd_update_needed(&self, id: &SessionId, cwd: &Path, observed_at: Instant) -> bool {
        let sessions = self.inner.sessions.write().await;
        sessions
            .get(id)
            .is_some_and(|entry| cwd_evidence_moves(entry, cwd, observed_at))
    }

    /// The association an observed `cwd` resolves to and whether `cwd` provably
    /// lies outside every repository, or `None` when resolving it failed and the
    /// session keeps its current association.
    ///
    /// Only a session with a launch marker consumes the outside confirmation, so
    /// any other session skips the extra `git` call. The marker never changes
    /// after the session is created, so reading it here cannot go stale.
    async fn resolve_cwd_association(
        &self,
        id: &SessionId,
        cwd: PathBuf,
    ) -> Option<(CwdAssociation, bool)> {
        let store = self.inner.store.clone();
        let marked = self
            .inner
            .sessions
            .write()
            .await
            .get(id)
            .is_some_and(|entry| entry.reference_launch.is_some());
        let search_path = self.search_path_snapshot();
        match tokio::task::spawn_blocking(move || {
            let resolved = resolve_cwd_association(cwd.as_path(), store.as_deref(), &search_path)?;
            let outside = marked
                && resolved == CwdAssociation::default()
                && crate::project::detect::confirmed_outside_repository(&cwd, &search_path);
            Ok::<_, ProtocolError>((resolved, outside))
        })
        .await
        {
            Ok(Ok(resolved)) => Some(resolved),
            Ok(Err(err)) => {
                warn!(
                    session_id = %id.0,
                    error = %err,
                    "failed to resolve cwd project/worktree association"
                );
                None
            }
            Err(err) => {
                warn!(
                    session_id = %id.0,
                    error = %err,
                    "cwd association task panicked"
                );
                None
            }
        }
    }

    /// Writes `metadata` into the durable record of `id` before the session
    /// shows it, so a refused write leaves both unchanged.
    ///
    /// The store replaces only the metadata of the record it reads under its
    /// write lock ([`Store::replace_session_metadata`]), so a stop, removal, or
    /// exit that persisted meanwhile keeps its state.
    async fn commit_session_metadata(
        &self,
        id: &SessionId,
        metadata: &BTreeMap<String, String>,
        updated_at: &str,
    ) -> Result<(), ProtocolError> {
        let Some(store) = self.store_for_write()? else {
            return Ok(());
        };
        let session_id = id.0.clone();
        let metadata = metadata.clone();
        let updated_at = updated_at.to_owned();
        self.inner
            .background
            .spawn_blocking("replace_session_metadata", move || {
                store.replace_session_metadata(&session_id, &metadata, &updated_at)
            })
            .await
            .map_err(|_join_error| {
                runtime_error(
                    "session_store_failed",
                    format!("metadata commit task panicked for {}", id.0),
                )
            })?
            .map_err(|error| {
                runtime_error(
                    "session_store_failed",
                    format!("failed to write the metadata of {}: {error}", id.0),
                )
            })?;
        Ok(())
    }

    /// Merge owner-controlled metadata into a session and return the updated info.
    pub async fn set_metadata(
        &self,
        id: &SessionId,
        merge: BTreeMap<String, Option<String>>,
    ) -> Result<SessionSetMetadataResult, ProtocolError> {
        self.ensure_not_external(id).await?;
        // `persist_lock` is held from the merge through the store write to the
        // in-memory edit, and the sessions lock is held across them, so an
        // unconditional record writer cannot interleave and write the previous
        // metadata over the edit.
        let persist = self.inner.persist_lock.lock().await;
        let (info, has_native) = {
            let mut sessions = self.inner.sessions.write().await;
            let entry = sessions
                .get_mut(id)
                .ok_or_else(|| session_not_found(&id.0))?;
            let mut candidate = entry.info.metadata.clone();
            for (key, value) in merge {
                match value {
                    Some(value) => {
                        candidate.insert(key, value);
                    }
                    None => {
                        candidate.remove(&key);
                    }
                }
            }
            validate_session_metadata(&candidate)?;
            validate_reserved_metadata(&candidate)?;
            let updated_at = timestamp_now();
            self.commit_session_metadata(id, &candidate, &updated_at)
                .await?;
            entry.info.metadata = candidate;
            entry.info.updated_at = updated_at;
            let has_native =
                entry.info.native_session_id.is_some() || entry.info.native_session_path.is_some();
            (entry.published_info(), has_native)
        };
        drop(persist);

        if has_native {
            self.persist_resume_binding(id).await;
        }

        self.emit(event::SESSION_UPDATED, &info);
        Ok(SessionSetMetadataResult { session: info })
    }

    /// Set or clear a session's display name and return the updated info.
    ///
    /// `name` is normalized and validated like the creation path
    /// ([`validate_session_name`]); `None` (or an all-whitespace name) clears it.
    ///
    /// # Errors
    ///
    /// Returns `session_not_found` for an unknown id, or the validation error
    /// when the trimmed name is too long or holds a control, separator or
    /// format character.
    pub async fn rename(
        &self,
        id: &SessionId,
        name: Option<String>,
    ) -> Result<protocol::SessionRenameResult, ProtocolError> {
        self.ensure_not_external(id).await?;
        let normalized = validate_session_name(name.as_deref())?;
        let (info, has_native) = {
            let mut sessions = self.inner.sessions.write().await;
            let entry = sessions
                .get_mut(id)
                .ok_or_else(|| session_not_found(&id.0))?;
            entry.info.name = normalized;
            entry.info.updated_at = timestamp_now();
            let has_native =
                entry.info.native_session_id.is_some() || entry.info.native_session_path.is_some();
            (entry.published_info(), has_native)
        };

        // The name lives in the resume binding so it survives a daemon restart;
        // refresh it only for a captured session (one with a binding to update).
        if has_native {
            self.persist_resume_binding(id).await;
        }

        self.emit(event::SESSION_UPDATED, &info);
        Ok(protocol::SessionRenameResult { session: info })
    }

    /// Resize a running session PTY and return the updated session info.
    pub async fn resize(
        &self,
        id: &SessionId,
        cols: u16,
        rows: u16,
    ) -> Result<protocol::SessionResizeResult, ProtocolError> {
        self.resize_inner(id, cols, rows, None).await
    }

    /// Resize a session on behalf of an attach stream.
    ///
    /// Only the session's attach owner may drive the PTY geometry; a viewer's
    /// resize is refused with the stable `not_attach_owner` code so the client
    /// can show its size as local-only instead.
    pub async fn resize_from_attach(
        &self,
        id: &SessionId,
        cols: u16,
        rows: u16,
        attach: &str,
    ) -> Result<protocol::SessionResizeResult, ProtocolError> {
        self.resize_inner(id, cols, rows, Some(attach)).await
    }

    async fn resize_inner(
        &self,
        id: &SessionId,
        cols: u16,
        rows: u16,
        attach: Option<&str>,
    ) -> Result<protocol::SessionResizeResult, ProtocolError> {
        if let Some(stream_id) = attach {
            if !self.is_attach_owner(id, stream_id) {
                return Err(ProtocolError::new(
                    ErrorClass::Daemon,
                    "not_attach_owner",
                    format!("attach stream {stream_id} does not own session {}", id.0),
                    Some(
                        "take ownership first, or let the current owner size the session"
                            .to_owned(),
                    ),
                ));
            }
        }
        self.ensure_not_external(id).await?;
        if cols == 0 || rows == 0 {
            return Err(ProtocolError::bad_request(
                "session.resize requires non-zero cols and rows",
            ));
        }

        let (runtime, loss_reason) = {
            let sessions = self.inner.sessions.write().await;
            let entry = sessions.get(id).ok_or_else(|| session_not_found(&id.0))?;
            if entry.info.state != SessionState::Running {
                return Err(not_running_refusal(id, entry));
            }
            (entry.runtime.clone(), runtime_loss_reason(entry))
        };

        let update = match runtime {
            RuntimeHandle::Worker(worker) => {
                let sequence = self
                    .inner
                    .next_resize_sequence
                    .fetch_add(1, Ordering::Relaxed);
                let dimensions = pohunek_worker_protocol::Dimensions::new(cols, rows)
                    .map_err(|error| runtime_error("worker_resize_invalid", error.to_string()))?;
                let update = worker
                    .resize(sequence, dimensions)
                    .await
                    .map_err(worker_error_to_protocol)?;
                let applied = update.dimensions();
                // A concurrent resize with a higher sequence may have been applied instead.
                if applied != dimensions {
                    warn!(
                        session_id = %id.0,
                        sequence,
                        requested_cols = cols,
                        requested_rows = rows,
                        applied_cols = applied.columns(),
                        applied_rows = applied.rows(),
                        "worker reported a terminal size other than the requested one"
                    );
                }
                update
            }
            RuntimeHandle::Unavailable(state) => {
                return Err(unavailable_runtime_error(id, state, loss_reason.as_deref()));
            }
        };

        let info = self.record_dimensions(id, &update).await?;
        Ok(protocol::SessionResizeResult { session: info })
    }

    async fn record_dimensions(
        &self,
        id: &SessionId,
        update: &DimensionUpdate,
    ) -> Result<SessionInfo, ProtocolError> {
        let dimensions = update.dimensions();
        let cols = dimensions.columns();
        let rows = dimensions.rows();
        let (info, detector_resize, has_native) = {
            let mut sessions = self.inner.sessions.write().await;
            let entry = sessions
                .get_mut(id)
                .ok_or_else(|| session_not_found(&id.0))?;
            if entry.info.state != SessionState::Running {
                return Err(not_running_refusal(id, entry));
            }
            entry.info.cols = cols;
            entry.info.rows = rows;
            entry.info.updated_at = timestamp_now();
            let has_native =
                entry.info.native_session_id.is_some() || entry.info.native_session_path.is_some();
            (
                entry.published_info(),
                entry.detector_resize.clone(),
                has_native,
            )
        };
        let _ = detector_resize.send((rows, cols));

        // A captured session has a persisted binding holding the pre-resize
        // size; refresh it so a daemon restart resumes at the current size.
        // Uncaptured sessions have no binding, so we skip the store entirely to
        // keep file I/O off the common resize path. `persist_resume_binding`
        // re-reads the current size, so a racing capture/resize cannot persist a
        // stale one.
        if has_native {
            self.persist_resume_binding(id).await;
        }

        self.emit(event::SESSION_UPDATED, &info);
        Ok(info)
    }

    /// Stop a running session.
    ///
    /// A session whose agent runtime is not installed (or whose recorded kind
    /// is not a runtime id) can still be stopped: ending the worker needs only
    /// the recorded worker identity, never the runtime definition.
    ///
    /// A session whose runtime is unavailable is refused before any durable
    /// write, except a `conflict` whose recorded worker is journal-proven: its
    /// supervised job is stopped by that recorded identity.
    pub async fn stop(&self, id: &SessionId) -> Result<SessionStopResult, ProtocolError> {
        self.ensure_not_external_session(id).await?;
        let _guard = self.lock_lifecycle(id).await;
        if let Some(stopped) = self.stop_unavailable_runtime(id).await? {
            return Ok(stopped);
        }
        self.stop_with_intent(
            id,
            DesiredState::Stopped,
            TransactionKind::Stop,
            UnansweredStop::Escalate,
            None,
        )
        .await
    }

    #[expect(
        clippy::too_many_lines,
        reason = "the stop transaction stays linear so durable intent, runtime shutdown, and terminal commit ordering remain explicit"
    )]
    async fn stop_with_intent(
        &self,
        id: &SessionId,
        desired_state: DesiredState,
        transaction_kind: TransactionKind,
        unanswered: UnansweredStop,
        only_if: Option<&(dyn Fn(&SessionEntry) -> bool + Sync)>,
    ) -> Result<SessionStopResult, ProtocolError> {
        self.ensure_not_external_session(id).await?;
        let sequence = self.inner.next_write_id.fetch_add(1, Ordering::Relaxed);
        let operation = match transaction_kind {
            TransactionKind::Stop => "stop",
            TransactionKind::Remove => "remove",
            TransactionKind::Create => "create",
            TransactionKind::Recover => "recover",
        };
        let transaction_id = format!("{operation}-{sequence}");
        let (runtime, runtime_watch_cancel, previous_desired_state, stop_runtime, durable_intent) = {
            let mut sessions = self.inner.sessions.write().await;
            let entry = sessions
                .get_mut(id)
                .ok_or_else(|| session_not_found(&id.0))?;
            if is_terminal(entry.info.state) {
                return Ok(SessionStopResult { stopped: false });
            }
            // A stop that depends on the session's state is decided here, under
            // the lock that marks the session as stopping, so no report can
            // slip in between the decision and the mark.
            if only_if.is_some_and(|holds| !holds(entry)) {
                return Ok(SessionStopResult { stopped: false });
            }

            let previous_desired_state = entry.desired_state;
            let stop_runtime = RuntimeWatchIdentity::from_info(&entry.info);
            entry.stopping = true;
            entry.stop_transaction_id = Some(transaction_id.clone());
            entry.desired_state = desired_state;
            (
                entry.runtime.clone(),
                entry.runtime_watch_cancel.clone(),
                previous_desired_state,
                stop_runtime,
                Self::session_record(
                    id,
                    entry,
                    desired_state,
                    Some(SessionTransaction {
                        id: transaction_id.clone(),
                        kind: transaction_kind,
                        phase: "requested".to_owned(),
                        previous_worker_id: None,
                        previous_worker_instance_id: None,
                        daemon_instance_id: None,
                    }),
                ),
            )
        };
        #[cfg(test)]
        self.hold_stop_intent(id).await;
        let committed = Box::pin(self.commit_intent(
            id,
            durable_intent,
            "its stop intent",
            "session_stop_intent_busy",
        ))
        .await;
        let (terminal_base, replaced_record) = match committed {
            Ok(IntentCommit::Committed { intent, previous }) => (*intent, previous),
            // The exit that ended the session saw this stop's in-memory intent
            // and applied its outcome; the binding is still cleared before
            // the stop returns.
            Ok(IntentCommit::Ended(state)) => {
                runtime_watch_cancel.cancel();
                Box::pin(self.persist_resume_binding(id)).await;
                return Ok(SessionStopResult {
                    stopped: state == SessionState::Stopped,
                });
            }
            Err(error) => {
                self.rollback_stop_intent(
                    id,
                    previous_desired_state,
                    desired_state,
                    &transaction_id,
                    stop_runtime.as_ref(),
                )
                .await;
                return Err(error);
            }
        };

        // The detector and the process watch keep running through the stop and
        // no-op while `stopping`; only the terminal commit cancels them, so a
        // stop that fails leaves the session monitored.
        self.remove_pending_attaches_for_session(id).await;
        self.cancel_session_attaches(id).await;

        let exit = match runtime {
            RuntimeHandle::Worker(worker) => {
                let transaction =
                    pohunek_worker_protocol::TransactionId::new(transaction_id.clone())
                        .map_err(|error| runtime_error("worker_stop_invalid", error.to_string()))?;
                let bound = self.inner.config.worker_stop_bound();
                let waits = StopWaits {
                    exchange: self.inner.config.worker_exchange_wait,
                    input: self.inner.config.worker_input_stop_wait,
                    answer: bound,
                };
                match Box::pin(worker.stop_within(transaction, waits)).await {
                    Ok(Some(status)) => ObservedExit::from_status(&status),
                    Ok(None) => {
                        self.clear_stopping(id, &transaction_id, stop_runtime.as_ref())
                            .await;
                        return Err(runtime_error(
                            "worker_stop_incomplete",
                            format!("worker for {} did not return a terminal outcome", id.0),
                        ));
                    }
                    Err(
                        WorkerError::StopUnanswered { .. } | WorkerError::ExchangeTimedOut { .. },
                    ) if unanswered == UnansweredStop::Escalate => {
                        // The worker is frozen, not slow: it is ended through its
                        // supervisor and the stop commits the terminal outcome of
                        // a runtime that was lost. A removal escalates only when
                        // its caller asks for it (the rollback of a refused create).
                        Box::pin(self.end_unresponsive_worker(
                            id,
                            &transaction_id,
                            stop_runtime.as_ref(),
                            &worker,
                            Box::new(CommittedStop {
                                previous_desired_state,
                                intent: Box::new(terminal_base.clone()),
                                previous: replaced_record,
                            }),
                        ))
                        .await?;
                        RuntimeExit {
                            exit_code: None,
                            success: false,
                        }
                        .into()
                    }
                    // A deadline closed the connection before this stop got it;
                    // the watcher reconnects, and a retry finds the session
                    // reconnecting or stoppable.
                    Err(WorkerError::TornStream) => {
                        self.clear_stopping(id, &transaction_id, stop_runtime.as_ref())
                            .await;
                        return Err(unavailable_runtime_error(
                            id,
                            RuntimeState::Reconnecting,
                            Some(WORKER_CONNECTION_LOST),
                        ));
                    }
                    Err(error) => {
                        self.clear_stopping(id, &transaction_id, stop_runtime.as_ref())
                            .await;
                        return Err(worker_error_to_protocol(error));
                    }
                }
            }
            RuntimeHandle::Unavailable(state) => {
                self.clear_stopping(id, &transaction_id, stop_runtime.as_ref())
                    .await;
                return Err(unavailable_runtime_error(id, state, None));
            }
        };
        if let Err(error) = self.commit_user_stop_exit(id, exit, &terminal_base).await {
            // The worker already ended the session. The pending stop intent
            // makes the worker exit watcher commit the terminal state, so the
            // other watchers resume until it does.
            self.clear_stopping(id, &transaction_id, stop_runtime.as_ref())
                .await;
            return Err(error);
        }
        runtime_watch_cancel.cancel();
        // `stop` is the user-owned terminal transition and must be the final
        // word on native-recovery eligibility. A concurrent exit watcher can race
        // through `record_exit` first, making our later `record_exit(..., true)`
        // take its idempotent early-return path; this extra persist is
        // intentionally idempotent and guarantees the binding is gone when
        // `stop()` returns.
        self.persist_resume_binding(id).await;
        Ok(SessionStopResult { stopped: true })
    }

    /// Commits the desired state and transaction of `intent` over the
    /// durable record conditionally, retrying while another writer keeps
    /// changing the record under it.
    ///
    /// The committed record is rebuilt from the registry entry under the
    /// sessions lock, which is held through the write: a runtime transition
    /// that committed after the entry took the intent is carried into the
    /// record instead of being overwritten by it, and a session that such a
    /// transition ended is reported as [`IntentCommit::Ended`] with nothing
    /// written.
    ///
    /// `busy_code` is the error code of the exhaustion after the retry bound
    /// and of an entry that no longer carries the intent: the stop reports
    /// `session_stop_intent_busy`.
    async fn commit_intent(
        &self,
        id: &SessionId,
        intent: SessionRecord,
        what: &str,
        busy_code: &str,
    ) -> Result<IntentCommit, ProtocolError> {
        for _ in 0..MAX_RUNTIME_TRANSITION_COMMIT_ATTEMPTS {
            let durable_base = self.load_durable_session_record(id).await?;
            let sessions = self.inner.sessions.write().await;
            let entry = sessions.get(id).ok_or_else(|| session_not_found(&id.0))?;
            if is_terminal(entry.info.state) {
                return Ok(IntentCommit::Ended(entry.info.state));
            }
            if entry.desired_state != intent.desired_state {
                return Err(runtime_error(
                    busy_code,
                    format!("session {} changed while committing {what}", id.0),
                ));
            }
            let mut candidate =
                Self::session_record(id, entry, intent.desired_state, intent.transaction.clone());
            let durable_base = durable_base.unwrap_or_else(|| candidate.clone());
            preserve_durable_worker_metadata(&durable_base, &mut candidate);
            match self
                .write_session_record_if_current(durable_base.clone(), candidate.clone())
                .await
            {
                Ok(()) => {
                    return Ok(IntentCommit::Committed {
                        intent: Box::new(candidate),
                        previous: Box::new(durable_base),
                    })
                }
                Err(error)
                    if matches!(
                        error.code.as_str(),
                        "session_record_commit_stale" | "session_runtime_commit_stale"
                    ) =>
                {
                    drop(sessions);
                    tokio::task::yield_now().await;
                }
                Err(error) => return Err(error),
            }
        }
        Err(runtime_error(
            busy_code,
            format!("session {} kept changing while committing {what}", id.0),
        ))
    }

    /// Commits a stop intent of a session whose runtime cannot end on its
    /// own, so a session that ended first is refused as busy.
    async fn commit_stop_intent(
        &self,
        id: &SessionId,
        intent: SessionRecord,
    ) -> Result<(SessionRecord, SessionRecord), ProtocolError> {
        Box::pin(self.commit_settled_intent(
            id,
            intent,
            "its stop intent",
            "session_stop_intent_busy",
        ))
        .await
    }

    /// Commits a removal intent of a session whose runtime cannot end on its
    /// own, so a session that ended first is refused as busy.
    async fn commit_removal_intent(
        &self,
        id: &SessionId,
        intent: SessionRecord,
    ) -> Result<(SessionRecord, SessionRecord), ProtocolError> {
        Box::pin(self.commit_settled_intent(
            id,
            intent,
            "its removal intent",
            "session_removal_intent_busy",
        ))
        .await
    }

    /// Commits `intent` and returns it with the durable record it replaced,
    /// refusing a session that ended first with `busy_code`.
    async fn commit_settled_intent(
        &self,
        id: &SessionId,
        intent: SessionRecord,
        what: &str,
        busy_code: &str,
    ) -> Result<(SessionRecord, SessionRecord), ProtocolError> {
        match Box::pin(self.commit_intent(id, intent, what, busy_code)).await? {
            IntentCommit::Committed { intent, previous } => Ok((*intent, *previous)),
            IntentCommit::Ended(_) => Err(runtime_error(
                busy_code,
                format!("session {} ended while committing {what}", id.0),
            )),
        }
    }

    async fn commit_user_stop_exit(
        &self,
        id: &SessionId,
        exit: ObservedExit,
        terminal_base: &SessionRecord,
    ) -> Result<(), ProtocolError> {
        let mut use_terminal_base = true;
        let mut last_persistence_error = None;
        for _ in 0..MAX_RUNTIME_TRANSITION_COMMIT_ATTEMPTS {
            let expected_record = use_terminal_base.then_some(terminal_base);
            match self
                .record_exit(id, exit, true, None, expected_record)
                .await
            {
                Ok(true) => return Ok(()),
                Ok(false) => {
                    use_terminal_base = false;
                    last_persistence_error = None;
                }
                Err(error) => last_persistence_error = Some(error),
            }
            tokio::task::yield_now().await;
        }
        if let Some(error) = last_persistence_error {
            return Err(error);
        }
        Err(runtime_error(
            "session_runtime_transition_busy",
            format!(
                "session {} kept changing while committing its terminal state",
                id.0
            ),
        ))
    }

    /// Evict a session from the registry, stopping it first if still live.
    ///
    /// `stop` only flips a live session to a terminal state; the entry stays in
    /// the registry so `list`/`inspect` keep showing it, which is why a stopped
    /// session otherwise lingers forever. `remove` is the eviction step. A
    /// still-live worker-backed session is stopped first (so removal never
    /// orphans a live PTY), then the entry is dropped and its resume binding
    /// cleared so a daemon restart cannot resurrect it. An ambiguous
    /// conflict, a reconnecting, or an incompatible runtime cannot be stopped
    /// through its worker yet may still own a live PTY, so its exact recorded
    /// generation is retired through the supervisor and its journaled worker
    /// proven gone before the record is deleted. Such a runtime whose record
    /// names no generation, a conflict over a job or worker that is not the
    /// recorded generation's, and a worker still running after retirement are
    /// refused instead. Every removal then sweeps the marked processes of the
    /// session's runtimes, since a descendant that left the worker's process
    /// group outlives both the stop and the retirement. A `session_removed`
    /// event is emitted with the final snapshot so subscribed clients drop
    /// their view of the session.
    ///
    /// Worktree cleanup is best-effort: a checkout that could not be deleted is
    /// counted in [`SessionRemoveResult::worktrees_failed`] instead of failing
    /// the removal, so a caller reporting cleaned worktrees can tell the two
    /// apart.
    ///
    /// # Errors
    ///
    /// Returns `session_not_found` when no session has the given id, and
    /// surfaces any PTY shutdown error from the implied stop of a live session.
    /// An unreachable runtime without a recorded generation fails with its
    /// runtime-state code (`session_runtime_conflict`, `session_runtime_reconnecting`, or
    /// `worker_protocol_incompatible`). A conflict whose recorded identity
    /// cannot be proven fails with `runtime_identity_mismatch` or
    /// `runtime_supervision_ambiguous` before anything is written; the
    /// record is kept byte-identical and no foreign job is retired. A
    /// conflict that is proven keeps the removal intent durable from before
    /// its generation's retirement, so a retired-but-unproven generation
    /// (`runtime_supervision_unavailable`) leaves a retryable session listed
    /// with its intent, which daemon startup reconciliation also finishes. A
    /// marker sweep that cannot confirm every marked process exited fails
    /// with `runtime_supervision_ambiguous` after the removal intent was
    /// recorded; like any cleanup that fails then, it keeps the session
    /// listed with its intent, so the removal can be retried (daemon startup
    /// reconciliation also finishes it). An explicit retry of a durable
    /// proven-conflict intent whose classification no longer shows its
    /// `conflict` (a failed reconciliation reproof or retirement) re-proves
    /// the recorded identity with the errors of
    /// [`Self::remove_conflicted_runtime`] and never retires a foreign job.
    pub async fn remove(&self, id: &SessionId) -> Result<SessionRemoveResult, ProtocolError> {
        self.remove_with(id, UnconfirmedCleanup::Refuse).await
    }

    /// [`Self::remove`] with an explicit decision on unconfirmed cleanup.
    ///
    /// With [`UnconfirmedCleanup::Accept`], a runtime whose marker sweep is
    /// unconfirmed solely because of unreadable-marker processes does not
    /// refuse the removal on every removal path, a proven conflicted runtime
    /// included: those processes are never signalled and are returned in
    /// [`SessionRemoveResult::accepted_unconfirmed_processes`] and logged at
    /// `warn` before any cleanup step. Every other unconfirmed outcome (a signalled
    /// process still running, a sweep error, a missing supervision
    /// configuration) refuses exactly as under [`UnconfirmedCleanup::Refuse`].
    ///
    /// # Errors
    ///
    /// The errors of [`Self::remove`].
    pub async fn remove_with(
        &self,
        id: &SessionId,
        cleanup: UnconfirmedCleanup,
    ) -> Result<SessionRemoveResult, ProtocolError> {
        self.remove_with_unanswered(id, cleanup, UnansweredStop::Refuse)
            .await
    }

    /// [`Self::remove_with`] whose implied stop escalates an unanswered worker
    /// through its supervisor when `unanswered` says so.
    async fn remove_with_unanswered(
        &self,
        id: &SessionId,
        cleanup: UnconfirmedCleanup,
        unanswered: UnansweredStop,
    ) -> Result<SessionRemoveResult, ProtocolError> {
        self.ensure_not_external_session(id).await?;
        let _guard = self.lock_lifecycle(id).await;
        self.ensure_custody(id, CustodyUse::Remove).await?;
        let prove_and_remove_conflict = {
            let sessions = self.inner.sessions.write().await;
            let entry = sessions.get(id).ok_or_else(|| session_not_found(&id.0))?;
            !is_terminal(entry.info.state)
                && matches!(
                    entry.runtime,
                    RuntimeHandle::Unavailable(RuntimeState::Conflict)
                )
                && entry.job.is_some()
                && entry
                    .info
                    .runtime
                    .as_ref()
                    .and_then(|runtime| runtime.loss_reason.as_deref())
                    != Some(crate::runtime::lifecycle::SUPERVISION_AMBIGUOUS)
        };
        if prove_and_remove_conflict {
            // The conflict's old reason alone cannot prove what `remove` may
            // retire: removal owns the whole conflict flow, so the removal
            // intent is persisted before the retirement and never stranded
            // behind a stop.
            return Box::pin(self.remove_conflict_unavailable_runtime(id, cleanup)).await;
        }
        // A retry of an interrupted proven-conflict removal is the intent's
        // replay, not a plain `retire_unstopped_job`: see
        // [`SessionRegistry::is_retried_conflict_removal`] and
        // [`SessionRegistry::remove_retried_conflict_intent`].
        if self.is_retried_conflict_removal(id).await? {
            return Box::pin(self.remove_retried_conflict_intent(id, cleanup)).await;
        }
        let (should_stop, identity_proof_skipped) =
            self.plan_unreachable_removal(id, cleanup).await?;
        let stopped = if should_stop {
            let stopped = self
                .stop_with_intent(
                    id,
                    DesiredState::Removed,
                    TransactionKind::Remove,
                    unanswered,
                    None,
                )
                .await?
                .stopped;
            self.retire_unstopped_job(id).await?;
            stopped
        } else {
            // Retiring first means a refused or failed retirement leaves no
            // removal intent behind; the record keeps its runtime state.
            self.retire_unstopped_job(id).await?;
            self.write_entry_record(id, |entry| {
                entry.desired_state = DesiredState::Removed;
                Self::session_record(
                    id,
                    entry,
                    DesiredState::Removed,
                    Some(SessionTransaction {
                        id: format!(
                            "remove-{}",
                            self.inner.next_write_id.fetch_add(1, Ordering::Relaxed)
                        ),
                        kind: TransactionKind::Remove,
                        phase: "requested".to_owned(),
                        previous_worker_id: None,
                        previous_worker_instance_id: None,
                        daemon_instance_id: None,
                    }),
                )
            })
            .await?;
            false
        };

        let (job, worker_instance_id) = {
            let sessions = self.inner.sessions.write().await;
            let entry = sessions.get(id).ok_or_else(|| session_not_found(&id.0))?;
            (
                entry.job.clone(),
                entry
                    .info
                    .runtime
                    .as_ref()
                    .and_then(|runtime| runtime.worker_instance_id.clone()),
            )
        };
        let released = self
            .release_removed_session(
                id,
                job.as_ref(),
                worker_instance_id.as_deref(),
                cleanup,
                identity_proof_skipped,
            )
            .await?;
        let (accepted_unconfirmed_processes, accepted_unconfirmed_total) =
            supervision::bound_accepted_listing(released.accepted_unconfirmed);
        Ok(SessionRemoveResult {
            removed: released.evicted,
            stopped,
            worktrees_removed: u32::try_from(released.worktrees.removed).unwrap_or(u32::MAX),
            worktrees_failed: u32::try_from(released.worktrees.failed).unwrap_or(u32::MAX),
            accepted_unconfirmed_processes,
            accepted_unconfirmed_total,
            identity_proof_skipped,
            warnings: released.warnings,
        })
    }

    /// Decides how the removal of `id` proceeds past its runtime.
    ///
    /// Returns whether the session must be stopped first and whether the
    /// identity proof is skipped (see [`conflict_without_generation_consented`]);
    /// a skipped proof is allowed only while no evidence says a worker of the
    /// session may still run ([`Self::ensure_no_worker_may_run`]).
    ///
    /// # Errors
    ///
    /// Returns the refusal of [`ensure_retirable`] or of the evidence check.
    async fn plan_unreachable_removal(
        &self,
        id: &SessionId,
        cleanup: UnconfirmedCleanup,
    ) -> Result<(bool, bool), ProtocolError> {
        let (should_stop, identity_proof_skipped) = {
            let sessions = self.inner.sessions.write().await;
            let entry = sessions.get(id).ok_or_else(|| session_not_found(&id.0))?;
            let mut skipped = false;
            if let Some(state) = unreachable_live_state(entry) {
                skipped = conflict_without_generation_consented(entry, state, cleanup);
                if !skipped {
                    ensure_retirable(id, entry, state)?;
                }
            }
            (
                !is_terminal(entry.info.state) && matches!(entry.runtime, RuntimeHandle::Worker(_)),
                skipped,
            )
        };
        if identity_proof_skipped {
            self.ensure_no_worker_may_run(id).await?;
        }
        Ok((should_stop, identity_proof_skipped))
    }

    /// Deletes everything a removed session owns once its workers are proven
    /// gone: marked processes of its runtimes, owned worktrees, the worker log
    /// family, the registry entry, the resume binding, and finally the
    /// durable record.
    ///
    /// Shared by [`Self::remove_with`] and the reconciliation that finishes a
    /// durable removal intent, so both leave the same state behind. The
    /// marker sweep of every runtime of `generation` and of `worker_instance_id`
    /// ([`Self::sweep_removed_runtimes`], governed by `cleanup`) comes first, because nothing
    /// controls a surviving descendant once the record is gone. The record is
    /// deleted even when no entry is listed (startup reconciliation runs
    /// before the session is installed), and `session_removed` is emitted
    /// only for an evicted entry.
    ///
    /// # Errors
    ///
    /// Returns `runtime_supervision_ambiguous` when a runtime's marked
    /// processes are not proven gone, before anything is deleted, and
    /// otherwise the worktree, log, or store error that stopped the cleanup.
    /// Every step is idempotent and the durable record is deleted last, so a
    /// failed cleanup keeps the removal intent for a later attempt, and an
    /// entry evicted before the record could be deleted is listed again.
    async fn release_removed_session(
        &self,
        id: &SessionId,
        generation: Option<&Generation>,
        worker_instance_id: Option<&str>,
        cleanup: UnconfirmedCleanup,
        proof_skipped: bool,
    ) -> Result<ReleasedSession, ProtocolError> {
        let accepted_unconfirmed = self
            .sweep_removed_runtimes(id, generation, worker_instance_id, cleanup, proof_skipped)
            .await?;
        // Every runtime is judged and the cap passed, so the removal proceeds
        // past these processes; logged before the first destructive step so
        // a later failure still leaves the decision on record.
        for (process, accepted_worker_instance_id) in &accepted_unconfirmed {
            warn!(
                session_id = %id.0,
                worker_instance_id = %accepted_worker_instance_id,
                pid = process.pid,
                start_identity = %process.start_identity,
                comm = process.command.as_deref().unwrap_or("unavailable"),
                "removal proceeds past an unreadable-marker process that may belong to the removed runtime"
            );
        }
        let (cleanup_warnings, worktrees) = self.cleanup_owned_worktrees_for_removal(id).await?;
        if !cleanup_warnings.is_empty() {
            let mut sessions = self.inner.sessions.write().await;
            if let Some(entry) = sessions.get_mut(id) {
                entry.info.warnings.extend(cleanup_warnings.iter().cloned());
            }
        }
        // The entry is about to leave the map and its warnings with it, so the
        // caller's result carries them and a checkout that survived is logged.
        if worktrees.failed > 0 {
            warn!(
                session_id = %id.0,
                worktrees_failed = worktrees.failed,
                "session removal left an owned worktree on disk"
            );
        }

        // The PTY has ended, so cleanup removes the accumulated family. A
        // retained terminal worker may still emit a final control diagnostic,
        // but the shared writer keeps any such file within the same hard cap.
        self.delete_session_logs(id).await?;
        self.delete_session_tmpdir(id).await;

        // A concurrent eviction (another removal path) leaves no entry here.
        let evicted = self.remove_session_entry(id).await;
        if let Some(entry) = &evicted {
            entry.cancel_runtime_watchers();
        }

        // The entry is gone, so this re-reads as "no live session" and clears any
        // lingering resume binding (idempotent for a session that already dropped
        // its binding on exit or stop).
        self.persist_resume_binding(id).await;
        let record_durably_gone = match self.delete_session_record_durably(id).await {
            Ok(durable) => durable,
            Err(error) => {
                // The entry leaves first so the binding cleanup above cannot
                // re-read it as live. The record still holds the removal
                // intent, so the entry is listed again for a retried removal;
                // the callers hold the lifecycle lock, so no other entry can
                // have taken its place.
                if let Some(entry) = evicted {
                    self.inner
                        .sessions
                        .write()
                        .await
                        .entry(id.clone())
                        .or_insert(entry);
                }
                return Err(error);
            }
        };
        // The record is gone, so nothing replays this removal any more. Logs
        // and the temporary directory go before the record; the journals go
        // after it, because a replayed removal proves its workers gone from
        // them. A cleanup accepted without confirmation, a removal that skipped
        // the identity proof, or a record delete a crash could undo, keeps its
        // journals for the startup collection.
        if record_durably_gone && accepted_unconfirmed.is_empty() && !proof_skipped {
            self.delete_session_journals(id).await;
        }
        if let Some(entry) = &evicted {
            let info = entry.published_info();
            self.emit(event::SESSION_REMOVED, &info);
        }
        let accepted_unconfirmed = accepted_unconfirmed
            .into_iter()
            .map(|(process, _)| process)
            .collect();
        Ok(ReleasedSession {
            evicted: evicted.is_some(),
            worktrees,
            accepted_unconfirmed,
            warnings: cleanup_warnings,
        })
    }

    /// Retires the worker job of a session that removal does not stop
    /// through its worker.
    ///
    /// A terminal worker only retains its final output, so its exact
    /// generation is retired. An unreachable worker that is not proven gone
    /// (see [`unreachable_live_state`]) may still own a live PTY, and deleting
    /// its record alone would leave it running unrecorded: every journaled
    /// worker of the session is collected from a fresh journal scan, the
    /// generation is retired, and those workers must then be proven gone
    /// ([`Self::retire_generation_for_removal`]). A lost
    /// runtime was already classified ended and is left alone.
    ///
    /// # Errors
    ///
    /// Returns `runtime_supervision_unavailable` when the supervisor cannot
    /// retire the job, and `runtime_supervision_ambiguous` or
    /// `runtime_identity_mismatch` when an unreachable worker is not proven
    /// gone afterwards; the logical record is kept so removal can be retried.
    async fn retire_unstopped_job(&self, id: &SessionId) -> Result<(), ProtocolError> {
        let target = {
            let sessions = self.inner.sessions.write().await;
            sessions.get(id).and_then(|entry| {
                let terminal = entry
                    .info
                    .runtime
                    .as_ref()
                    .is_some_and(|runtime| runtime.state == RuntimeState::Terminal);
                let unreachable = unreachable_live_state(entry).is_some();
                (terminal || unreachable)
                    .then(|| entry.job.clone().map(|job| (job, unreachable)))
                    .flatten()
            })
        };
        let Some((job, unreachable)) = target else {
            return Ok(());
        };
        let lifecycle = self.lifecycle()?;
        if unreachable {
            return self
                .retire_generation_for_removal(id, &job, &lifecycle)
                .await;
        }
        lifecycle.retire(&job).await.map_err(|error| {
            runtime_error(
                crate::runtime::lifecycle::SUPERVISION_UNAVAILABLE,
                format!(
                    "failed to retire worker generation {} of session {}: {error}",
                    job.service_id(),
                    id.0
                ),
            )
        })
    }

    /// Wait until a session reaches a terminal process-exit state.
    pub async fn wait_for_exit(
        &self,
        id: &SessionId,
        timeout: Duration,
    ) -> Result<SessionInfo, ProtocolError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let info = self.inspect(id).await?;
            if matches!(info.state, SessionState::Done | SessionState::Failed) {
                return Ok(info);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(runtime_error(
                    "session_exit_timeout",
                    format!("timed out waiting for session {} to exit", id.0),
                ));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "the watcher is one loop over the worker's snapshots and its reconnects"
    )]
    fn spawn_worker_exit_watcher(
        &self,
        id: SessionId,
        initial_worker: Worker,
        expected: RuntimeWatchIdentity,
        cancel: CancellationToken,
    ) {
        let registry = self.clone();
        let gate = self.inner.settle.gate(&id);
        self.spawn_cooperative("worker_exit_watcher", async move {
            let socket_path = initial_worker.socket_path().to_path_buf();
            let mut worker = initial_worker;
            let mut metadata = WorkerMetadataTracker::default();
            loop {
                let mut retry_delay = WORKER_CONNECT_RETRY;
                let inspected = tokio::select! {
                    () = cancel.cancelled() => return,
                    inspected = worker.inspect_ordered() => inspected,
                };
                match inspected {
                    Ok((snapshot, order)) => {
                        // The snapshot is pending input until it is applied.
                        let _applying = gate.begin();
                        #[cfg(test)]
                        registry.hold_input(&id, "worker_snapshot").await;
                        registry
                            .observe_worker_snapshot(&id, &snapshot, order)
                            .await;
                        let worker_metadata = worker_metadata_fingerprint(&snapshot);
                        let initial_empty_metadata =
                            metadata.is_initial() && worker_metadata_is_empty(&worker_metadata);
                        if !initial_empty_metadata && metadata.should_apply(&worker_metadata) {
                            let outcome = registry
                                .apply_worker_metadata_snapshot(&id, &snapshot)
                                .await;
                            match metadata.record(
                                worker_metadata.clone(),
                                outcome,
                                snapshot.phase,
                                crate::time::now(),
                            ) {
                                WorkerMetadataProgress::Complete => {}
                                WorkerMetadataProgress::IdentityDiscarded => {
                                    warn!(
                                        session_id = %id.0,
                                        "discarding unverified terminal worker identity after safe metadata commit"
                                    );
                                }
                                WorkerMetadataProgress::NotCurrentDiscarded => {
                                    warn!(
                                        session_id = %id.0,
                                        "discarding worker metadata: the record was not current when the worker exited"
                                    );
                                }
                                WorkerMetadataProgress::Retry(retry) => {
                                    if retry.should_warn {
                                        warn!(
                                            session_id = %id.0,
                                            attempts = retry.attempts,
                                            retry_delay_ms = retry.delay.as_millis(),
                                            "worker metadata remains retryable"
                                        );
                                    }
                                    retry_delay = retry.delay;
                                }
                            }
                        } else {
                            metadata.complete(worker_metadata.clone());
                        }
                        if snapshot.phase == pohunek_worker_protocol::RuntimePhase::Exited
                            && metadata.is_complete(&worker_metadata)
                        {
                            let exit = snapshot.exit.as_ref().map_or(
                                ObservedExit::from(RuntimeExit {
                                    exit_code: None,
                                    success: false,
                                }),
                                ObservedExit::from_status,
                            );
                            if matches!(
                                registry
                                    .record_exit(&id, exit, false, Some(&expected), None)
                                    .await,
                                Ok(true)
                            ) {
                                break;
                            }
                        }
                    }
                    Err(error) => {
                        let Some(reconnected) = Box::pin(registry.reconnect_worker(
                            &id,
                            &expected,
                            &socket_path,
                            &cancel,
                            &error,
                            registry.inner.config.worker_connect_deadline,
                        ))
                        .await
                        else {
                            return;
                        };
                        worker = reconnected;
                        // The fingerprint applied before the outage may equal the
                        // reconnected worker's, while the unreachable runtime cleared
                        // what it held, so its metadata is applied again.
                        metadata = WorkerMetadataTracker::default();
                    }
                }
                tokio::select! {
                    () = cancel.cancelled() => return,
                    () = tokio::time::sleep(retry_delay) => {}
                }
            }
        });
    }

    /// Reconnects a lost worker, classifying the loss whenever the socket
    /// stays unreachable for `connect_deadline`.
    ///
    /// The deadline is a parameter so the unanswered-socket test can bound
    /// this attempt without shortening the launch budget of its healthy
    /// session; the watcher passes the configured `worker_connect_deadline`.
    async fn reconnect_worker(
        &self,
        id: &SessionId,
        expected: &RuntimeWatchIdentity,
        socket_path: &Path,
        cancel: &CancellationToken,
        error: &WorkerError,
        connect_deadline: Duration,
    ) -> Option<Worker> {
        Box::pin(self.reconnect_worker_attempts(
            id,
            expected,
            socket_path,
            cancel,
            error,
            connect_deadline,
        ))
        .await
    }

    async fn reconnect_worker_attempts(
        &self,
        id: &SessionId,
        expected: &RuntimeWatchIdentity,
        socket_path: &Path,
        cancel: &CancellationToken,
        error: &WorkerError,
        connect_deadline: Duration,
    ) -> Option<Worker> {
        // A cancelled watcher no longer owns the runtime, and a daemon that is
        // shutting down leaves every worker runtime to the next daemon's
        // reconciliation, so neither rewrites the runtime's state.
        if cancel.is_cancelled() || self.inner.daemon_shutdown_started.load(Ordering::Relaxed) {
            return None;
        }
        // The loss is pending input from here until it is marked and first
        // classified; the wait for the socket that follows is not.
        let applying = self.inner.settle.gate(id).begin();
        if !self.mark_worker_reconnecting(id, expected, error).await {
            return None;
        }
        // A worker whose death is already provable is classified at once
        // instead of after the whole connect deadline.
        let classified = tokio::select! {
            () = cancel.cancelled() => return None,
            classified = self.classify_lost_worker(id, expected, true) => classified,
        };
        if classified == LossClassification::Settled {
            return None;
        }
        drop(applying);
        let mut deadline = tokio::time::Instant::now() + connect_deadline;
        loop {
            if cancel.is_cancelled() || self.inner.daemon_shutdown_started.load(Ordering::Relaxed) {
                return None;
            }
            // Each attempt ends at the deadline too: a socket that accepts and
            // then never answers negotiation or acquisition would otherwise
            // keep one attempt pending and the loss would never be classified.
            let attempt = tokio::select! {
                () = cancel.cancelled() => return None,
                attempt = tokio::time::timeout_at(
                    deadline,
                    Worker::connect(socket_path, &id.0, self.daemon_instance_id()),
                ) => attempt.inspect(|connected| {
                    if let Ok(worker) = connected {
                        worker.set_exchange_deadlines(self.inner.config.worker_exchange_deadlines);
                    }
                }),
            };
            let unreachable = match attempt {
                Ok(Ok(worker)) => {
                    match Box::pin(self.adopt_reconnected_worker(id, expected, worker.clone()))
                        .await
                    {
                        RuntimeTransitionOutcome::Applied(_) => return Some(worker),
                        RuntimeTransitionOutcome::IdentityMismatch => return None,
                        RuntimeTransitionOutcome::RetryablePersistenceFailure(_)
                        | RuntimeTransitionOutcome::RetryableConcurrentChange => {
                            // The worker answered, so the deadline restarts:
                            // it bounds how long the worker stays unreachable,
                            // not how long adoption keeps being retried.
                            deadline = tokio::time::Instant::now() + connect_deadline;
                            tokio::select! {
                                () = cancel.cancelled() => return None,
                                () = tokio::time::sleep(WORKER_CONNECT_RETRY) => {}
                            }
                        }
                    }
                    continue;
                }
                Ok(Err(reconnect_error)) if tokio::time::Instant::now() < deadline => {
                    debug!(
                        session_id = %id.0,
                        error = %reconnect_error,
                        "session worker is not reconnectable yet"
                    );
                    tokio::select! {
                        () = cancel.cancelled() => return None,
                        () = tokio::time::sleep(WORKER_CONNECT_RETRY) => {}
                    }
                    continue;
                }
                Ok(Err(reconnect_error)) => reconnect_error.to_string(),
                Err(_elapsed) => format!(
                    "worker socket did not answer within {}ms",
                    connect_deadline.as_millis()
                ),
            };
            debug!(
                session_id = %id.0,
                error = %unreachable,
                "session worker stayed unreachable for the connect deadline"
            );
            let classified = tokio::select! {
                () = cancel.cancelled() => return None,
                classified = self.classify_lost_worker(id, expected, false) => classified,
            };
            if classified == LossClassification::Settled {
                return None;
            }
            deadline = tokio::time::Instant::now() + connect_deadline;
        }
    }

    async fn mark_worker_reconnecting(
        &self,
        id: &SessionId,
        expected: &RuntimeWatchIdentity,
        error: &WorkerError,
    ) -> bool {
        let mut sessions = self.inner.sessions.write().await;
        let Some(entry) = sessions.get_mut(id) else {
            return false;
        };
        if !expected.matches(entry) {
            return false;
        }
        if let Some(runtime) = entry.info.runtime.as_mut() {
            runtime.state = RuntimeState::Reconnecting;
            runtime.loss_reason = Some(WORKER_CONNECTION_LOST.to_owned());
            runtime.exit = None;
            runtime.loss_cause = None;
            runtime.loss_detected_at = None;
            runtime.loss_group = None;
        }
        entry.info.updated_at = timestamp_now();
        drop(sessions);
        reconcile::warn_unavailable(
            &id.0,
            Some(&expected.worker_id),
            RuntimeState::Reconnecting,
            WORKER_CONNECTION_LOST,
            &error.to_string(),
        );
        true
    }

    /// Commits the classification of a worker whose control connection is gone.
    ///
    /// The transition is conditional on `expected` still naming the entry's
    /// runtime, and it keeps newer durable metadata; a `Lost` classification
    /// also terminalizes running subagents.
    async fn mark_worker_unavailable(
        &self,
        id: &SessionId,
        expected: &RuntimeWatchIdentity,
        classification: Unavailability,
        reason: &str,
    ) -> RuntimeTransitionOutcome {
        let state = classification.state();
        let activity_is_lost = classification.proof().is_some();
        let (base, candidate) = {
            let sessions = self.inner.sessions.write().await;
            let Some(entry) = sessions.get(id) else {
                return RuntimeTransitionOutcome::IdentityMismatch;
            };
            if !expected.matches(entry) {
                return RuntimeTransitionOutcome::IdentityMismatch;
            }
            let base = Self::session_record(id, entry, entry.desired_state, None);
            let mut candidate = entry.clone();
            candidate.runtime = RuntimeHandle::Unavailable(state);
            candidate.info.background = None;
            if let Some(runtime) = candidate.info.runtime.as_mut() {
                let was_lost = runtime.state == RuntimeState::Lost;
                classification.apply_exit(runtime);
                self.inner
                    .loss_groups
                    .stamp(runtime, state, was_lost, &timestamp_now());
                runtime.state = state;
                runtime.loss_reason = Some(reason.to_owned());
            }
            if let Some(proof) = classification.proof() {
                let desired_state = candidate.desired_state;
                if present_lost_runtime(&mut candidate.info, proof, desired_state) {
                    clear_entry_agent(&mut candidate);
                }
            }
            let now = timestamp_now();
            settle_ended_at(&mut candidate.info, &now);
            candidate.info.updated_at = now;
            (base, candidate)
        };
        let lost_owner = candidate.turn_owner();
        let durable_base = match self.load_durable_session_record(id).await {
            Ok(Some(record)) => record,
            Ok(None) => base.clone(),
            Err(error) => return RuntimeTransitionOutcome::RetryablePersistenceFailure(error),
        };
        let policy = if state == RuntimeState::Lost {
            RuntimeMetadataPolicy::Terminal
        } else {
            RuntimeMetadataPolicy::Live
        };
        let outcome = Box::pin(self.commit_runtime_transition(
            id,
            expected,
            &base,
            &durable_base,
            candidate,
            policy,
        ))
        .await;
        if let RuntimeTransitionOutcome::RetryablePersistenceFailure(store_error) = &outcome {
            warn!(
                session_id = %id.0,
                error = %store_error,
                "failed to persist the unreachable worker classification"
            );
        }
        if let RuntimeTransitionOutcome::Applied(info) = &outcome {
            if activity_is_lost {
                // The session shows no activity now, so a running turn can no
                // longer be seen to end.
                self.inner.turns.abandon_running(id, lost_owner);
            }
            reconcile::warn_unavailable(&id.0, Some(&expected.worker_id), state, reason, "");
            let event_name = match state {
                RuntimeState::Lost | RuntimeState::Incompatible => event::SESSION_RUNTIME_LOST,
                RuntimeState::Conflict => event::SESSION_RUNTIME_CONFLICT,
                RuntimeState::Starting
                | RuntimeState::Live
                | RuntimeState::Reconnecting
                | RuntimeState::Terminal
                | RuntimeState::Unknown => event::SESSION_UPDATED,
            };
            self.emit(event_name, info.as_ref());
            if base.info.background.is_some() {
                self.emit_background_state(info.as_ref());
            }
        }
        outcome
    }

    async fn adopt_reconnected_worker(
        &self,
        id: &SessionId,
        expected: &RuntimeWatchIdentity,
        worker: Worker,
    ) -> RuntimeTransitionOutcome {
        let worker_id = worker.worker_id().await.to_string();
        let Some(worker_instance_id) = worker
            .worker_instance_id()
            .await
            .map(|value| value.to_string())
        else {
            return RuntimeTransitionOutcome::IdentityMismatch;
        };
        if worker_id != expected.worker_id || worker_instance_id != expected.worker_instance_id {
            return RuntimeTransitionOutcome::IdentityMismatch;
        }
        let (base, candidate) = {
            let sessions = self.inner.sessions.write().await;
            let Some(entry) = sessions.get(id) else {
                return RuntimeTransitionOutcome::IdentityMismatch;
            };
            if !expected.matches(entry) {
                return RuntimeTransitionOutcome::IdentityMismatch;
            }
            let base = Self::session_record(id, entry, entry.desired_state, None);
            let mut candidate = entry.clone();
            candidate.runtime = RuntimeHandle::Worker(worker);
            if let Some(runtime) = candidate.info.runtime.as_mut() {
                runtime.state = RuntimeState::Live;
                runtime.worker_id = Some(worker_id);
                runtime.worker_instance_id = Some(worker_instance_id);
                runtime.last_connected_at = Some(timestamp_now());
                runtime.loss_reason = None;
                runtime.exit = None;
                runtime.loss_cause = None;
                runtime.loss_detected_at = None;
                runtime.loss_group = None;
            }
            candidate.info.updated_at = timestamp_now();
            (base, candidate)
        };
        let durable_base = match self.load_durable_session_record(id).await {
            Ok(Some(record)) => record,
            Ok(None) => base.clone(),
            Err(error) => return RuntimeTransitionOutcome::RetryablePersistenceFailure(error),
        };
        let outcome = Box::pin(self.commit_runtime_transition(
            id,
            expected,
            &base,
            &durable_base,
            candidate,
            RuntimeMetadataPolicy::Live,
        ))
        .await;
        if let RuntimeTransitionOutcome::RetryablePersistenceFailure(error) = &outcome {
            warn!(session_id = %id.0, error = %error, "failed to persist reconnected worker");
        }
        if let RuntimeTransitionOutcome::Applied(info) = &outcome {
            self.emit(event::SESSION_RUNTIME_RECONNECTED, info.as_ref());
        }
        outcome
    }

    /// Reads the final snapshot of the generation `expected` names and imports
    /// the native reference its worker journaled into `candidate`.
    ///
    /// Every commit of terminal recovery metadata (a PTY exit, an explicit
    /// stop, a lost worker) passes through here, so a conversation switch the
    /// worker accepted is never dropped by the transition that ends the
    /// session. The import is the terminal one: the ordered journaled
    /// reference wins, and a previous-release worker that keeps a switch only
    /// as its leased active-identity claim still carries it across here,
    /// validated with the schema of the session's pinned runtime when the
    /// snapshot names none. With neither a worker snapshot nor a readable
    /// generation journal, the reference stays as is.
    async fn import_final_native_reference(
        &self,
        id: &SessionId,
        expected: &RuntimeWatchIdentity,
        candidate: &mut SessionEntry,
    ) {
        let worker = {
            let sessions = self.inner.sessions.write().await;
            sessions.get(id).and_then(|entry| match &entry.runtime {
                RuntimeHandle::Worker(worker) if expected.matches(entry) => Some(worker.clone()),
                _ => None,
            })
        };
        let mut record = Self::session_record(id, candidate, candidate.desired_state, None);
        let live = match worker {
            Some(worker) => worker.inspect().await.ok(),
            None => None,
        };
        // A worker that cannot be asked (it crashed after journaling a switch)
        // leaves its own generation's journal as the only evidence.
        let snapshot = match live {
            Some(snapshot) => snapshot,
            None => match self.generation_journal_snapshot(&record).await {
                Some(snapshot) => snapshot,
                None => return,
            },
        };
        let schema = self.record_hook_schema(&record, snapshot.hook_schema.as_deref());
        reconcile::import_terminal_native_reference(&mut record, &snapshot, schema);
        candidate
            .info
            .native_session_id
            .clone_from(&record.info.native_session_id);
        candidate
            .info
            .native_session_path
            .clone_from(&record.info.native_session_path);
        if let Some(recovery) = &record.recovery {
            candidate.snapshot.reference_provenance = recovery.native_reference_provenance;
        }
        candidate.last_native_report = record.native_identity_ordering;
    }

    /// Commits `candidate`, derived from the in-memory `memory_base` and the
    /// durable `durable_base`, to the store and then to memory.
    ///
    /// The sessions lock is held from the memory check through the durable
    /// write to the install, so a transition derived from a superseded entry
    /// fails before it writes anything, and no other runtime transition can
    /// land between this one's durable write and its install. A durable writer
    /// outside the lock that changes the record after `durable_base` was
    /// loaded fails the write's condition on it.
    async fn commit_runtime_transition(
        &self,
        id: &SessionId,
        expected: &RuntimeWatchIdentity,
        memory_base: &SessionRecord,
        durable_base: &SessionRecord,
        mut candidate: SessionEntry,
        metadata_policy: RuntimeMetadataPolicy,
    ) -> RuntimeTransitionOutcome {
        if metadata_policy == RuntimeMetadataPolicy::Terminal {
            self.import_final_native_reference(id, expected, &mut candidate)
                .await;
        }
        preserve_durable_transition_metadata(durable_base, &mut candidate, metadata_policy);
        let mut record = Self::session_record(id, &candidate, candidate.desired_state, None);
        crate::store::preserve_newer_native_identity(durable_base, &mut record);
        candidate
            .info
            .native_session_id
            .clone_from(&record.info.native_session_id);
        candidate
            .info
            .native_session_path
            .clone_from(&record.info.native_session_path);
        if let Some(recovery) = &record.recovery {
            candidate.snapshot.reference_provenance = recovery.native_reference_provenance;
        }
        candidate
            .last_native_report
            .clone_from(&record.native_identity_ordering);
        // The memory checks run before the durable write: a refusal after it
        // would leave the store holding a state the registry never shows, and
        // nothing would write over it.
        let mut sessions = self.inner.sessions.write().await;
        let Some(current) = sessions.get(id) else {
            return RuntimeTransitionOutcome::IdentityMismatch;
        };
        if !expected.matches(current) {
            return RuntimeTransitionOutcome::IdentityMismatch;
        }
        let current_record = Self::session_record(id, current, current.desired_state, None);
        if &current_record != memory_base {
            return RuntimeTransitionOutcome::RetryableConcurrentChange;
        }
        if let Err(error) = self
            .write_session_record_if_current(durable_base.clone(), record)
            .await
        {
            return match error.code.as_str() {
                "session_runtime_commit_stale" => RuntimeTransitionOutcome::IdentityMismatch,
                "session_record_commit_stale" => {
                    RuntimeTransitionOutcome::RetryableConcurrentChange
                }
                _ => RuntimeTransitionOutcome::RetryablePersistenceFailure(error),
            };
        }
        // An unavailable runtime has no worker left to watch; only a later
        // adoption, with fresh tokens, may watch this session again.
        if matches!(candidate.runtime, RuntimeHandle::Unavailable(_)) {
            candidate.cancel_runtime_watchers();
        }
        let info = candidate.published_info();
        self.set_unpersisted(&id.0, None);
        self.inner.turns.observe_state(id, info.state);
        sessions.insert(id.clone(), candidate);
        RuntimeTransitionOutcome::Applied(Box::new(info))
    }

    /// Records or clears the placeholder classification shown for `id`.
    ///
    /// Callers hold the `sessions` lock, so the flag and the entry it
    /// describes change together; this lock is never held across an await.
    fn set_unpersisted(&self, id: &str, shown: Option<(RuntimeState, String)>) {
        let mut flagged = self
            .inner
            .unpersisted_classifications
            .lock()
            .expect("unpersisted classifications are never poisoned");
        match shown {
            Some(shown) => {
                flagged.insert(id.to_owned(), shown);
            }
            None => {
                flagged.remove(id);
            }
        }
    }

    /// Installs `entry`, which carries fresh watcher tokens, as the session's
    /// registry entry.
    ///
    /// The watchers of a replaced entry are cancelled, so re-adopting or
    /// reclassifying a runtime never leaves a second watcher set on it.
    async fn install_session_entry(&self, id: &SessionId, mut entry: SessionEntry) {
        let replaced = {
            let mut sessions = self.inner.sessions.write().await;
            // A rebuilt entry of the same session keeps the launch association
            // the live one held, and a recorded deferred drop: a placeholder
            // that carried `dropped(daemon_restart)` is replaced by the live
            // adoption, which must keep the reason.
            if entry.reference_launch.is_none() {
                entry.reference_launch = sessions
                    .get(id)
                    .and_then(|live| live.reference_launch.clone());
            }
            // A rebuilt entry under unchanged custody keeps the move step
            // clients were shown.
            if let Some(live) = sessions.get(id) {
                if live.custody == entry.custody {
                    entry.info.custody.clone_from(&live.info.custody);
                }
            }
            if entry.deferred_initial_input.is_none() {
                let recorded = sessions.get(id).and_then(|live| {
                    live.deferred_initial_input
                        .clone()
                        .filter(|deferred| deferred.outcome.is_some() && !deferred.delivering)
                });
                if recorded.is_some() {
                    entry.deferred_initial_input = recorded;
                }
            }
            self.note_input_fence(id, entry.custody.as_deref());
            self.set_unpersisted(&id.0, None);
            self.inner.turns.observe_state(id, entry.info.state);
            self.inner.turns.new_generation(id);
            self.inner.turns.depart(id, entry.turn_owner());
            if entry.info.activity == Some(AgentActivity::Working) {
                self.inner.turns.adopt(id, entry.turn_owner());
            }
            sessions.insert(id.clone(), entry)
        };
        if let Some(replaced) = replaced {
            replaced.cancel_runtime_watchers();
        }
    }

    /// Installs `placeholder`, showing `shown`, unless the session has an
    /// entry; returns whether it was installed. The entry and its flag are
    /// set in one critical section, so a real install never meets a stale
    /// flag.
    async fn install_placeholder_entry(
        &self,
        id: &SessionId,
        placeholder: SessionEntry,
        shown: (RuntimeState, String),
    ) -> bool {
        let mut sessions = self.inner.sessions.write().await;
        if sessions.contains_key(id) {
            return false;
        }
        self.set_unpersisted(&id.0, Some(shown));
        self.inner.turns.observe_state(id, placeholder.info.state);
        sessions.insert(id.clone(), placeholder);
        true
    }

    /// Drops the entry of `id` together with its placeholder flag.
    async fn remove_session_entry(&self, id: &SessionId) -> Option<SessionEntry> {
        let mut sessions = self.inner.sessions.write().await;
        self.set_unpersisted(&id.0, None);
        self.inner.turns.forget(id);
        // The ownership map must not grow with removed sessions; attach
        // bridges exiting later find no entry and no-op. The ownership mutex
        // is separate, so this does not deadlock under the sessions lock.
        self.drop_ownership_entry(id);
        sessions.remove(id)
    }

    async fn record_exit(
        &self,
        id: &SessionId,
        exit: impl Into<ObservedExit>,
        stopped_by_user: bool,
        expected: Option<&RuntimeWatchIdentity>,
        expected_record: Option<&SessionRecord>,
    ) -> Result<bool, ProtocolError> {
        let exit = exit.into();
        let updated = Box::new({
            let sessions = self.inner.sessions.write().await;
            let Some(entry) = sessions.get(id) else {
                debug!(session_id = %id.0, "PTY exit arrived for unknown session");
                return Ok(true);
            };
            let expected = expected
                .cloned()
                .or_else(|| RuntimeWatchIdentity::from_info(&entry.info));
            let Some(expected) = expected else {
                return Ok(true);
            };
            if !expected.matches(entry) {
                return Ok(true);
            }

            if self.inner.daemon_shutdown_started.load(Ordering::Relaxed)
                && !stopped_by_user
                && !entry.stopping
            {
                debug!(
                    session_id = %id.0,
                    "ignoring PTY exit observed after daemon shutdown started"
                );
                return Ok(true);
            }

            if entry.info.state == SessionState::Stopped && stopped_by_user && !entry.stopping {
                return Ok(true);
            }

            if is_terminal(entry.info.state) && !stopped_by_user && !entry.stopping {
                return Ok(true);
            }

            exit_transition(id, entry, expected, exit, stopped_by_user)
        });
        #[cfg(test)]
        self.hold_exit_commit(id).await;
        let loaded_durable_base;
        let durable_base = if let Some(expected_record) = expected_record {
            expected_record
        } else {
            loaded_durable_base = match Box::pin(self.load_durable_session_record(id)).await {
                Ok(Some(record)) => record,
                Ok(None) => updated.base.clone(),
                Err(error) => return Err(error),
            };
            &loaded_durable_base
        };
        let had_background = updated.base.info.background.is_some();
        let mut updated = *updated;
        let acknowledge = updated.acknowledge.take();
        let committed_info = match Box::pin(self.commit_runtime_transition(
            id,
            &updated.expected,
            &updated.base,
            durable_base,
            updated.candidate,
            RuntimeMetadataPolicy::Terminal,
        ))
        .await
        {
            RuntimeTransitionOutcome::Applied(info) => info,
            RuntimeTransitionOutcome::IdentityMismatch => return Ok(true),
            RuntimeTransitionOutcome::RetryablePersistenceFailure(error) => {
                warn!(
                    session_id = %id.0,
                    error = %error,
                    "failed to persist terminal session outcome"
                );
                return Err(error);
            }
            RuntimeTransitionOutcome::RetryableConcurrentChange => return Ok(false),
        };
        #[cfg(test)]
        self.hold_exit_announcement(id).await;
        updated.detector_cancel.cancel();
        updated.procwatch_cancel.cancel();
        if updated.cancel_attaches {
            self.cancel_session_attaches(id).await;
        }
        self.remove_pending_attaches_for_session(id).await;
        self.persist_resume_binding(id).await;
        self.discard_ended_deferred_prompt(id, stopped_by_user)
            .await;
        self.spawn_session_hook(SessionHookRequest {
            stop_reason: Some(updated.stop_reason),
            ..SessionHookRequest::of(HookEvent::SessionStop, &committed_info)
        });
        self.emit(updated.event, committed_info.as_ref());
        if had_background {
            self.emit_background_state(committed_info.as_ref());
        }
        if let Some(acknowledge) = acknowledge {
            self.spawn_terminal_acknowledgement(id.clone(), acknowledge);
        }
        Ok(true)
    }

    async fn clear_stopping(
        &self,
        id: &SessionId,
        transaction_id: &str,
        expected_runtime: Option<&RuntimeWatchIdentity>,
    ) {
        let mut sessions = self.inner.sessions.write().await;
        if let Some(entry) = sessions.get_mut(id) {
            let runtime_matches = expected_runtime.map_or_else(
                || RuntimeWatchIdentity::from_info(&entry.info).is_none(),
                |expected| expected.matches(entry),
            );
            if !is_terminal(entry.info.state)
                && runtime_matches
                && entry.stop_transaction_id.as_deref() == Some(transaction_id)
            {
                entry.stopping = false;
                entry.stop_transaction_id = None;
                // The process watch paused for the stop and waits for this
                // wakeup; the permit is kept when it is mid-scan.
                entry.procwatch_rescan.request();
            }
        }
    }

    /// Restores the in-memory desired state of the intent-only removal write
    /// of [`Self::remove_conflicted_runtime`].
    ///
    /// Only the exact intent that writer set is undone: the entry must still
    /// show the proved runtime, and only a `Removed` desired state can belong
    /// to it (the lifecycle lock serializes removals, and no watcher writes a
    /// desired state).
    async fn rollback_removal_intent(
        &self,
        id: &SessionId,
        previous_desired_state: DesiredState,
        expected_runtime: Option<&RuntimeWatchIdentity>,
    ) {
        let mut sessions = self.inner.sessions.write().await;
        let Some(entry) = sessions.get_mut(id) else {
            return;
        };
        let runtime_matches = expected_runtime.map_or_else(
            || RuntimeWatchIdentity::from_info(&entry.info).is_none(),
            |expected| expected.matches(entry),
        );
        if runtime_matches
            && !is_terminal(entry.info.state)
            && entry.desired_state == DesiredState::Removed
        {
            entry.desired_state = previous_desired_state;
        }
    }

    async fn rollback_stop_intent(
        &self,
        id: &SessionId,
        previous_desired_state: DesiredState,
        attempted_desired_state: DesiredState,
        attempted_transaction_id: &str,
        expected_runtime: Option<&RuntimeWatchIdentity>,
    ) -> bool {
        let mut sessions = self.inner.sessions.write().await;
        let Some(entry) = sessions.get_mut(id) else {
            return false;
        };
        let runtime_matches = expected_runtime.map_or_else(
            || RuntimeWatchIdentity::from_info(&entry.info).is_none(),
            |expected| expected.matches(entry),
        );
        // The failed durable writer may finish after runtime replacement or a
        // newer stop/remove request. Only undo the exact in-memory intent that
        // belonged to the writer.
        if runtime_matches
            && !is_terminal(entry.info.state)
            && entry.stopping
            && entry.desired_state == attempted_desired_state
            && entry.stop_transaction_id.as_deref() == Some(attempted_transaction_id)
        {
            entry.stopping = false;
            entry.stop_transaction_id = None;
            entry.desired_state = previous_desired_state;
            entry.procwatch_rescan.request();
            return true;
        }
        false
    }

    async fn ensure_session_running(&self, id: &SessionId) -> Result<(), ProtocolError> {
        self.ensure_not_external(id).await?;
        let sessions = self.inner.sessions.write().await;
        let entry = sessions.get(id).ok_or_else(|| session_not_found(&id.0))?;
        if entry.info.state == SessionState::Running {
            Ok(())
        } else {
            Err(not_running_refusal(id, entry))
        }
    }

    /// Rejects a mutation of an external (observed, not owned) session.
    ///
    /// Stop and remove use this guard alone: they release what a session
    /// already owns and never launch, resume, fork or write input, so they do
    /// not need its agent runtime to resolve.
    ///
    /// # Errors
    ///
    /// Returns `session_external_read_only` for an external session.
    async fn ensure_not_external_session(&self, id: &SessionId) -> Result<(), ProtocolError> {
        if self.inner.external.contains_id(id).await {
            return Err(session_external_read_only(id));
        }
        Ok(())
    }

    async fn ensure_not_external(&self, id: &SessionId) -> Result<(), ProtocolError> {
        self.ensure_not_external_session(id).await?;
        let sessions = self.inner.sessions.write().await;
        if let Some(entry) = sessions.get(id) {
            self.ensure_mutable_kinds(&entry.info, &entry.snapshot.launch_binding)?;
        }
        Ok(())
    }

    /// Rejects a mutation of a session whose runtime is not launchable on
    /// this host, or whose active agent is not a runtime id.
    ///
    /// A session pinned to a package that is still installed stays mutable
    /// while that package is disabled or another version is selected.
    ///
    /// An active agent of another runtime (an agent a shell session hosts in
    /// its foreground) need not be served: input, attach, resize and the other
    /// mutations act on the session's own runtime and never read the nested
    /// runtime's definition, and its package can be missing or uninstalled
    /// while the hooks of an earlier install still report it.
    ///
    /// # Errors
    ///
    /// Returns `agent_kind_unsupported` for a kind that is not a runtime id,
    /// `runtime_builtin_removed` for a session launched from the built-in
    /// runtime of an official alias this daemon does not compile in while
    /// nothing serves the alias, and `runtime_not_installed` for any other
    /// session runtime id no definition backs.
    fn ensure_mutable_kinds(
        &self,
        info: &SessionInfo,
        pin: &host::LaunchPin,
    ) -> Result<(), ProtocolError> {
        let runtimes = self.inner.profiles.runtimes();
        runtimes.ensure_session_runtime(&info.agent_base, pin)?;
        if let Some(active) = &info.active_agent_base {
            // An active agent that is the session's own runtime is covered by
            // the session's pin.
            if active == &info.agent_base {
                runtimes.ensure_session_runtime(active, pin)?;
            } else {
                active.launchable()?;
            }
        }
        Ok(())
    }

    /// Rescan same-user processes for external agents.
    pub(crate) async fn rescan_external_agents(&self, transcripts: &TranscriptIndex) {
        let facts = match self.inner.inspector.same_user_processes() {
            Ok(facts) => facts,
            Err(err) => {
                warn!(error = %err, "failed to inspect same-user processes for external agents");
                // Per-external pidfd exit watches remain the authoritative removal
                // backstop when a sweep cannot refresh process facts.
                return;
            }
        };
        let owned_pids = self.owned_process_pids(&facts).await;
        let mut observed_pids = HashSet::new();

        for fact in facts {
            if owned_pids.contains(&fact.pid) {
                continue;
            }
            let Some(agent_base) = identify_agent(self.inner.profiles.runtimes(), &fact) else {
                continue;
            };
            // A process carrying pohunek ownership markers is a PTY child of
            // *some* pohunek daemon — this one (already excluded by the owned
            // pid walk, markers are the backstop for ppid gaps) or another
            // instance (a nested test-suite daemon, a second dev daemon). A
            // managed agent must never surface as an external session.
            match self.inner.inspector.ownership_markers(fact.pid) {
                Ok(markers) if markers.is_marked() => continue,
                Ok(_) => {}
                Err(err) => {
                    debug!(
                        pid = fact.pid,
                        error = %err,
                        "failed to read external candidate ownership markers; keeping it observable"
                    );
                }
            }
            let cwd = match self.inner.inspector.cwd(fact.pid) {
                Ok(cwd) => cwd,
                Err(err) => {
                    debug!(
                        pid = fact.pid,
                        error = %err,
                        "failed to inspect external agent cwd"
                    );
                    continue;
                }
            };
            let candidate = transcripts.best_match(&agent_base, &cwd, &fact);
            let association = self
                .resolve_external_cwd_association(fact.pid, cwd.clone())
                .await;
            let info = external_session_info(&fact, agent_base, cwd, candidate, association);
            let identity = fact.identity();
            let upsert = match self
                .inner
                .external
                .upsert_if_current(
                    identity,
                    info,
                    || {
                        self.inner
                            .inspector
                            .identity(identity.pid)
                            .map(|current| current == Some(identity))
                    },
                    |change| match change {
                        ExternalSessionChange::Created(info) => {
                            self.emit(event::SESSION_CREATED, info);
                        }
                        ExternalSessionChange::Updated(info) => {
                            self.emit(event::SESSION_UPDATED, info);
                        }
                    },
                )
                .await
            {
                Ok(Some(upsert)) => upsert,
                Ok(None) => continue,
                Err(err) if err.is_race() => continue,
                Err(err) => {
                    debug!(
                        pid = identity.pid,
                        error = %err,
                        "failed to revalidate external agent identity"
                    );
                    observed_pids.insert(identity.pid);
                    continue;
                }
            };
            observed_pids.insert(identity.pid);
            if let Some(identity) = upsert.watch_identity {
                self.spawn_external_exit_watch(identity);
            }
        }

        self.inner
            .external
            .remove_unobserved(&observed_pids, |removed| {
                self.emit(event::SESSION_REMOVED, removed);
            })
            .await;
    }

    async fn owned_process_pids(&self, facts: &[ProcessFact]) -> HashSet<Pid> {
        let roots = {
            let sessions = self.inner.sessions.write().await;
            sessions
                .values()
                .filter(|entry| !is_terminal(entry.info.state))
                .map(|entry| entry.info.pid)
                .collect::<Vec<_>>()
        };
        let mut owned = roots.iter().copied().collect::<HashSet<_>>();
        let mut queue = VecDeque::from(roots);
        let mut children_by_parent: HashMap<Pid, Vec<Pid>> = HashMap::new();
        for fact in facts {
            children_by_parent
                .entry(fact.ppid)
                .or_default()
                .push(fact.pid);
        }
        while let Some(parent) = queue.pop_front() {
            let Some(children) = children_by_parent.get(&parent) else {
                continue;
            };
            for &child in children {
                if owned.insert(child) {
                    queue.push_back(child);
                }
            }
        }
        owned
    }

    async fn resolve_external_cwd_association(
        &self,
        pid: Pid,
        cwd: PathBuf,
    ) -> Option<CwdAssociation> {
        #[cfg(test)]
        {
            let block = self
                .inner
                .external_association_block
                .lock()
                .expect("external association test lock")
                .clone();
            if let Some(block) = block {
                block.entered.notify_one();
                block.release.notified().await;
            }
        }
        let store = self.inner.store.clone();
        let search_path = self.search_path_snapshot();
        match tokio::task::spawn_blocking(move || {
            resolve_cwd_association(cwd.as_path(), store.as_deref(), &search_path)
        })
        .await
        {
            Ok(Ok(association)) => Some(association),
            Ok(Err(err)) => {
                debug!(
                    pid,
                    error = %err,
                    "failed to resolve external agent cwd association"
                );
                None
            }
            Err(err) => {
                warn!(
                    pid,
                    error = %err,
                    "external cwd association task panicked"
                );
                None
            }
        }
    }

    fn spawn_external_exit_watch(&self, identity: ProcessIdentity) {
        let watch = match self.inner.inspector.exit_watch(identity) {
            Ok(watch) => watch,
            Err(err) => {
                debug!(
                    pid = identity.pid,
                    process_start_identity = identity.start_identity.get(),
                    error = %err,
                    "failed to arm external agent exit watch; falling back to poll cleanup"
                );
                return;
            }
        };
        self.spawn_external_exit_watch_task(identity, watch);
    }

    fn spawn_external_exit_watch_task(&self, identity: ProcessIdentity, watch: ExitWatch) {
        let registry = self.clone();
        let shutdown = self.inner.external.shutdown_token();
        let gate = self.inner.settle.unattributed_gate();
        self.spawn_cooperative("external_exit_watch", async move {
            tokio::select! {
                () = shutdown.cancelled() => {}
                result = watch.wait() => {
                    let _applying = gate.begin();
                    if let Err(err) = result {
                        debug!(
                            pid = identity.pid,
                            process_start_identity = identity.start_identity.get(),
                            error = %err,
                            "external process exit watch failed"
                        );
                        return;
                    }
                    registry.on_external_agent_exit(identity).await;
                }
            }
        });
    }

    async fn on_external_agent_exit(&self, identity: ProcessIdentity) {
        self.inner
            .external
            .remove_identity(identity, |info| self.emit(event::SESSION_REMOVED, info))
            .await;
    }

    /// Publishes `background_state` carrying the snapshot `info` holds, or a
    /// null snapshot when it holds none. Callers publish the session event that
    /// names the same runtime first, so clients accept the snapshot against it.
    fn emit_background_state(&self, info: &SessionInfo) {
        let event = crate::events::event(
            event::BACKGROUND_STATE,
            event_payload(BackgroundStateEvent {
                session_id: info.id.clone(),
                background: info.background.clone(),
                runtime: event_runtime(info),
            }),
        );
        self.publish(event);
    }

    /// Publishes a session event that announces a state the registry loaded
    /// unchanged. The notification projector takes it as a baseline and
    /// notifies nothing.
    fn emit_replayed(&self, name: &str, info: &SessionInfo) {
        let event = Arc::new(crate::events::event(
            name,
            event_payload(SessionEventRef { session: info }),
        ));
        let _ = self.inner.produced_events.send(ProducedEvent {
            event: Arc::clone(&event),
            produced: std::time::Instant::now(),
            origin: EventOrigin::Replayed,
        });
        let _ = self.inner.events.send(event);
    }

    fn emit(&self, name: &str, info: &SessionInfo) {
        if name == event::SESSION_REMOVED {
            self.inner.turns.forget(&info.id);
        }
        let event = crate::events::event(name, event_payload(SessionEventRef { session: info }));
        self.publish(event);
    }

    fn emit_native_recovered(
        &self,
        info: &SessionInfo,
        previous_worker_instance_id: Option<String>,
    ) {
        let worker_instance_id = info
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.worker_instance_id.clone());
        let event = crate::events::event(
            event::SESSION_NATIVE_RECOVERED,
            event_payload(SessionNativeRecoveredEventRef {
                session: info,
                previous_worker_instance_id,
                worker_instance_id,
            }),
        );
        self.publish(event);
    }
}

type WorkerMetadataFingerprint = (
    Option<pohunek_worker_protocol::ReportedLaunchIdentity>,
    Option<pohunek_worker_protocol::ActiveIdentityClaim>,
    Option<pohunek_worker_protocol::ReleasedIdentityClaim>,
    Option<pohunek_worker_protocol::ReportedNativeReference>,
    Vec<pohunek_worker_protocol::SubagentSnapshot>,
    Option<pohunek_worker_protocol::BackgroundSnapshot>,
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerMetadataApplyOutcome {
    Applied,
    Retryable(WorkerMetadataRetryCause),
    Discarded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerMetadataRetryCause {
    Commit,
    IdentityValidation,
    /// The record names the snapshot's worker but has not caught up with it.
    NotCurrent,
}

#[derive(Debug, Default)]
struct WorkerMetadataTracker {
    completed: Option<WorkerMetadataFingerprint>,
    pending: Option<(WorkerMetadataFingerprint, usize)>,
    last_retry_warning: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WorkerMetadataRetry {
    attempts: usize,
    delay: Duration,
    should_warn: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerMetadataProgress {
    Complete,
    IdentityDiscarded,
    NotCurrentDiscarded,
    Retry(WorkerMetadataRetry),
}

impl WorkerMetadataTracker {
    fn is_initial(&self) -> bool {
        self.completed.is_none() && self.pending.is_none()
    }

    fn should_apply(&self, fingerprint: &WorkerMetadataFingerprint) -> bool {
        self.completed.as_ref() != Some(fingerprint)
    }

    fn is_complete(&self, fingerprint: &WorkerMetadataFingerprint) -> bool {
        self.completed.as_ref() == Some(fingerprint) && self.pending.is_none()
    }

    fn complete(&mut self, fingerprint: WorkerMetadataFingerprint) {
        self.completed = Some(fingerprint);
        self.pending = None;
        self.last_retry_warning = None;
    }

    fn retry(
        &mut self,
        fingerprint: &WorkerMetadataFingerprint,
        now: Instant,
    ) -> WorkerMetadataRetry {
        let attempts = self
            .pending
            .as_ref()
            .filter(|(pending, _)| pending == fingerprint)
            .map_or(1, |(_, attempts)| attempts.saturating_add(1));
        self.pending = Some((fingerprint.clone(), attempts));
        let multiplier =
            2_u32.saturating_pow(u32::try_from(attempts.saturating_sub(1)).unwrap_or(u32::MAX));
        let delay = WORKER_CONNECT_RETRY
            .saturating_mul(multiplier)
            .min(MAX_WORKER_METADATA_RETRY_DELAY);
        let should_warn = self.last_retry_warning.is_none_or(|last_warning| {
            now.saturating_duration_since(last_warning) >= WORKER_METADATA_RETRY_WARN_INTERVAL
        });
        if should_warn {
            self.last_retry_warning = Some(now);
        }
        WorkerMetadataRetry {
            attempts,
            delay,
            should_warn,
        }
    }

    fn record(
        &mut self,
        fingerprint: WorkerMetadataFingerprint,
        outcome: WorkerMetadataApplyOutcome,
        phase: pohunek_worker_protocol::RuntimePhase,
        now: Instant,
    ) -> WorkerMetadataProgress {
        match outcome {
            WorkerMetadataApplyOutcome::Applied | WorkerMetadataApplyOutcome::Discarded => {
                self.complete(fingerprint);
                WorkerMetadataProgress::Complete
            }
            WorkerMetadataApplyOutcome::Retryable(WorkerMetadataRetryCause::IdentityValidation)
                if phase == pohunek_worker_protocol::RuntimePhase::Exited =>
            {
                self.complete(fingerprint);
                WorkerMetadataProgress::IdentityDiscarded
            }
            // An exited worker's last snapshot gets no further attempt: a
            // record that is still not current must not hold back the exit.
            WorkerMetadataApplyOutcome::Retryable(WorkerMetadataRetryCause::NotCurrent)
                if phase == pohunek_worker_protocol::RuntimePhase::Exited =>
            {
                self.complete(fingerprint);
                WorkerMetadataProgress::NotCurrentDiscarded
            }
            WorkerMetadataApplyOutcome::Retryable(_) => {
                WorkerMetadataProgress::Retry(self.retry(&fingerprint, now))
            }
        }
    }
}

fn worker_metadata_fingerprint(
    snapshot: &pohunek_worker_protocol::InspectSnapshot,
) -> WorkerMetadataFingerprint {
    (
        snapshot.launch_identity.clone(),
        snapshot.active_identity.clone(),
        snapshot.active_identity_release.clone(),
        snapshot.native_reference.clone(),
        snapshot.subagents.clone(),
        snapshot.background.clone(),
    )
}

fn worker_metadata_is_empty(identity: &WorkerMetadataFingerprint) -> bool {
    identity.0.is_none()
        && identity.1.is_none()
        && identity.2.is_none()
        && identity.3.is_none()
        && identity.4.is_empty()
        && identity.5.is_none()
}

fn identity_claim_expiry_is_valid(value: &str) -> bool {
    let Ok(expires_at) = OffsetDateTime::parse(value, &Rfc3339) else {
        return false;
    };
    let now = OffsetDateTime::now_utc();
    let max_expiry = now
        + time::Duration::seconds(
            i64::try_from(protocol::MAX_IDENTITY_CLAIM_TTL_SECS)
                .expect("identity TTL ceiling fits i64"),
        );
    expires_at > now && expires_at <= max_expiry
}

fn event_payload<T>(payload: T) -> Value
where
    T: serde::Serialize,
{
    serde_json::to_value(payload).expect("protocol event payload serialization is infallible")
}

/// Borrowed form of [`protocol::SessionEvent`]: serializes a session without
/// cloning it. Its JSON must stay identical to the protocol type's.
#[derive(serde::Serialize)]
struct SessionEventRef<'a> {
    session: &'a SessionInfo,
}

/// Borrowed form of [`protocol::SessionNativeRecoveredEvent`]. Keep the
/// `skip_serializing_if` attributes of the protocol type so absent ids stay absent.
#[derive(serde::Serialize)]
struct SessionNativeRecoveredEventRef<'a> {
    session: &'a SessionInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_worker_instance_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    worker_instance_id: Option<String>,
}

/// Whether cwd evidence observed at `observed_at` moves a live session to `cwd`.
///
/// Evidence older than the evidence that set the current cwd is stale.
fn cwd_evidence_moves(entry: &SessionEntry, cwd: &Path, observed_at: Instant) -> bool {
    !entry.stopping
        && !is_terminal(entry.info.state)
        && observed_at >= entry.cwd_observed_at
        && entry.info.cwd != cwd
}

fn apply_cwd_change(
    entry: &mut SessionEntry,
    cwd: PathBuf,
    source: CwdSource,
    association: Option<CwdAssociation>,
) -> SessionInfo {
    entry.info.cwd = cwd;
    entry.info.cwd_source = Some(source);
    if let Some(association) = association {
        entry.info.project_id = association.project_id;
        entry.info.project_label = None;
        entry.info.is_linked_worktree = association.is_linked_worktree;
        entry.info.repo = association.repo;
        entry.info.branch = association.branch;
        entry.info.worktree_path = association.worktree_path;
    }
    entry.info.updated_at = timestamp_now();
    entry.published_info()
}

fn external_session_info(
    fact: &ProcessFact,
    agent_base: RuntimeRef,
    cwd: PathBuf,
    candidate: Option<TranscriptCandidate>,
    association: Option<CwdAssociation>,
) -> SessionInfo {
    let now = timestamp_now();
    let agent = agent_kind_label(&agent_base).to_owned();
    let (native_session_id, native_session_path) = candidate.map_or((None, None), |candidate| {
        let path = candidate.publishable_path().map(ToOwned::to_owned);
        (candidate.native_session_id, path)
    });
    let association = association.unwrap_or_default();
    SessionInfo {
        blocked_kind: None,
        agent_error: None,
        activity_epoch: None,
        activity_revision: None,
        initial_input: None,
        recovery_note: None,
        id: external_session_id(fact.pid),
        external: Some(true),
        capabilities: protocol::SessionCapabilities::default(),
        name: None,
        agent,
        agent_base,
        agent_display_name: None,
        cwd,
        cwd_source: Some(CwdSource::Procwatch),
        pid: fact.pid,
        runtime: None,
        cols: EXTERNAL_TERMINAL_COLS,
        rows: EXTERNAL_TERMINAL_ROWS,
        attach_ownership: None,
        state: SessionState::Running,
        state_source: StateSource::Process,
        activity: None,
        subagents: Vec::new(),
        background: None,
        active_agent: None,
        active_agent_base: None,
        active_agent_pid: None,
        active_agent_session_id: None,
        active_agent_session_path: None,
        native_session_id,
        native_session_path,
        native_last_activity_at: None,
        project_id: association.project_id,
        project_label: None,
        is_linked_worktree: association.is_linked_worktree,
        repo: association.repo,
        branch: association.branch,
        worktree_path: association.worktree_path,
        warnings: Vec::new(),
        capability_refusals: None,
        children: None,
        placement: None,
        output_force_closed: false,
        custody: None,
        metadata: BTreeMap::new(),
        spawned_by: None,
        // An observed process was not started by a `session.new`.
        skip_repo_hooks: false,
        attention_isolated_by: None,
        created_at: now.clone(),
        updated_at: now,
        ended_at: None,
        exit_code: None,
        agent_options: std::collections::BTreeMap::new(),
    }
}

fn resolve_cwd_association(
    cwd: &Path,
    store: Option<&Store>,
    search_path: &crate::runtime::SearchPath,
) -> Result<CwdAssociation, ProtocolError> {
    let canonical_cwd = canonical_or_original(cwd);
    let worktree = match store {
        Some(store) => active_worktree_for_cwd(store, &canonical_cwd)?,
        None => None,
    };
    let detected = detect_at(cwd, search_path)?;
    let mut association = match detected {
        Some(detected) => association_from_detected_project(&detected),
        None => CwdAssociation::default(),
    };

    if let Some(binding) = worktree {
        association.worktree_path = Some(binding.path);
        association.repo = Some(binding.repository);
        association.branch = Some(binding.branch);
        association.is_linked_worktree = Some(true);
        if binding.project_id.is_some() {
            association.project_id = binding.project_id;
        }
    }

    Ok(association)
}

/// Associates a detected repo with its *derived* project id — deliberately
/// without registering it. Cwd hints (OSC 7, procwatch focus) are transient
/// observations; letting them upsert project records means any repo a watched
/// process merely sits in — e.g. a throwaway fixture repo created by a nested
/// test-suite daemon — permanently pollutes the registry. Registration happens
/// only on `session.new` (see `SessionTarget` resolution) and explicit
/// `project add`. The derived id is stable, so it matches the record whenever
/// the project is (or later becomes) registered.
fn association_from_detected_project(detected: &DetectedProject) -> CwdAssociation {
    CwdAssociation {
        project_id: Some(project_id(&detected.git_common_dir)),
        is_linked_worktree: Some(detected.is_linked_worktree),
        repo: Some(detected.repo_root.clone()),
        branch: detected.branch.clone(),
        worktree_path: None,
    }
}

fn active_worktree_for_cwd(
    store: &Store,
    canonical_cwd: &Path,
) -> Result<Option<crate::store::WorktreeBinding>, ProtocolError> {
    let mut best = None;
    for binding in store.load_worktrees().map_err(|err| {
        runtime_error(
            "cwd_worktree_resolve_failed",
            format!("failed to load worktree bindings: {err}"),
        )
    })? {
        if binding.status != WorktreeStatus::Active {
            continue;
        }
        let path = canonical_or_original(&binding.path);
        if !canonical_cwd.starts_with(&path) {
            continue;
        }
        let depth = path.components().count();
        let replace = best
            .as_ref()
            .is_none_or(|(best_depth, _)| depth > *best_depth);
        if replace {
            best = Some((depth, binding));
        }
    }
    Ok(best.map(|(_, binding)| binding))
}

fn validate_new_params(params: &SessionNewParams) -> Result<(), ProtocolError> {
    if params.cols == 0 || params.rows == 0 {
        return Err(ProtocolError::bad_request(
            "session.new requires non-zero cols and rows",
        ));
    }
    // `--project` and `--repo` are two ways to name the same target repository;
    // accepting both would let the worktree be cut from one while the session is
    // stamped with the other's project id (an incoherent binding). The CLI rejects
    // this at parse time too; this guards non-CLI / remote callers.
    if params.project.is_some() && params.repo.is_some() {
        return Err(ProtocolError::bad_request(
            "session.new: --project and --repo are mutually exclusive (both name the target repository)",
        ));
    }
    if params.branch_source == Some(protocol::BranchSource::Remote) {
        if params.branch.is_none() {
            return Err(ProtocolError::bad_request(
                "session.new branch_source remote requires branch",
            ));
        }
        if params.base_branch.is_some() {
            return Err(ProtocolError::bad_request(
                "session.new branch_source remote excludes base_branch (the commit comes from origin/<branch>)",
            ));
        }
    }
    if params.on_diverged.is_some() && params.branch_source != Some(protocol::BranchSource::Remote)
    {
        return Err(ProtocolError::bad_request(
            "session.new on_diverged requires branch_source remote",
        ));
    }
    if let Some(timeout_ms) = params.input_ack_timeout_ms {
        if params.input.is_none() {
            return Err(ProtocolError::bad_request(
                "session.new: input_ack_timeout_ms requires input",
            ));
        }
        if timeout_ms == 0 {
            return Err(ProtocolError::observation(
                "session_input_invalid_wait",
                "input_ack_timeout_ms must be greater than zero",
            ));
        }
        if timeout_ms > protocol::MAX_SESSION_WAIT_MS {
            return Err(ProtocolError::session_wait_limit_exceeded());
        }
    }
    if let Some(key) = &params.client_request_id {
        if !protocol::is_valid_client_request_id(key) {
            return Err(ProtocolError::bad_request(format!(
                "session.new: client_request_id must be 1..={} bytes of [A-Za-z0-9._:-]",
                protocol::MAX_CLIENT_REQUEST_ID_BYTES
            )));
        }
    }
    // The extra ref is fetched from `origin` without checking it out: it only
    // makes sense for a worktree session; fail fast before anything is
    // created. The shape check mirrors the worktree trust boundary so a
    // malformed request never reaches `git`.
    if let Some(fetch) = params.fetch_ref.as_ref() {
        if params.branch.is_none() {
            return Err(ProtocolError::bad_request(
                "session.new fetch_ref requires branch (the ref is pinned for a worktree session)",
            ));
        }
        crate::worktree::check_session_fetch_request(&fetch.source_ref, &fetch.commit)?;
    }
    // Ids only reach resolution, and its error messages, in the shape a
    // profile may declare them.
    if params.agent_options.len() > protocol::MAX_PROFILE_OPTIONS
        || params
            .agent_options
            .iter()
            .any(|(option, choice)| !is_option_id(option) || !is_option_id(choice))
    {
        return Err(ProtocolError::bad_request(format!(
            "session.new agent_options: at most {} entries, each option and choice id 1..={} bytes of [A-Za-z0-9._-], not starting with '.' or '-'",
            protocol::MAX_PROFILE_OPTIONS,
            protocol::MAX_PROFILE_OPTION_ID_BYTES
        )));
    }
    validate_session_metadata(&params.metadata)?;
    validate_reserved_metadata(&params.metadata)?;
    validate_session_name(params.name.as_deref())?;
    Ok(())
}

/// The durable intent of a `session.new` (RFC section 14, phase 2): a
/// `create/preparing` record with the create's structural metadata and no
/// worker generation.
///
/// It is written before the target is bound, so a worktree the create binds
/// is always reachable from a record: reconciliation of a create record that
/// names no generation proves nothing was launched and compensates it. The
/// launch directory is provisional until the preparing record of
/// [`SessionRegistry::run_pty_registration`] replaces the intent.
///
/// # Errors
///
/// Returns `bad_request` for an invalid session name.
#[expect(clippy::too_many_lines, reason = "one literal initializes every field")]
fn create_intent_record(
    id: &SessionId,
    params: &SessionNewParams,
    resolved: &ResolvedAgent,
    cwd: &Path,
    spawned_by: Option<&protocol::SpawnedBy>,
    create_request: Option<&CreateRequest>,
) -> Result<SessionRecord, ProtocolError> {
    let native = resolved.native_launch();
    let created_at = timestamp_now();
    let info = SessionInfo {
        blocked_kind: None,
        agent_error: None,
        attention_isolated_by: None,
        initial_input: None,
        recovery_note: None,
        activity_epoch: None,
        activity_revision: None,
        id: id.clone(),
        external: Some(false),
        capabilities: protocol::SessionCapabilities {
            resume: native.is_some(),
            ..protocol::SessionCapabilities::default()
        },
        name: validate_session_name(params.name.as_deref())?,
        agent: resolved.name.clone(),
        agent_base: RuntimeRef::from(resolved.base.clone()),
        agent_display_name: None,
        agent_options: resolved.agent_options(),
        cwd: cwd.to_path_buf(),
        cwd_source: Some(CwdSource::Launch),
        attach_ownership: None,
        pid: 0,
        runtime: Some(SessionRuntime {
            state: RuntimeState::Starting,
            runtime_generation: protocol::RuntimeGeneration::new(1),
            worker_id: None,
            worker_instance_id: None,
            started_at: None,
            last_connected_at: None,
            loss_reason: None,
            exit: None,
            loss_cause: None,
            loss_detected_at: None,
            loss_group: None,
            generation_recorded: None,
        }),
        cols: params.cols,
        rows: params.rows,
        state: SessionState::Starting,
        state_source: StateSource::Process,
        activity: None,
        subagents: Vec::new(),
        background: None,
        active_agent: None,
        active_agent_base: None,
        active_agent_pid: None,
        active_agent_session_id: None,
        active_agent_session_path: None,
        native_session_id: None,
        native_session_path: None,
        native_last_activity_at: None,
        project_id: None,
        project_label: None,
        is_linked_worktree: None,
        repo: params.repo.clone(),
        branch: params.branch.clone(),
        worktree_path: None,
        metadata: params.metadata.clone(),
        spawned_by: spawned_by.cloned(),
        skip_repo_hooks: params.skip_repo_hooks,
        warnings: Vec::new(),
        capability_refusals: None,
        children: None,
        placement: None,
        output_force_closed: false,
        custody: None,
        created_at: created_at.clone(),
        updated_at: created_at,
        ended_at: None,
        exit_code: None,
    };
    Ok(SessionRecord {
        schema_version: SESSION_RECORD_SCHEMA_VERSION,
        session_id: id.0.clone(),
        desired_state: DesiredState::Running,
        transaction: Some(SessionTransaction {
            id: format!("create-{}", id.0),
            kind: TransactionKind::Create,
            phase: "preparing".to_owned(),
            previous_worker_id: None,
            previous_worker_instance_id: None,
            daemon_instance_id: None,
        }),
        info,
        native_identity_ordering: None,
        active_agent_origin: None,
        create_request: create_request.cloned().map(Box::new),
        launch_rights: None,
        worker_process: None,
        custody: None,
        recovery: None,
        runtime: RuntimeRecord {
            state: RuntimeState::Starting,
            worker_id: None,
            worker_instance_id: None,
            service_id: None,
            generation: None,
            executable: None,
            reason: None,
        },
    })
}

/// `err` plus the backup ref of a `branch_source: remote` reset, when the request
/// made one: the failed create leaves the branch at the remote head, so the old
/// head is reachable only through that ref.
fn note_kept_backup(
    err: ProtocolError,
    branch: Option<&str>,
    source: Option<&protocol::WorktreeSource>,
) -> ProtocolError {
    match (
        branch,
        source.and_then(|source| source.backup_ref.as_deref()),
    ) {
        (Some(branch), Some(backup)) => note_backup(err, branch, backup),
        _ => err,
    }
}

/// Extends a failed create's error `msg` with the compensation it left
/// pending for the supervision retry.
fn unfinished_compensation_message(msg: &str, id: &SessionId) -> String {
    format!(
        "{msg}; session {} keeps its create record until its worktree is removed, \
         and stays listed as create_compensation_pending while the daemon retries the removal",
        id.0
    )
}

/// The one warning a launch on a forward-compatible untested release
/// carries (#2917): the probed release is newer than the declared range, so
/// it launches untested. `None` for an in-range release or no probe.
fn untested_version_warning(
    program: Option<&crate::agent::ValidatedLaunchProgram>,
) -> Option<SessionWarning> {
    let program = program?;
    let (min, below) = program.untested_range()?;
    let version = program.version()?;
    Some(SessionWarning {
        kind: protocol::SessionWarningKind::RuntimeVersionUntested,
        message: format!(
            "runtime version {version} is newer than the declared range [{min}, {below}) and launches untested"
        ),
        detail: None,
    })
}

/// Appends each failing create hook's stderr tail to its `hook` warning in the
/// `session.new` result.
///
/// `info` is the caller's copy: the stored session, `session.list`, and the logs
/// keep the warning without the tail, which bounds what every listing carries.
fn with_hook_stderr_tails(mut info: SessionInfo, tails: Vec<HookStderrTail>) -> SessionInfo {
    for tail in tails {
        let Some(warning) = info.warnings.get_mut(tail.warning) else {
            continue;
        };
        if warning.kind != protocol::SessionWarningKind::Hook {
            continue;
        }
        let detail = warning.detail.get_or_insert_with(String::new);
        detail.push_str("; stderr tail:\n");
        detail.push_str(&tail.text);
    }
    info
}

/// Normalize and validate an owner-set session name.
///
/// Trims surrounding whitespace, treats an all-whitespace name as unset
/// (`None`), and rejects a name that exceeds [`MAX_SESSION_NAME_BYTES`] or
/// carries a control, separator or format character (the label rule of
/// [`pohunek_worker_protocol::is_hidden_or_separator`]), so a client is never
/// shown a name that hides or reorders other text.
///
/// Only input is validated. A name already persisted under a weaker rule is
/// loaded, listed and served unchanged, and a rename replaces it.
///
/// # Errors
///
/// Returns a `bad_request` [`ProtocolError`] when the trimmed name is too long
/// or contains a control, separator or format character.
fn validate_session_name(name: Option<&str>) -> Result<Option<String>, ProtocolError> {
    let Some(name) = name else {
        return Ok(None);
    };
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > MAX_SESSION_NAME_BYTES {
        return Err(ProtocolError::bad_request(format!(
            "session name exceeds {MAX_SESSION_NAME_BYTES} bytes"
        )));
    }
    if trimmed
        .chars()
        .any(pohunek_worker_protocol::is_hidden_or_separator)
    {
        return Err(ProtocolError::bad_request(
            "session name must not contain control, separator, or format characters",
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

fn validate_session_metadata(metadata: &BTreeMap<String, String>) -> Result<(), ProtocolError> {
    if metadata.len() > MAX_SESSION_METADATA_KEYS {
        return Err(ProtocolError::bad_request(format!(
            "session metadata must contain at most {MAX_SESSION_METADATA_KEYS} keys"
        )));
    }
    for (key, value) in metadata {
        let key_len = key.len();
        if key_len > MAX_SESSION_METADATA_KEY_BYTES {
            return Err(ProtocolError::bad_request(format!(
                "session metadata key exceeds {MAX_SESSION_METADATA_KEY_BYTES} bytes"
            )));
        }
        let value_len = value.len();
        if value_len > MAX_SESSION_METADATA_VALUE_BYTES {
            return Err(ProtocolError::bad_request(format!(
                "session metadata value for key {key:?} exceeds {MAX_SESSION_METADATA_VALUE_BYTES} bytes"
            )));
        }
    }
    let serialized_len = serde_json::to_vec(metadata)
        .map_err(|err| ProtocolError::bad_request(format!("session metadata is invalid: {err}")))?
        .len();
    if serialized_len > MAX_SESSION_METADATA_SERIALIZED_BYTES {
        return Err(ProtocolError::bad_request(format!(
            "session metadata serialized size exceeds {MAX_SESSION_METADATA_SERIALIZED_BYTES} bytes"
        )));
    }
    Ok(())
}

/// Refuse a reserved metadata value other than the documented one.
///
/// The reserved `pohunek.attention.children` key accepts only `isolate`; a
/// typo would otherwise look like success while the daemon ignores the key.
/// Clearing the key is always allowed. List filters stay free: this runs at
/// the two mutation sites only (`session.new` validation and
/// `session.set_metadata`), never from `validate_session_list_filters`.
fn validate_reserved_metadata(metadata: &BTreeMap<String, String>) -> Result<(), ProtocolError> {
    if let Some(value) = metadata.get(ATTENTION_CHILDREN_METADATA_KEY) {
        if value != ATTENTION_CHILDREN_ISOLATE {
            return Err(ProtocolError::bad_request(format!(
                "session metadata key {ATTENTION_CHILDREN_METADATA_KEY:?} accepts only {ATTENTION_CHILDREN_ISOLATE:?}; got {value:?}"
            )));
        }
    }
    Ok(())
}

pub(crate) fn validate_session_list_filters(
    filters: &[SessionListFilter],
) -> Result<(), ProtocolError> {
    for filter in filters {
        let metadata = match filter {
            SessionListFilter::MetadataEq { key, value } => {
                Some(BTreeMap::from([(key.clone(), value.clone())]))
            }
            SessionListFilter::MetadataHas { key } => {
                Some(BTreeMap::from([(key.clone(), String::new())]))
            }
            _ => None,
        };
        if let Some(metadata) = metadata {
            validate_session_metadata(&metadata)?;
        }
    }
    Ok(())
}

fn is_terminal(state: SessionState) -> bool {
    state.is_terminal()
}

fn agent_kind_label(agent: &RuntimeRef) -> &str {
    agent.as_wire()
}

impl SessionRegistry {
    /// Checks a hook operation reported through the public socket against the
    /// hook schema of session `id`'s runtime, with the admission rule the
    /// worker applies on its own socket. `operation` names the report in the
    /// WARN that every refusal logs.
    ///
    /// A session this registry does not hold is admitted here: the callers
    /// already ignore a report for an unknown session.
    ///
    /// The schema resolves through the session's launch pin: the schema of
    /// [`SessionEntry::pinned`]. A session without one (this daemon did not
    /// serve its pin at adoption) is checked with the schema its live worker
    /// journaled, the rule the worker applies on its own socket, so the
    /// definition serving the runtime id now never decides. When the worker
    /// cannot be asked, the admission waits for it within the configured
    /// `worker_connect_deadline` (see [`Self::journaled_hook_schema`]). Only a
    /// worker that answered without a known schema, or a session without a
    /// live worker to ask, falls back to the schema the pin resolves to now
    /// ([`Self::session_hook_schema`]), which for an unserved built-in pin is
    /// none, so the report is refused.
    ///
    /// # Errors
    ///
    /// With `retryable` the wait for the worker ends after the configured
    /// `hook_admission_wait`, so the caller can answer the retryable
    /// `hook_schema_unavailable` error before the reporter gives up.
    ///
    /// # Errors
    ///
    /// Returns the [`HookAdmissionError`] when the session's runtime has no
    /// schema, the schema does not admit `action`, `provider` may not report
    /// it, or the worker could not report its schema within the bound.
    pub async fn admit_session_hook(
        &self,
        id: &SessionId,
        action: pohunek_worker_protocol::HookAction,
        provider: &str,
        operation: &str,
        retryable: bool,
    ) -> Result<(), HookAdmissionError> {
        match self
            .session_hook_admission(id, action, provider, operation, retryable)
            .await
        {
            None => Ok(()),
            Some(admission) => admission.map(|_schema| ()),
        }
    }

    /// Reserves `id` for a launch in flight, from before its agent starts
    /// until its entry is installed or the launch fails. While the guard
    /// lives, a hook report for `id` is judged by `hook_schema`, the schema
    /// the launch's worker enforces, whether or not the registry holds an
    /// entry for it.
    pub(super) fn reserve_launch(
        &self,
        id: &SessionId,
        agent_base: RuntimeRef,
        hook_schema: Option<&'static pohunek_worker_protocol::HookSchema>,
    ) -> LaunchReservationGuard {
        self.inner
            .launching
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                id.clone(),
                LaunchReservation {
                    agent_base,
                    hook_schema,
                    worker_root: None,
                },
            );
        LaunchReservationGuard {
            registry: self.clone(),
            id: id.clone(),
        }
    }

    /// Records the worker a launch started, before its PTY child exists.
    pub(super) fn record_launch_worker(&self, id: &SessionId, worker: ProcessIdentity) {
        if let Some(reservation) = self
            .inner
            .launching
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(id)
        {
            reservation.worker_root = Some(worker);
        }
    }

    fn launch_reservation(&self, id: &SessionId) -> Option<LaunchReservation> {
        self.inner
            .launching
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    /// Like [`Self::admit_session_hook`], for a report that stores a record
    /// and so must name a session this registry holds or is launching: any
    /// other session is refused with [`HookAdmissionError::UnknownSession`].
    ///
    /// # Errors
    ///
    /// Returns the [`HookAdmissionError`] of [`Self::admit_session_hook`], or
    /// `UnknownSession` when the registry neither holds nor is launching `id`.
    pub async fn admit_held_session_hook(
        &self,
        id: &SessionId,
        action: pohunek_worker_protocol::HookAction,
        provider: &str,
        operation: &str,
        retryable: bool,
    ) -> Result<(), HookAdmissionError> {
        match self
            .session_hook_admission(id, action, provider, operation, retryable)
            .await
        {
            None => {
                let refusal = HookAdmissionError::UnknownSession;
                log_hook_refusal(id, operation, &refusal);
                Err(refusal)
            }
            Some(admission) => admission.map(|_schema| ()),
        }
    }

    /// The hook schema that admits `action` from `provider` on session `id`,
    /// or the refusal, which is logged at WARN naming `operation`. `None` when
    /// the session is neither held nor launching.
    async fn session_hook_admission(
        &self,
        id: &SessionId,
        action: pohunek_worker_protocol::HookAction,
        provider: &str,
        operation: &str,
        retryable: bool,
    ) -> Option<Result<&'static pohunek_worker_protocol::HookSchema, HookAdmissionError>> {
        // A launch in flight is judged first: a recovery keeps the entry of
        // the runtime it replaces installed, and the new worker enforces the
        // reserved schema. The entry is installed before the reservation is
        // released, so a session is never missing from both.
        if let Some(launch) = self.launch_reservation(id) {
            return Some(
                pohunek_worker_protocol::admit_hook(
                    launch.hook_schema,
                    action,
                    provider,
                    Some(agent_kind_label(&launch.agent_base)),
                )
                .map_err(|denial| {
                    let refusal = HookAdmissionError::Denied(denial);
                    log_hook_refusal(id, operation, &refusal);
                    refusal
                }),
            );
        }
        let (agent_base, pinned, pin) = {
            let sessions = self.inner.sessions.write().await;
            let entry = sessions.get(id)?;
            (
                entry.info.agent_base.clone(),
                entry.pinned.clone(),
                entry.snapshot.launch_binding.clone(),
            )
        };
        let bound = if retryable {
            self.inner.config.hook_admission_wait
        } else {
            self.forward_bound()
        };
        let schema = match pinned {
            Some(definition) => definition.hook_schema(),
            None => match self.journaled_hook_schema(id, operation, bound).await? {
                JournaledHookSchema::Journaled(schema) => Some(schema),
                JournaledHookSchema::Absent => self.session_hook_schema(&agent_base, &pin),
                JournaledHookSchema::Unavailable => {
                    let refusal = HookAdmissionError::SchemaUnavailable { bound };
                    log_hook_refusal(id, operation, &refusal);
                    return Some(Err(refusal));
                }
            },
        };
        Some(
            pohunek_worker_protocol::admit_hook(
                schema,
                action,
                provider,
                Some(agent_kind_label(&agent_base)),
            )
            .map_err(|denial| {
                let refusal = HookAdmissionError::Denied(denial);
                log_hook_refusal(id, operation, &refusal);
                refusal
            }),
        )
    }

    /// Whether the hook schema of session `id` admits `action` from
    /// `provider`; a refusal is logged naming the `operation`. A report that
    /// opted into the retryable answer gets the `hook_schema_unavailable`
    /// error when the refusal is only that the worker's schema was unavailable.
    async fn hook_report_admitted(
        &self,
        id: &SessionId,
        action: pohunek_worker_protocol::HookAction,
        provider: &str,
        operation: &str,
        retryable: bool,
    ) -> Result<bool, ProtocolError> {
        match self
            .admit_session_hook(id, action, provider, operation, retryable)
            .await
        {
            Ok(()) => Ok(true),
            Err(refusal @ HookAdmissionError::SchemaUnavailable { .. }) if retryable => {
                Err(refusal.retryable_error())
            }
            Err(_refusal) => Ok(false),
        }
    }

    /// The hook schema the live worker of session `id` journaled, read for
    /// the hook report `operation`. `None` when the session is unknown.
    ///
    /// A worker that cannot be asked, because its inspect fails or it is
    /// starting or reconnecting, is asked again every `WORKER_CONNECT_RETRY`
    /// until `bound` (the configured `worker_connect_deadline`, or the shorter
    /// `hook_admission_wait` for a report that opted into the retryable
    /// answer), measured from the first attempt; an inspect still pending at
    /// the deadline is abandoned. A report
    /// that comes in while the worker reconnects is therefore admitted by the
    /// worker's schema once it is back, never by the pin's.
    async fn journaled_hook_schema(
        &self,
        id: &SessionId,
        operation: &str,
        bound: Duration,
    ) -> Option<JournaledHookSchema> {
        let deadline = tokio::time::Instant::now() + bound;
        let mut waiting_logged = false;
        loop {
            let runtime = {
                let sessions = self.inner.sessions.write().await;
                sessions.get(id)?.runtime.clone()
            };
            match runtime {
                RuntimeHandle::Worker(worker) => {
                    match tokio::time::timeout_at(deadline, self.inspect_hook_schema(&worker)).await
                    {
                        Ok(Ok(schema)) => {
                            return Some(schema.map_or(
                                JournaledHookSchema::Absent,
                                JournaledHookSchema::Journaled,
                            ));
                        }
                        // The watcher logs the lost connection at WARN, and a
                        // refusal is logged at WARN when the bound ends.
                        Ok(Err(error)) if !waiting_logged => {
                            waiting_logged = true;
                            info!(
                                name: "session.hook.journaled_schema_unavailable",
                                session_id = %id.0,
                                operation,
                                error = %error,
                                "the worker cannot report its journaled hook schema; the hook admission waits for it"
                            );
                        }
                        Ok(Err(error)) => {
                            debug!(session_id = %id.0, operation, error = %error, "the worker still cannot report its journaled hook schema");
                        }
                        Err(_elapsed) => {}
                    }
                }
                RuntimeHandle::Unavailable(
                    state @ (RuntimeState::Starting | RuntimeState::Reconnecting),
                ) => {
                    if !waiting_logged {
                        waiting_logged = true;
                        info!(
                            session_id = %id.0,
                            operation,
                            state = ?state,
                            "the hook admission waits for the session's worker to come back"
                        );
                    }
                }
                RuntimeHandle::Unavailable(_) => return Some(JournaledHookSchema::Absent),
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Some(JournaledHookSchema::Unavailable);
            }
            tokio::time::sleep(WORKER_CONNECT_RETRY.min(deadline - now)).await;
        }
    }

    /// The hook schema `worker` journaled, `None` when it journaled none this
    /// daemon knows.
    async fn inspect_hook_schema(
        &self,
        worker: &Worker,
    ) -> Result<Option<&'static pohunek_worker_protocol::HookSchema>, WorkerError> {
        let snapshot = worker.inspect().await?;
        Ok(snapshot
            .hook_schema
            .as_deref()
            .and_then(pohunek_worker_protocol::hook_schema))
    }

    /// The hook schema of the runtime a session of `agent_base` launched with
    /// `pin`, resolved through the runtime's integration.
    ///
    /// A runtime that cannot be resolved or has no integration yields `None`,
    /// so the session admits no hook report.
    pub(super) fn session_hook_schema(
        &self,
        agent_base: &RuntimeRef,
        pin: &crate::agent::host::LaunchPin,
    ) -> Option<&'static pohunek_worker_protocol::HookSchema> {
        let lookup = runtime_hook_schema(self.inner.profiles.runtimes(), agent_base, pin);
        if let HookSchemaLookup::Unresolved(error) = &lookup {
            debug!(
                runtime = %agent_kind_label(agent_base),
                error = %error,
                "the session runtime has no resolvable hook schema"
            );
        }
        lookup.schema()
    }
}

/// A launch in flight: the facts a hook report is judged by before the
/// session's entry exists.
#[derive(Debug, Clone)]
struct LaunchReservation {
    agent_base: RuntimeRef,
    hook_schema: Option<&'static pohunek_worker_protocol::HookSchema>,
    /// The launched worker, recorded before it forks the PTY child.
    worker_root: Option<ProcessIdentity>,
}

/// Releases a launch reservation when dropped: after the launch installed its
/// entry, and on every path that ends the launch without one.
pub(super) struct LaunchReservationGuard {
    registry: SessionRegistry,
    id: SessionId,
}

impl Drop for LaunchReservationGuard {
    fn drop(&mut self) {
        self.registry
            .inner
            .launching
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.id);
    }
}

/// Why a hook report reaching the public socket is not admitted.
#[derive(Debug)]
pub enum HookAdmissionError {
    /// The session's hook schema does not admit the report.
    Denied(pohunek_worker_protocol::HookDenial),
    /// The session's live worker could not report its journaled hook schema
    /// within `bound`.
    SchemaUnavailable {
        /// The configured `worker_connect_deadline` the admission waited.
        bound: Duration,
    },
    /// The registry neither holds nor is launching a session with the reported
    /// id.
    UnknownSession,
}

/// Code of the retryable refusal of a hook report whose session worker could
/// not report its hook schema within the admission wait.
pub const HOOK_SCHEMA_UNAVAILABLE_CODE: &str = "hook_schema_unavailable";

impl HookAdmissionError {
    /// The retryable `hook_schema_unavailable` error a report that opted in
    /// receives for a refusal caused only by an unreachable worker.
    #[must_use]
    pub fn retryable_error(&self) -> ProtocolError {
        ProtocolError::new(
            protocol::ErrorClass::Daemon,
            HOOK_SCHEMA_UNAVAILABLE_CODE,
            "the session's worker could not report its hook schema in time".to_owned(),
            Some("the session's worker is reconnecting; retry the report".to_owned()),
        )
    }
}

/// What the live worker of a session without a launch pin reports about its
/// journaled hook schema.
enum JournaledHookSchema {
    /// The worker journaled this schema.
    Journaled(&'static pohunek_worker_protocol::HookSchema),
    /// The worker answered without a schema this daemon knows, or the session
    /// has no live worker to ask.
    Absent,
    /// The worker could not be asked within the bound.
    Unavailable,
}

/// Logs the refusal of the hook report `operation` on session `id` at WARN.
fn log_hook_refusal(id: &SessionId, operation: &str, refusal: &HookAdmissionError) {
    match refusal {
        HookAdmissionError::Denied(denial) => warn!(
            name: "session.hook.report_refused",
            session_id = %id.0,
            operation,
            ?denial,
            "the hook report is refused by the session's hook schema"
        ),
        HookAdmissionError::SchemaUnavailable { bound } => warn!(
            name: "session.hook.report_refused",
            session_id = %id.0,
            operation,
            bound_ms = bound.as_millis(),
            "the hook report is refused: the worker's hook schema was unavailable after the bound"
        ),
        HookAdmissionError::UnknownSession => warn!(
            name: "session.hook.report_refused",
            session_id = %id.0,
            operation,
            "the hook report is refused: the registry neither holds nor is launching such a session"
        ),
    }
}

/// Why a callback of a session is not attributed to an agent.
#[derive(Debug)]
enum CallbackRefusal {
    /// The name resolves to no agent.
    Unresolved(ProtocolError),
    /// The name is the session's own runtime, and the session holds no
    /// definition of its launch pin because this daemon did not serve that
    /// source when it launched or adopted the session.
    UnservedPin(RuntimeRef),
}

/// An agent a callback names, resolved for one session.
struct SessionAgentResolution {
    agent: ResolvedAgent,
    /// The session's pinned definition the agent resolved against.
    pinned: Option<Arc<RuntimeDefinition>>,
    /// The registry snapshot, taken before the resolution, that every other
    /// runtime resolved through.
    registry: Arc<host::RuntimeRegistry>,
}

impl SessionAgentResolution {
    /// Whether a package change replaced a definition this resolution used:
    /// the session's pin, or the registry other runtimes resolve through.
    fn is_stale(&self, entry: &SessionEntry, registry: &Arc<host::RuntimeRegistry>) -> bool {
        !same_pin(entry.pinned.as_ref(), self.pinned.as_ref())
            || !Arc::ptr_eq(&self.registry, registry)
    }
}

/// Re-resolutions an active-agent report or a worker identity projection
/// attempts when package changes keep replacing the session's pin between its
/// resolution and its commit; each one needs a package transaction to finish
/// inside that window.
const MAX_STALE_REPORT_RESOLUTIONS: u32 = 3;

/// Whether `current` is still the pinned definition `resolved` captured.
fn same_pin(
    current: Option<&Arc<RuntimeDefinition>>,
    resolved: Option<&Arc<RuntimeDefinition>>,
) -> bool {
    match (current, resolved) {
        (Some(current), Some(resolved)) => Arc::ptr_eq(current, resolved),
        (None, None) => true,
        _ => false,
    }
}

/// What the runtime definitions say about a session's hook schema.
#[derive(Debug)]
enum HookSchemaLookup {
    /// The runtime declares this schema.
    Schema(&'static pohunek_worker_protocol::HookSchema),
    /// The runtime resolves and declares no integration.
    NoIntegration,
    /// The runtime or its pinned definition cannot be resolved.
    Unresolved(ProtocolError),
}

impl HookSchemaLookup {
    /// The schema, if one was found.
    fn schema(&self) -> Option<&'static pohunek_worker_protocol::HookSchema> {
        match self {
            Self::Schema(schema) => Some(schema),
            Self::NoIntegration | Self::Unresolved(_) => None,
        }
    }
}

/// Resolves the hook schema of a session of `agent_base` pinned by `pin` from
/// `runtimes` alone.
///
/// Startup adoption and the upgrade preflight both decide through this, so a
/// worker that journals no schema is validated with the same one.
fn runtime_hook_schema(
    runtimes: &crate::agent::host::RuntimeHost,
    agent_base: &RuntimeRef,
    pin: &crate::agent::host::LaunchPin,
) -> HookSchemaLookup {
    match runtimes.definition_for_pin(agent_base, pin) {
        Ok(definition) => definition
            .hook_schema()
            .map_or(HookSchemaLookup::NoIntegration, HookSchemaLookup::Schema),
        Err(error) => runtimes.legacy_hook_schema(pin).map_or(
            HookSchemaLookup::Unresolved(error),
            HookSchemaLookup::Schema,
        ),
    }
}

fn detector_config_for_resolved_agent(resolved: &ResolvedAgent) -> DetectorConfig {
    let origin = protocol::ManifestOrigin::ProfileOverride;
    let manifest = resolved.profile.as_ref().and_then(|p| p.manifest.clone());
    manifest.map_or_else(
        || DetectorConfig::for_definition(&resolved.definition),
        |manifest| DetectorConfig {
            manifest: Some(Arc::new(manifest.with_origin(origin))),
            input_readiness: resolved.input_readiness(),
            ..DetectorConfig::default()
        },
    )
}

impl SessionRegistry {
    /// Applies the test-only detector startup-grace override to a config a
    /// session detector starts with (M-TEST-UTIL).
    ///
    /// Only the value the registry was configured with decides; a production
    /// build carries no override and returns `config` unchanged.
    pub(super) fn apply_detector_startup_grace(&self, config: DetectorConfig) -> DetectorConfig {
        #[cfg(feature = "test-util")]
        {
            let mut config = config;
            if let Some(grace) = self.inner.config.detection_startup_grace {
                config.detection.startup_grace = grace;
            }
            config
        }
        #[cfg(not(feature = "test-util"))]
        {
            // The receiver only carries the override in the test-util build.
            let _ = self;
            config
        }
    }
}

/// Why a hook's claimed process-start identity was not confirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartIdentityRefusal {
    /// The claim names an identity but no pid.
    MissingPid,
    /// The process behind the pid started differently.
    Mismatch,
    /// No process runs under the pid.
    ProcessGone,
    /// The host could not read the process.
    Unreadable,
}

fn bind_report_process(
    entry: &SessionEntry,
    reported_pid: Option<Pid>,
    agent_base: &RuntimeRef,
    attested_start: Option<u64>,
) -> (Option<Pid>, Option<u64>) {
    if let Some(pid) = reported_pid {
        // PID-bearing hooks are exact claims. A start identity the daemon read
        // for the pid binds the claim to that process. Without one, procwatch's
        // observation supplies it; if procwatch has not observed the process
        // yet, keep the exact pid so the immediate rescan can either bind it or
        // release it instead of falling back to an ambiguous base-kind match.
        let start_identity = attested_start.or_else(|| {
            entry
                .observed_agents
                .iter()
                .find(|observed| observed.pid == pid && &observed.agent_base == agent_base)
                .map(|observed| observed.start_identity)
        });
        return (Some(pid), start_identity);
    }

    let mut matching = entry
        .observed_agents
        .iter()
        .filter(|observed| &observed.agent_base == agent_base)
        .map(|observed| (observed.pid, observed.start_identity));
    let Some(first) = matching.next() else {
        return (None, None);
    };
    if matching.next().is_none() {
        (Some(first.0), Some(first.1))
    } else {
        (None, None)
    }
}

fn clear_active_agent(
    entry: &mut SessionEntry,
    tombstone: ActiveAgentReport,
    turns: &TurnEvents,
) -> SessionInfo {
    entry.agent_left(turns);
    let activity_reported = entry
        .active_agent
        .as_ref()
        .is_some_and(|active| active.activity_reported);
    entry.last_agent_report = Some(tombstone);
    entry.active_agent = None;
    entry.info.active_agent = None;
    entry.info.active_agent_base = None;
    entry.info.active_agent_pid = None;
    entry.info.active_agent_session_id = None;
    entry.info.active_agent_session_path = None;
    if activity_reported || entry.info.state_source == StateSource::OscProgress {
        clear_activity(&mut entry.info);
        entry.info.state_source = StateSource::Process;
    }
    let default_detector_config = entry.default_detector_config.clone();
    send_detector_config(entry, default_detector_config);
    entry.info.updated_at = timestamp_now();
    entry.published_info()
}

/// How the active agent `entry.info` names became known, when the report
/// behind it is still the entry's.
fn active_agent_origin(entry: &SessionEntry) -> Option<ActiveAgentOrigin> {
    let report = entry.active_agent.as_ref()?;
    (entry.info.active_agent.as_deref() == Some(report.agent.as_str())).then_some(
        if report.observed {
            ActiveAgentOrigin::Observed
        } else {
            ActiveAgentOrigin::Reported
        },
    )
}

/// The program-status app a configuration's manifest opts in with.
fn program_status_app(config: &DetectorConfig) -> Option<&str> {
    config
        .manifest
        .as_deref()
        .and_then(crate::detect::Manifest::program_status)
        .map(crate::detect::ProgramStatusConfig::app)
}

fn send_detector_config(entry: &SessionEntry, mut config: DetectorConfig) {
    #[cfg(feature = "test-util")]
    if let Some(grace) = entry.detection_startup_grace {
        config.detection.startup_grace = grace;
    }
    config.launch_name.clone_from(&entry.launch_name);
    // Only the session's own runtime carries the version its launch probed; a
    // nested agent of another runtime has none, and its gate is waived.
    let own_runtime = program_status_app(&config)
        .is_some_and(|app| program_status_app(&entry.default_detector_config) == Some(app));
    config.runtime_version = own_runtime.then(|| entry.runtime_version.clone()).flatten();
    config.gate_waived = program_status_app(&config).is_some() && !own_runtime;
    // A repeated report of the same agent does not change how the detector
    // reads the session. Reconfiguring anyway would drop the held OSC 7501
    // record, and a Pi launch reports its first idle record before its
    // identity report reaches this path.
    if entry.detector_config.borrow().config == config {
        return;
    }
    let gate = config.authority_gate();
    if program_status_app(&config).is_some() {
        tracing::info!(
        target: "session.program_status.gate",
        session = %entry.info.id.0,
        runtime = %entry.info.agent_base,
        runtime_version = ?gate.runtime_version.map(|version| version.to_string()),
        authority_from = ?gate.authority_from.map(|version| version.to_string()),
        gate_open = gate.open,
        reason = gate.reason.as_str(),
        answer_probe = config.answers_program_status_probe(),
        "program-status authority gate reconfigured"
        );
    }
    let generation = entry
        .detector_config
        .borrow()
        .generation
        .checked_add(1)
        .expect("detector configuration generation must not exhaust u64");
    let _ = entry
        .detector_config
        .send_replace(DetectorConfigUpdate { generation, config });
}

fn report_is_current(
    current: Option<&ActiveAgentReport>,
    source: &str,
    agent: &str,
    seq: Option<u64>,
) -> bool {
    let Some(current) = current else {
        return true;
    };
    if current.source != source || current.agent != agent {
        return true;
    }
    report_seq_is_newer(current.seq, seq)
}

fn report_seq_is_newer(current: Option<u64>, incoming: Option<u64>) -> bool {
    match (current, incoming) {
        (Some(current), Some(incoming)) => incoming > current,
        (Some(_), None) => false,
        (None, _) => true,
    }
}

/// Whether a report of `transport` stamped `sequence` is newer than the last
/// accepted one.
///
/// A sequence is only compared with the high-water mark of its own transport
/// in its own runtime generation.
fn native_report_is_current(
    current: Option<&NativeIdentityReport>,
    worker_instance_id: &str,
    sequence: u64,
    transport: ReportTransport,
) -> bool {
    current.is_none_or(|current| current.admits(worker_instance_id, transport, sequence))
}

fn release_matches(
    current: &ActiveAgentReport,
    source: &str,
    agent: &str,
    seq: Option<u64>,
) -> bool {
    current.source == source && current.agent == agent && seq_is_current(current.seq, seq)
}

fn seq_is_current(current: Option<u64>, incoming: Option<u64>) -> bool {
    match (current, incoming) {
        (Some(current), Some(incoming)) => incoming >= current,
        (Some(_), None) => false,
        (None, _) => true,
    }
}

fn validate_agent_session_id(session_id: &SessionId, value: Option<&str>) -> Option<String> {
    value.and_then(|raw| match SessionRef::id(raw) {
        Ok(session_ref) => Some(session_ref.value().to_owned()),
        Err(err) => {
            debug!(
                session_id = %session_id.0,
                error = %err,
                "ignoring active-agent report with an invalid native session id"
            );
            None
        }
    })
}

fn validate_agent_session_path(session_id: &SessionId, value: Option<&str>) -> Option<String> {
    value.and_then(|raw| match SessionRef::path(raw) {
        Ok(session_ref) => Some(session_ref.value().to_owned()),
        Err(err) => {
            debug!(
                session_id = %session_id.0,
                error = %err,
                "ignoring active-agent report with an invalid native session path"
            );
            None
        }
    })
}

pub(super) fn session_not_found(id: &str) -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Runtime,
        "session_not_found",
        format!("session not found: {id}"),
        None,
    )
}

/// How the initial-input readiness wait of a create ended.
enum InitialInputReadiness {
    /// The agent showed an editable prompt; the prompt was written.
    Ready,
    /// The agent waits on a dialog that needs an answer (`blocked`
    /// activity at the timeout): only then is a create kept with a
    /// deferred prompt instead of rolled back. The initial observation
    /// stays open when this is returned, so the detector keeps publishing
    /// `input_ready`.
    Blocked,
    /// The agent showed no editable prompt in time.
    NotReady(ProtocolError),
    /// The daemon shut down before the wait ended.
    ShutDown(ProtocolError),
}

/// The non-kept refusal for a create whose agent waits on a dialog that
/// needs an answer (for example a hook-handshake runtime this change does
/// not keep yet): nothing was sent and the session was not kept.
fn blocked_readiness_error() -> ProtocolError {
    runtime_error(
        "session_input_not_ready",
        "the agent waits on a dialog that needs an answer (last activity: blocked); nothing was sent and the session was not kept, start the session without --input, answer the agent's dialog in it (`pohunek attach <session-id>`) and then send the input",
    )
}

/// The refusal for an operation that needs a running session.
///
/// A lost runtime keeps its own error, with the recovery it carries, whether
/// or not the session also ended.
fn not_running_refusal(id: &SessionId, entry: &SessionEntry) -> ProtocolError {
    match entry.info.runtime.as_ref() {
        Some(runtime) if runtime.state == RuntimeState::Lost => {
            unavailable_runtime_error(id, runtime.state, runtime.loss_reason.as_deref())
        }
        _ => session_not_running(id),
    }
}

fn session_not_running(id: &SessionId) -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Runtime,
        "session_not_running",
        format!("session is not running: {}", id.0),
        None,
    )
}

pub(super) fn session_external_read_only(id: &SessionId) -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Runtime,
        "session_external_read_only",
        format!(
            "session {} is an external observe-only agent and has no pohunek-owned PTY",
            id.0
        ),
        Some(
            "start the agent through pohunek to attach, send input, resize, or stop it".to_owned(),
        ),
    )
}

/// The refusal of a launch whose working directory does not exist. The hint
/// names the directory; the assistant working directory also names the
/// command that creates it.
fn launch_cwd_missing_error(cwd: &Path, assistant_workdir: Option<&Path>) -> ProtocolError {
    let mut hint = format!(
        "the working directory {} does not exist; nothing was started",
        cwd.display()
    );
    // `Path` equality compares components, so a `.` or a repeated or trailing
    // separator in the requested path still names the assistant directory. A
    // `..` is not folded: after a missing or symlinked component it is not the
    // lexical parent.
    if assistant_workdir == Some(cwd) {
        hint.push_str(
            "; `pohunek assistant` creates it (run `pohunek assistant setup` first if the assistant is not installed)",
        );
    }
    ProtocolError::new(
        ErrorClass::Runtime,
        "session_cwd_missing",
        format!("working directory does not exist: {}", cwd.display()),
        Some(hint),
    )
}

fn worker_error_to_protocol(err: WorkerError) -> ProtocolError {
    match err {
        unsupported @ WorkerError::AttachSnapshotUnsupported { .. } => ProtocolError::new(
            ErrorClass::Runtime,
            "attach_snapshot_unsupported",
            unsupported.to_string(),
            Some(
                "restart the session on the upgraded worker, or start a new session".to_owned(),
            ),
        ),
        WorkerError::Rejected {
            code: pohunek_worker_protocol::ControlCode::InputStalled,
            message,
            ..
        } => ProtocolError::new(
            ErrorClass::Runtime,
            "session_input_stalled",
            message,
            Some(
                "part of the input may already have reached the agent; inspect the session before resending"
                    .to_owned(),
            ),
        ),
        WorkerError::Rejected {
            code: pohunek_worker_protocol::ControlCode::LaunchCwdMissing,
            message,
            ..
        } => ProtocolError::new(
            ErrorClass::Runtime,
            "session_cwd_missing",
            message,
            Some(
                "the working directory does not exist; nothing was started".to_owned(),
            ),
        ),
        unanswered @ WorkerError::StopUnanswered { .. } => ProtocolError::new(
            ErrorClass::Runtime,
            "worker_operation_failed",
            unanswered.to_string(),
            Some(
                "the worker is not responding: inspect the session and retry the stop once the worker answers"
                    .to_owned(),
            ),
        ),
        other => runtime_error("worker_operation_failed", other.to_string()),
    }
}

/// Recovery of an operation refused because the session's worker predates the
/// worker-instance marker (`worker_marker_legacy`).
const LEGACY_WORKER_RECOVERY: &str = "the session's worker was started by a release before \
0.33.1, whose processes this daemon cannot attribute, so it is not managed and its end is not \
noticed; remove it with `pohunek session rm` and accept losing its runtime";

/// Refuses an operation on a runtime in `state`.
///
/// `reason` is the runtime's recorded loss reason. A worker refused for
/// `worker_marker_legacy` keeps the state's code; the message names the
/// reason and the error carries its recovery.
fn unavailable_runtime_error(
    id: &SessionId,
    state: RuntimeState,
    reason: Option<&str>,
) -> ProtocolError {
    let label = runtime_state_label(state);
    match reason {
        Some(reason) if reason == CODE_WORKER_MARKER_LEGACY => ProtocolError::new(
            ErrorClass::Runtime,
            unavailable_runtime_code(state),
            format!("session {} runtime is {label}: {reason}", id.0),
            Some(LEGACY_WORKER_RECOVERY.to_owned()),
        ),
        Some(_) | None => runtime_error(
            unavailable_runtime_code(state),
            format!("session {} runtime is {label}", id.0),
        ),
    }
}

/// The loss reason the entry's runtime records, if any.
fn runtime_loss_reason(entry: &SessionEntry) -> Option<String> {
    entry
        .info
        .runtime
        .as_ref()
        .and_then(|runtime| runtime.loss_reason.clone())
}

fn unavailable_runtime_code(state: RuntimeState) -> &'static str {
    match state {
        RuntimeState::Lost => "session_runtime_lost",
        RuntimeState::Conflict => "session_runtime_conflict",
        RuntimeState::Incompatible => "worker_protocol_incompatible",
        RuntimeState::Starting | RuntimeState::Reconnecting => "session_runtime_reconnecting",
        RuntimeState::Terminal => "session_not_running",
        RuntimeState::Live | RuntimeState::Unknown => "worker_operation_failed",
    }
}

/// Returns the state of an entry whose worker is unreachable but not proven
/// gone.
///
/// Such a worker may still own a live PTY: the daemon cannot stop it through
/// its control connection, only retire its recorded generation through the
/// supervisor. Terminal and lost runtimes have ended.
fn unreachable_live_state(entry: &SessionEntry) -> Option<RuntimeState> {
    match entry.runtime {
        RuntimeHandle::Unavailable(RuntimeState::Terminal | RuntimeState::Lost)
        | RuntimeHandle::Worker(_) => None,
        RuntimeHandle::Unavailable(state) => Some(state),
    }
}

/// Whether the caller's consent lets the removal of `entry` skip the identity
/// proof: a conflict whose record names no worker generation has no journal or
/// job to prove, so only the operator's explicit unconfirmed-cleanup consent
/// lets the record go, and the result says the proof was skipped.
/// A partial, malformed or foreign generation fixed at classification
/// (`generation_malformed`) is never skipped for as long as the entry
/// classified from that record stays in memory; the flag is not persisted.
fn conflict_without_generation_consented(
    entry: &SessionEntry,
    state: RuntimeState,
    cleanup: UnconfirmedCleanup,
) -> bool {
    state == RuntimeState::Conflict
        && entry.job.is_none()
        && !entry.generation_malformed
        && cleanup == UnconfirmedCleanup::Accept
}

/// Refuses the removal of an unreachable runtime its session cannot retire.
///
/// Retirement needs the generation the record names, and a conflict is
/// retirable only while it is ambiguous whether this session's own worker
/// still runs. Any other conflict means reconciliation found a job or worker
/// that is not the recorded generation's, which is never touched.
fn ensure_retirable(
    id: &SessionId,
    entry: &SessionEntry,
    state: RuntimeState,
) -> Result<(), ProtocolError> {
    let refusal = if entry.job.is_none() {
        "its record names no worker generation to retire"
    } else if state == RuntimeState::Conflict
        && entry
            .info
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.loss_reason.as_deref())
            != Some(crate::runtime::lifecycle::SUPERVISION_AMBIGUOUS)
    {
        "its job or worker is not proven to be the recorded generation's"
    } else {
        return Ok(());
    };
    Err(runtime_error(
        unavailable_runtime_code(state),
        format!(
            "session {} runtime is {} and {refusal}; stop its worker before removing the session",
            id.0,
            runtime_state_label(state)
        ),
    ))
}

fn runtime_state_label(state: RuntimeState) -> &'static str {
    match state {
        RuntimeState::Starting => "starting",
        RuntimeState::Live => "live",
        RuntimeState::Reconnecting => "reconnecting",
        RuntimeState::Terminal => "terminal",
        RuntimeState::Lost => "lost",
        RuntimeState::Conflict => "conflict",
        RuntimeState::Incompatible => "incompatible",
        RuntimeState::Unknown => "unknown",
    }
}

/// What ended the wait for a freshly spawned agent's input readiness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InitialInputWait {
    /// The detector reported the agent's input reader as ready.
    Ready,
    /// The readiness grace elapsed first.
    TimedOut,
    /// The daemon began shutting down first.
    ShutDown,
}

fn runtime_error(code: impl Into<String>, msg: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ErrorClass::Runtime, code, msg, None)
}

/// Builds the runtime host over the built-in runtimes and the package store at
/// `plugins_dir`.
///
/// An unsafe or uncreatable store directory fails startup instead of serving a
/// registry that silently lacks the installed packages; an unreadable
/// registry record inside a safe directory degrades to the built-in runtimes
/// with the fault reported by the host.
fn open_runtime_host(plugins_dir: &Path) -> Result<RuntimeHost, ProtocolError> {
    let store = host::PackageStore::open(plugins_dir).map_err(|error| {
        warn!(error = %error, "the runtime package store cannot be opened");
        runtime_error(
            "plugin_store_unavailable",
            "the runtime package store cannot be opened safely",
        )
    })?;
    runtime_host_over(store)
}

/// Builds the runtime host over the built-in runtimes and the already opened
/// package `store`.
pub(crate) fn runtime_host_over(store: host::PackageStore) -> Result<RuntimeHost, ProtocolError> {
    RuntimeHost::with_packages(
        host::BuiltinSource::from_host_environment(),
        host::PackageSource::new(store),
    )
    .map_err(|error| {
        warn!(error = %error, "the built-in runtime registry is invalid");
        runtime_error(
            "runtime_registry_invalid",
            "the built-in runtime registry is invalid",
        )
    })
}

fn validate_observation_config(config: &SessionRegistryConfig) -> Result<(), ProtocolError> {
    let hard_wait_ceiling = Duration::from_millis(u64::from(protocol::MAX_SESSION_WAIT_MS));
    let turn_wait_ceiling = Duration::from_millis(u64::from(protocol::MAX_SESSION_WAIT_TURN_MS));
    let invalid = config.observation_output_bytes == 0
        || config.observation_output_bytes > protocol::MAX_SESSION_OUTPUT_BYTES
        || config.observation_output_wait.is_zero()
        || config.observation_output_wait > hard_wait_ceiling
        || config.placement_check_interval.is_zero()
        || config.placement_check_interval > MAX_PLACEMENT_CHECK_INTERVAL
        || config.session_wait.is_zero()
        || config.session_wait > hard_wait_ceiling
        || config.observation_screen_rows == 0
        || config.observation_screen_cols == 0
        || config.observation_screen_bytes == 0
        || config.observation_screen_bytes > protocol::MAX_SESSION_SCREEN_RESPONSE_BYTES
        || config.observation_screen_links > pohunek_terminal::MAX_SCREEN_LINKS
        || config.observation_screen_link_bytes == 0
        || config.observation_screen_link_bytes > pohunek_terminal::MAX_LINK_URL_BYTES
        || config.observation_global_waiters == 0
        || config.observation_session_waiters == 0
        || config.observation_session_waiters > config.observation_global_waiters
        || config.turn_wait_default.is_zero()
        || config.turn_wait_default > config.turn_wait_max
        || config.turn_wait_max > turn_wait_ceiling
        || config.turn_global_waiters == 0
        || config.turn_session_waiters == 0
        || config.turn_session_waiters > config.turn_global_waiters
        || config.turn_event_capacity == 0;
    if invalid {
        return Err(ProtocolError::new(
            ErrorClass::Configuration,
            "observation_limits_invalid",
            "daemon observation limits are zero, exceed protocol bounds, or conflict",
            Some("fix the daemon observation configuration and restart".to_owned()),
        ));
    }
    Ok(())
}

fn timestamp_now() -> String {
    now_rfc3339()
}

fn preserve_newer_updated_at(existing: &str, replacement: &mut String) {
    let existing_time = OffsetDateTime::parse(existing, &Rfc3339);
    let replacement_time = OffsetDateTime::parse(replacement, &Rfc3339);
    if matches!(
        (existing_time, replacement_time),
        (Ok(existing_time), Ok(replacement_time)) if existing_time > replacement_time
    ) {
        replacement.clear();
        replacement.push_str(existing);
    }
}

fn preserve_durable_worker_metadata(existing: &SessionRecord, replacement: &mut SessionRecord) {
    replacement
        .info
        .subagents
        .clone_from(&existing.info.subagents);
    replacement
        .info
        .background
        .clone_from(&existing.info.background);
    replacement
        .info
        .active_agent
        .clone_from(&existing.info.active_agent);
    replacement
        .info
        .active_agent_base
        .clone_from(&existing.info.active_agent_base);
    replacement.info.active_agent_pid = existing.info.active_agent_pid;
    replacement
        .info
        .active_agent_session_id
        .clone_from(&existing.info.active_agent_session_id);
    replacement
        .info
        .active_agent_session_path
        .clone_from(&existing.info.active_agent_session_path);
    replacement.active_agent_origin = existing.active_agent_origin;
    let preserved_launch = preserve_durable_launch_identity(
        existing,
        &mut replacement.info,
        replacement.native_identity_ordering.is_some(),
    );
    if preserved_launch {
        match (replacement.recovery.as_mut(), existing.recovery.as_ref()) {
            (Some(replacement), Some(existing)) => {
                replacement
                    .native_session_id
                    .clone_from(&existing.native_session_id);
                replacement
                    .native_session_path
                    .clone_from(&existing.native_session_path);
                replacement.native_reference_provenance = existing.native_reference_provenance;
            }
            (None, Some(existing)) => replacement.recovery = Some(existing.clone()),
            _ => {}
        }
    }
    crate::store::preserve_newer_native_identity(existing, replacement);
    preserve_newer_updated_at(&existing.info.updated_at, &mut replacement.info.updated_at);
}

fn preserve_durable_transition_metadata(
    existing: &SessionRecord,
    replacement: &mut SessionEntry,
    policy: RuntimeMetadataPolicy,
) {
    // Active identity is intentionally not copied from storage: terminal
    // transitions must clear it, while live transitions retain the richer
    // in-memory report needed for ordering and later process validation.
    for durable in &existing.info.subagents {
        match replacement
            .info
            .subagents
            .iter_mut()
            .find(|current| current.provider == durable.provider && current.id == durable.id)
        {
            Some(current) if durable.revision > current.revision => current.clone_from(durable),
            Some(_) => {}
            None => replacement.info.subagents.push(durable.clone()),
        }
    }
    let _ = preserve_durable_launch_identity(
        existing,
        &mut replacement.info,
        replacement.last_native_report.is_some(),
    );
    if policy == RuntimeMetadataPolicy::Terminal {
        terminalize_running_subagents(&mut replacement.info.subagents, current_time_millis());
        replacement.info.background = None;
    } else {
        sort_subagents(&mut replacement.info.subagents);
    }
    preserve_newer_updated_at(&existing.info.updated_at, &mut replacement.info.updated_at);
}

fn preserve_durable_launch_identity(
    existing: &SessionRecord,
    replacement: &mut SessionInfo,
    replacement_has_ordering: bool,
) -> bool {
    if existing.native_identity_ordering.is_some() || replacement_has_ordering {
        return false;
    }
    replacement
        .native_session_id
        .clone_from(&existing.info.native_session_id);
    replacement
        .native_session_path
        .clone_from(&existing.info.native_session_path);
    true
}

fn current_time_millis() -> u64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    u64::try_from(millis).unwrap_or(u64::MAX)
}

/// The runtime identity a session event carries: the worker instance and the
/// generation of the runtime the session holds.
fn event_runtime(info: &SessionInfo) -> Option<SessionRuntimeIdentity> {
    let runtime = info.runtime.as_ref()?;
    SessionRuntimeIdentity::new(
        runtime.worker_instance_id.clone()?,
        runtime.runtime_generation,
    )
    .ok()
}

fn terminalize_running_subagents(subagents: &mut [SubagentInfo], occurred_at_ms: u64) {
    let mut revision = subagents
        .iter()
        .map(|subagent| subagent.revision.get())
        .max()
        .unwrap_or(0);
    for subagent in subagents
        .iter_mut()
        .filter(|subagent| subagent.lifecycle == SubagentLifecycle::Running)
    {
        revision = revision.saturating_add(1);
        subagent.lifecycle = SubagentLifecycle::Lost;
        subagent.activity = None;
        subagent.revision = SubagentRevision::new(revision);
        subagent.updated_at_ms = occurred_at_ms;
        subagent.finished_at_ms = Some(occurred_at_ms);
    }
    sort_subagents(subagents);
}

fn sort_subagents(subagents: &mut [SubagentInfo]) {
    subagents.sort_by(|left, right| {
        let left_terminal = left.lifecycle != SubagentLifecycle::Running;
        let right_terminal = right.lifecycle != SubagentLifecycle::Running;
        left_terminal
            .cmp(&right_terminal)
            .then_with(|| right.started_at_ms.cmp(&left.started_at_ms))
            .then_with(|| left.provider.as_wire().cmp(right.provider.as_wire()))
            .then_with(|| left.id.cmp(&right.id))
    });
}

/// Resolves the worker roots of a test registry.
///
/// Roots the config does not name are fresh directories; the third value owns
/// them and must live as long as the registry.
#[cfg(test)]
fn owned_test_worker_roots(
    config: &SessionRegistryConfig,
) -> (PathBuf, PathBuf, Vec<tempfile::TempDir>) {
    let mut owned = Vec::new();

    // State root (journals) has no path-length limit, so it can keep sharing
    // the metadata store's temp directory when the caller did not override
    // it explicitly.
    let state_base = config.store_path.as_ref().map_or_else(
        || {
            let dir = pohunek_test_support::tempdir_with_prefix("pohunek-daemon-worker-test-")
                .expect("create the worker state base");
            let path = dir.path().to_path_buf();
            owned.push(dir);
            path
        },
        |store| {
            store
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("worker-test")
        },
    );

    // The runtime root holds the worker's Unix domain socket
    // (`<runtime_root>/<session_id>/control.sock`), whose path is bound by
    // `sun_path` (108 bytes on Linux, 104 on Darwin). The metadata store's temp
    // directory embeds a test tag plus a 19-digit nanosecond timestamp and
    // routinely overflows that budget for longer tags, so -- unlike the
    // state root -- the default runtime root always uses a short, unique
    // path directly under the fixture temp root, independent of `store_path`.
    let runtime_root = config.worker_runtime_root.clone().unwrap_or_else(|| {
        let dir = pohunek_test_support::tempdir_with_prefix("pw-")
            .expect("create the worker runtime root");
        let path = dir.path().to_path_buf();
        owned.push(dir);
        path
    });
    let state_root = config
        .worker_state_root
        .clone()
        .unwrap_or_else(|| state_base.join("state"));
    (runtime_root, state_root, owned)
}

/// Supervision retry delay of the scenarios that wait for a background retry
/// pass. Other scenarios keep `SUPERVISION_RETRY_INITIAL`, so a retry cannot
/// run inside their explicit steps.
#[cfg(test)]
const TEST_SUPERVISION_RETRY_INITIAL: Duration = Duration::from_millis(25);

/// Supervision inputs for the in-process test launcher.
///
/// The in-process launcher serves the generation named by the service ID and
/// never runs the definition's executable, so the definition only has to
/// satisfy the job contract.
#[cfg(test)]
fn test_supervision(runtime_root: &Path, state_root: &Path) -> SupervisionConfig {
    /// Sweep grace of the unit-test fixtures.
    ///
    /// The sweep waits this long for a process it cannot attribute before it
    /// leaves a cleanup unconfirmed, and every refused sweep of a scripted host
    /// waits it out in real time. A few hundred milliseconds is far above the
    /// scripted hosts' response time and short enough to keep those scenarios
    /// quick; the production default is `DEV_SWEEP_GRACE`.
    const TEST_SWEEP_GRACE: Duration = Duration::from_millis(300);
    let mut supervision = crate::runtime::SubprocessWorkerEnvironment {
        runtime_home: runtime_root.to_path_buf(),
        state_home: state_root.to_path_buf(),
        data_home: state_root.to_path_buf(),
        config_home: state_root.to_path_buf(),
        cache_home: state_root.to_path_buf(),
        home: state_root.to_path_buf(),
        daemon_socket: runtime_root.join("test-daemon.sock"),
    }
    .supervision(PathBuf::from("/nonexistent/pohunek-sessiond"))
    .with_environment_source(crate::test_support::thread_environment_source());
    supervision.sweep_grace = TEST_SWEEP_GRACE;
    supervision
}

#[cfg(test)]
mod tests;

/// The refusal of a launch whose secret slot names a variable the launch itself
/// sets. The slot is the owner's own profile key, so it is named; no value is.
fn secret_slot_collision(profile: &str, slot: &str) -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Runtime,
        "invalid_profile",
        format!("invalid agent profile '{profile}': secret_env name '{slot}' is set by the runtime's launch itself"),
        None,
    )
}
