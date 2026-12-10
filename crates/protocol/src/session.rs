//! Typed session lifecycle payloads.
//!
//! The generic request, response, and event envelopes still carry opaque JSON
//! values. These shared types define the JSON shape both sides should use inside
//! those values for session lifecycle methods and events.

use std::{collections::BTreeMap, path::PathBuf};

use base64::prelude::{Engine as _, BASE64_STANDARD};
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

use crate::{
    envelope::StateSource, ActivityRevision, BackgroundRevision, OutputOffset, PackageDigest,
    ProcessStartIdentity, ProtocolError, ReportSequence, RuntimeGeneration, RuntimeRef,
    SessionSecretEnv, SubagentRevision, TerminalWatermark, MAX_SESSION_ID_BYTES,
    MAX_SESSION_OUTPUT_BYTES, MAX_SESSION_READ_LINES, MAX_SESSION_SEARCH_HITS,
    MAX_SESSION_SEARCH_HITS_PER_SESSION, MAX_SESSION_SEARCH_PATTERN_BYTES,
    MAX_SESSION_SEARCH_TARGETS, MAX_SESSION_SEARCH_TIMEOUT_MS, MAX_SESSION_WAIT_MS,
    MAX_WORKER_INSTANCE_ID_BYTES,
};

/// Current detected agent activity within a running session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AgentActivity.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum AgentActivity {
    /// The agent is actively processing work.
    Working,
    /// The agent is waiting for user input or approval.
    Blocked,
    /// The agent is running but not currently producing work.
    Idle,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(AgentActivity);

/// Closed reason class of a turn that ended on a provider error.
///
/// The classes are deliberately few and stable: a provider's error text is
/// never on the wire, so a manager can route on the class alone. A class a
/// newer daemon sends decodes as [`Self::Unknown`] through the tolerant client
/// path; the daemon never holds one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AgentErrorClass.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum AgentErrorClass {
    /// Authentication or authorization failed: a rejected, expired or missing
    /// credential (HTTP 401/403 and the provider's auth error names).
    Credential,
    /// The provider's rate, quota or usage limit stopped the turn (HTTP 429).
    RateLimit,
    /// The provider was overloaded or unavailable (HTTP 502/503/504/529, an
    /// upstream or gateway error).
    Overloaded,
    /// Any other failure the closed classes do not name.
    Other,
    /// A value a newer daemon sent that this build does not know.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(AgentErrorClass);

impl AgentErrorClass {
    /// Returns the stable wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Credential => "credential",
            Self::RateLimit => "rate_limit",
            Self::Overloaded => "overloaded",
            Self::Other => "other",
            Self::Unknown => "unknown",
        }
    }
}

/// A turn that ended on a provider error, as one session condition.
///
/// [`Self::at_ms`] is the millisecond Unix timestamp at which the program or an
/// admitted provider hook reported the failure. The condition clears on the next
/// turn; a completed turn after it never keeps a stale error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AgentErrorCondition.ts"))]
pub struct AgentErrorCondition {
    /// Closed reason class, never the provider's message.
    pub class: AgentErrorClass,
    /// Millisecond Unix timestamp of the report.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub at_ms: u64,
}

/// What a blocked agent waits for, as the agent reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "BlockedKind.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum BlockedKind {
    /// A permission prompt: a tool call, a plan or a safety check awaits approval.
    Permission,
    /// A question to the owner, including an MCP elicitation.
    Question,
    /// An authentication step.
    Auth,
    /// The program's status record reported `blocked` without naming what it
    /// waits for.
    Unspecified,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(BlockedKind);

impl BlockedKind {
    /// Returns the stable wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Question => "question",
            Self::Auth => "auth",
            Self::Unspecified => "unspecified",
            Self::Unknown => "unknown",
        }
    }
}

/// Lifecycle of one provider-managed subagent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SubagentLifecycle.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SubagentLifecycle {
    /// The provider reports that the subagent is still running.
    Running,
    /// The provider reports a successful completion.
    Completed,
    /// The provider reports an unsuccessful completion.
    Failed,
    /// The provider reports an explicit cancellation.
    Cancelled,
    /// The owning runtime ended before the provider reported completion.
    Lost,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(SubagentLifecycle);

/// Sanitized durable state for one provider-managed subagent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SubagentInfo.ts"))]
pub struct SubagentInfo {
    /// Provider-native identifier used only to correlate lifecycle hooks.
    pub id: String,
    /// Parent provider-native identifier for a nested subagent, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub parent_id: Option<String>,
    /// Provider that owns this subagent.
    pub provider: RuntimeRef,
    /// Provider-defined subagent type, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub agent_type: Option<String>,
    /// Current lifecycle state.
    pub lifecycle: SubagentLifecycle,
    /// Current coarse activity while the subagent is running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub activity: Option<AgentActivity>,
    /// Worker-owned monotonic revision for stale-event rejection.
    pub revision: SubagentRevision,
    /// Millisecond Unix timestamp of the first accepted start hook.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub started_at_ms: u64,
    /// Millisecond Unix timestamp of the latest accepted transition.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub updated_at_ms: u64,
    /// Millisecond Unix timestamp of the terminal transition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub finished_at_ms: Option<u64>,
}

/// Closed kind of one background task reported by the provider.
///
/// Values mirror the provider's own task `type` strings. Any other provider
/// string maps to [`Self::Other`] with the string kept in
/// [`BackgroundItem::provider_kind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "BackgroundKind.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum BackgroundKind {
    /// A provider subagent. Its lifecycle is also tracked in [`SubagentInfo`].
    Subagent,
    /// A provider workflow run.
    Workflow,
    /// A backgrounded local shell command.
    Shell,
    /// A watch that runs as a local shell (for example a `Monitor` tool wait).
    Monitor,
    /// A task of an MCP server.
    McpTask,
    /// A teammate agent.
    Teammate,
    /// A provider memory consolidation task.
    Dream,
    /// A provider auto-mode scan.
    AutoModeScan,
    /// A provider memory import.
    MemoryImport,
    /// A cloud session.
    CloudSession,
    /// A provider task type this protocol does not name; see
    /// [`BackgroundItem::provider_kind`]. A kind a newer daemon defines also
    /// decodes to it on the client.
    Other,
}

crate::tolerant_enum!(BackgroundKind => Other);

/// Lifecycle of one background task as reported by the provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "BackgroundStatus.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum BackgroundStatus {
    /// The provider reports the task as running.
    Running,
    /// The provider reports the task as queued or waiting to start.
    Pending,
    /// The provider reports a status this protocol does not name. A status a
    /// newer daemon defines also decodes to it on the client.
    Other,
}

crate::tolerant_enum!(BackgroundStatus => Other);

/// Sanitized state of one background task in a [`SessionBackground`] snapshot.
///
/// No command argument, prompt or other free text beyond the bounded `label`
/// and `program` is ever carried here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "BackgroundItem.ts"))]
pub struct BackgroundItem {
    /// Provider-native task identifier. For subagent items it matches
    /// [`SubagentInfo::id`], so clients can join the two.
    pub id: String,
    /// Closed task kind.
    pub kind: BackgroundKind,
    /// Provider task type string, present only when [`Self::kind`] is
    /// [`BackgroundKind::Other`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub provider_kind: Option<String>,
    /// Current provider-reported status.
    pub status: BackgroundStatus,
    /// Provider-defined subagent type, present for subagent items when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub agent_type: Option<String>,
    /// Sanitized, bounded human-readable description of the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub label: Option<String>,
    /// Program name of a shell task (for example `cargo`), never its
    /// arguments or the full command line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub program: Option<String>,
    /// Millisecond Unix timestamp of pohunek's first observation of this task.
    ///
    /// This is not the task's start time: the provider does not report one, so
    /// the task started at or before this instant.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub first_seen_ms: u64,
    /// Millisecond Unix timestamp of the latest snapshot that listed this task.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub last_seen_ms: u64,
}

/// Latest background-task snapshot reported for one session runtime.
///
/// The snapshot is replaced wholesale on every change. It is cleared when the
/// runtime ends or the agent session restarts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionBackground.ts"))]
pub struct SessionBackground {
    /// Monotonic revision of this snapshot; a new revision accompanies every
    /// change, including an age refresh with identical items.
    pub revision: BackgroundRevision,
    /// Millisecond Unix timestamp at which the worker observed this snapshot.
    /// Clients render the snapshot age from it.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub observed_at_ms: u64,
    /// Background tasks listed by the snapshot, in provider order.
    pub items: Vec<BackgroundItem>,
}

impl AgentActivity {
    /// Returns the stable wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Idle => "idle",
            Self::Unknown => "unknown",
        }
    }
}

/// Source of the current working-directory value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "CwdSource.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum CwdSource {
    /// Captured at session launch or resume.
    Launch,
    /// Read from the focus process through procwatch.
    Procwatch,
    /// Reported by OSC 7 terminal output.
    Osc7,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(CwdSource);

impl CwdSource {
    /// Returns the stable wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Launch => "launch",
            Self::Procwatch => "procwatch",
            Self::Osc7 => "osc7",
            Self::Unknown => "unknown",
        }
    }
}

/// Where the branch of a worktree session comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "BranchSource.ts"))]
#[serde(rename_all = "snake_case")]
pub enum BranchSource {
    /// Use the local branch when it exists, else create it from the base.
    Local,
    /// Fetch `origin/<branch>` and build the worktree from that commit,
    /// fast-forwarding a local branch that is behind it.
    Remote,
}

/// Resolution of a local branch that has diverged from its remote namesake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "OnDiverged.ts"))]
#[serde(rename_all = "snake_case")]
pub enum OnDiverged {
    /// Keep the local head as `backup/<branch>-<short-sha>`, then reset the
    /// branch to the remote head.
    BackupReset,
}

/// Request to fetch one extra ref into a worktree session without checking
/// it out. Sent as `SessionNewParams.fetch_ref`; requires `branch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "FetchRefRequest.ts"))]
pub struct FetchRefRequest {
    /// Full ref on `origin` the daemon fetches: must start with `refs/` and
    /// must pass `git check-ref-format`.
    pub source_ref: String,
    /// Full commit id the fetched ref must peel to, lowercase hex, 40 or 64
    /// digits.
    pub commit: String,
}

/// The ref a `session.new` worktree create fetched and pinned in the source
/// repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "FetchedRef.ts"))]
pub struct FetchedRef {
    /// Daemon-chosen ref the commit was fetched to:
    /// `refs/pohunek/sessions/<session_id>/fetched`.
    #[serde(rename = "ref")]
    #[cfg_attr(feature = "ts", ts(rename = "ref"))]
    pub fetched_ref: String,
    /// The requested source ref, as sent.
    pub source_ref: String,
    /// The requested commit, as sent.
    pub commit: String,
}

/// The commit a `session.new` worktree was built from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "WorktreeSource.ts"))]
pub struct WorktreeSource {
    /// `origin/<branch>` when the worktree starts at the fetched remote head,
    /// `refs/heads/<branch>` when it starts at a local head that is ahead of it.
    #[serde(rename = "ref")]
    #[cfg_attr(feature = "ts", ts(rename = "ref"))]
    pub source_ref: String,
    /// Commit the worktree was created at.
    pub commit: String,
    /// The previous local head, when the local branch was fast-forwarded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub fast_forwarded_from: Option<String>,
    /// The ref (without `refs/heads/`) that keeps the previous local head, when
    /// a diverged branch was reset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub backup_ref: Option<String>,
}

/// Parameters for `session.new`.
///
/// The daemon fingerprints a keyed request (`client_request_id`) from these
/// fields, so a new field must leave the fingerprint unchanged when unset, or
/// the fingerprint version must change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionNewParams.ts"))]
pub struct SessionNewParams {
    /// Agent profile name to start.
    pub agent: String,
    /// Owner-set display name for the session. Cosmetic only: it never affects
    /// targeting or resume, and `None` leaves the session showing its id. The
    /// daemon trims it and rejects an over-long name and one holding a control,
    /// separator or format character (for example a bidirectional override).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub name: Option<String>,
    /// Working directory for the session. If omitted, the daemon chooses one.
    ///
    /// For an in-place session (no `branch`) it is the directory the session
    /// starts in when it is an absolute path of an existing directory on the
    /// daemon's host. With `project` or `repo` anything else fails with
    /// `bad_request`; without them the project is detected from it. A daemon
    /// advertises that it honors it as `session_new_cwd_supported`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub cwd: Option<PathBuf>,
    /// Initial terminal width in columns.
    pub cols: u16,
    /// Initial terminal height in rows.
    pub rows: u16,
    /// Project to run in, by `<id|label>` reference (see `docs/design/projects.md`).
    /// The daemon resolves it against **its own** project store and turns it into a
    /// host-local checkout, so the reference itself carries no filesystem path;
    /// the only path sent next to it is an explicit absolute `cwd`, which the
    /// target host resolves. With `branch` it picks the worktree's
    /// source repository (the project's `repo_root`); without `branch` the agent
    /// runs in-place, in `cwd` when one is given and otherwise in that checkout.
    /// Takes precedence over `cwd` auto-detection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub project: Option<String>,
    /// Git repository to bind a dedicated worktree for. When set together with
    /// `branch`, the daemon creates/binds one worktree per
    /// `(session, repository, branch)` and launches the agent inside it instead
    /// of in `cwd` (see `docs/architecture.md` "Projects and Worktree Isolation"). `repo`
    /// and `branch` must be supplied together.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub repo: Option<PathBuf>,
    /// Branch to check out in the bound worktree. Requires `repo`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub branch: Option<String>,
    /// Base branch the worktree's branch is created from. When the named base
    /// branch is missing the daemon falls back to the repository's default
    /// branch and records a non-fatal warning. Requires `repo` + `branch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub base_branch: Option<String>,
    /// Where `branch` comes from. Absent or `local` checks out an existing
    /// local branch as it is; `remote` fetches `origin/<branch>` first and
    /// builds the worktree from it (see [`BranchSource`]). `remote` requires
    /// `branch` and excludes `base_branch`. A daemon that predates the option
    /// ignores it, so a client must not send it to one (the N-1 client adapter
    /// refuses it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub branch_source: Option<BranchSource>,
    /// What to do when a `remote` branch has diverged from its local namesake.
    /// Absent refuses with `branch_diverged`. Requires `branch_source: remote`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub on_diverged: Option<OnDiverged>,
    /// Initial text to inject into the freshly spawned PTY in the same
    /// `session.new` round-trip. The daemon applies the same agent-specific
    /// submit framing used by `session.input`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub input: Option<String>,
    /// Wait through the host's full reader startup grace before injecting
    /// `input`. Omission keeps a shorter bound for clients whose response
    /// deadline cannot accommodate a longer silent startup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub extended_input_ready_wait: Option<bool>,
    /// Acknowledge the initial `input` like a waited `session.input` with
    /// `until: [working]`: the daemon waits up to this many milliseconds
    /// (`1..=MAX_SESSION_WAIT_MS`) for `working` activity after the submit and
    /// reports the outcome as [`SessionNewResult::prompt_delivered`]. Requires
    /// `input`. A daemon that does not advertise
    /// `HostCapabilities::session_new_input_ack_supported` ignores the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub input_ack_timeout_ms: Option<u32>,
    /// Secret environment variables for the agent process: variable name to
    /// value. The profile's `secret_env` key declares the names a caller may
    /// fill and every declared name is required; values are never listed,
    /// persisted or logged. A daemon that does not advertise
    /// `HostCapabilities::session_new_secret_env_supported` would drop the field
    /// silently, so a client checks the flag before sending it.
    #[serde(default, skip_serializing_if = "SessionSecretEnv::is_unset")]
    #[cfg_attr(feature = "ts", ts(optional, type = "Record<string, string>"))]
    pub secret_env: SessionSecretEnv,
    /// Owner-controlled metadata for the session. Must not contain secrets.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    /// Idempotency key of the request: 1..=[`MAX_CLIENT_REQUEST_ID_BYTES`]
    /// bytes of `[A-Za-z0-9._:-]`, scoped to the daemon.
    ///
    /// The daemon persists the key with the session it creates. A later
    /// `session.new` with the same key and the same parameters returns that
    /// session with [`SessionNewResult::replayed`] instead of creating another;
    /// the same key with other parameters fails with `session_request_conflict`,
    /// and a key whose create has not settled fails with
    /// `session_request_in_progress`. A removed session frees its key, and so
    /// does a create that was rolled back. A daemon that does not advertise
    /// `HostCapabilities::session_new_request_id_supported` would drop the field
    /// silently, so a client checks the flag before sending it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub client_request_id: Option<String>,
    /// The digest of the context package whose files the session reads by
    /// path, as `assistant.materialize` reports it in `content_hash`.
    ///
    /// The daemon accepts it only for an installed, enabled package of the
    /// assistant context package id whose root verifies, and otherwise fails
    /// with `assistant_package_missing` before anything is created. It records
    /// the digest with the session, so `package.uninstall` refuses the digest
    /// while the session is live, lost or resumable. A daemon that does not
    /// advertise `HostCapabilities::session_new_context_pin_supported` would
    /// drop the field silently and leave the files unpinned, so a client checks
    /// the flag before sending it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub context_package_digest: Option<PackageDigest>,
    /// An extra ref to fetch into the worktree's repository without checking
    /// it out, pinned under
    /// `refs/pohunek/sessions/<session_id>/fetched`. Requires `branch`. The
    /// daemon fetches `fetch_ref.source_ref` from `origin` into that ref and
    /// checks that it peels to `fetch_ref.commit` before the worktree is
    /// bound; the commit must already exist on `origin` (nothing is uploaded).
    /// A daemon that does not advertise
    /// `HostCapabilities::session_new_fetch_ref_supported` would drop the
    /// field silently, so a client checks the flag before sending it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub fetch_ref: Option<FetchRefRequest>,
    /// The choice to launch for each named option of the agent profile:
    /// option id to choice id, at most
    /// [`MAX_PROFILE_OPTIONS`](crate::MAX_PROFILE_OPTIONS) entries. An option
    /// the map does not name takes its default; the values each choice adds
    /// to the launch stay in the profile file. A daemon that does not
    /// advertise `HostCapabilities::session_new_agent_options_supported` would
    /// drop the field silently and launch every default, so a client checks
    /// the flag before sending it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<BTreeMap<String, String>>"))]
    pub agent_options: BTreeMap<String, String>,
    /// Skip the in-repo hook layer (`.pohunek/hooks/<event>` and the legacy
    /// `.pohunek/setup`) for every lifecycle hook of the session, for its
    /// whole life: create, session, agent-state and remove events. The
    /// host-global layer still runs. The session also runs none of git's own
    /// hooks (the hooks directory and the hooks the configuration names,
    /// `hook.<name>.command`) and no fsmonitor hook. The daemon's git commands
    /// for it take `core.hooksPath=/dev/null` and `core.fsmonitor=false` and
    /// turn every configured hook and filter driver off (its session diff also
    /// takes `--no-textconv`). The agent and the host-global hook scripts get
    /// the two settings and the off settings of the configured hooks they see
    /// as more `GIT_CONFIG_COUNT` pairs; their own git still applies filter
    /// drivers. An agent environment that sets `GIT_CONFIG_PARAMETERS` or a
    /// non-numeric `GIT_CONFIG_COUNT`, or in which git cannot list the
    /// configured hooks, fails the start with `git_hooks_env_conflict`. When
    /// `hooks.required` names an event the host-global layer has no script for,
    /// the create fails with `hook_required_skipped` before anything runs. A
    /// later session in the same checkout does not inherit the switch.
    /// Recorded as [`SessionInfo::skip_repo_hooks`]. A daemon that does not
    /// advertise `HostCapabilities::session_new_skip_repo_hooks_supported`
    /// would drop the field silently and run the repository's hooks, so a
    /// client checks the flag before sending it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<bool>"))]
    pub skip_repo_hooks: bool,
}

/// Most bytes a [`SessionNewParams::client_request_id`] may hold.
pub const MAX_CLIENT_REQUEST_ID_BYTES: usize = 128;

/// Reserved metadata key that isolates a session's descendants from attention.
///
/// Setting `pohunek.attention.children` to [`ATTENTION_CHILDREN_ISOLATE`] on a
/// session stops the attention of its descendants (reachable through
/// [`SessionInfo::spawned_by`] links) from reaching the flagged session or the
/// owner: no inbox record, no parent roll-up, no `Needs you` entry, no tray
/// count and no owner notification. The flagged session itself is unaffected.
pub const ATTENTION_CHILDREN_METADATA_KEY: &str = "pohunek.attention.children";
/// The only accepted value of [`ATTENTION_CHILDREN_METADATA_KEY`].
///
/// Any other value for the key is refused with `bad_request`; clearing the key
/// unsets the flag.
pub const ATTENTION_CHILDREN_ISOLATE: &str = "isolate";

/// Whether `id` is a valid [`SessionNewParams::client_request_id`]:
/// 1..=[`MAX_CLIENT_REQUEST_ID_BYTES`] bytes of `[A-Za-z0-9._:-]`.
#[must_use]
pub fn is_valid_client_request_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_CLIENT_REQUEST_ID_BYTES
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-'))
}

/// Parameters for `session.resume`.
///
/// A bare session id is the original shape and stays valid; the object form
/// adds the owner's decision on a changed host profile. A bare id serializes
/// back as a bare id, so a client that does not request the override keeps
/// speaking the shape every daemon of the protocol window understands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionResumeParams.ts"))]
#[serde(untagged)]
pub enum SessionResumeParams {
    /// The session to resume, refusing a changed host profile.
    Id(SessionId),
    /// The session to resume with an explicit decision on a changed profile.
    Options {
        /// The session to resume.
        session_id: SessionId,
        /// Relaunch under the session's current host profile although it
        /// changed since the session was launched, or never recorded a
        /// revision. Accepted from the local owner only; the resumed session
        /// freezes the current revision.
        #[serde(default)]
        accept_profile_change: bool,
    },
}

impl SessionResumeParams {
    /// Parameters resuming `session_id`, in the shortest wire shape that
    /// carries `accept_profile_change`.
    #[must_use]
    pub fn new(session_id: SessionId, accept_profile_change: bool) -> Self {
        if accept_profile_change {
            Self::Options {
                session_id,
                accept_profile_change,
            }
        } else {
            Self::Id(session_id)
        }
    }

    /// The session to resume.
    #[must_use]
    pub fn session_id(&self) -> &SessionId {
        match self {
            Self::Id(session_id) | Self::Options { session_id, .. } => session_id,
        }
    }

    /// Whether the request asks to relaunch under a changed host profile.
    #[must_use]
    pub fn accept_profile_change(&self) -> bool {
        matches!(
            self,
            Self::Options {
                accept_profile_change: true,
                ..
            }
        )
    }
}

impl From<SessionId> for SessionResumeParams {
    fn from(session_id: SessionId) -> Self {
        Self::Id(session_id)
    }
}

/// Parameters for `session.list`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionListParams.ts"))]
pub struct SessionListParams {
    /// Exact-match filters applied with AND semantics.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<SessionListFilter>,
    /// Maximum number of sessions to return. Sessions are ordered by id; a
    /// page holds the first `limit` sessions after `cursor`. Absent means the
    /// whole matching set in one response, which the daemon refuses with
    /// `session_list_too_large` when it does not fit one control line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub limit: Option<u32>,
    /// The `id` of the last session of the previous page; the page starts
    /// with the first matching session whose id sorts after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub cursor: Option<String>,
}

/// A single exact-match session-list filter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionListFilter.ts"))]
#[serde(tag = "key", content = "value", rename_all = "snake_case")]
pub enum SessionListFilter {
    /// Match [`SessionInfo::state`].
    State(SessionState),
    /// Match [`SessionInfo::activity`].
    Activity(AgentActivity),
    /// Match launch or active agent identity by profile name or base kind label.
    Agent(String),
    /// Match [`SessionInfo::id`].
    Id(String),
    /// Match the session's project by `<id|label>` reference — its derived id
    /// ([`SessionInfo::project_id`]) or its enriched label
    /// ([`SessionInfo::project_label`]). Requires the list to be project-enriched
    /// (it is, by `session.list`).
    Project(String),
    /// Match an owner-controlled metadata key to an exact value.
    MetadataEq { key: String, value: String },
    /// Match sessions that contain an owner-controlled metadata key.
    MetadataHas { key: String },
    /// Match the sessions whose [`SessionInfo::spawned_by`] names this session id.
    ///
    /// The daemon id of the recorded origin is not compared: a session id is
    /// unique on its own, and a cross-host origin is a reference, not a
    /// session this daemon resolves.
    SpawnedBy(String),
    /// Match the sessions with no `spawned_by`, or whose `spawned_by` names a
    /// session absent from this daemon's list (an orphan, including an origin
    /// on another host). Needs the listed registry, so [`Self::matches`]
    /// never answers it; the daemon handler uses [`Self::matches_in`].
    TopLevel,
    /// Match the sessions that carry any `spawned_by` attribution.
    HasSpawnedBy,
}

impl SessionListFilter {
    /// Whether this filter matches `session` exactly.
    ///
    /// A context-free check: `TopLevel` needs the listed registry to tell an
    /// orphan from a filtered-out parent, so it always answers `false` here
    /// and is decided by [`Self::matches_in`] instead.
    #[must_use]
    pub fn matches(&self, session: &SessionInfo) -> bool {
        match self {
            Self::State(state) => session.state == *state,
            Self::Activity(activity) => session.activity == Some(*activity),
            Self::Agent(name) => {
                session.agent == *name
                    || session.agent_base.as_wire() == name
                    || session.active_agent.as_deref() == Some(name)
                    || session
                        .active_agent_base
                        .as_ref()
                        .is_some_and(|base| base.as_wire() == name)
            }
            Self::Id(id) => session.id.0 == *id,
            Self::Project(reference) => {
                session.project_id.as_deref() == Some(reference)
                    || session.project_label.as_deref() == Some(reference)
            }
            Self::MetadataEq { key, value } => session.metadata.get(key) == Some(value),
            Self::MetadataHas { key } => session.metadata.contains_key(key),
            Self::SpawnedBy(id) => session
                .spawned_by
                .as_ref()
                .is_some_and(|spawned_by| spawned_by.session_id.0 == *id),
            // `TopLevel` needs the listed registry to tell an orphan from a
            // nested session, so it stays non-matching here; see
            // `matches_in`. `HasSpawnedBy` is context-free.
            Self::TopLevel => false,
            Self::HasSpawnedBy => session.spawned_by.is_some(),
        }
    }

    /// Whether this filter matches `session` within the listed `tree`.
    ///
    /// The daemon handler filters with this one predicate: `TopLevel` and
    /// `HasSpawnedBy` are resolved against the unfiltered list the tree was
    /// built from, and every other variant behaves exactly as
    /// [`Self::matches`].
    #[must_use]
    pub fn matches_in(&self, session: &SessionInfo, tree: &crate::SessionTree<'_>) -> bool {
        match self {
            // Resolved against the unfiltered list: an orphan stays
            // top-level even when its parent was filtered out of view.
            Self::TopLevel => tree.is_top_level(session),
            Self::HasSpawnedBy => session.spawned_by.is_some(),
            _ => self.matches(session),
        }
    }
}

/// Opaque session identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionId.ts"))]
pub struct SessionId(pub String);

/// Validated terminal dimensions for an interactive attach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "TerminalDimensions.ts"))]
pub struct TerminalDimensions {
    cols: u16,
    rows: u16,
}

impl TerminalDimensions {
    /// Creates nonzero terminal dimensions.
    ///
    /// # Errors
    ///
    /// Returns [`TerminalDimensionsError::Zero`] when either axis is zero.
    pub const fn new(cols: u16, rows: u16) -> Result<Self, TerminalDimensionsError> {
        if cols == 0 || rows == 0 {
            Err(TerminalDimensionsError::Zero { cols, rows })
        } else {
            Ok(Self { cols, rows })
        }
    }

    /// Returns the terminal width in columns.
    #[must_use]
    pub const fn cols(self) -> u16 {
        self.cols
    }

    /// Returns the terminal height in rows.
    #[must_use]
    pub const fn rows(self) -> u16 {
        self.rows
    }
}

impl<'de> Deserialize<'de> for TerminalDimensions {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct WireTerminalDimensions {
            cols: u16,
            rows: u16,
        }

        let dimensions = WireTerminalDimensions::deserialize(deserializer)?;
        Self::new(dimensions.cols, dimensions.rows).map_err(serde::de::Error::custom)
    }
}

/// Reports invalid interactive terminal dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum TerminalDimensionsError {
    /// One or both terminal axes were zero.
    #[error("terminal dimensions must be nonzero, got {cols}x{rows}")]
    Zero {
        /// Requested terminal width in columns.
        cols: u16,
        /// Requested terminal height in rows.
        rows: u16,
    },
}

/// Ownership role a client requests for an attach.
///
/// The daemon resolves the role into an actual owner (see
/// [`SessionAttachResult::is_owner`](crate::SessionAttachResult)). The default,
/// [`AttachOwnership::Auto`], makes an attach the owner when the session has no
/// live owner (or the previous owner's grace period lapsed) and a viewer
/// otherwise, so today's clients keep working unchanged.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AttachOwnership.ts"))]
#[serde(rename_all = "snake_case")]
pub enum AttachOwnership {
    /// Become the owner when the session has none; otherwise a viewer.
    #[default]
    Auto,
    /// Take ownership even when another client is the owner.
    Take,
    /// Never become the owner; always a viewer.
    Viewer,
}

/// Output format a client requests for the attach stream.
///
/// Absent on the wire means [`AttachStreamFormat::Raw`], exactly today's opaque
/// byte stream. A daemon that understands framing confirms the choice by echoing
/// the same value in the attach result; a daemon that does not ignores the
/// request and the client must fall back to raw bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AttachStreamFormat.ts"))]
#[serde(rename_all = "snake_case")]
pub enum AttachStreamFormat {
    /// Opaque PTY bytes after the prelude.
    Raw,
    /// Length-prefixed frames carrying ring offsets.
    Framed,
}

/// Position in the output ring a framed attach resumes from.
///
/// The identity scopes the offset to one worker life, exactly as
/// [`SessionRuntimeIdentity`] scopes `session.output` offsets. The daemon decodes
/// this strictly: an unknown key is refused rather than silently ignored, so a
/// typo cannot turn into an unintended full replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AttachResumePoint.ts"))]
pub struct AttachResumePoint {
    worker_instance_id: String,
    runtime_generation: RuntimeGeneration,
    after_offset: OutputOffset,
}

impl<'de> Deserialize<'de> for AttachResumePoint {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct WireResumePoint {
            worker_instance_id: String,
            runtime_generation: RuntimeGeneration,
            after_offset: OutputOffset,
        }
        let wire = WireResumePoint::deserialize(deserializer)?;
        Self::new(
            wire.worker_instance_id,
            wire.runtime_generation,
            wire.after_offset,
        )
        .map_err(serde::de::Error::custom)
    }
}

impl AttachResumePoint {
    /// Creates a validated resume point.
    ///
    /// # Errors
    ///
    /// Returns [`ObservationParamsError::InvalidIdentifier`] for an empty or
    /// control-bearing worker identifier, or
    /// [`ObservationParamsError::IdentifierTooLong`] when it exceeds the
    /// protocol bound.
    pub fn new(
        worker_instance_id: impl Into<String>,
        runtime_generation: RuntimeGeneration,
        after_offset: OutputOffset,
    ) -> Result<Self, ObservationParamsError> {
        let worker_instance_id = worker_instance_id.into();
        validate_bounded_identifier(
            &worker_instance_id,
            "worker_instance_id",
            MAX_WORKER_INSTANCE_ID_BYTES,
        )?;
        Ok(Self {
            worker_instance_id,
            runtime_generation,
            after_offset,
        })
    }

    /// Returns the worker instance identifier the offset belongs to.
    #[must_use]
    pub fn worker_instance_id(&self) -> &str {
        &self.worker_instance_id
    }

    /// Returns the logical-session runtime generation.
    #[must_use]
    pub const fn runtime_generation(&self) -> RuntimeGeneration {
        self.runtime_generation
    }

    /// Returns the offset where the resumed stream continues.
    #[must_use]
    pub const fn after_offset(&self) -> OutputOffset {
        self.after_offset
    }
}

/// Parameters for `session.attach`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionAttachParams.ts"))]
pub struct SessionAttachParams {
    /// Session to attach to.
    pub session_id: SessionId,
    /// Physical terminal geometry observed before attach negotiation, when known.
    ///
    /// The daemon binds these dimensions to the one-shot attach token so the
    /// worker can resize and capture the initial terminal snapshot before it
    /// emits any bytes on the raw stream. `None` represents a non-terminal or
    /// unknown client geometry; the worker retains its current geometry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub initial_dimensions: Option<TerminalDimensions>,
    /// Session the attaching client is itself running inside, when known.
    ///
    /// Set by the CLI from `POHUNEK_SESSION_ID` (see
    /// [`ENV_SESSION_ID`](crate::ENV_SESSION_ID)): a process running inside a
    /// session's own PTY carries that session's id here. Paired with
    /// [`Self::origin_worker_id`], it lets the daemon reject an attach that would
    /// pipe a PTY's output back into its own input (an infinite loop), including
    /// after daemon replacement. Sent for every transport because the loop is
    /// reachable even over a same-host loopback TCP attach. Additive: an older
    /// daemon ignores it; an older CLI omits it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub origin_session_id: Option<SessionId>,
    /// Daemon instance the [`Self::origin_session_id`] belongs to, from
    /// `POHUNEK_DAEMON_ID` (see [`ENV_DAEMON_ID`](crate::ENV_DAEMON_ID)).
    ///
    /// Worker-backed sessions ignore this value for self-feedback protection.
    /// It remains an additive compatibility fallback only for the isolated
    /// workerless test runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub origin_daemon_id: Option<String>,
    /// Stable worker identity inherited from the originating managed PTY.
    ///
    /// A daemon restart changes its instance ID but does not change the worker
    /// that owns the PTY. New peers use this field with
    /// [`Self::origin_session_id`] for the self-feedback guard. This stable pair
    /// is authoritative for production sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub origin_worker_id: Option<String>,
    /// Requested ownership role for this attach. Absent means [`AttachOwnership::Auto`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub ownership: Option<AttachOwnership>,
    /// Non-secret display label for this client, shown in `session.inspect`.
    ///
    /// The label is metadata, and it is also the returning owner's proof: an
    /// owner that disconnects keeps the session reserved for the grace window,
    /// and a later `auto` attach carrying the same label re-claims the role
    /// inside it. It is self-declared, never authenticated, so it decides
    /// nothing about a *connected* client's role and grants no `take` right.
    /// Absent entries are shown without a label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub client_label: Option<String>,
    /// Requested attach output format. Absent means [`AttachStreamFormat::Raw`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub stream_format: Option<AttachStreamFormat>,
    /// Resume point for an opt-in framed stream.
    ///
    /// Only meaningful together with [`Self::stream_format`] set to
    /// [`AttachStreamFormat::Framed`]; the daemon refuses the pair otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub resume: Option<AttachResumePoint>,
}

/// Result returned by `session.attach`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionAttachResult.ts"))]
pub struct SessionAttachResult {
    /// One-shot stream identifier used by the attach connection header.
    pub stream_id: String,
    /// Whether this attach owns the session's PTY geometry and input.
    ///
    /// Absent means the daemon predates ownership-aware attaches; such a client
    /// keeps today's last-attach-wins behaviour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub is_owner: Option<bool>,
    /// Confirmed attach output format, echoed only when the daemon will frame
    /// this stream and only when the session's worker negotiated the framed
    /// attach protocol. Absent means the stream is raw.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub stream_format: Option<AttachStreamFormat>,
}

/// Parameters for `session.input`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionInputParams.ts"))]
pub struct SessionInputParams {
    /// Session whose PTY should receive input.
    pub session_id: SessionId,
    /// Text to inject. The daemon applies agent-specific submit framing.
    pub text: String,
    /// Optional bounded delivery-and-activity wait; absent keeps fire-and-forget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub wait: Option<SessionInputWait>,
}

/// Optional delivery-wait contract attached to a `session.input` request.
///
/// Agents that require delayed submit framing are served by two daemon-paced
/// worker writes (body, then Enter after the delay) so activity is revalidated
/// before Enter is written. On such agents an `idle` target is satisfied only
/// by `idle` evidence that follows `working` evidence after the submit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionInputWait.ts"))]
pub struct SessionInputWait {
    /// Agent activities that complete the wait once observed after submission.
    /// An absent or empty list defaults to `idle` and `blocked`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub until: Option<Vec<AgentActivity>>,
    /// Overall gate, worker-reservation, delivery, and activity-wait deadline in
    /// milliseconds from `1` to [`MAX_SESSION_WAIT_MS`]. A pre-send timeout
    /// writes no input; a post-send timeout may have an unknown delivery outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub timeout_ms: Option<u32>,
    /// Opts in to a `working` target being satisfied by the agent's own
    /// prompt-submit hook when no `working` activity was observed. The result
    /// then carries [`SessionInputResult::prompt_accepted`], and its activity
    /// fields are absent. A daemon that predates the field ignores it and
    /// answers on activity alone, without `prompt_accepted`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub allow_prompt_accepted: Option<bool>,
}

/// Result returned by `session.input`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionInputResult.ts"))]
pub struct SessionInputResult {
    /// Whether the daemon accepted the input for delivery.
    pub accepted: bool,
    /// Final detected agent activity when a wait was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub activity: Option<AgentActivity>,
    /// Evidence source behind [`Self::activity`] when a wait was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub activity_source: Option<StateSource>,
    /// Runtime that produced the activity evidence for a waited delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub runtime: Option<SessionRuntimeIdentity>,
    /// Daemon epoch that scopes [`Self::activity_revision`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub activity_epoch: Option<String>,
    /// Exact post-submission activity revision within [`Self::activity_epoch`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub activity_revision: Option<ActivityRevision>,
    /// `true` when a waited input's Enter was written and the requested
    /// activity was observed after it. Absent for fire-and-forget input and
    /// from daemons that predate the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub submitted: Option<bool>,
    /// Present only when the request set
    /// [`SessionInputWait::allow_prompt_accepted`] and the session is a Claude
    /// session on worker protocol 8 or newer whose hook schema admits the
    /// prompt action. `true` when the agent's
    /// prompt-submit hook reported acceptance of this input before the result;
    /// the activity fields are then absent unless activity evidence also
    /// arrived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub prompt_accepted: Option<bool>,
}

/// Reports an invalid bounded-observation request.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ObservationParamsError {
    /// A required identifier was empty or contained control characters.
    #[error("{field} must be nonempty and contain no control characters")]
    InvalidIdentifier {
        /// Invalid field name.
        field: &'static str,
    },
    /// An identifier exceeded its documented UTF-8 byte ceiling.
    #[error("{field} must be at most {maximum} UTF-8 bytes, got {actual}")]
    IdentifierTooLong {
        /// Invalid field name.
        field: &'static str,
        /// Maximum accepted UTF-8 byte length.
        maximum: usize,
        /// Actual UTF-8 byte length.
        actual: usize,
    },
    /// A cursor was supplied without the runtime that scopes it.
    #[error("{cursor} requires a runtime identity")]
    CursorRequiresRuntime {
        /// Cursor field name.
        cursor: &'static str,
    },
    /// A bounded byte count was zero or exceeded the protocol ceiling.
    #[error("max_bytes must be between 1 and {maximum}, got {actual}")]
    InvalidMaxBytes {
        /// Protocol maximum.
        maximum: u32,
        /// Requested value.
        actual: u32,
    },
    /// A required or optional wait duration was zero.
    #[error("{field} must be nonzero")]
    ZeroDuration {
        /// Invalid duration field.
        field: &'static str,
    },
    /// A bounded duration exceeded the public protocol ceiling.
    #[error("{field} must be at most {maximum} ms, got {actual}")]
    DurationTooLong {
        /// Invalid duration field.
        field: &'static str,
        /// Protocol maximum in milliseconds.
        maximum: u32,
        /// Requested duration in milliseconds.
        actual: u32,
    },
    /// Waiting output requires an explicit cursor.
    #[error("wait_ms requires after_offset")]
    OutputWaitRequiresCursor,
    /// A present state or activity predicate was empty.
    #[error("{field} must be omitted or contain at least one value")]
    EmptyPredicate {
        /// Empty predicate field.
        field: &'static str,
    },
    /// A wait contained no condition except its timeout.
    #[error("session.wait requires at least one predicate or cursor")]
    MissingPredicate,
    /// A timestamp was not valid RFC 3339.
    #[error("{field} must be a valid RFC 3339 timestamp")]
    InvalidTimestamp {
        /// Invalid timestamp field.
        field: &'static str,
    },
    /// A process identifier was zero.
    #[error("pid must be nonzero")]
    ZeroPid,
    /// Output data was not canonical standard base64.
    #[error("data_base64 must be canonical standard base64")]
    InvalidOutputBase64,
    /// Decoded output exceeded the protocol byte ceiling.
    #[error("decoded output must be at most {maximum} bytes, got {actual}")]
    OutputDataTooLarge {
        /// Protocol byte ceiling.
        maximum: usize,
        /// Actual decoded byte length.
        actual: usize,
    },
    /// Output offsets were not monotonically ordered.
    #[error("output offsets must satisfy history_start <= start <= next <= runtime_end")]
    InvalidOutputOffsetOrder,
    /// Decoded data length did not match the returned offset interval.
    #[error("decoded output length {decoded} does not match offset span {span}")]
    OutputLengthMismatch {
        /// Decoded data byte length.
        decoded: u64,
        /// `next_offset - start_offset`.
        span: u64,
    },
    /// Gap coordinates did not describe the evicted range ending at retained history.
    #[error("output gap must be nonempty and end at history_start_offset/start_offset")]
    InvalidOutputGap,
    /// `has_more` disagreed with the returned and runtime end offsets.
    #[error("has_more must equal next_offset < runtime_end_offset")]
    InvalidOutputHasMore,

    /// A requested screen-read line count was outside the protocol range.
    #[error("lines must be between 1 and {maximum}, got {actual}")]
    ReadLinesOutOfRange {
        /// Protocol maximum.
        maximum: u32,
        /// Requested value.
        actual: u32,
    },
}

fn validate_identifier(value: &str, field: &'static str) -> Result<(), ObservationParamsError> {
    if value.is_empty() || value.chars().any(char::is_control) {
        Err(ObservationParamsError::InvalidIdentifier { field })
    } else {
        Ok(())
    }
}

fn validate_bounded_identifier(
    value: &str,
    field: &'static str,
    maximum: usize,
) -> Result<(), ObservationParamsError> {
    validate_identifier(value, field)?;
    if value.len() > maximum {
        Err(ObservationParamsError::IdentifierTooLong {
            field,
            maximum,
            actual: value.len(),
        })
    } else {
        Ok(())
    }
}

fn validate_timestamp(value: &str, field: &'static str) -> Result<(), ObservationParamsError> {
    OffsetDateTime::parse(value, &Rfc3339)
        .map(|_timestamp| ())
        .map_err(|_error| ObservationParamsError::InvalidTimestamp { field })
}

/// Parameters for `session.screen`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionScreenParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct SessionScreenParams {
    /// Session whose managed terminal should be rendered.
    session_id: SessionId,
}

impl SessionScreenParams {
    /// Creates a terminal-screen request.
    #[must_use]
    pub const fn new(session_id: SessionId) -> Self {
        Self { session_id }
    }

    /// Returns the requested logical session.
    #[must_use]
    pub const fn session_id(&self) -> &SessionId {
        &self.session_id
    }
}

/// Detection region supported by the manifest engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "DetectionRegionKind.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum DetectionRegionKind {
    /// Latest OSC terminal title.
    OscTitle,
    /// Latest OSC progress payload.
    OscProgress,
    /// Whole recent visible screen.
    WholeRecent,
    /// Bounded visible rows counted from the bottom.
    BottomLines,
    /// Bounded non-empty rows counted from the bottom.
    BottomNonEmptyLines,
    /// Bounded non-empty rows counted from the top.
    TopNonEmptyLines,
    /// Nearest non-empty row above a prompt box.
    LastNonEmptyAbovePromptBox,
    /// Visible text after the last prompt marker.
    AfterLastPromptMarker,
    /// Visible text inside the prompt box.
    PromptBoxBody,
    /// Visible text after the last horizontal rule.
    AfterLastHorizontalRule,
    /// Canonical form of the held OSC 7501 program-status record. The daemon
    /// returns no preview of it while this enum is strict for older clients.
    ProgramStatus,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(DetectionRegionKind);

impl DetectionRegionKind {
    /// All region kinds accepted by this protocol implementation.
    pub const ALL: [Self; 11] = [
        Self::OscTitle,
        Self::OscProgress,
        Self::WholeRecent,
        Self::BottomLines,
        Self::BottomNonEmptyLines,
        Self::TopNonEmptyLines,
        Self::LastNonEmptyAbovePromptBox,
        Self::AfterLastPromptMarker,
        Self::PromptBoxBody,
        Self::AfterLastHorizontalRule,
        Self::ProgramStatus,
    ];
}

/// One active manifest region rendered for diagnosis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "DetectionRegionPreview.ts"))]
pub struct DetectionRegionPreview {
    /// Region kind independent of any parameterized count.
    pub kind: DetectionRegionKind,
    /// Canonical manifest syntax, including a count when parameterized.
    pub region: String,
    /// Current rendered text supplied to matchers.
    pub text: String,
}

/// Decodes `supported_regions`, dropping every region a newer daemon sent that
/// this build does not know.
fn deserialize_known_regions<'de, D>(deserializer: D) -> Result<Vec<DetectionRegionKind>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let regions = Vec::<DetectionRegionKind>::deserialize(deserializer)?;
    Ok(regions
        .into_iter()
        .filter(|region| *region != DetectionRegionKind::Unknown)
        .collect())
}

/// Parameters for `session.detection`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionDetectionParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct SessionDetectionParams {
    /// Session whose active detector should be inspected.
    session_id: SessionId,
}

impl SessionDetectionParams {
    /// Creates a detector-diagnostic request.
    #[must_use]
    pub const fn new(session_id: SessionId) -> Self {
        Self { session_id }
    }

    /// Returns the requested logical session.
    #[must_use]
    pub const fn session_id(&self) -> &SessionId {
        &self.session_id
    }
}

/// Active detector regions returned by `session.detection`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionDetectionResult.ts"))]
pub struct SessionDetectionResult {
    /// Logical session whose detector supplied the previews.
    pub session_id: SessionId,
    /// Complete region set supported by this detector engine. A region a newer
    /// daemon defines is dropped on decode.
    #[serde(deserialize_with = "deserialize_known_regions")]
    pub supported_regions: Vec<DetectionRegionKind>,
    /// Regions required by the active manifest, in manifest order.
    pub previews: Vec<DetectionRegionPreview>,
    /// Which source decided the activity and why. Absent from a daemon that
    /// predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub status: Option<DetectionStatus>,
}

/// The evidence behind a session's activity, returned by `session.detection`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "DetectionStatus.ts"))]
pub struct DetectionStatus {
    /// The source of the session's current activity, as in `session.info`.
    pub state_source: Option<StateSource>,
    /// Whether the session worker answers the program's OSC 7501 probe. Not
    /// known when `gate.reason` is `version_unknown` (a launch with an unknown
    /// release, or a session re-attached after a daemon restart, whose worker
    /// keeps the probe flag it was spawned with): the value then reads `false`.
    pub probe_answered: bool,
    /// Whether an authoritative OSC 7501 root record is held.
    pub record_present: bool,
    /// The held record's state, such as `working` or `blocked`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub record_state: Option<String>,
    /// The release gate of the program-status records.
    pub gate: AuthorityGate,
    /// Milliseconds since the detector last applied evidence; absent before
    /// any evidence arrived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub last_evidence_age_ms: Option<u64>,
    /// The stale-record fallback the detector arbitrates under, while it
    /// lasts. Absent when the held record is authoritative (or none is held).
    /// Added without a protocol bump: an older reader ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub fallback: Option<ProgramStatusFallback>,
}

/// A held OSC 7501 record the screen replaced after it disagreed with it for
/// the manifest's `stale_after_ms`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProgramStatusFallback.ts"))]
pub struct ProgramStatusFallback {
    /// The held record's state, such as `blocked`.
    pub record_state: String,
    /// Age of the held record when the fallback began, in milliseconds.
    pub record_age_ms: u64,
    /// The screen rule whose reading replaced the record.
    pub rule_id: String,
    /// The activity that rule reads.
    pub screen_state: AgentActivity,
}

/// The release gate of a runtime's OSC 7501 records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AuthorityGate.ts"))]
pub struct AuthorityGate {
    /// Whether the manifest declares an `authority_from` release.
    pub declared: bool,
    /// Whether the runtime release is known and at or above it.
    pub open: bool,
    pub reason: AuthorityGateReason,
    /// The release the session's launch probed. A session re-attached after a daemon
    /// restart carries the lowest release its package accepts, when that opens the gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub runtime_version: Option<String>,
    /// The first release whose records are authoritative.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub authority_from: Option<String>,
}

/// Why an [`AuthorityGate`] is open or closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AuthorityGateReason.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum AuthorityGateReason {
    /// The manifest declares no `authority_from`; its records, if any, are
    /// authoritative for every release.
    NotDeclared,
    /// The release is at or above `authority_from`.
    AtOrAbove,
    /// The release is below `authority_from`.
    Below,
    /// `authority_from` is declared but the release is unknown.
    VersionUnknown,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(AuthorityGateReason);

impl AuthorityGateReason {
    /// Returns the stable wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotDeclared => "not_declared",
            Self::AtOrAbove => "at_or_above",
            Self::Below => "below",
            Self::VersionUnknown => "version_unknown",
            Self::Unknown => "unknown",
        }
    }
}

/// Text source selected for `session.read`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionReadSource.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SessionReadSource {
    /// Current visible terminal rows.
    Visible,
    /// Recent rendered text with wrapping preserved, when available.
    Recent,
    /// Recent rendered text after removing soft wraps, when available.
    RecentUnwrapped,
    /// Detection-oriented recent text, when available.
    Detection,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(SessionReadSource);

impl SessionReadSource {
    /// Returns the stable wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Visible => "visible",
            Self::Recent => "recent",
            Self::RecentUnwrapped => "recent_unwrapped",
            Self::Detection => "detection",
            Self::Unknown => "unknown",
        }
    }
}

/// Encoding selected for `session.read`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionReadFormat.ts"))]
#[serde(rename_all = "snake_case")]
pub enum SessionReadFormat {
    /// Sanitized terminal text.
    Text,
    /// ANSI stream that reproduces the captured state when available.
    Ansi,
}

impl SessionReadFormat {
    /// Returns the stable wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Ansi => "ansi",
        }
    }
}

/// Parameters for `session.read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionReadParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct SessionReadParams {
    /// Session whose managed terminal should be read.
    session_id: SessionId,
    /// Requested source. Omission uses [`SessionReadSource::Visible`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    source: Option<SessionReadSource>,
    /// Maximum returned lines. Omission uses the protocol ceiling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    lines: Option<u32>,
    /// Requested encoding. Omission uses [`SessionReadFormat::Text`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    format: Option<SessionReadFormat>,
}

impl SessionReadParams {
    /// Creates a bounded session-screen read request.
    ///
    /// # Errors
    ///
    /// Returns [`ObservationParamsError::ReadLinesOutOfRange`] when `lines` is
    /// outside `1..=MAX_SESSION_READ_LINES`.
    pub fn new(
        session_id: SessionId,
        source: Option<SessionReadSource>,
        lines: Option<u32>,
        format: Option<SessionReadFormat>,
    ) -> Result<Self, ObservationParamsError> {
        if let Some(actual) = lines.filter(|count| !(1..=MAX_SESSION_READ_LINES).contains(count)) {
            return Err(ObservationParamsError::ReadLinesOutOfRange {
                maximum: MAX_SESSION_READ_LINES,
                actual,
            });
        }
        Ok(Self {
            session_id,
            source,
            lines,
            format,
        })
    }

    /// Returns the requested logical session.
    #[must_use]
    pub const fn session_id(&self) -> &SessionId {
        &self.session_id
    }
    /// Returns the requested source or its default.
    #[must_use]
    pub const fn source(&self) -> Option<SessionReadSource> {
        self.source
    }

    /// Returns the requested line limit.
    #[must_use]
    pub const fn lines(&self) -> Option<u32> {
        self.lines
    }

    /// Returns the requested encoding or its default.
    #[must_use]
    pub const fn format(&self) -> Option<SessionReadFormat> {
        self.format
    }
}

impl<'de> Deserialize<'de> for SessionReadParams {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct WireParams {
            session_id: SessionId,
            #[serde(default)]
            source: Option<SessionReadSource>,
            #[serde(default)]
            lines: Option<u32>,
            #[serde(default)]
            format: Option<SessionReadFormat>,
        }

        let wire = WireParams::deserialize(deserializer)?;
        Self::new(wire.session_id, wire.source, wire.lines, wire.format)
            .map_err(serde::de::Error::custom)
    }
}

/// Bounded terminal text returned by `session.read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionReadResult.ts"))]
pub struct SessionReadResult {
    /// Captured terminal text in the requested format.
    pub text: String,
    /// Source actually used to produce the capture.
    ///
    /// Workers currently expose only visible rendered rows, so unsupported
    /// requested sources safely report [`SessionReadSource::Visible`].
    pub source_used: SessionReadSource,
    /// Runtime identity that supplied and validated this capture.
    #[serde(flatten)]
    pub runtime: SessionRuntimeIdentity,
    /// Worker output offset represented by this snapshot.
    pub revision: TerminalWatermark,
    /// Whether the captured terminal was in its alternate screen buffer.
    pub alternate_screen: bool,
    /// Effective line limit applied by the daemon.
    pub lines_requested: u32,
    /// Whether any line or byte limit discarded content.
    pub truncated: bool,
}

/// Visible terminal cursor in a rendered screen snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "TerminalCursor.ts"))]
pub struct TerminalCursor {
    /// Zero-based visible row.
    pub row: u16,
    /// Zero-based visible column.
    pub col: u16,
    /// Whether the terminal cursor is currently visible.
    pub visible: bool,
}

/// Runtime identity that scopes terminal cursors and output offsets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionRuntimeIdentity.ts"))]
pub struct SessionRuntimeIdentity {
    /// Worker instance identifier.
    worker_instance_id: String,
    /// Monotonic logical-session generation for this runtime.
    runtime_generation: RuntimeGeneration,
}

impl<'de> Deserialize<'de> for SessionRuntimeIdentity {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct WireIdentity {
            worker_instance_id: String,
            runtime_generation: RuntimeGeneration,
        }
        let wire = WireIdentity::deserialize(deserializer)?;
        Self::new(wire.worker_instance_id, wire.runtime_generation)
            .map_err(serde::de::Error::custom)
    }
}

/// Runtime identity nested in strict params: the daemon decodes it, so a key it
/// does not know stays refused, unlike the identity a client reads from a
/// result.
struct StrictRuntimeIdentity(SessionRuntimeIdentity);

impl<'de> Deserialize<'de> for StrictRuntimeIdentity {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct StrictWireIdentity {
            worker_instance_id: String,
            runtime_generation: RuntimeGeneration,
        }
        let wire = StrictWireIdentity::deserialize(deserializer)?;
        SessionRuntimeIdentity::new(wire.worker_instance_id, wire.runtime_generation)
            .map(Self)
            .map_err(serde::de::Error::custom)
    }
}

impl SessionRuntimeIdentity {
    /// Creates a validated runtime identity.
    ///
    /// # Errors
    ///
    /// Returns [`ObservationParamsError::InvalidIdentifier`] for an empty or
    /// control-bearing runtime identifier.
    pub fn new(
        worker_instance_id: impl Into<String>,
        runtime_generation: RuntimeGeneration,
    ) -> Result<Self, ObservationParamsError> {
        let worker_instance_id = worker_instance_id.into();
        validate_bounded_identifier(
            &worker_instance_id,
            "worker_instance_id",
            MAX_WORKER_INSTANCE_ID_BYTES,
        )?;
        Ok(Self {
            worker_instance_id,
            runtime_generation,
        })
    }

    /// Returns the worker instance identifier.
    #[must_use]
    pub fn worker_instance_id(&self) -> &str {
        &self.worker_instance_id
    }

    /// Returns the logical-session runtime generation.
    #[must_use]
    pub const fn runtime_generation(&self) -> RuntimeGeneration {
        self.runtime_generation
    }
}

/// Identifier of the screen model that produced a `session.screen` snapshot.
///
/// Optional on the wire: a daemon that predates the field omits it, which a
/// reader treats as `vt100`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ScreenModelId.ts"))]
#[serde(rename_all = "snake_case")]
pub enum ScreenModelId {
    /// The pure-Rust `vt100` parser.
    Vt100,
    /// libghostty-vt through `pohunek-terminal-ghostty-sys`.
    Libghostty,
}

/// Rendered terminal snapshot returned by `session.screen`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionScreenResult.ts"))]
pub struct SessionScreenResult {
    /// Logical session that owns the terminal.
    pub session_id: SessionId,
    /// Stable worker identity that supplied the snapshot.
    pub worker_id: String,
    /// Runtime identity scoped to this snapshot.
    #[serde(flatten)]
    pub runtime: SessionRuntimeIdentity,
    /// Monotonic terminal repaint revision.
    pub watermark: TerminalWatermark,
    /// Terminal geometry at the snapshot point.
    pub dimensions: TerminalDimensions,
    /// Cursor projection at the snapshot point.
    pub cursor: TerminalCursor,
    /// Whether the terminal is in its alternate screen buffer.
    pub alternate_screen: bool,
    /// Screen model that rendered this snapshot, when the worker reports one.
    ///
    /// Omitted by a worker that predates the field; a reader treats that
    /// absence as `vt100`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub screen_model: Option<ScreenModelId>,
    /// Wire format version of the snapshot payload, when the worker reports
    /// one.
    ///
    /// Omitted by a worker that predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub format_version: Option<u32>,
    /// Sanitized terminal title when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub title: Option<String>,
    /// Sanitized terminal progress when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub progress: Option<String>,
    /// Visible terminal lines with control sequences removed.
    pub visible_lines: Vec<String>,
    /// Links found on the visible screen, in reading order.
    ///
    /// Omitted when the screen has none, and by a daemon that does not report
    /// links (`HostCapabilities::session_screen_links_supported`). The links
    /// are data only: nothing opens a URL because it was reported.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<Vec<ScreenLink>>"))]
    pub links: Vec<ScreenLink>,
}

/// Where a [`ScreenLink`] was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ScreenLinkSource.ts"))]
#[serde(rename_all = "snake_case")]
pub enum ScreenLinkSource {
    /// A URL matched in the visible text.
    Text,
    /// An OSC 8 hyperlink anchor.
    Osc8,
}

/// One link on the visible terminal screen.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ScreenLink.ts"))]
pub struct ScreenLink {
    /// The URL, free of control characters.
    pub url: String,
    /// How the link was found.
    pub source: ScreenLinkSource,
    /// Zero-based row of the link's first cell.
    pub row: u16,
    /// Zero-based column of the link's first cell.
    pub col: u16,
}

impl std::fmt::Debug for ScreenLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScreenLink")
            .field("url", &"<redacted>")
            .field("source", &self.source)
            .field("row", &self.row)
            .field("col", &self.col)
            .finish()
    }
}

/// Parameters for `session.output`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionOutputParams.ts"))]
pub struct SessionOutputParams {
    /// Session whose retained PTY output should be read.
    session_id: SessionId,
    /// Runtime that owns [`Self::after_offset`], when continuing a read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    runtime: Option<SessionRuntimeIdentity>,
    /// Exclusive output cursor. Omission requests the newest retained tail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    after_offset: Option<OutputOffset>,
    /// Maximum raw output bytes requested before base64 encoding.
    max_bytes: u32,
    /// Bounded wait used only when `after_offset` is at the current end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    wait_ms: Option<u32>,
}

impl SessionOutputParams {
    /// Creates a bounded output-read request.
    ///
    /// A cursor is meaningful only with its exact runtime identity. Waiting is
    /// allowed only at an explicit cursor, never on an implicit newest tail.
    ///
    /// # Errors
    ///
    /// Returns [`ObservationParamsError`] for an unscoped cursor, zero or
    /// over-limit byte count, zero wait, or wait without a cursor.
    pub fn new(
        session_id: SessionId,
        runtime: Option<SessionRuntimeIdentity>,
        after_offset: Option<OutputOffset>,
        max_bytes: u32,
        wait_ms: Option<u32>,
    ) -> Result<Self, ObservationParamsError> {
        if after_offset.is_some() && runtime.is_none() {
            return Err(ObservationParamsError::CursorRequiresRuntime {
                cursor: "after_offset",
            });
        }
        let maximum = u32::try_from(MAX_SESSION_OUTPUT_BYTES)
            .expect("session output ceiling is guaranteed to fit u32");
        if max_bytes == 0 || max_bytes > maximum {
            return Err(ObservationParamsError::InvalidMaxBytes {
                maximum,
                actual: max_bytes,
            });
        }
        if wait_ms == Some(0) {
            return Err(ObservationParamsError::ZeroDuration { field: "wait_ms" });
        }
        if wait_ms.is_some_and(|wait| wait > MAX_SESSION_WAIT_MS) {
            return Err(ObservationParamsError::DurationTooLong {
                field: "wait_ms",
                maximum: MAX_SESSION_WAIT_MS,
                actual: wait_ms.unwrap_or_default(),
            });
        }
        if wait_ms.is_some() && after_offset.is_none() {
            return Err(ObservationParamsError::OutputWaitRequiresCursor);
        }
        Ok(Self {
            session_id,
            runtime,
            after_offset,
            max_bytes,
            wait_ms,
        })
    }

    /// Returns the requested session.
    #[must_use]
    pub const fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    /// Returns the runtime that scopes the cursor.
    #[must_use]
    pub const fn runtime(&self) -> Option<&SessionRuntimeIdentity> {
        self.runtime.as_ref()
    }

    /// Returns the exclusive output cursor.
    #[must_use]
    pub const fn after_offset(&self) -> Option<OutputOffset> {
        self.after_offset
    }

    /// Returns the requested raw-byte ceiling.
    #[must_use]
    pub const fn max_bytes(&self) -> u32 {
        self.max_bytes
    }

    /// Returns the optional bounded wait duration.
    #[must_use]
    pub const fn wait_ms(&self) -> Option<u32> {
        self.wait_ms
    }
}

impl<'de> Deserialize<'de> for SessionOutputParams {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct WireParams {
            session_id: SessionId,
            #[serde(default)]
            runtime: Option<StrictRuntimeIdentity>,
            #[serde(default)]
            after_offset: Option<OutputOffset>,
            max_bytes: u32,
            #[serde(default)]
            wait_ms: Option<u32>,
        }
        let wire = WireParams::deserialize(deserializer)?;
        Self::new(
            wire.session_id,
            wire.runtime.map(|runtime| runtime.0),
            wire.after_offset,
            wire.max_bytes,
            wire.wait_ms,
        )
        .map_err(serde::de::Error::custom)
    }
}

/// Retained-history range missing before an output replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionOutputGap.ts"))]
pub struct SessionOutputGap {
    /// First unavailable byte offset requested by the caller.
    start_offset: OutputOffset,
    /// First retained byte offset returned by the daemon.
    end_offset: OutputOffset,
}

impl SessionOutputGap {
    /// Creates a nonempty evicted-output range.
    ///
    /// # Errors
    ///
    /// Returns [`ObservationParamsError::InvalidOutputGap`] unless `start_offset`
    /// is strictly before `end_offset`.
    pub fn new(
        start_offset: OutputOffset,
        end_offset: OutputOffset,
    ) -> Result<Self, ObservationParamsError> {
        if start_offset >= end_offset {
            Err(ObservationParamsError::InvalidOutputGap)
        } else {
            Ok(Self {
                start_offset,
                end_offset,
            })
        }
    }

    /// Returns the first unavailable requested offset.
    #[must_use]
    pub const fn start_offset(self) -> OutputOffset {
        self.start_offset
    }

    /// Returns the first retained offset after the gap.
    #[must_use]
    pub const fn end_offset(self) -> OutputOffset {
        self.end_offset
    }
}

impl<'de> Deserialize<'de> for SessionOutputGap {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct WireGap {
            start_offset: OutputOffset,
            end_offset: OutputOffset,
        }

        let wire = WireGap::deserialize(deserializer)?;
        Self::new(wire.start_offset, wire.end_offset).map_err(serde::de::Error::custom)
    }
}

/// Bounded retained-output replay returned by `session.output`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionOutputResult.ts"))]
pub struct SessionOutputResult {
    /// Logical session that owns the output.
    session_id: SessionId,
    /// Runtime identity that scopes every returned offset.
    #[serde(flatten)]
    runtime: SessionRuntimeIdentity,
    /// First retained output byte offset.
    history_start_offset: OutputOffset,
    /// First byte included in this response.
    start_offset: OutputOffset,
    /// Exclusive cursor for the next output request.
    next_offset: OutputOffset,
    /// Current exclusive end offset for the runtime.
    runtime_end_offset: OutputOffset,
    /// Raw output bytes encoded as standard base64.
    data_base64: String,
    /// Missing retained-history range, when the requested cursor was evicted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    gap: Option<SessionOutputGap>,
    /// Whether more bytes are immediately available after `next_offset`.
    has_more: bool,
    /// Whether a bounded wait elapsed without output.
    timed_out: bool,
}

impl SessionOutputResult {
    /// Creates a validated retained-output result.
    ///
    /// # Errors
    ///
    /// Returns [`ObservationParamsError`] when identifiers exceed their wire
    /// bounds, data is not canonical standard base64 or exceeds the protocol
    /// limit, offsets and decoded length disagree, gap coordinates are
    /// inconsistent, or `has_more` disagrees with the runtime end offset.
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are the independent public output coordinates"
    )]
    pub fn new(
        session_id: SessionId,
        runtime: SessionRuntimeIdentity,
        history_start_offset: OutputOffset,
        start_offset: OutputOffset,
        next_offset: OutputOffset,
        runtime_end_offset: OutputOffset,
        data_base64: impl Into<String>,
        gap: Option<SessionOutputGap>,
        has_more: bool,
        timed_out: bool,
    ) -> Result<Self, ObservationParamsError> {
        validate_bounded_identifier(&session_id.0, "session_id", MAX_SESSION_ID_BYTES)?;
        let data_base64 = data_base64.into();
        let decoded = BASE64_STANDARD
            .decode(&data_base64)
            .map_err(|_error| ObservationParamsError::InvalidOutputBase64)?;
        if decoded.len() > MAX_SESSION_OUTPUT_BYTES {
            return Err(ObservationParamsError::OutputDataTooLarge {
                maximum: MAX_SESSION_OUTPUT_BYTES,
                actual: decoded.len(),
            });
        }

        let history_start = history_start_offset.get();
        let start = start_offset.get();
        let next = next_offset.get();
        let runtime_end = runtime_end_offset.get();
        if !(history_start <= start && start <= next && next <= runtime_end) {
            return Err(ObservationParamsError::InvalidOutputOffsetOrder);
        }
        let span = next - start;
        let decoded_len = u64::try_from(decoded.len()).expect("decoded output length fits u64");
        if decoded_len != span {
            return Err(ObservationParamsError::OutputLengthMismatch {
                decoded: decoded_len,
                span,
            });
        }
        if gap.is_some_and(|range| {
            range.end_offset() != history_start_offset || start_offset != history_start_offset
        }) {
            return Err(ObservationParamsError::InvalidOutputGap);
        }
        if has_more != (next < runtime_end) {
            return Err(ObservationParamsError::InvalidOutputHasMore);
        }

        Ok(Self {
            session_id,
            runtime,
            history_start_offset,
            start_offset,
            next_offset,
            runtime_end_offset,
            data_base64,
            gap,
            has_more,
            timed_out,
        })
    }

    /// Returns the logical session that owns the output.
    #[must_use]
    pub const fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    /// Returns the runtime identity that scopes the offsets.
    #[must_use]
    pub const fn runtime(&self) -> &SessionRuntimeIdentity {
        &self.runtime
    }

    /// Returns the first retained output offset.
    #[must_use]
    pub const fn history_start_offset(&self) -> OutputOffset {
        self.history_start_offset
    }

    /// Returns the first byte offset included in this response.
    #[must_use]
    pub const fn start_offset(&self) -> OutputOffset {
        self.start_offset
    }

    /// Returns the exclusive cursor for the next request.
    #[must_use]
    pub const fn next_offset(&self) -> OutputOffset {
        self.next_offset
    }

    /// Returns the current exclusive runtime end offset.
    #[must_use]
    pub const fn runtime_end_offset(&self) -> OutputOffset {
        self.runtime_end_offset
    }

    /// Returns the canonical standard-base64 output data.
    #[must_use]
    pub fn data_base64(&self) -> &str {
        &self.data_base64
    }

    /// Returns the missing retained-history range, when present.
    #[must_use]
    pub const fn gap(&self) -> Option<SessionOutputGap> {
        self.gap
    }

    /// Reports whether more output is immediately available.
    #[must_use]
    pub const fn has_more(&self) -> bool {
        self.has_more
    }

    /// Reports whether a bounded output wait elapsed.
    #[must_use]
    pub const fn timed_out(&self) -> bool {
        self.timed_out
    }
}

impl<'de> Deserialize<'de> for SessionOutputResult {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct WireResult {
            session_id: SessionId,
            worker_instance_id: String,
            runtime_generation: RuntimeGeneration,
            history_start_offset: OutputOffset,
            start_offset: OutputOffset,
            next_offset: OutputOffset,
            runtime_end_offset: OutputOffset,
            data_base64: String,
            #[serde(default)]
            gap: Option<SessionOutputGap>,
            has_more: bool,
            timed_out: bool,
        }

        let wire = WireResult::deserialize(deserializer)?;
        let runtime = SessionRuntimeIdentity::new(wire.worker_instance_id, wire.runtime_generation)
            .map_err(serde::de::Error::custom)?;
        Self::new(
            wire.session_id,
            runtime,
            wire.history_start_offset,
            wire.start_offset,
            wire.next_offset,
            wire.runtime_end_offset,
            wire.data_base64,
            wire.gap,
            wire.has_more,
            wire.timed_out,
        )
        .map_err(serde::de::Error::custom)
    }
}

/// Parameters for `session.search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionSearchParams.ts"))]
pub struct SessionSearchParams {
    /// Regex pattern applied to every target session's retained output.
    pattern: String,
    /// Sessions to search, in target order. An empty list searches every live
    /// managed session of the daemon in session-id order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<Vec<SessionId>>"))]
    session_ids: Vec<SessionId>,
    /// Per-session hit cap. Omission takes the daemon default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    max_hits_per_session: Option<u32>,
    /// Overall hit cap across all targets. Omission takes the daemon default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    max_hits: Option<u32>,
    /// Deadline for the whole call, including every session scan. Omission
    /// takes the daemon default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    timeout_ms: Option<u32>,
}

/// Search parameter validation failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SearchParamsError {
    /// The pattern is empty or beyond [`crate::MAX_SESSION_SEARCH_PATTERN_BYTES`].
    #[error("{field} must be between 1 and {maximum} bytes, got {actual}")]
    PatternBytes {
        /// Offending field name.
        field: &'static str,
        /// Accepted inclusive maximum.
        maximum: usize,
        /// Rejected byte count.
        actual: usize,
    },
    /// A cap is zero or above its ceiling.
    #[error("{field} must be between 1 and {maximum}, got {actual}")]
    HitCap {
        /// Offending field name.
        field: &'static str,
        /// Accepted inclusive maximum.
        maximum: u32,
        /// Rejected value.
        actual: u32,
    },
    /// The deadline is zero or above its ceiling.
    #[error("{field} must be between 1 and {maximum}, got {actual}")]
    Timeout {
        /// Offending field name.
        field: &'static str,
        /// Accepted inclusive maximum.
        maximum: u32,
        /// Rejected value.
        actual: u32,
    },
    /// Too many explicit session targets, or a list with duplicates.
    #[error("{field} accepts at most {maximum} distinct sessions")]
    Targets {
        /// Offending field name.
        field: &'static str,
        /// Accepted inclusive maximum.
        maximum: usize,
    },
}

impl SessionSearchParams {
    /// Creates a bounded search request.
    ///
    /// # Errors
    ///
    /// Returns [`SearchParamsError`] for a mis-sized pattern, a zero or
    /// over-ceiling cap or deadline, or a duplicated or over-count target list.
    pub fn new(
        pattern: String,
        session_ids: Vec<SessionId>,
        max_hits_per_session: Option<u32>,
        max_hits: Option<u32>,
        timeout_ms: Option<u32>,
    ) -> Result<Self, SearchParamsError> {
        let length = pattern.len();
        if length == 0 || length > MAX_SESSION_SEARCH_PATTERN_BYTES {
            return Err(SearchParamsError::PatternBytes {
                field: "pattern",
                maximum: MAX_SESSION_SEARCH_PATTERN_BYTES,
                actual: length,
            });
        }
        if session_ids.len() > MAX_SESSION_SEARCH_TARGETS {
            return Err(SearchParamsError::Targets {
                field: "session_ids",
                maximum: MAX_SESSION_SEARCH_TARGETS,
            });
        }
        let mut seen = std::collections::HashSet::new();
        if !session_ids.iter().all(|id| seen.insert(id.clone())) {
            return Err(SearchParamsError::Targets {
                field: "session_ids",
                maximum: MAX_SESSION_SEARCH_TARGETS,
            });
        }
        for (field, value, ceiling) in [
            (
                "max_hits_per_session",
                max_hits_per_session,
                MAX_SESSION_SEARCH_HITS_PER_SESSION,
            ),
            ("max_hits", max_hits, MAX_SESSION_SEARCH_HITS),
        ] {
            let Some(value) = value else {
                continue;
            };
            if value == 0 || value > ceiling {
                return Err(SearchParamsError::HitCap {
                    field,
                    maximum: ceiling,
                    actual: value,
                });
            }
        }
        if let Some(timeout) = timeout_ms {
            if timeout == 0 || timeout > MAX_SESSION_SEARCH_TIMEOUT_MS {
                return Err(SearchParamsError::Timeout {
                    field: "timeout_ms",
                    maximum: MAX_SESSION_SEARCH_TIMEOUT_MS,
                    actual: timeout,
                });
            }
        }
        Ok(Self {
            pattern,
            session_ids,
            max_hits_per_session,
            max_hits,
            timeout_ms,
        })
    }

    /// Returns the regex pattern.
    #[must_use]
    pub fn pattern(&self) -> &str {
        &self.pattern
    }

    /// Returns the explicit targets; empty means every live managed session.
    #[must_use]
    pub fn session_ids(&self) -> &[SessionId] {
        &self.session_ids
    }

    /// Returns the per-session hit cap.
    #[must_use]
    pub const fn max_hits_per_session(&self) -> Option<u32> {
        self.max_hits_per_session
    }

    /// Returns the overall hit cap.
    #[must_use]
    pub const fn max_hits(&self) -> Option<u32> {
        self.max_hits
    }

    /// Returns the requested deadline in milliseconds.
    #[must_use]
    pub const fn timeout_ms(&self) -> Option<u32> {
        self.timeout_ms
    }
}

impl<'de> Deserialize<'de> for SessionSearchParams {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct WireParams {
            pattern: String,
            #[serde(default)]
            session_ids: Vec<SessionId>,
            #[serde(default)]
            max_hits_per_session: Option<u32>,
            #[serde(default)]
            max_hits: Option<u32>,
            #[serde(default)]
            timeout_ms: Option<u32>,
        }

        let wire = WireParams::deserialize(deserializer)?;
        Self::new(
            wire.pattern,
            wire.session_ids,
            wire.max_hits_per_session,
            wire.max_hits,
            wire.timeout_ms,
        )
        .map_err(serde::de::Error::custom)
    }
}

/// One match in a session's retained output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionSearchHit.ts"))]
pub struct SessionSearchHit {
    /// Logical session whose ring matched.
    pub session_id: SessionId,
    /// Absolute runtime offset of the first matched byte; the cursor a client
    /// jumps to with `session output`.
    pub offset: OutputOffset,
    /// Absolute offset of the first byte of the line containing the match.
    pub line_start: OutputOffset,
    /// Exclusive offset after the line's terminator, or after the retained
    /// end when the line is still open.
    pub line_end: OutputOffset,
    /// Bounded excerpt of the containing line, lossy UTF-8, at most
    /// [`crate::MAX_SESSION_SEARCH_EXCERPT_BYTES`] bytes.
    pub excerpt: String,
}

/// Why one target session contributed no hits to a `session.search` result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionSearchSkipReason.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SessionSearchSkipReason {
    /// The session's worker predates output search and does not serve it.
    #[serde(rename = "search_unsupported")]
    SearchUnsupported,
    /// The session's runtime was replaced or ended while it was searched; its
    /// partial hits were dropped.
    #[serde(rename = "runtime_changed")]
    RuntimeChanged,
    /// The session's worker refused or failed the scan; it is skipped so one
    /// broken runtime never fails a fleet-wide search.
    #[serde(rename = "scan_failed")]
    ScanFailed,
    /// The call's deadline had already passed when this session's scan would
    /// have started; no scan was attempted.
    #[serde(rename = "deadline_truncated")]
    DeadlineTruncated,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(SessionSearchSkipReason);

impl std::fmt::Display for SessionSearchSkipReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::SearchUnsupported => "search_unsupported",
            Self::RuntimeChanged => "runtime_changed",
            Self::ScanFailed => "scan_failed",
            Self::DeadlineTruncated => "deadline_truncated",
            Self::Unknown => "unknown",
        };
        f.write_str(s)
    }
}

/// One target session a `session.search` could not report hits for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionSearchSkip.ts"))]
pub struct SessionSearchSkip {
    /// Logical session that was skipped.
    pub session_id: SessionId,
    /// Why it contributed nothing.
    pub reason: SessionSearchSkipReason,
}

/// Result of `session.search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionSearchResult.ts"))]
pub struct SessionSearchResult {
    /// Matches in session-id order, then offset order. Empty when nothing
    /// matched or every target was skipped.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<Vec<SessionSearchHit>>"))]
    pub hits: Vec<SessionSearchHit>,
    /// Number of target sessions actually scanned.
    pub sessions_searched: u32,
    /// Targets that contributed no hits for a stated reason.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<Vec<SessionSearchSkip>>"))]
    pub skipped: Vec<SessionSearchSkip>,
    /// Sessions whose ring may hold more matches than reported: the scan hit
    /// its per-session cap, the overall cap cut the session's hit list
    /// short, the deadline or the response budget truncated the scan, or the
    /// worker's response was trimmed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<Vec<SessionId>>"))]
    pub sessions_with_more: Vec<SessionId>,
    /// Whether the overall hit cap stopped the scan; more matches may exist.
    pub total_cap_hit: bool,
    /// Whether the deadline ended some session's scan; its hits cover only the
    /// scanned prefix.
    pub deadline_hit: bool,
}

impl SessionSearchResult {
    /// Assembles a validated result.
    ///
    /// # Errors
    ///
    /// Returns [`ObservationParamsError::InvalidOutputOffsetOrder`] when a
    /// hit's offsets are not ordered `line_start <= offset < line_end`.
    pub fn new(
        hits: Vec<SessionSearchHit>,
        sessions_searched: u32,
        skipped: Vec<SessionSearchSkip>,
        sessions_with_more: Vec<SessionId>,
        total_cap_hit: bool,
        deadline_hit: bool,
    ) -> Result<Self, ObservationParamsError> {
        for hit in &hits {
            if hit.line_start.get() > hit.offset.get() || hit.offset.get() >= hit.line_end.get() {
                return Err(ObservationParamsError::InvalidOutputOffsetOrder);
            }
        }
        Ok(Self {
            hits,
            sessions_searched,
            skipped,
            sessions_with_more,
            total_cap_hit,
            deadline_hit,
        })
    }

    /// Returns the matches.
    #[must_use]
    pub fn hits(&self) -> &[SessionSearchHit] {
        &self.hits
    }

    /// Returns how many sessions were scanned.
    #[must_use]
    pub const fn sessions_searched(&self) -> u32 {
        self.sessions_searched
    }

    /// Returns the skipped targets.
    #[must_use]
    pub fn skipped(&self) -> &[SessionSearchSkip] {
        &self.skipped
    }

    /// Returns the sessions that may hold more matches than reported.
    #[must_use]
    pub fn sessions_with_more(&self) -> &[SessionId] {
        &self.sessions_with_more
    }

    /// Returns whether the overall cap stopped the scan.
    #[must_use]
    pub const fn total_cap_hit(&self) -> bool {
        self.total_cap_hit
    }

    /// Returns whether the deadline ended some session's scan.
    #[must_use]
    pub const fn deadline_hit(&self) -> bool {
        self.deadline_hit
    }
}

/// Parameters for the bounded long-poll `session.wait` method.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionWaitParams.ts"))]
pub struct SessionWaitParams {
    /// Session to observe.
    session_id: SessionId,
    /// Runtime identity whose replacement should wake the waiter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    runtime: Option<SessionRuntimeIdentity>,
    /// Session update cursor in the daemon's RFC 3339 wire format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    after_updated_at: Option<String>,
    /// Terminal watermark cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    after_terminal_watermark: Option<TerminalWatermark>,
    /// Output cursor scoped by [`Self::runtime`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    after_output_offset: Option<OutputOffset>,
    /// Terminal states that complete the wait when observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    states: Option<Vec<SessionState>>,
    /// Agent activities that complete the wait when observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    activities: Option<Vec<AgentActivity>>,
    /// Required nonzero bounded wait duration.
    timeout_ms: u32,
}

impl SessionWaitParams {
    /// Creates a validated bounded session wait.
    ///
    /// # Errors
    ///
    /// Returns [`ObservationParamsError`] when the timeout is zero, a present
    /// predicate is empty, a runtime-scoped cursor lacks a runtime identity, a
    /// timestamp is invalid, or no wake predicate is supplied.
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are the independent public wait predicates"
    )]
    pub fn new(
        session_id: SessionId,
        runtime: Option<SessionRuntimeIdentity>,
        after_updated_at: Option<String>,
        after_terminal_watermark: Option<TerminalWatermark>,
        after_output_offset: Option<OutputOffset>,
        states: Option<Vec<SessionState>>,
        activities: Option<Vec<AgentActivity>>,
        timeout_ms: u32,
    ) -> Result<Self, ObservationParamsError> {
        if timeout_ms == 0 {
            return Err(ObservationParamsError::ZeroDuration {
                field: "timeout_ms",
            });
        }
        if timeout_ms > MAX_SESSION_WAIT_MS {
            return Err(ObservationParamsError::DurationTooLong {
                field: "timeout_ms",
                maximum: MAX_SESSION_WAIT_MS,
                actual: timeout_ms,
            });
        }
        if (after_terminal_watermark.is_some() || after_output_offset.is_some())
            && runtime.is_none()
        {
            return Err(ObservationParamsError::CursorRequiresRuntime {
                cursor: "terminal/output cursor",
            });
        }
        if states.as_ref().is_some_and(Vec::is_empty) {
            return Err(ObservationParamsError::EmptyPredicate { field: "states" });
        }
        if activities.as_ref().is_some_and(Vec::is_empty) {
            return Err(ObservationParamsError::EmptyPredicate {
                field: "activities",
            });
        }
        if let Some(timestamp) = &after_updated_at {
            validate_timestamp(timestamp, "after_updated_at")?;
        }
        if runtime.is_none()
            && after_updated_at.is_none()
            && after_terminal_watermark.is_none()
            && after_output_offset.is_none()
            && states.is_none()
            && activities.is_none()
        {
            return Err(ObservationParamsError::MissingPredicate);
        }
        Ok(Self {
            session_id,
            runtime,
            after_updated_at,
            after_terminal_watermark,
            after_output_offset,
            states,
            activities,
            timeout_ms,
        })
    }

    /// Returns the requested session.
    #[must_use]
    pub const fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    /// Returns the runtime-change predicate and cursor scope.
    #[must_use]
    pub const fn runtime(&self) -> Option<&SessionRuntimeIdentity> {
        self.runtime.as_ref()
    }

    /// Returns the session update cursor.
    #[must_use]
    pub fn after_updated_at(&self) -> Option<&str> {
        self.after_updated_at.as_deref()
    }

    /// Returns the terminal watermark cursor.
    #[must_use]
    pub const fn after_terminal_watermark(&self) -> Option<TerminalWatermark> {
        self.after_terminal_watermark
    }

    /// Returns the output cursor.
    #[must_use]
    pub const fn after_output_offset(&self) -> Option<OutputOffset> {
        self.after_output_offset
    }

    /// Returns lifecycle-state predicates.
    #[must_use]
    pub fn states(&self) -> Option<&[SessionState]> {
        self.states.as_deref()
    }

    /// Returns agent-activity predicates.
    #[must_use]
    pub fn activities(&self) -> Option<&[AgentActivity]> {
        self.activities.as_deref()
    }

    /// Returns the bounded wait duration.
    #[must_use]
    pub const fn timeout_ms(&self) -> u32 {
        self.timeout_ms
    }
}

impl<'de> Deserialize<'de> for SessionWaitParams {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct WireParams {
            session_id: SessionId,
            #[serde(default)]
            runtime: Option<StrictRuntimeIdentity>,
            #[serde(default)]
            after_updated_at: Option<String>,
            #[serde(default)]
            after_terminal_watermark: Option<TerminalWatermark>,
            #[serde(default)]
            after_output_offset: Option<OutputOffset>,
            #[serde(default)]
            states: Option<Vec<SessionState>>,
            #[serde(default)]
            activities: Option<Vec<AgentActivity>>,
            timeout_ms: u32,
        }
        let wire = WireParams::deserialize(deserializer)?;
        Self::new(
            wire.session_id,
            wire.runtime.map(|runtime| runtime.0),
            wire.after_updated_at,
            wire.after_terminal_watermark,
            wire.after_output_offset,
            wire.states,
            wire.activities,
            wire.timeout_ms,
        )
        .map_err(serde::de::Error::custom)
    }
}

/// Reason a bounded `session.wait` request completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionWaitReason.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SessionWaitReason {
    /// A requested lifecycle state is current.
    StateMatched,
    /// A requested agent activity is current.
    ActivityMatched,
    /// Metadata changed after the supplied session-update cursor.
    SessionUpdated,
    /// The terminal repaint watermark advanced.
    TerminalChanged,
    /// The runtime output cursor advanced.
    OutputAdvanced,
    /// The supplied runtime identity no longer matches.
    RuntimeChanged,
    /// The requested bounded wait elapsed.
    Timeout,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(SessionWaitReason);

/// Result returned by the bounded long-poll `session.wait` method.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionWaitResult.ts"))]
pub struct SessionWaitResult {
    /// Condition that completed the wait.
    pub reason: SessionWaitReason,
    /// Redacted current public session snapshot.
    pub session: SessionInfo,
    /// Current terminal watermark when a managed terminal is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub terminal_watermark: Option<TerminalWatermark>,
    /// Current output cursor when a managed terminal is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub output_offset: Option<OutputOffset>,
}

/// Parameters for `session.report_native_id`.
///
/// Fire-and-forget capture sent by an agent's `SessionStart` hook (see
/// `docs/architecture.md` "PTY/TUI Agent Runtime"). The hook learns the pohunek
/// `session_id` and `agent` from the launch-time handshake env and reads the
/// agent's own `native_session_id` (and optional `transcript_path`) from its
/// stdin JSON. The daemon records it as the session's resume binding.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "SessionReportNativeIdParams.ts")
)]
pub struct SessionReportNativeIdParams {
    /// The pohunek session id the agent was launched under.
    session_id: SessionId,
    /// Worker instance that received the report.
    worker_instance_id: String,
    /// Agent profile name reporting its native session id.
    agent: String,
    /// Reporting process identifier.
    pid: u32,
    /// Kernel process-start identity paired with [`Self::pid`].
    pid_start_identity: ProcessStartIdentity,
    /// Strictly monotonic report sequence for this process/runtime claim.
    sequence: ReportSequence,
    /// RFC 3339 expiry after which the report is invalid.
    expires_at: String,
    /// The agent's own native session identifier used to build the resume argv.
    native_session_id: String,
    /// Optional transcript path reported by the agent (Claude provides one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    transcript_path: Option<String>,
    /// Opts into the retryable admission answer: when the session's worker
    /// cannot report its hook schema, the daemon waits only its configured
    /// admission wait and answers `hook_schema_unavailable` instead of the
    /// refusal a schema denial gets. Reporters send it only to a daemon that
    /// announced support through the launch environment.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    retryable_admission: bool,
}

impl SessionReportNativeIdParams {
    /// Creates a validated ordered native-identity report.
    ///
    /// # Errors
    ///
    /// Returns [`ObservationParamsError`] for invalid identifiers, zero PID, or
    /// a non-RFC-3339 expiry.
    #[expect(
        clippy::too_many_arguments,
        reason = "all arguments are authenticated identity-claim coordinates"
    )]
    pub fn new(
        session_id: SessionId,
        worker_instance_id: impl Into<String>,
        agent: impl Into<String>,
        pid: u32,
        pid_start_identity: ProcessStartIdentity,
        sequence: ReportSequence,
        expires_at: impl Into<String>,
        native_session_id: impl Into<String>,
        transcript_path: Option<String>,
    ) -> Result<Self, ObservationParamsError> {
        let worker_instance_id = worker_instance_id.into();
        let agent = agent.into();
        let expires_at = expires_at.into();
        let native_session_id = native_session_id.into();
        validate_bounded_identifier(
            &worker_instance_id,
            "worker_instance_id",
            MAX_WORKER_INSTANCE_ID_BYTES,
        )?;
        validate_identifier(&agent, "agent")?;
        validate_identifier(&native_session_id, "native_session_id")?;
        if pid == 0 {
            return Err(ObservationParamsError::ZeroPid);
        }
        validate_timestamp(&expires_at, "expires_at")?;
        Ok(Self {
            session_id,
            worker_instance_id,
            agent,
            pid,
            pid_start_identity,
            sequence,
            expires_at,
            native_session_id,
            transcript_path,
            retryable_admission: false,
        })
    }

    /// Returns the report with the retryable admission answer requested.
    #[must_use]
    pub const fn with_retryable_admission(mut self, retryable: bool) -> Self {
        self.retryable_admission = retryable;
        self
    }

    /// Whether the reporter asked for the retryable admission answer.
    #[must_use]
    pub const fn retryable_admission(&self) -> bool {
        self.retryable_admission
    }

    /// Returns the logical session receiving the report.
    #[must_use]
    pub const fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    /// Returns the exact worker instance identifier.
    #[must_use]
    pub fn worker_instance_id(&self) -> &str {
        &self.worker_instance_id
    }

    /// Returns the reporting agent profile.
    #[must_use]
    pub fn agent(&self) -> &str {
        &self.agent
    }

    /// Returns the reporting process identifier.
    #[must_use]
    pub const fn pid(&self) -> u32 {
        self.pid
    }

    /// Returns the paired kernel process-start identity.
    #[must_use]
    pub const fn pid_start_identity(&self) -> ProcessStartIdentity {
        self.pid_start_identity
    }

    /// Returns the monotonic report sequence.
    #[must_use]
    pub const fn sequence(&self) -> ReportSequence {
        self.sequence
    }

    /// Returns the validated RFC 3339 expiry.
    #[must_use]
    pub fn expires_at(&self) -> &str {
        &self.expires_at
    }

    /// Returns the provider-native recovery reference.
    #[must_use]
    pub fn native_session_id(&self) -> &str {
        &self.native_session_id
    }

    /// Returns the optional provider-native transcript path.
    #[must_use]
    pub fn transcript_path(&self) -> Option<&str> {
        self.transcript_path.as_deref()
    }
}

impl<'de> Deserialize<'de> for SessionReportNativeIdParams {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct WireParams {
            session_id: SessionId,
            worker_instance_id: String,
            agent: String,
            pid: u32,
            pid_start_identity: ProcessStartIdentity,
            sequence: ReportSequence,
            expires_at: String,
            native_session_id: String,
            #[serde(default)]
            transcript_path: Option<String>,
            #[serde(default)]
            retryable_admission: bool,
        }
        let wire = WireParams::deserialize(deserializer)?;
        Self::new(
            wire.session_id,
            wire.worker_instance_id,
            wire.agent,
            wire.pid,
            wire.pid_start_identity,
            wire.sequence,
            wire.expires_at,
            wire.native_session_id,
            wire.transcript_path,
        )
        .map(|params| params.with_retryable_admission(wire.retryable_admission))
        .map_err(serde::de::Error::custom)
    }
}

impl std::fmt::Debug for SessionReportNativeIdParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionReportNativeIdParams")
            .field("session_id", &self.session_id)
            .field("worker_instance_id", &self.worker_instance_id)
            .field("agent", &self.agent)
            .field("pid", &self.pid)
            .field("pid_start_identity", &self.pid_start_identity)
            .field("sequence", &self.sequence)
            .field("expires_at", &self.expires_at)
            .field("retryable_admission", &self.retryable_admission)
            .field("native_session_id", &"[REDACTED]")
            .field(
                "transcript_path",
                &self.transcript_path.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

/// Result returned by `session.report_native_id`.
///
/// The hook fires-and-forgets and ignores this body; it exists so the method has
/// a typed, round-trippable response like every other control method.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "SessionReportNativeIdResult.ts")
)]
pub struct SessionReportNativeIdResult {
    /// Whether the daemon recorded the report as a resume binding.
    pub recorded: bool,
}

/// Parameters for `session.report_agent`.
///
/// Fire-and-forget capture sent by an agent launched inside an existing
/// session. The daemon treats it as active runtime identity only; it does not
/// replace the parent session's launch agent or native resume binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionReportAgentParams.ts"))]
pub struct SessionReportAgentParams {
    /// The pohunek session id that currently hosts the nested agent.
    pub session_id: SessionId,
    /// Hook source identifier, usually `pohunek:<agent>`.
    pub source: String,
    /// Agent profile name reporting active ownership of the session.
    pub agent: String,
    /// Current activity reported by the hook, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub activity: Option<AgentActivity>,
    /// Optional monotonic sequence from the reporting hook.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub seq: Option<ReportSequence>,
    /// OS pid of the active nested agent process, when the hook can report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub pid: Option<u32>,
    /// Kernel process-start identity paired with [`Self::pid`]. The daemon
    /// refuses the report when the process it reads for the pid differs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub pid_start_identity: Option<ProcessStartIdentity>,
    /// Sequence on the session host's `CLOCK_MONOTONIC` clock, the clock the
    /// worker hook path orders reports with. It is distinct from [`Self::seq`],
    /// which orders wall-clock reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub monotonic_sequence: Option<ReportSequence>,
    /// Native session id for the active nested agent, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub agent_session_id: Option<String>,
    /// Native session path for the active nested agent, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub agent_session_path: Option<String>,
    /// Opts into the retryable admission answer: when the session's worker
    /// cannot report its hook schema, the daemon waits only its configured
    /// admission wait and answers `hook_schema_unavailable` instead of the
    /// refusal a schema denial gets. Reporters send it only to a daemon that
    /// announced support through the launch environment.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub retryable_admission: bool,
}

/// Parameters for `session.release_agent`.
///
/// Fire-and-forget release sent by a nested agent hook when the active agent no
/// longer owns the host session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionReleaseAgentParams.ts"))]
pub struct SessionReleaseAgentParams {
    /// The pohunek session id that currently hosts the nested agent.
    pub session_id: SessionId,
    /// Hook source identifier, usually `pohunek:<agent>`.
    pub source: String,
    /// Agent profile name releasing active ownership of the session.
    pub agent: String,
    /// Optional monotonic sequence from the reporting hook.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub seq: Option<ReportSequence>,
    /// OS pid of the agent process that releases, when the hook can report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub pid: Option<u32>,
    /// Kernel process-start identity paired with [`Self::pid`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub pid_start_identity: Option<ProcessStartIdentity>,
    /// Sequence on the session host's `CLOCK_MONOTONIC` clock; see
    /// [`SessionReportAgentParams::monotonic_sequence`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub monotonic_sequence: Option<ReportSequence>,
    /// Opts into the retryable admission answer: when the session's worker
    /// cannot report its hook schema, the daemon waits only its configured
    /// admission wait and answers `hook_schema_unavailable` instead of the
    /// refusal a schema denial gets. Reporters send it only to a daemon that
    /// announced support through the launch environment.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub retryable_admission: bool,
}

/// Result returned by `session.report_agent`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionReportAgentResult.ts"))]
pub struct SessionReportAgentResult {
    /// Whether the daemon recorded the active-agent report.
    pub recorded: bool,
}

/// Result returned by `session.release_agent`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionReleaseAgentResult.ts"))]
pub struct SessionReleaseAgentResult {
    /// Whether the daemon released the active-agent report.
    pub released: bool,
}

/// Parameters for `session.detach`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionDetachParams.ts"))]
pub struct SessionDetachParams {
    /// Active attach stream to detach.
    pub stream_id: String,
}

/// Result returned by `session.detach`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionDetachResult.ts"))]
pub struct SessionDetachResult {
    /// Whether an active attach stream was detached.
    pub detached: bool,
    /// Stream-local failure recorded before the raw connection closed.
    ///
    /// Clients should surface this error instead of treating the closure as a
    /// transient daemon or runtime replacement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub error: Option<ProtocolError>,
}

/// Parameters for `session.resize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionResizeParams.ts"))]
pub struct SessionResizeParams {
    /// Session whose PTY should be resized.
    pub session_id: SessionId,
    /// Updated terminal width in columns.
    pub cols: u16,
    /// Updated terminal height in rows.
    pub rows: u16,
    /// Attach stream issuing the resize, when it comes from an attached client.
    ///
    /// A resize carrying a viewer's stream id is refused with
    /// `not_attach_owner` and leaves the PTY untouched. Absent keeps today's
    /// control-plane behaviour, which is not attributed to any attach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub attach: Option<String>,
}

/// Header sent as the first line on a raw attach connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AttachHeader.ts"))]
pub struct AttachHeader {
    /// One-shot stream identifier returned by `session.attach`.
    pub attach: String,
}

/// Lifecycle state of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionState.ts"))]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    /// The daemon accepted the session and is starting its process.
    Starting,
    /// The session process is running.
    Running,
    /// A stop was requested and the session is winding down.
    Stopped,
    /// The session completed successfully.
    Done,
    /// The session failed.
    Failed,
}

/// Availability of the PTY runtime backing a logical session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "RuntimeState.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum RuntimeState {
    /// A worker unit is being initialized.
    Starting,
    /// The existing worker and PTY are connected.
    Live,
    /// The daemon is reconnecting to a known worker.
    Reconnecting,
    /// The worker observed a terminal child outcome.
    Terminal,
    /// The worker or host was lost and the PTY no longer exists.
    Lost,
    /// More than one runtime identity claims the logical session.
    Conflict,
    /// The live worker has no compatible private protocol version.
    Incompatible,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one. It is treated
    /// as a runtime that may still be live and is never stoppable or removable.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(RuntimeState);

/// Discovery classification for one independently surviving worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "RuntimeInventoryStatus.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum RuntimeInventoryStatus {
    /// The worker is the unique authenticated runtime for its logical session.
    Managed,
    /// The worker has no matching logical session and is deliberately left alive.
    Orphaned,
    /// Multiple authenticated workers claim the same logical session.
    Conflict,
    /// The worker speaks no compatible private protocol version.
    Incompatible,
    /// The runtime-directory, logical-record, and worker identities disagree.
    IdentityMismatch,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(RuntimeInventoryStatus);

/// Public, read-only inventory entry for one discovered worker endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "RuntimeInventoryEntry.ts"))]
pub struct RuntimeInventoryEntry {
    /// Owner-private runtime-directory name containing the worker socket.
    pub runtime_slot: String,
    /// Session identity authenticated through the worker protocol, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub claimed_session_id: Option<String>,
    /// Stable worker identity, when negotiation and inspection succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub worker_id: Option<String>,
    /// Current worker instance identity, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub worker_instance_id: Option<String>,
    /// Fail-closed discovery classification.
    pub status: RuntimeInventoryStatus,
    /// Stable machine-readable explanation for non-managed entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub reason: Option<String>,
}

/// Event payload emitted when discovery quarantines a worker endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "RuntimeInventoryEvent.ts"))]
pub struct RuntimeInventoryEvent {
    /// Newly classified worker endpoint.
    pub entry: RuntimeInventoryEntry,
}

/// Runtime generation attached to a logical session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionRuntime.ts"))]
pub struct SessionRuntime {
    /// Current runtime availability.
    pub state: RuntimeState,
    /// Monotonic generation scoped to the logical session.
    pub runtime_generation: RuntimeGeneration,
    /// Stable owner of the PTY, when one is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub worker_id: Option<String>,
    /// Worker instance identity, when one is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub worker_instance_id: Option<String>,
    /// Timestamp at which this runtime generation started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub started_at: Option<String>,
    /// Timestamp of the latest successful daemon connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub last_connected_at: Option<String>,
    /// Stable machine-readable reason when the runtime is unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub loss_reason: Option<String>,
    /// How the service manager saw the worker end, when it still held a
    /// failed result at the moment of loss.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub exit: Option<RuntimeExit>,
    /// Why the runtime was lost when no service-manager verdict exists: the
    /// manager that held the worker, or the host, is gone. Open string;
    /// clients must tolerate a value they do not know. The documented values
    /// are `user_manager_lost` and `host_restarted`. Set only while `exit` is
    /// absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub loss_cause: Option<String>,
    /// Whether the daemon's record of this `conflict` runtime names the worker
    /// generation (the supervised job) that `session.stop` and `session.remove`
    /// prove before they act. Set only while [`Self::state`] is `conflict`;
    /// stored records never carry it. `None` from a daemon that predates the
    /// field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub generation_recorded: Option<bool>,
}

impl SessionRuntime {
    /// Whether a `conflict` runtime names what the daemon proves before it
    /// stops or removes the session: the worker, the worker instance, and a
    /// recorded generation. A peer that predates
    /// [`Self::generation_recorded`] is taken to record one.
    fn names_provable_conflict(&self) -> bool {
        self.worker_id.is_some()
            && self.worker_instance_id.is_some()
            && self.generation_recorded != Some(false)
    }
}

/// The end of a worker as recorded by the service manager.
///
/// `cause` is an open string: clients must tolerate a value they do not
/// know. The documented values are `oom_kill`, `signal`, `exit_code`,
/// `core_dump`, `timeout`, `watchdog`, `resources` and `other`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "RuntimeExit.ts"))]
pub struct RuntimeExit {
    /// Why the service manager ended the worker.
    pub cause: String,
    /// Signal that ended the worker process, when it was killed by one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub signal: Option<i32>,
    /// Exit code of the worker process, when it exited by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub code: Option<i32>,
    /// Which memory killer ended the worker when `cause` is `oom_kill`. Open
    /// string; clients must tolerate a value they do not know. The
    /// documented values are `kernel`, `systemd_oomd` and `jetsam`. Absent
    /// when the evidence does not name exactly one killer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub oom_killer: Option<String>,
    /// Highest memory use of the worker's unit in bytes, children included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub memory_peak_bytes: Option<u64>,
    /// When the worker's main process ended (RFC 3339), per the manager.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub ended_at: Option<String>,
}

impl RuntimeState {
    /// Returns the stable wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Live => "live",
            Self::Reconnecting => "reconnecting",
            Self::Terminal => "terminal",
            Self::Lost => "lost",
            Self::Conflict => "conflict",
            Self::Incompatible => "incompatible",
            Self::Unknown => "unknown",
        }
    }
}

impl SessionState {
    /// Returns the stable wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Stopped => "stopped",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }

    /// Whether this is a **terminal** state — the session has stopped, completed,
    /// or failed and no longer holds resources (its worktree is free again, no
    /// process is attached). `Starting` and `Running` are the non-terminal,
    /// **live** states. Centralizing the set here keeps every "is this session
    /// still live?" check (daemon lifecycle guards, `project show` worktree
    /// enrichment) in agreement.
    #[must_use]
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Stopped | Self::Done | Self::Failed)
    }
}

/// The kind of a non-fatal session warning.
///
/// The worktree variants mirror a Kandev worktree warning field (see
/// `docs/architecture.md` "Projects and Worktree Isolation"): none of them aborts session
/// creation — the worktree is kept, the warning is surfaced, and the user
/// decides whether to intervene.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionWarningKind.ts"))]
#[serde(rename_all = "snake_case")]
pub enum SessionWarningKind {
    /// A `git fetch` from the configured remote failed; the worktree was bound
    /// from the local base ref instead, which may be out of date.
    Fetch,
    /// The requested base branch was not used: it did not exist and the
    /// worktree was bound from the repository's default branch, or the
    /// session's branch already existed locally at another commit and was
    /// checked out as it is. The `message` says which.
    BaseBranchFallback,
    /// The repository setup script failed; the worktree was kept without it.
    SetupScript,
    /// A lifecycle hook (worktree pre/post-create or -remove, or a session-level
    /// hook) failed, timed out, or could not be run, or the managed hook assets
    /// of the session's agent are installed but outdated (the `message` then
    /// names the `pohunek integration install` command). Non-fatal: the session
    /// proceeds and the worktree is kept. The failing event name + reason ride in
    /// the warning's `message`/`detail`, not the kind (a **unit** variant, so the
    /// enum stays `Copy` and serializes to the bare string `"hook"`).
    /// `session.list` also uses it, without storing it, for a session launched
    /// from a package digest that a recorded catalog revoked: the `detail`
    /// then starts with `package_revoked digest=`.
    Hook,
    /// The session's stored native recovery record could not be completed
    /// after an upgrade, so it cannot resume natively. The session
    /// stays listed; start a new session and resume the native conversation
    /// from the reference in the warning's `detail`.
    NativeRecovery,
    /// A `remote` worktree session started at the local head of a branch that
    /// is ahead of `origin/<branch>`, so commits not on the remote are in the
    /// worktree. The `detail` names both heads.
    BranchAheadOfRemote,
    /// A kind this build does not know, sent by a newer daemon. Decoding a
    /// [`SessionInfo`] drops warnings of this kind, and serializing it fails,
    /// so it never reaches a display or a re-emitted document.
    #[serde(other, skip_serializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

/// A non-fatal warning surfaced for a session.
///
/// Carries a machine-readable [`kind`](Self::kind), a human-readable summary,
/// and optional raw detail (e.g. trimmed git output) for debugging. Never
/// contains secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionWarning.ts"))]
pub struct SessionWarning {
    /// Machine-readable warning kind.
    pub kind: SessionWarningKind,
    /// Human-readable summary of what happened and what was done instead.
    pub message: String,
    /// Optional longer detail (e.g. trimmed git stderr) for diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub detail: Option<String>,
}

/// Decodes [`SessionInfo::warnings`], dropping the warnings of a kind this
/// build does not know.
fn known_warnings<'de, D>(deserializer: D) -> Result<Vec<SessionWarning>, D::Error>
where
    D: Deserializer<'de>,
{
    let mut warnings = Vec::<SessionWarning>::deserialize(deserializer)?;
    warnings.retain(|warning| warning.kind != SessionWarningKind::Unknown);
    Ok(warnings)
}

/// Mutation capabilities frozen for one logical session.
///
/// Clients use these flags to render the resume action without inferring
/// provider behavior from [`SessionInfo::agent`] or [`SessionInfo::agent_base`].
/// A daemon loading a record that predates this field defaults both flags to
/// false, preserving the fail-closed persistence contract.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionCapabilities.ts"))]
pub struct SessionCapabilities {
    /// Whether the session has a frozen native resume operation.
    pub resume: bool,
    /// Always `false`: sessions cannot be forked. The field stays for
    /// clients of earlier releases.
    pub fork: bool,
    /// Keys of a newer daemon this build does not know; refused outside
    /// `protocol::tolerant`.
    #[serde(flatten)]
    #[cfg_attr(feature = "ts", ts(skip))]
    pub unknown_fields: crate::tolerant::UnknownFields,
}

/// Typed reasons the session's recovery resolution refuses an operation its
/// frozen [`SessionCapabilities`] allow.
///
/// Each code is the error code `session.resume` returns for
/// that resolution, derived from the same check that clears the matching
/// capability in a list or inspect response. Refusals that depend on the
/// session's current state or on one request are not listed. Unlike the capability
/// object, this object is open: a newer daemon may add operations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionCapabilityRefusals.ts"))]
pub struct SessionCapabilityRefusals {
    /// Error code `session.resume` refuses with when the recovery resolution
    /// refuses it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub resume: Option<String>,
}

impl SessionCapabilityRefusals {
    /// Whether no operation is refused.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.resume.is_none()
    }
}

/// Pending initial input of a kept `session.new` create.
///
/// Set on `session.list`, `session.inspect` and `session.new` responses (the
/// `SessionInfo` flattened into `SessionNewResult`) and on session events,
/// for a session whose initial-input wait timed out while the agent was
/// `blocked`: the session is kept, the prompt text is held in daemon memory
/// (never persisted at rest), and the same readiness signal the normal
/// initial-input path uses delivers it exactly once. Absent for sessions
/// created without initial input. Computed live; stored records never carry
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionInitialInput.ts"))]
pub struct SessionInitialInput {
    /// Lifecycle of the deferred prompt.
    pub state: SessionInitialInputState,
    /// Why a non-delivered prompt will never arrive. Present only when
    /// `state` is not `delivered`: the daemon dropped the held text on
    /// restart, or discarded it because the session stopped or exited
    /// before readiness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub reason: Option<SessionInitialInputDrop>,
}

impl SessionInitialInput {
    /// A still-pending deferred prompt.
    #[must_use]
    pub const fn pending() -> Self {
        Self {
            state: SessionInitialInputState::Pending,
            reason: None,
        }
    }
}

/// Lifecycle of a deferred initial prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionInitialInputState.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SessionInitialInputState {
    /// The prompt is held and delivered once readiness shows.
    Pending,
    /// The prompt was delivered through the readiness trigger.
    Delivered,
    /// The held prompt was dropped or discarded; `reason` names why.
    Dropped,
    /// A value a newer daemon sent that this build does not know.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(SessionInitialInputState);

/// Why a deferred initial prompt never arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionInitialInputDrop.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SessionInitialInputDrop {
    /// The daemon restarted while the text was held in memory.
    DaemonRestart,
    /// The session stopped before readiness.
    SessionStopped,
    /// The session exited before readiness.
    SessionExited,
    /// The deferred write failed while the session was still running.
    DeliveryFailed,
    /// A value a newer daemon sent that this build does not know.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(SessionInitialInputDrop);

/// The latest placement escape check of a live session.
///
/// A runtime that declares `[placement]` is checked by its worker: a process
/// of the runtime generation that left the PTY's POSIX session as a daemon is
/// reported here. The check kills nothing. The object is set only on
/// `session.inspect` responses of a live session whose worker has run the
/// check; stored records, events and list entries never carry it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionPlacement.ts"))]
pub struct SessionPlacement {
    /// Open string; clients must tolerate a value they do not know. The
    /// documented values are `clean`, `escaped` and `unobservable` (the host
    /// withheld evidence about a candidate, so the generation is not reported
    /// clean).
    pub outcome: String,
    /// The escaped processes, ordered by process id and bounded; empty unless
    /// `outcome` is `escaped`.
    #[serde(default)]
    pub processes: Vec<SessionPlacementProcess>,
}

/// One process a placement check found outside the PTY's POSIX session.
///
/// Only the process id and the kernel command name are reported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionPlacementProcess.ts"))]
pub struct SessionPlacementProcess {
    /// Process id at the time of the check.
    pub pid: u32,
    /// Kernel command name.
    pub comm: String,
}

/// The origin pair of the request that created a session.
///
/// The daemon copies the pair from the request envelope when it handles
/// `session.new`; a client cannot supply it as a parameter.
/// The record is attribution, not a security boundary: a process of the same
/// user can omit the origin variables, and then nothing is recorded. The pair
/// is kept as received and is never resolved against the sessions of this
/// daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SpawnedBy.ts"))]
pub struct SpawnedBy {
    /// Session that sent the creating request.
    pub session_id: SessionId,
    /// Daemon instance that launched `session_id`'s runtime: an earlier
    /// instance on this host or another host, since a worker keeps its launch
    /// daemon id across daemon restarts.
    pub daemon_id: String,
}

/// Attach ownership view attached to a `session.inspect` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionAttachOwnership.ts"))]
pub struct SessionAttachOwnership {
    /// Current owner, when the session has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub owner: Option<SessionAttachClient>,
    /// Every client currently attached, owner included. Each entry carries its
    /// attach `stream_id`, so a client finds its own entry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clients: Vec<SessionAttachClient>,
}

/// One client attached to a session, as reported by `session.inspect`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionAttachClient.ts"))]
pub struct SessionAttachClient {
    /// Self-declared label from `session.attach`, when provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub client_label: Option<String>,
    /// Wall-clock milliseconds since the Unix epoch when the client attached.
    pub since_ms: u64,
    /// Whether this client is the session's current owner.
    pub owner: bool,
    /// Whether the client's stream is still connected. The owner stays listed,
    /// with `connected = false`, for the grace period after it disconnects.
    pub connected: bool,
    /// Attach stream id of this client: the `stream_id` its `session.attach`
    /// returned. Set on `clients` entries only; the `owner` entry can name a
    /// minted token that has not redeemed yet, and that id must not be exposed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub stream_id: Option<String>,
}

/// Summary returned by session lifecycle methods and published by events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionInfo.ts"))]
pub struct SessionInfo {
    /// Stable session identifier.
    pub id: SessionId,
    /// Whether this entry represents an observe-only process outside pohunek.
    ///
    /// `Some(false)` marks a normal PTY-backed session owned by the daemon.
    /// `Some(true)` marks an external agent observed by the opt-in external
    /// observer; those entries are read-only and have no PTY. `None` means the
    /// peer predates this additive field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub external: Option<bool>,
    /// Session-specific mutation capabilities frozen when the session started.
    #[serde(default)]
    pub capabilities: SessionCapabilities,
    /// Why the daemon refuses a capability the frozen [`Self::capabilities`]
    /// allow, set only on list and inspect responses whose capability it
    /// cleared. Stored records and events never carry it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub capability_refusals: Option<SessionCapabilityRefusals>,
    /// Direct-child count, set only on `session.list` responses: the sessions
    /// in that answer whose `spawned_by` names this session. Stored records,
    /// events and `session.inspect` never carry it; absent means unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub children: Option<u32>,
    /// The latest placement escape check of a live session, set only on
    /// `session.inspect` responses. Stored records, events and list entries
    /// never carry it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub placement: Option<SessionPlacement>,
    /// Owner-set display name, or `None` when the session is shown by its id.
    /// Set at `session.new` and changed via `session.rename`; cosmetic only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub name: Option<String>,
    /// Agent profile name backing the session.
    pub agent: String,
    /// Runtime identity backing the session. A grammar-invalid historical label
    /// stays displayable but is never launchable.
    pub agent_base: RuntimeRef,
    /// Human label of the session's agent profile, read live from the profile
    /// file. Set only on `session.list` and `session.inspect` responses, when
    /// the session runs on a labelled profile whose file still parses; absent
    /// for a bare runtime, a missing profile file, or an unparsable one.
    /// Stored records and events never carry it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub agent_display_name: Option<String>,
    /// The choice each option of the session's agent profile launched with:
    /// option id to choice id, defaults included. Empty (absent on the wire)
    /// for a bare runtime and a profile without options. Persisted: a resume
    /// relaunches with these choices.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<BTreeMap<String, String>>"))]
    pub agent_options: BTreeMap<String, String>,
    /// Current working directory for the session.
    pub cwd: PathBuf,
    /// Source that last set [`Self::cwd`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub cwd_source: Option<CwdSource>,
    /// Operating-system process id of the session root process.
    pub pid: u32,
    /// Durable worker runtime information.
    ///
    /// `None` means the peer predates worker-backed sessions or this is an
    /// observe-only external process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub runtime: Option<SessionRuntime>,
    /// Current terminal width in columns.
    pub cols: u16,
    /// Current terminal height in rows.
    pub rows: u16,
    /// Attach ownership and the attached-client list.
    ///
    /// Set only on `session.inspect` responses; stored records, list entries and
    /// events never carry it. Absent means the peer predates ownership-aware
    /// attaches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub attach_ownership: Option<SessionAttachOwnership>,
    /// Current lifecycle state.
    pub state: SessionState,
    /// Source of the current state signal.
    pub state_source: StateSource,
    /// Current detected agent activity, when the detector has published one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub activity: Option<AgentActivity>,
    /// What the agent waits for, present only while [`Self::activity`] is
    /// `blocked` and the program's status record reported the wait. Derived
    /// from the live detector: stored records never carry it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub blocked_kind: Option<BlockedKind>,
    /// The provider error that ended the session's last turn, present from the
    /// report until the next turn. The activity stays the closest existing
    /// state (`idle`: the program is at its prompt), and this condition is what
    /// says the turn failed; [`Self::condition`] reads `error` while it is set.
    /// Derived from the live detector: stored records never carry it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub agent_error: Option<AgentErrorCondition>,
    /// Daemon epoch that scopes [`Self::activity_revision`]. Set only on
    /// `session.list` and `session.inspect` responses; events and stored
    /// records never carry it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub activity_epoch: Option<String>,
    /// Revision of the newest activity the daemon recorded for this session
    /// within [`Self::activity_epoch`], taken with this snapshot. A buffered
    /// `agent_state` of the same runtime and epoch whose `revision` is not
    /// greater is older than the snapshot. Set only on `session.list` and
    /// `session.inspect` responses, and only once activity was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub activity_revision: Option<ActivityRevision>,
    /// Durable provider-managed subagents, including bounded recent history.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<SubagentInfo>,
    /// Latest background-task snapshot, or `None` when no snapshot is held
    /// (no agent has reported one, or the runtime ended).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub background: Option<SessionBackground>,
    /// Active nested agent profile name reported by a session-level hook.
    ///
    /// This is runtime metadata only: it does not change the launch identity in
    /// [`Self::agent`] and is cleared when the nested agent releases the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub active_agent: Option<String>,
    /// Runtime identity for [`Self::active_agent`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub active_agent_base: Option<RuntimeRef>,
    /// OS pid backing [`Self::active_agent`], when process facts have bound it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub active_agent_pid: Option<u32>,
    /// Native session id for the active nested agent, when reported.
    ///
    /// This metadata is distinct from [`Self::native_session_id`] and never acts
    /// as the parent session's resume binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub active_agent_session_id: Option<String>,
    /// Native session path for the active nested agent, when reported.
    ///
    /// This metadata is distinct from [`Self::native_session_path`] and never
    /// acts as the parent session's resume binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub active_agent_session_path: Option<String>,
    /// Selected native conversation id of the verified launch agent, when one
    /// has been reported. A later verified in-session switch replaces it.
    /// Recovery still requires a valid transcript and runtime binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub native_session_id: Option<String>,
    /// Native agent session **path** captured via the `SessionStart` hook, for an
    /// agent whose host profile resumes from a transcript path rather than an
    /// opaque id (`ref_kind = "path"`, Part C). Mutually exclusive with
    /// [`Self::native_session_id`]: a session resumes by exactly one of the two,
    /// chosen by its frozen `ref_kind`. `None` for the common id-resuming agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub native_session_path: Option<String>,
    /// Last verified file modification of the selected native conversation.
    ///
    /// RFC3339 UTC, currently derived for Claude from a regular transcript
    /// file under its effective config home when `session.inspect` or
    /// `session.list` responds.
    /// `None` means no native file activity was verified. This never falls
    /// back to the control-plane [`Self::updated_at`] timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub native_last_activity_at: Option<String>,
    /// Project this session belongs to, by derived id (`p-…`), when it started
    /// inside (or was pointed at) a git repository. `None` for a session with no
    /// git identity (a plain shell in a non-git directory).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub project_id: Option<String>,
    /// Current display label of [`Self::project_id`]'s project, **denormalized for
    /// display** and populated only by `session.list` (resolved fresh from the
    /// store at list time, so it reflects a rename). `None` for a session with no
    /// project or on responses that do not enrich it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub project_label: Option<String>,
    /// Whether the session's checkout is a linked git worktree rather than the
    /// repository's main checkout. `Some(true)` for a worktree-per-session, the
    /// detected value for an in-place session in a linked worktree, `Some(false)`
    /// for the main checkout, and `None` when the session has no git identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub is_linked_worktree: Option<bool>,
    /// Source git repository, when the session is bound to a worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub repo: Option<PathBuf>,
    /// Branch checked out in the bound worktree, when the session has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub branch: Option<String>,
    /// Path to the bound worktree, when the session was launched in one. Equal
    /// to `cwd` for worktree sessions; absent for plain-`cwd` sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub worktree_path: Option<PathBuf>,
    /// Non-fatal warnings raised while setting up the worktree. Empty when the
    /// session has no worktree or setup was clean; omitted from the wire form
    /// when empty.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "known_warnings"
    )]
    pub warnings: Vec<SessionWarning>,
    /// Whether the session's PTY output was force-closed when its runtime
    /// ended: a process outside the session's process group kept the terminal
    /// open past the stop deadline or past the drain after the root's own
    /// exit. The session still ended with its root's exit; output the holder
    /// wrote after the close is not retained. Set only on a terminal session
    /// whose exit was observed, and omitted from the wire form when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<bool>"))]
    pub output_force_closed: bool,
    /// Metadata set at creation or updated via `session.set_metadata`.
    /// Owner-controlled; must not contain secrets.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    /// The session whose request created this one, recorded by the daemon from
    /// the request origin and never changed afterwards. `None` when the
    /// creating request carried no origin. See [`SpawnedBy`] for what the
    /// record does and does not prove.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub spawned_by: Option<SpawnedBy>,
    /// Whether the session runs none of the in-repo hook layer
    /// (`.pohunek/hooks/<event>`, `.pohunek/setup`) for any of its lifecycle
    /// hooks and none of git's own hooks (hooks directory and configured
    /// hooks) or fsmonitor hook, and whose daemon git applies no filter
    /// driver, as
    /// [`SessionNewParams::skip_repo_hooks`] requested. Set at
    /// creation and never changed; persisted, so a resume and a daemon
    /// restart keep it. Omitted from the wire form when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<bool>"))]
    pub skip_repo_hooks: bool,
    /// Nearest flagged ancestor isolating this session's attention, set only
    /// on `session.list` responses. `Some` names the ancestor carrying
    /// [`ATTENTION_CHILDREN_METADATA_KEY`] set to [`ATTENTION_CHILDREN_ISOLATE`];
    /// absent means not isolated or unknown. Clients skip roll-up, `Needs you`
    /// and tray counting for a session that carries it. Like
    /// [`Self::capability_refusals`], stored records, events and inspect
    /// responses never carry it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub attention_isolated_by: Option<SessionId>,
    /// Deferred initial prompt of a kept `session.new` create (see
    /// [`SessionInitialInput`]). Absent for sessions created without
    /// initial input. Computed live and carried by list, inspect and new
    /// responses and by session events; stored records never carry it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub initial_input: Option<SessionInitialInput>,
    /// Creation timestamp in the daemon's wire timestamp format.
    pub created_at: String,
    /// Last update timestamp in the daemon's wire timestamp format.
    pub updated_at: String,
    /// When the session entered a terminal state (`stopped`, `done` or
    /// `failed`), in the daemon's wire timestamp format. Set once at that
    /// transition and unaffected by later record updates; retention ages a
    /// finished session from it. Omitted while the session has not ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub ended_at: Option<String>,
    /// Process exit code, when the session has exited with one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub exit_code: Option<i32>,
}

impl SessionInfo {
    /// Whether the session may still own a live PTY runtime.
    ///
    /// An external observe-only entry owns none. Otherwise the session may own
    /// one while its runtime is starting, live, reconnecting, in conflict,
    /// incompatible or of a state this build does not know, or while the session
    /// itself is starting or running.
    #[must_use]
    pub fn may_own_runtime(&self) -> bool {
        if self.external == Some(true) {
            return false;
        }
        let runtime_live = self.runtime.as_ref().is_some_and(|runtime| {
            matches!(
                runtime.state,
                RuntimeState::Starting
                    | RuntimeState::Live
                    | RuntimeState::Reconnecting
                    | RuntimeState::Conflict
                    | RuntimeState::Incompatible
                    | RuntimeState::Unknown
            )
        });
        runtime_live || matches!(self.state, SessionState::Starting | SessionState::Running)
    }

    /// Whether `session.stop` can still act on this session.
    ///
    /// An external observe-only entry has no PTY to stop, a terminal session has
    /// already stopped, and a runtime that is neither connected nor on its way
    /// back cannot be asked to shut one down; neither can a runtime in a state
    /// this build does not know. A [`RuntimeState::Conflict`] runtime is
    /// stoppable when it names its worker and worker instance and does not
    /// report [`SessionRuntime::generation_recorded`] as `false`, because the
    /// daemon stops it by that recorded identity once the worker journal and the
    /// service manager's job prove it; the call can still be refused when the
    /// proof fails. A session with no runtime at all predates worker-backed runtimes
    /// and is treated as stoppable.
    #[must_use]
    pub fn can_stop(&self) -> bool {
        if self.external == Some(true) || self.state.is_terminal() {
            return false;
        }
        self.runtime
            .as_ref()
            .is_none_or(|runtime| match runtime.state {
                RuntimeState::Live | RuntimeState::Starting | RuntimeState::Reconnecting => true,
                RuntimeState::Conflict => runtime.names_provable_conflict(),
                _ => false,
            })
    }

    /// Whether `session.remove` can evict this session.
    ///
    /// Removal is refused for an external entry the daemon does not own, for an
    /// [`RuntimeState::Incompatible`] or [`RuntimeState::Unknown`] runtime, and
    /// for a [`RuntimeState::Conflict`] runtime that does not name its worker and
    /// worker instance, or that reports [`SessionRuntime::generation_recorded`]
    /// as `false`: the identity backing such a session is unresolved and
    /// evicting the record could strand a live PTY. A conflict that does name
    /// them is removable, because the daemon proves the recorded identity before
    /// it retires anything; the call can still be refused when the proof fails.
    /// A conflict without a recorded generation is removed only through
    /// `session.remove_accepting_unconfirmed`, which this helper does not model.
    /// Everything else is removable once it is terminal, still stoppable, or
    /// lost. The daemon's retention sweep applies this rule and additionally
    /// never selects a conflict.
    #[must_use]
    pub fn can_remove(&self) -> bool {
        if self.external == Some(true) {
            return false;
        }
        if self.runtime.as_ref().is_some_and(|runtime| {
            matches!(
                runtime.state,
                RuntimeState::Incompatible | RuntimeState::Unknown
            ) || (runtime.state == RuntimeState::Conflict && !runtime.names_provable_conflict())
        }) {
            return false;
        }
        self.state.is_terminal()
            || self.can_stop()
            || self
                .runtime
                .as_ref()
                .is_some_and(|runtime| runtime.state == RuntimeState::Lost)
    }

    /// The activity cursor of this snapshot, when `session.list` or
    /// `session.inspect` reported one: the daemon epoch scoping the revision
    /// plus the newest recorded activity revision.
    #[must_use]
    pub fn activity_cursor(&self) -> Option<(&str, ActivityRevision)> {
        match (self.activity_epoch.as_deref(), self.activity_revision) {
            (Some(epoch), Some(revision)) => Some((epoch, revision)),
            _ => None,
        }
    }

    /// Whether a buffered `agent_state` event is older than this snapshot.
    ///
    /// Returns `Some(true)` when the event names the snapshot's runtime and
    /// carries the cursor's epoch with a revision at or below the cursor,
    /// `Some(false)` when it names the snapshot's runtime and carries the
    /// cursor's epoch with a newer revision, and `None` when either side has
    /// no cursor, the epochs or runtimes differ, or an identity is missing,
    /// so the two cannot be ordered.
    #[must_use]
    pub fn agent_state_is_stale(&self, event: &AgentStateEvent) -> Option<bool> {
        let (epoch, revision) = self.activity_cursor()?;
        let event_epoch = event.activity_epoch.as_deref()?;
        let event_revision = event.revision?;
        if event_epoch != epoch {
            return None;
        }
        let seed = self.runtime.as_ref()?;
        let (instance, generation) = (seed.worker_instance_id.as_deref()?, seed.runtime_generation);
        let event_runtime = event.runtime.as_ref()?;
        if event_runtime.worker_instance_id() != instance
            || event_runtime.runtime_generation() != generation
        {
            return None;
        }
        Some(event_revision <= revision)
    }
}

/// Payload shared by session lifecycle events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionEvent.ts"))]
pub struct SessionEvent {
    /// Session summary carried by the lifecycle event.
    pub session: SessionInfo,
}

/// Payload for `session_native_recovered`.
///
/// Native recovery preserves the logical session while replacing its PTY
/// runtime generation. The previous runtime may be absent for a session
/// imported from the one-time legacy migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "SessionNativeRecoveredEvent.ts")
)]
pub struct SessionNativeRecoveredEvent {
    /// Recovered logical session and its new runtime.
    pub session: SessionInfo,
    /// Runtime generation replaced by the explicit recovery, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub previous_worker_instance_id: Option<String>,
    /// Newly-created runtime generation, when the active backend exposes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub worker_instance_id: Option<String>,
}

/// Payload for an `agent_state` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AgentStateEvent.ts"))]
pub struct AgentStateEvent {
    /// Session whose activity changed.
    pub session_id: SessionId,
    /// Current detected activity.
    pub activity: AgentActivity,
    /// Signal source that produced the activity value.
    pub source: StateSource,
    /// What the agent waits for, when `activity` is `blocked` and the program's
    /// status record was reported (`unspecified` when it names no kind).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub blocked_kind: Option<BlockedKind>,
    /// The provider error of the activity transition, present exactly when the
    /// program reported a failed turn. Added without a protocol bump: an older
    /// reader ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub agent_error: Option<AgentErrorCondition>,
    /// Runtime that produced this activity transition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub runtime: Option<SessionRuntimeIdentity>,
    /// Daemon epoch that scopes [`Self::revision`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub activity_epoch: Option<String>,
    /// Exact monotonic revision within [`Self::activity_epoch`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub revision: Option<ActivityRevision>,
    /// The stale-record fallback the activity was arbitrated under, frozen
    /// when the fallback began. Present on every `agent_state` event whose
    /// activity comes from a fallback. Added without a protocol bump: an
    /// older reader ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub fallback: Option<ProgramStatusFallback>,
}

/// Payload for a `subagent_state` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SubagentStateEvent.ts"))]
pub struct SubagentStateEvent {
    /// Session that owns the subagent.
    pub session_id: SessionId,
    /// Complete current state for the changed subagent.
    pub subagent: SubagentInfo,
    /// Runtime that accepted the provider hook.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub runtime: Option<SessionRuntimeIdentity>,
}

/// Payload for a `background_state` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "BackgroundStateEvent.ts"))]
pub struct BackgroundStateEvent {
    /// Session that owns the background tasks.
    pub session_id: SessionId,
    /// Complete new snapshot, or `None` when the snapshot was cleared.
    pub background: Option<SessionBackground>,
    /// Runtime that accepted the snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub runtime: Option<SessionRuntimeIdentity>,
}

/// Payload shared by attach lifecycle events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AttachEvent.ts"))]
pub struct AttachEvent {
    /// Session owning the attach stream.
    pub session_id: SessionId,
    /// One-shot attach stream identifier.
    pub stream_id: String,
}

/// Result returned by `session.new`.
///
/// The created session is flattened so the wire shape is a superset of
/// [`SessionInfo`]: a pre-`input` daemon (or any peer that does not understand
/// the field) still produces a plain `SessionInfo` object, and an older client
/// deserializing a newer daemon's reply simply ignores the extra
/// `applied_input` key — fully additive in both directions.
///
/// `applied_input` lets a client that sent [`SessionNewParams::input`] tell
/// whether the daemon actually injected it: a daemon that predates initial-input
/// support silently drops the field and returns `None` here, so the client can
/// warn instead of falsely reporting an injected prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionNewResult.ts"))]
pub struct SessionNewResult {
    /// The freshly created session.
    #[serde(flatten)]
    pub session: SessionInfo,
    /// `Some(true)` when the daemon applied an initial `input` in this same
    /// round-trip; absent when no initial input was requested or the daemon does
    /// not support it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub applied_input: Option<bool>,
    /// Which commit the worktree was built from; present for a worktree
    /// session started with `branch_source: remote`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub worktree_source: Option<WorktreeSource>,
    /// The extra ref the worktree create fetched and pinned. Present on the
    /// first response of a worktree session started with
    /// [`SessionNewParams::fetch_ref`], like `worktree_source`; absent on a
    /// replay and never persisted on [`SessionInfo`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub fetched_ref: Option<FetchedRef>,
    /// With [`SessionNewParams::input_ack_timeout_ms`]: `true` when the agent
    /// showed `working` activity after the initial input was submitted within
    /// the window. `false` when the window elapsed first, the runtime changed,
    /// the session ended, the daemon began shutting down, or the delivery ended
    /// after Enter's send began: the prompt may or may not have been submitted,
    /// so a client must not resend it on `false` alone. The session is kept
    /// either way. Absent when no acknowledgement was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub prompt_delivered: Option<bool>,
    /// `true` when the request's [`SessionNewParams::client_request_id`] named a
    /// session an earlier request created: nothing was created, no hook ran and
    /// no input was injected. `session` is that session as it is now.
    /// `worktree_source` and `prompt_delivered` are facts of the first response
    /// and are absent on a replay. Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub replayed: Option<bool>,
}

/// Result returned by `session.stop`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionStopResult.ts"))]
pub struct SessionStopResult {
    /// Whether the daemon stopped a live session.
    pub stopped: bool,
}

/// Result returned by `session.resume`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionResumeResult.ts"))]
pub struct SessionResumeResult {
    /// Relaunched session summary.
    pub session: SessionInfo,
}

/// A process a removal accepted as possibly belonging to the removed
/// session's runtime without proving it gone.
///
/// Reported by `session.remove_accepting_unconfirmed` when it accepted the
/// process. Carries the process identity and kernel command name only, never
/// its environment or command line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "UnconfirmedProcess.ts"))]
pub struct UnconfirmedProcess {
    /// Operating-system process identifier.
    pub pid: u32,
    /// Kernel process-start identity paired with [`Self::pid`], so a reused
    /// PID is not mistaken for this process.
    pub start_identity: ProcessStartIdentity,
    /// Kernel command name, when the process table still listed the process.
    ///
    /// The process chooses this name, so the daemon shows only ASCII letters,
    /// digits, space and `._-+:@/` literally, writes every other character as a
    /// `\u{..}` escape, and ends a shortened name with `...`. It is safe to
    /// print to a terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub command: Option<String>,
}

/// Result returned by `session.remove`.
///
/// Removal is the one operation that makes a session truly disappear from the
/// daemon: `stop` only flips a live session to a terminal state, but the entry
/// lingers in the registry so `list`/`inspect` keep showing it. `remove` evicts
/// that entry, stopping a still-live session first so removal never orphans a
/// live PTY.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionRemoveResult.ts"))]
pub struct SessionRemoveResult {
    /// Whether the daemon evicted a session entry from its registry. `false`
    /// only when a concurrent remove already evicted the same session.
    pub removed: bool,
    /// Whether a still-live session was stopped as part of this removal.
    pub stopped: bool,
    /// Pohunek-owned worktrees whose checkout this removal deleted.
    pub worktrees_removed: u32,
    /// Pohunek-owned worktrees whose checkout could not be deleted. Their
    /// binding is dropped either way, so the leftover directory is no longer
    /// tracked and needs manual cleanup.
    pub worktrees_failed: u32,
    /// Processes the removal accepted without proving them gone, because the
    /// caller consented to unconfirmed cleanup
    /// (`session.remove_accepting_unconfirmed`). Empty when the
    /// removal needed no consent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accepted_unconfirmed_processes: Vec<UnconfirmedProcess>,
    /// How many processes the removal accepted when more than the list above
    /// holds (the daemon log names all of them). Omitted when the list is
    /// complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub accepted_unconfirmed_total: Option<u32>,
    /// Whether the removal skipped the worker-journal identity proof because
    /// the session's `conflict` runtime names no worker generation and the
    /// caller consented to unconfirmed cleanup. The runtime the record names
    /// was swept by its ownership marker, and so was every runtime any
    /// journal of the session names, within the journaled worker's bounds.
    /// Omitted when `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub identity_proof_skipped: bool,
    /// Non-fatal warnings the removal raised, such as a failing `pre-remove`
    /// or `post-remove` worktree hook. The session record is gone once the
    /// result is returned, so this is the only place they are reported.
    /// Omitted from the wire form when empty.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "known_warnings"
    )]
    pub warnings: Vec<SessionWarning>,
}

/// Maximum sessions one `session.remove_tree` call removes, root included.
///
/// A bounded tree keeps one call's request, report and runtime bounded: the
/// cascade removes through the normal per-session safety, so one oversized
/// tree would otherwise hold the caller's lifecycle lock far past the honest
/// budget the client can offer.
pub const MAX_SESSION_REMOVE_TREE_SESSIONS: usize = 64;

/// Parameters for `session.remove_tree`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionRemoveTreeParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct SessionRemoveTreeParams {
    /// The session whose descendants are removed first, then itself.
    pub session_id: SessionId,
    /// Consent for this call only to accept the unproven cleanup on every
    /// node, like `session.remove_accepting_unconfirmed`. Omitted when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub accept_unconfirmed_cleanup: bool,
}

/// How one node of a `session.remove_tree` call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionTreeOutcome.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SessionTreeOutcome {
    /// The daemon evicted the session entry (a concurrent remove counts).
    Removed,
    /// The daemon kept the session entry, for the recorded keep reason.
    Kept,
    /// The removal failed with the recorded error.
    Refused,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(SessionTreeOutcome);

impl SessionTreeOutcome {
    /// Returns the stable wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Removed => "removed",
            Self::Kept => "kept",
            Self::Refused => "refused",
            Self::Unknown => "unknown",
        }
    }
}

/// Why `session.remove_tree` kept one node of the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionTreeKeepReason.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SessionTreeKeepReason {
    /// The session is still live and was never stopped: the cascade stops
    /// nothing below the named root.
    Live,
    /// The session is live but cannot be stopped, or its runtime cannot be
    /// removed: a generationless `conflict` kept without consent, an
    /// incompatible runtime, or a state `session.remove` would refuse.
    NotRemovable,
    /// The session is external to this daemon's ownership.
    External,
    /// A pohunek-owned worktree of the session holds unsaved or unpushed
    /// work; `hold` names the reason.
    WorktreeHeld,
    /// One of its descendants was kept or refused.
    DescendantKept,
    /// A new direct child appeared after the cascade enumerated the node.
    DescendantAdded,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(SessionTreeKeepReason);

impl SessionTreeKeepReason {
    /// Returns the stable wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::NotRemovable => "not_removable",
            Self::External => "external",
            Self::WorktreeHeld => "worktree_held",
            Self::DescendantKept => "descendant_kept",
            Self::DescendantAdded => "descendant_added",
            Self::Unknown => "unknown",
        }
    }
}

/// One node of a `session.remove_tree` call, in removal order, root last.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionTreeRemoval.ts"))]
pub struct SessionTreeRemoval {
    /// The removed or kept session.
    pub session_id: SessionId,
    /// The session its record names as the origin, when it names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub parent: Option<SessionId>,
    /// The node's depth below the named root, which is depth 0.
    pub depth: u32,
    /// How this node ended.
    pub outcome: SessionTreeOutcome,
    /// Why the node was kept; set only with `kept`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub keep_reason: Option<SessionTreeKeepReason>,
    /// The worktree hold that kept the node; set only with `worktree_held`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub hold: Option<SessionRetentionHold>,
    /// The error that refused the node; set only with `refused`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub error: Option<ProtocolError>,
    /// The per-session removal result; set only with `removed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub removal: Option<SessionRemoveResult>,
}

/// Result returned by `session.remove_tree`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionRemoveTreeResult.ts"))]
pub struct SessionRemoveTreeResult {
    /// Nodes the cascade evicted from the registry.
    pub removed: u32,
    /// Nodes the cascade kept, for the recorded reasons.
    pub kept: u32,
    /// Nodes the cascade refused, with the recorded errors.
    pub refused: u32,
    /// Every node in removal order, the named root last.
    pub sessions: Vec<SessionTreeRemoval>,
}

/// Default interval between daemon-owned session retention sweeps.
///
/// Six hours matches the notification retention cadence. Unrecoverable sessions
/// accumulate slowly, so a tighter interval would only add daemon wakeups
/// without pruning anything sooner in practice.
const DEFAULT_SESSION_SWEEP_INTERVAL_SECS: u32 = 21_600;

/// Default age after which a terminal session becomes eligible for removal.
///
/// Thirty days keeps a finished session listable well past the review window it
/// belongs to. A sweep is destructive — it also deletes the session's logs and
/// any pohunek-owned worktree bound to it — so the default deliberately errs
/// toward keeping the record.
const DEFAULT_SESSION_TERMINAL_TTL_SECS: u32 = 2_592_000;

/// Default age after which a session with a lost runtime becomes eligible.
///
/// Ninety days is three times the terminal grace because a lost runtime is not
/// a finished session: it can still be relaunched with `session resume`, so its
/// record must outlive a long absence from the host.
const DEFAULT_SESSION_LOST_TTL_SECS: u32 = 7_776_000;

/// Default upper bound on removals performed by a single sweep.
///
/// Caps the blast radius of a mistaken policy: a wrong TTL prunes at most this
/// many sessions per interval, leaving the operator time to notice and correct
/// it. The next sweep continues where this one stopped.
const DEFAULT_SESSION_MAX_REMOVALS_PER_SWEEP: u32 = 25;

/// Automatic retention settings for unrecoverable logical sessions.
///
/// A sweep is destructive: it evicts the logical record, deletes the session's
/// logs, and cleans the pohunek-owned worktree bound to it. Automatic sweeps are
/// therefore opt-in via [`Self::enabled`], and the shipped TTLs are generous so
/// that turning them on cannot surprise an operator who still has a stale
/// session parked on a review worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionRetentionPolicy.ts"))]
pub struct SessionRetentionPolicy {
    /// Whether the daemon performs automatic retention sweeps.
    ///
    /// `false` leaves the sweep task running but idle; an explicit
    /// `session.retention.sweep` still applies the TTLs below, because that is
    /// an operator-triggered action rather than an unattended one.
    pub enabled: bool,
    /// Interval between daemon-owned retention sweeps.
    pub sweep_interval_secs: u32,
    /// Age after which a terminal session is removed.
    pub terminal_ttl_secs: u32,
    /// Age after which a session whose runtime is `lost` is removed.
    ///
    /// Separate from [`Self::terminal_ttl_secs`] and expected to be longer: a
    /// lost session is not finished, only unreachable, and may still be
    /// resumable.
    pub lost_ttl_secs: u32,
    /// Upper bound on sessions removed by one sweep.
    pub max_removals_per_sweep: u32,
    /// Keys of a newer daemon this build does not know; refused outside
    /// `protocol::tolerant`.
    #[serde(flatten)]
    #[cfg_attr(feature = "ts", ts(skip))]
    pub unknown_fields: crate::tolerant::UnknownFields,
}

impl Default for SessionRetentionPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            sweep_interval_secs: DEFAULT_SESSION_SWEEP_INTERVAL_SECS,
            terminal_ttl_secs: DEFAULT_SESSION_TERMINAL_TTL_SECS,
            lost_ttl_secs: DEFAULT_SESSION_LOST_TTL_SECS,
            max_removals_per_sweep: DEFAULT_SESSION_MAX_REMOVALS_PER_SWEEP,
            unknown_fields: crate::tolerant::UnknownFields::default(),
        }
    }
}

/// Why a retention sweep selected a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionRetentionReason.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SessionRetentionReason {
    /// The session reached a terminal lifecycle state.
    Terminal,
    /// The session's PTY runtime was lost and never recovered.
    Lost,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(SessionRetentionReason);

impl SessionRetentionReason {
    /// Returns the stable wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Terminal => "terminal",
            Self::Lost => "lost",
            Self::Unknown => "unknown",
        }
    }

    /// Returns the policy TTL that applies to this reason.
    #[must_use]
    pub const fn ttl_secs(self, policy: &SessionRetentionPolicy) -> u32 {
        match self {
            Self::Terminal => policy.terminal_ttl_secs,
            Self::Lost => policy.lost_ttl_secs,
            // A reason this build does not know is never aged out.
            Self::Unknown => u32::MAX,
        }
    }
}

/// Why a retention sweep refused a session whose age already matched the policy.
///
/// A sweep is unattended, so it removes a pohunek-owned worktree only when it
/// can prove the checkout holds nothing that removal would destroy. Every hold
/// below keeps the session and its worktree until an operator removes them
/// deliberately with `session rm`, which is unaffected by these rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionRetentionHold.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SessionRetentionHold {
    /// The owned worktree has uncommitted changes to tracked files.
    WorktreeUncommitted,
    /// The owned worktree has untracked files.
    WorktreeUntracked,
    /// The owned worktree's commits are contained in no other branch, remote
    /// branch or tag.
    WorktreeUnpushed,
    /// The owned worktree's state could not be determined, so the sweep fails
    /// closed and keeps it.
    WorktreeUnknown,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(SessionRetentionHold);

impl SessionRetentionHold {
    /// Returns the stable wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WorktreeUncommitted => "worktree_uncommitted",
            Self::WorktreeUntracked => "worktree_untracked",
            Self::WorktreeUnpushed => "worktree_unpushed",
            Self::WorktreeUnknown => "worktree_unknown",
            Self::Unknown => "unknown",
        }
    }
}

/// One session a retention sweep matched, whether it removed it or held it back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionRetentionCandidate.ts"))]
pub struct SessionRetentionCandidate {
    /// Selected session.
    pub session_id: SessionId,
    /// Rule that selected it.
    pub reason: SessionRetentionReason,
    /// Age in seconds at selection time, measured from the timestamp the rule
    /// used: `ended_at` for a terminal session (the last update for a record
    /// without one), or the runtime's last connection for a lost one.
    pub age_secs: u64,
    /// Pohunek-owned worktree the removal cleans, when the session bound one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub worktree_path: Option<PathBuf>,
    /// Why the sweep kept this session although its age matched the policy.
    /// `None` for a session the sweep is free to remove.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub hold: Option<SessionRetentionHold>,
    /// Whether this sweep actually removed the session. Always `false` for a
    /// dry run, for a held candidate, and for a candidate the sweep's removal
    /// cap deferred.
    pub removed: bool,
}

/// Maximum session ids a retention sweep selector accepts.
///
/// A bounded selector keeps one sweep's request and report small; a whole
/// subtree is `session.remove_tree`'s job, not the sweep's.
pub const MAX_RETENTION_SELECTOR_IDS: usize = 256;

/// Parameters for `session.retention.sweep`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionRetentionParams.ts"))]
pub struct SessionRetentionParams {
    /// Whether to report the selection without removing anything.
    #[serde(default)]
    pub dry_run: bool,
    /// Maximum removals for this sweep, capped by the policy's own limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub limit: Option<u32>,
    /// Sweep only the direct children of this session, matched like the
    /// `session.list` `spawned_by` filter, including orphans whose record
    /// names the id. A daemon that predates
    /// `session_retention_selector_supported` ignores the selector and
    /// sweeps everything eligible, so a client refuses to send one without
    /// the flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub spawned_by: Option<SessionId>,
    /// Sweep only these sessions, by id. Unknown ids are not examined and
    /// not reported. Same older-daemon hazard and client refusal as
    /// [`Self::spawned_by`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub session_ids: Option<Vec<SessionId>>,
}

/// Result returned by `session.retention.sweep`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionRetentionResult.ts"))]
pub struct SessionRetentionResult {
    /// Whether the sweep only reported its selection.
    pub dry_run: bool,
    /// Sessions the sweep considered, including the ones it kept.
    pub examined: u32,
    /// Sessions that matched the policy and are safe to remove, before the
    /// removal cap applied.
    pub eligible: u32,
    /// Sessions whose age matched the policy but whose owned worktree holds
    /// work, or could not be inspected. Counted separately from
    /// [`Self::eligible`] because the sweep never removes them.
    pub held: u32,
    /// Sessions the sweep actually removed.
    pub removed: u32,
    /// Pohunek-owned worktrees this sweep confirmed gone from disk.
    pub worktrees_cleaned: u32,
    /// Owned worktrees whose checkout survived the removal and may still be on
    /// disk. The session record is gone, so the leftover needs manual cleanup.
    pub worktrees_failed: u32,
    /// Selected sessions whose removal returned an error and were left in place.
    pub failed: u32,
    /// Per-session detail for every matched session, held ones included.
    pub sessions: Vec<SessionRetentionCandidate>,
}

/// Result returned by `session.resize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionResizeResult.ts"))]
pub struct SessionResizeResult {
    /// Updated session summary after the resize.
    pub session: SessionInfo,
}

/// Parameters for `session.set_metadata`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionSetMetadataParams.ts"))]
pub struct SessionSetMetadataParams {
    /// Session whose metadata should be merged.
    pub session_id: SessionId,
    /// Owner-controlled metadata patch. `Some(value)` sets a key and `None`
    /// removes it. Values must not contain secrets.
    pub metadata: BTreeMap<String, Option<String>>,
}

/// Result returned by `session.set_metadata`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionSetMetadataResult.ts"))]
pub struct SessionSetMetadataResult {
    /// Updated session summary after the metadata merge.
    pub session: SessionInfo,
}

/// Parameters for `session.rename`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionRenameParams.ts"))]
pub struct SessionRenameParams {
    /// Session whose display name should change.
    pub session_id: SessionId,
    /// New display name. `Some(name)` sets it (trimmed by the daemon) and `None`
    /// clears it back to id-only display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub name: Option<String>,
}

/// Result returned by `session.rename`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionRenameResult.ts"))]
pub struct SessionRenameResult {
    /// Updated session summary after the rename.
    pub session: SessionInfo,
}

/// Parameters for `session.adopt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionAdoptParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct SessionAdoptParams {
    /// The session that gets a new parent.
    pub session_id: SessionId,
    /// The session that becomes its parent.
    pub new_parent: SessionId,
}

/// Result returned by `session.adopt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionAdoptResult.ts"))]
pub struct SessionAdoptResult {
    /// Updated summary of the adopted session.
    pub session: SessionInfo,
}

/// Parameters for `session.diff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionDiffParams.ts"))]
pub struct SessionDiffParams {
    /// Session whose worktree should be diffed against its base.
    pub session_id: SessionId,
    /// Explicit base ref to diff against. `None` defers to the worktree
    /// binding's recorded base branch, then the repository's default branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub base: Option<String>,
}

/// Result returned by `session.diff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionDiffResult.ts"))]
pub struct SessionDiffResult {
    /// Unified diff text of the session's worktree against `base`. May be
    /// truncated at a file boundary; see [`Self::truncated`].
    pub diff: String,
    /// Base ref the diff was actually computed against: the caller's explicit
    /// `base` when given, otherwise the resolved worktree/repository default.
    pub base: String,
    /// Whether `diff` was cut short at a file boundary to stay within
    /// [`crate::MAX_SESSION_DIFF_BYTES`]. When `true`, later files in the
    /// change set are omitted from `diff` entirely.
    pub truncated: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `running`, `claude`, `working` session with the given id, for filter
    /// matching tests. This is the predicate the daemon actually runs
    /// (`handle_session_list`), so it is pinned directly here, not only through
    /// the daemon's socket/TCP integration tests.
    fn session(id: &str) -> SessionInfo {
        SessionInfo {
            blocked_kind: None,
            agent_error: None,
            activity_epoch: None,
            activity_revision: None,
            spawned_by: None,
            attention_isolated_by: None,
            initial_input: None,
            id: SessionId(id.to_owned()),
            external: Some(false),
            capabilities: SessionCapabilities::default(),
            name: None,
            agent: "claude".to_owned(),
            agent_base: RuntimeRef::claude(),
            agent_display_name: None,
            cwd: PathBuf::from("/workspace"),
            cwd_source: Some(CwdSource::Launch),
            pid: 4242,
            runtime: None,
            cols: 80,
            rows: 24,
            attach_ownership: None,
            state: SessionState::Running,
            state_source: StateSource::Process,
            activity: Some(AgentActivity::Working),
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
            repo: None,
            branch: None,
            worktree_path: None,
            warnings: Vec::new(),
            capability_refusals: None,
            children: None,
            placement: None,
            output_force_closed: false,
            metadata: BTreeMap::new(),
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            updated_at: "2026-01-01T00:00:00Z".to_owned(),
            ended_at: None,
            exit_code: None,
            agent_options: std::collections::BTreeMap::new(),
            skip_repo_hooks: false,
        }
    }

    #[test]
    fn session_state_terminal_set_is_exactly_stopped_done_failed() {
        // The live states keep a worktree occupied; the terminal states free it.
        // `project show`'s worktree enrichment and the daemon lifecycle guards
        // both depend on this split, so pin it directly.
        assert!(!SessionState::Starting.is_terminal());
        assert!(!SessionState::Running.is_terminal());
        assert!(SessionState::Stopped.is_terminal());
        assert!(SessionState::Done.is_terminal());
        assert!(SessionState::Failed.is_terminal());
    }

    #[test]
    fn filter_matches_each_field() {
        let mut s = session("s-42");
        s.project_id = Some("p-abc".to_owned());
        s.project_label = Some("ui".to_owned());
        assert!(SessionListFilter::State(SessionState::Running).matches(&s));
        assert!(SessionListFilter::Agent("claude".to_owned()).matches(&s));
        assert!(SessionListFilter::Activity(AgentActivity::Working).matches(&s));
        assert!(SessionListFilter::Id("s-42".to_owned()).matches(&s));
        // A project filter matches the derived id or the enriched label.
        assert!(SessionListFilter::Project("p-abc".to_owned()).matches(&s));
        assert!(SessionListFilter::Project("ui".to_owned()).matches(&s));
    }

    #[test]
    fn filter_rejects_non_matching_field() {
        let s = session("s-42");
        assert!(!SessionListFilter::State(SessionState::Stopped).matches(&s));
        assert!(!SessionListFilter::Agent("codex".to_owned()).matches(&s));
        assert!(!SessionListFilter::Activity(AgentActivity::Blocked).matches(&s));
        // No project on this session ⇒ a project filter never matches.
        assert!(!SessionListFilter::Project("ui".to_owned()).matches(&s));
    }

    #[test]
    fn agent_filter_matches_profile_name_or_base_kind() {
        let mut s = session("s-42");
        s.agent = "claude-sonnet".to_owned();
        s.agent_base = RuntimeRef::claude();

        assert!(SessionListFilter::Agent("claude-sonnet".to_owned()).matches(&s));
        assert!(SessionListFilter::Agent("claude".to_owned()).matches(&s));
        assert!(!SessionListFilter::Agent("codex".to_owned()).matches(&s));
    }

    #[test]
    fn agent_filter_matches_active_profile_name_or_base_kind() {
        let mut s = session("s-42");
        s.agent = "shell".to_owned();
        s.agent_base = RuntimeRef::shell();
        s.active_agent = Some("codex-gpt-5".to_owned());
        s.active_agent_base = Some(RuntimeRef::codex());

        assert!(SessionListFilter::Agent("shell".to_owned()).matches(&s));
        assert!(SessionListFilter::Agent("codex-gpt-5".to_owned()).matches(&s));
        assert!(SessionListFilter::Agent("codex".to_owned()).matches(&s));
        assert!(!SessionListFilter::Agent("claude".to_owned()).matches(&s));
    }

    #[test]
    fn id_filter_is_exact_not_prefix() {
        // Documented decision: id matching is exact, no prefix/glob in v1.
        let s = session("s-42");
        assert!(SessionListFilter::Id("s-42".to_owned()).matches(&s));
        assert!(!SessionListFilter::Id("s-4".to_owned()).matches(&s));
        assert!(!SessionListFilter::Id("s-420".to_owned()).matches(&s));
    }

    #[test]
    fn activity_filter_does_not_match_absent_activity() {
        let mut s = session("s-42");
        s.activity = None;
        assert!(!SessionListFilter::Activity(AgentActivity::Working).matches(&s));
        assert!(!SessionListFilter::Activity(AgentActivity::Idle).matches(&s));
    }

    #[test]
    fn attach_params_origin_is_additive_and_omitted_when_absent() {
        // Without an origin the wire form is exactly the pre-guard shape, so an
        // older daemon still parses it and a newer daemon sees `None` for both.
        let bare = SessionAttachParams {
            session_id: SessionId("s-1".to_owned()),
            initial_dimensions: None,
            origin_session_id: None,
            origin_daemon_id: None,
            origin_worker_id: None,
            ownership: None,
            client_label: None,
            stream_format: None,
            resume: None,
        };
        let value = serde_json::to_value(&bare).expect("serialize");
        assert_eq!(value, serde_json::json!({ "session_id": "s-1" }));
        // A pre-guard daemon's reply shape (no origin keys) still deserializes.
        let parsed: SessionAttachParams =
            serde_json::from_value(serde_json::json!({ "session_id": "s-1" })).expect("parse");
        assert_eq!(parsed, bare);
    }

    #[test]
    fn attach_params_origin_round_trips_when_present() {
        let with_origin = SessionAttachParams {
            session_id: SessionId("s-1".to_owned()),
            initial_dimensions: Some(TerminalDimensions::new(120, 40).expect("valid dimensions")),
            origin_session_id: Some(SessionId("s-1".to_owned())),
            origin_daemon_id: Some("daemon-abc".to_owned()),
            origin_worker_id: Some("worker-abc".to_owned()),
            ownership: None,
            client_label: None,
            stream_format: None,
            resume: None,
        };
        let value = serde_json::to_value(&with_origin).expect("serialize");
        assert_eq!(
            value,
            serde_json::json!({
                "session_id": "s-1",
                "initial_dimensions": { "cols": 120, "rows": 40 },
                "origin_session_id": "s-1",
                "origin_daemon_id": "daemon-abc",
                "origin_worker_id": "worker-abc",
            })
        );
        let parsed: SessionAttachParams = serde_json::from_value(value).expect("parse");
        assert_eq!(parsed, with_origin);
    }

    #[test]
    fn attach_dimensions_reject_zero_axes() {
        assert!(matches!(
            TerminalDimensions::new(0, 24),
            Err(TerminalDimensionsError::Zero { cols: 0, rows: 24 })
        ));
        serde_json::from_value::<TerminalDimensions>(serde_json::json!({
            "cols": 80,
            "rows": 0,
        }))
        .expect_err("wire dimensions with a zero axis must be rejected");
    }

    #[test]
    fn session_event_payload_matches_legacy_json_payload() {
        let info = session("s-1");
        let typed = serde_json::to_value(SessionEvent {
            session: info.clone(),
        })
        .expect("serialize typed session event");
        let legacy = serde_json::json!({ "session": info });

        assert_eq!(
            serde_json::to_string(&typed).expect("typed json string"),
            serde_json::to_string(&legacy).expect("legacy json string")
        );
    }

    #[test]
    fn native_recovered_event_round_trips_runtime_generations() {
        let payload = SessionNativeRecoveredEvent {
            session: session("s-1"),
            previous_worker_instance_id: Some("runtime-old".to_owned()),
            worker_instance_id: Some("runtime-new".to_owned()),
        };
        let value = serde_json::to_value(&payload).expect("serialize recovery event");
        assert_eq!(value["previous_worker_instance_id"], "runtime-old");
        assert_eq!(value["worker_instance_id"], "runtime-new");
        assert_eq!(
            serde_json::from_value::<SessionNativeRecoveredEvent>(value)
                .expect("parse recovery event"),
            payload
        );
    }

    #[test]
    fn agent_state_event_payload_matches_json_payload() {
        let typed = serde_json::to_value(AgentStateEvent {
            session_id: SessionId("s-1".to_owned()),
            activity: AgentActivity::Working,
            source: StateSource::Report,
            blocked_kind: None,
            agent_error: None,
            runtime: Some(
                SessionRuntimeIdentity::new("runtime-1", RuntimeGeneration::new(2))
                    .expect("valid runtime identity"),
            ),
            activity_epoch: Some("d-epoch-1".to_owned()),
            revision: Some(ActivityRevision::new(3)),
            fallback: None,
        })
        .expect("serialize typed agent-state event");
        let legacy = serde_json::json!({
            "session_id": SessionId("s-1".to_owned()),
            "activity": AgentActivity::Working,
            "source": StateSource::Report,
            "runtime": {
                "worker_instance_id": "runtime-1",
                "runtime_generation": "2"
            },
            "activity_epoch": "d-epoch-1",
            "revision": "3",
        });

        assert_eq!(
            serde_json::to_string(&typed).expect("typed json string"),
            serde_json::to_string(&legacy).expect("legacy json string")
        );
    }

    #[test]
    fn agent_state_event_accepts_v2_payload_without_wait_evidence() {
        let event: AgentStateEvent = serde_json::from_value(serde_json::json!({
            "session_id": "s-1",
            "activity": "working",
            "source": "report",
        }))
        .expect("parse pre-evidence agent-state event");

        assert_eq!(event.runtime, None);
        assert_eq!(event.activity_epoch, None);
        assert_eq!(event.revision, None);
    }

    #[test]
    fn attach_event_payload_matches_legacy_json_payload() {
        let session_id = SessionId("s-1".to_owned());
        let typed = serde_json::to_value(AttachEvent {
            session_id: session_id.clone(),
            stream_id: "a-1".to_owned(),
        })
        .expect("serialize typed attach event");
        let legacy = serde_json::json!({
            "session_id": session_id,
            "stream_id": "a-1",
        });

        assert_eq!(
            serde_json::to_string(&typed).expect("typed json string"),
            serde_json::to_string(&legacy).expect("legacy json string")
        );
    }

    #[test]
    fn diff_params_omit_base_when_absent() {
        // Without an explicit base the wire form carries only the session id,
        // so an older daemon that predates `base` still parses the request.
        let bare = SessionDiffParams {
            session_id: SessionId("s-1".to_owned()),
            base: None,
        };
        let value = serde_json::to_value(&bare).expect("serialize");
        assert_eq!(value, serde_json::json!({ "session_id": "s-1" }));
        let parsed: SessionDiffParams =
            serde_json::from_value(serde_json::json!({ "session_id": "s-1" })).expect("parse");
        assert_eq!(parsed, bare);
    }

    #[test]
    fn diff_params_round_trip_with_explicit_base() {
        let with_base = SessionDiffParams {
            session_id: SessionId("s-1".to_owned()),
            base: Some("main".to_owned()),
        };
        let value = serde_json::to_value(&with_base).expect("serialize");
        assert_eq!(
            value,
            serde_json::json!({ "session_id": "s-1", "base": "main" })
        );
        let parsed: SessionDiffParams = serde_json::from_value(value).expect("parse");
        assert_eq!(parsed, with_base);
    }

    #[test]
    fn diff_result_round_trips_all_fields() {
        let result = SessionDiffResult {
            diff: "diff --git a/f b/f\n".to_owned(),
            base: "main".to_owned(),
            truncated: true,
        };
        let value = serde_json::to_value(&result).expect("serialize");
        assert_eq!(
            value,
            serde_json::json!({
                "diff": "diff --git a/f b/f\n",
                "base": "main",
                "truncated": true,
            })
        );
        let parsed: SessionDiffResult = serde_json::from_value(value).expect("parse");
        assert_eq!(parsed, result);
    }
}
