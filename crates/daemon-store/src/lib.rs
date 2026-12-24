//! Unified metadata store (milestone 9).
//!
//! One owner-private JSON-lines file holds the record kinds the daemon must
//! survive a restart with: the resume bindings ([`ResumeBinding`]), the worktree
//! bindings ([`WorktreeBinding`]), and the project records ([`ProjectRecord`]).
//! They share a single file, a single serialization lock, and a single atomic
//! write-path: every mutation rewrites the whole file via one temp file +
//! `rename`, so a write of one record kind can never corrupt or drop a record of
//! another kind, and any single update is crash-atomic (one `rename(2)` commits
//! it). This is the transactional consistency a `SQLite` store would have given,
//! without the dependency (see `docs/architecture.md`, "Configuration, State,
//! and Log Storage").
//!
//! This is a consistency guarantee about the *write path*, not a lifecycle
//! pairing: the records are written by independent triggers (a worktree binding
//! at `session.new`, a resume binding when the agent later reports its native id,
//! a project record on auto-registration or `project add`) and they have
//! independent lifetimes — a stopped session's resume binding is removed, but its
//! worktree binding is intentionally kept (the on-disk worktree holds the user's
//! work; see its worktree binding documentation), and a project record outlives every session.
//!
//! Each line is a tagged [`Record`] (`{"kind":"resume", ...}` /
//! `{"kind":"worktree", ...}` / `{"kind":"project", ...}`). Every access reads the
//! whole file. The decode of the bytes last read or written is kept as a snapshot
//! and used again only when the bytes read are equal to it, so any writer, in this
//! process or outside it, is seen whatever it does to the file's metadata. Every
//! mutation takes the snapshot under the write lock, edits the relevant record
//! kind, and rewrites **all** records, preserving the other kinds untouched. The
//! rewrite serialises only the records the mutation touched and writes the cached
//! line of each other record, which is this build's serialisation of the decoded
//! record, never the text found in the file, so the bytes written are those of
//! serialising every record and the allocation work of a write does not grow with
//! the number of records. No daemon-derived secrets
//! are ever written: a native session id, a cwd, a repository path, a branch, a
//! worktree path, and a project's git common dir / credential-redacted origin URL
//! are not secrets. Owner-controlled session metadata is also persisted and must
//! not contain secrets.
//!
//! The resume binding additionally carries the **structural relaunch snapshot**
//! (Part C, C.4): `program`, `args`, `input_rules`, `native_launch` (the typed
//! native-session launch spec: reference kind plus the resume argv
//! with one reference slot), and `agent_base`. These are the non-secret
//! fields needed to relaunch-and-resume a host-profile session with exactly its
//! launch-time shape after a daemon restart. The profile's **`env` is deliberately NOT among them** —
//! it may hold secrets, so it is re-resolved by agent name at resume, never
//! persisted (a deleted profile resumes from the structural snapshot with no env).
//! An absent `native_launch` means the session has no native recovery. The
//! snapshot is frozen together with the [`LaunchPin`] of the runtime definition
//! it came from; a line without one loads as unpinned. Load and write checks on
//! the agent kind are syntactic (a valid runtime id): a record whose runtime is
//! not installed stays in the file untouched and is refused at resume time.
//! Persisted
//! bindings from earlier pre-1.0 builds do not infer capabilities from current
//! code.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::io;
#[cfg(test)]
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use pohunek_platform::filesystem::{AtomicReplaceError, FsError, TrustedDir};
use protocol::{
    ProjectSource, RepoHookScript, RuntimeRef, RuntimeState, SessionInfo, SessionSandbox,
};
use serde::{Deserialize, Serialize};
use tracing::warn;

use pohunek_native_session::{NativeReferenceProvenance, NativeSessionLaunch, SessionRefKind};

mod checkpoints;
mod custody;
mod dry_run;
mod launch_pin;
mod legacy_binding;
#[cfg(test)]
mod lib_tests;
mod moves;
#[cfg(test)]
mod moves_tests;
mod profile_revision;
mod project_id;
mod rejected;
mod schema;
#[cfg(test)]
mod shape_guard;

#[cfg(test)]
mod legacy_binding_tests;

pub use checkpoints::{CheckpointRecord, CheckpointSlot, SentCheckpoint};
pub use custody::Custody;
pub use dry_run::{DryRun, DryRunState};
pub use launch_pin::LaunchPin;
pub use legacy_binding::RecoveryOutcome;
pub use moves::{
    BackgroundPolicy, CommitRefusal, CommitResult, MoveOutcome, MoveRecord, MoveRequest,
    MoveRequester, MoveRole, MoveWhen, PostCreate, ResolveResult, SentContent,
};
pub use profile_revision::{ProfileRevision, PROFILE_REVISION_BYTES};
pub use project_id::project_id;
pub use schema::{
    migrate_at_startup, SchemaMigration, StartupMigrationError, StoreSchemaError,
    STORE_SCHEMA_VERSION,
};

#[cfg(unix)]
const OWNER_PRIVATE_FILE_MODE: u32 = 0o600;
const OWNER_PRIVATE_DIRECTORY_MODE: u32 = 0o700;
/// Upper bound for the line-oriented daemon metadata store.
const MAX_METADATA_STORE_BYTES: usize = 16 * 1024 * 1024;
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);
/// Room a rewrite reserves beyond the size of the store it replaces, so a
/// record that grew does not reallocate the body.
const BODY_CAPACITY_SLACK: usize = 4096;

/// The launch directory and project a session was created with.
///
/// Recorded once at create and never refreshed by a cwd change or a resume. The trusted-checkout predicate evaluates this pair,
/// not the session's current directory, which terminal output and the focus
/// process can move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchCheckout {
    /// The directory the session was launched in, as the create passed it to
    /// the trust predicate.
    pub cwd: PathBuf,
    /// The project the create resolved for that directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
}

/// One session's native resume recovery binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResumeBinding {
    /// The pohunek session id (stable across restart).
    pub session_id: String,
    /// Owner-set display name, captured so a restart restores it instead of
    /// dropping the session back to id-only display. Serde default (`None`) for a
    /// legacy line; the store carries no compatibility guarantee beyond loading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Resolved agent NAME backing the session (a host-profile name or a base
    /// kind). Free string since Part C; a name only, never a profile body/env.
    pub agent: String,
    /// Resolved base kind for the agent (drives resume/handshake on relaunch, and
    /// `session list --filter agent=<base>` grouping after a restart).
    pub agent_base: RuntimeRef,
    /// Working directory to relaunch in.
    pub cwd: PathBuf,
    /// Terminal width at capture time.
    pub cols: u16,
    /// Terminal height at capture time.
    pub rows: u16,
    /// Captured native session id used to build resume argv.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    /// Captured native session path, for agents that resume from a path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_path: Option<String>,
    /// Project this session belongs to ([`ProjectRecord::id`]), captured here so a
    /// daemon restart restores the resumed session's project context directly
    /// instead of re-running git detection on its cwd. `None` for a plain-shell
    /// (non-project) session. Serde default so an older line (no field) still
    /// loads; the store carries no compatibility guarantee beyond that (it may be
    /// wiped on upgrade).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Whether the session's cwd is a linked worktree (vs the main checkout),
    /// captured alongside `project_id` for the same restart-without-redetect
    /// reason. `None` when there is no project / it was never known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_linked_worktree: Option<bool>,
    /// Owner-controlled metadata for the session. The daemon validates size
    /// limits but does not classify values; callers must not store secrets here.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    /// The creating request's origin ([`protocol::SessionInfo::spawned_by`]),
    /// kept so a relaunch of the session reports the same spawner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawned_by: Option<protocol::SpawnedBy>,
    /// [`protocol::SessionInfo::skip_repo_hooks`], kept so a relaunch of the
    /// session keeps skipping the in-repo hook layer. Absent (false) on a
    /// binding stored before schema 21.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skip_repo_hooks: bool,
    /// Structural relaunch snapshot (C.4): the resolved launch program, frozen at
    /// creation so a host profile's `program` override survives a restart even if
    /// the profile is later edited or deleted. Serde default (`""`) for a legacy
    /// line — the store carries no compatibility guarantee beyond loading.
    #[serde(default)]
    pub program: String,
    /// Structural relaunch snapshot (C.4): the resolved launch args, frozen at
    /// creation. Serde default (`[]`) for a legacy line.
    #[serde(default)]
    pub args: Vec<String>,
    /// Structural relaunch snapshot (C.4): the resolved input-framing rules, frozen
    /// at creation so a profile's `[input_rules]` override survives a restart.
    #[serde(default)]
    pub input_rules: StoredInputRules,
    /// Structural relaunch snapshot (C.4): the native-session launch spec, frozen
    /// at creation so a profile's `[resume]` override drives the relaunch
    /// argv and decides which validation guard the captured reference passes.
    /// `None` for a session without native recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_launch: Option<NativeSessionLaunch>,
    /// The runtime identity the structural snapshot above was frozen with. A
    /// line written without one is [`LaunchPin::Unpinned`].
    #[serde(default, skip_serializing_if = "LaunchPin::is_unpinned")]
    pub launch_binding: LaunchPin,
    /// Where the captured native reference came from; absent means reported.
    #[serde(
        default,
        skip_serializing_if = "NativeReferenceProvenance::is_reported"
    )]
    pub native_reference_provenance: NativeReferenceProvenance,
    /// The keyed revision of the host profile the session was launched from,
    /// frozen when it was created or when the owner accepted a profile change.
    /// Resume relaunches under the profile only while its current
    /// revision matches. Absent for a session without a profile and for a
    /// binding written before revisions were frozen. A keyed MAC, so it reveals
    /// nothing about the profile's `[env]` values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_revision: Option<ProfileRevision>,
    /// The choice each option of the host profile launched with, defaults
    /// included: option id to choice id. A resume resolves the profile with
    /// exactly these choices, so the frozen revision compares the launch the
    /// session ran. Empty for a session without a profile or options, and for
    /// a binding stored before choices were recorded (schema 19 and older).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agent_options: BTreeMap<String, String>,
    /// Set by the schema migration on a binding that lost its `native_launch`
    /// and whose runtime has to supply it: the registry resolves the spec by
    /// agent name when the binding is loaded and clears the flag.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub native_launch_unresolved: bool,
    /// The create-time launch directory and project; absent for a session
    /// stored before it was recorded and for an external session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_checkout: Option<Box<LaunchCheckout>>,
    /// The digest of the context package whose files the session reads by path
    /// (the assistant knowledge bundle). The retention gate keeps the package
    /// while the record exists; absent for a session that reads no context
    /// package and for one stored before the pin was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_pin: Option<protocol::PackageDigest>,
}

impl ResumeBinding {
    /// The native reference kind this binding recovers with, when it recovers.
    #[must_use]
    pub fn reference_kind(&self) -> Option<SessionRefKind> {
        self.native_launch
            .as_ref()
            .map(NativeSessionLaunch::reference_kind)
    }

    /// Whether the binding can resume natively.
    #[must_use]
    pub fn resumable(&self) -> bool {
        self.native_launch.is_some()
    }
}

impl<'de> Deserialize<'de> for ResumeBinding {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawResumeBinding {
            session_id: String,
            #[serde(default)]
            name: Option<String>,
            agent: String,
            #[serde(default)]
            agent_base: Option<RuntimeRef>,
            cwd: PathBuf,
            cols: u16,
            rows: u16,
            #[serde(default)]
            native_session_id: Option<String>,
            #[serde(default)]
            native_session_path: Option<String>,
            #[serde(default)]
            project_id: Option<String>,
            #[serde(default)]
            is_linked_worktree: Option<bool>,
            #[serde(default)]
            metadata: BTreeMap<String, String>,
            #[serde(default)]
            spawned_by: Option<protocol::SpawnedBy>,
            #[serde(default)]
            skip_repo_hooks: bool,
            #[serde(default)]
            program: String,
            #[serde(default)]
            args: Vec<String>,
            #[serde(default)]
            input_rules: StoredInputRules,
            #[serde(default)]
            native_launch: Option<NativeSessionLaunch>,
            #[serde(default)]
            launch_binding: LaunchPin,
            #[serde(default)]
            native_reference_provenance: NativeReferenceProvenance,
            #[serde(default)]
            profile_revision: Option<ProfileRevision>,
            #[serde(default)]
            agent_options: BTreeMap<String, String>,
            #[serde(default)]
            native_launch_unresolved: bool,
            #[serde(default)]
            launch_checkout: Option<Box<LaunchCheckout>>,
            #[serde(default)]
            context_pin: Option<protocol::PackageDigest>,
        }

        let raw = RawResumeBinding::deserialize(deserializer)?;
        let agent_base = raw
            .agent_base
            .or_else(|| legacy_agent_base_from_agent(&raw.agent))
            .ok_or_else(|| serde::de::Error::missing_field("agent_base"))?;
        // Syntactic check only: whether the runtime is installed is decided
        // when the binding is used, so an unresolvable runtime keeps its line.
        if !kind_is_persistable(&agent_base) {
            return Err(serde::de::Error::custom(
                "agent_base is not a valid runtime id",
            ));
        }

        Ok(Self {
            session_id: raw.session_id,
            name: raw.name,
            agent: raw.agent,
            agent_base,
            cwd: raw.cwd,
            cols: raw.cols,
            rows: raw.rows,
            native_session_id: raw.native_session_id,
            native_session_path: raw.native_session_path,
            project_id: raw.project_id,
            is_linked_worktree: raw.is_linked_worktree,
            metadata: raw.metadata,
            spawned_by: raw.spawned_by,
            skip_repo_hooks: raw.skip_repo_hooks,
            program: raw.program,
            args: raw.args,
            input_rules: raw.input_rules,
            native_launch: raw.native_launch,
            launch_binding: raw.launch_binding,
            native_reference_provenance: raw.native_reference_provenance,
            profile_revision: raw.profile_revision,
            agent_options: raw.agent_options,
            native_launch_unresolved: raw.native_launch_unresolved,
            launch_checkout: raw.launch_checkout,
            context_pin: raw.context_pin,
        })
    }
}

/// Runtime ids that name their own base on a line written without `agent_base`.
pub const LEGACY_BASE_RUNTIME_IDS: [&str; 4] = ["shell", "codex", "claude", "hermes"];

/// Infers the base of a line written without `agent_base` from its agent
/// name; only a built-in runtime id names its own base.
fn legacy_agent_base_from_agent(agent: &str) -> Option<RuntimeRef> {
    LEGACY_BASE_RUNTIME_IDS
        .contains(&agent)
        .then(|| RuntimeRef::from_wire(agent))
}

/// Whether a record may carry `kind`: a grammar-valid runtime id, installed or
/// not. An uninstalled runtime keeps its record inert instead of dropping it.
fn kind_is_persistable(kind: &RuntimeRef) -> bool {
    matches!(kind, RuntimeRef::Id(_))
}

/// Serializable mirror of the daemon's input rules for the resume snapshot
/// (C.4). A `Duration` serializes as a `{secs, nanos}` object; this stores the
/// submit delay flat as whole milliseconds instead, matching the profile TOML.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StoredInputRules {
    /// Whether prompt text is wrapped in bracketed-paste markers.
    #[serde(default)]
    pub bracketed_paste: bool,
    /// Delay before the submit byte, in whole milliseconds.
    #[serde(default)]
    pub submit_delay_ms: u64,
    /// Whether the runtime's safe-text contract (text validation, and no
    /// automated input while blocked) applies. Kept so a session whose runtime
    /// definition cannot be resolved again keeps the protections it launched
    /// with.
    #[serde(default)]
    pub restricted: bool,
    /// Whether `session.input` is refused while the agent reads `blocked`,
    /// for a runtime that declares it without the safe-text contract. A record
    /// written before the field existed reads `false`.
    #[serde(default)]
    pub refuse_while_blocked: bool,
}

/// Lifecycle status of a worktree binding.
///
/// Mirrors Kandev's `active`/`merged`/`deleted` status strings. Today only
/// `Active` (on bind) and `Deleted` (on cleanup) are ever set; `Merged` is
/// reserved for forward-compatibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeStatus {
    /// The worktree is bound and in use.
    Active,
    /// The worktree's branch was merged (reserved for later milestones).
    Merged,
    /// The worktree was cleaned up.
    Deleted,
}

/// One bound worktree: the persisted record plus the daemon's ownership proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeBinding {
    /// The pohunek session id that owns this worktree.
    pub session_id: String,
    /// Canonicalized path of the source repository.
    pub repository: PathBuf,
    /// Branch checked out in the worktree.
    pub branch: String,
    /// Base branch the worktree's branch was created from.
    pub base_branch: String,
    /// Filesystem-safe branch slug used to disambiguate two branches of one
    /// `(session, repository)` pair so they never collapse onto one path.
    pub branch_slug: String,
    /// Absolute path of the worktree directory.
    pub path: PathBuf,
    /// Resolved agent NAME the worktree was bound for (Part B). A non-secret name
    /// only — never a profile body/env — exposed to remove hooks as `POHUNEK_AGENT`
    /// so pre/post-remove hooks see the same agent identity as create hooks. Serde
    /// default (`""`) for a legacy line written before Part B.
    #[serde(default)]
    pub agent: String,
    /// Lifecycle status.
    pub status: WorktreeStatus,
    /// Project this worktree belongs to ([`ProjectRecord::id`]), when the binding
    /// was created with a resolved project. `None` for a worktree bound before
    /// projects existed or via a bare `--repo` with no project. Lets
    /// `project show`/`project rm --prune-worktrees` find the worktrees pohunek
    /// created for a project. Serde default so an older line (no field) still
    /// loads; the store carries no compatibility guarantee beyond that (the file
    /// may be wiped on upgrade), this just keeps the read path simple.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Whether the owning session skips the in-repo hook layer, so the
    /// pre-/post-remove hooks of this worktree run the host-global layer only.
    /// Absent (false) on a binding stored before schema 21.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skip_repo_hooks: bool,
    /// Creation timestamp (RFC3339).
    pub created_at: String,
    /// Last-update timestamp (RFC3339).
    pub updated_at: String,
}

/// The owner's setting on the sandbox of a project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectSandbox {
    /// Every session of the project runs in a sandbox.
    Required,
    /// No sandbox is required, and the repository's own policy file does not
    /// apply either.
    Off,
}

/// One known project: a git repository the daemon has seen on this host.
///
/// Persisted shape, keyed (and upserted) by the canonical [`Self::git_common_dir`]
/// — the main checkout and every linked worktree of one repository share it, so
/// they collapse to a single record (design `projects.md` → "Data model"). The
/// display `id` and `label` are **derived** ([`Self::id`] / [`Self::label`]), not
/// stored: the id is a deterministic FNV-1a hash of the key, and the label is the
/// custom name or the repo-root basename — so the persisted form holds only what
/// cannot be recomputed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectRecord {
    /// The git common dir — the project's identity key (canonical, absolute).
    pub git_common_dir: PathBuf,
    /// The repository's main checkout (the dir an in-place session runs in).
    pub repo_root: PathBuf,
    /// Operator-set display name; overrides the derived label when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_name: Option<String>,
    /// The `origin` remote URL, credentials already redacted; `None` when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_url: Option<String>,
    /// Base branch for worktrees created against this project; `None` = repo HEAD
    /// at creation time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_base_branch: Option<String>,
    /// Whether the repository is bare (no working tree); a bare project cannot
    /// host an in-place session.
    #[serde(default)]
    pub is_bare: bool,
    /// Whether the record was auto-registered or added explicitly.
    pub source: ProjectSource,
    /// Registration timestamp (RFC3339).
    pub added_at: String,
    /// Last-used timestamp (RFC3339), bumped on each session start in the project.
    pub last_used_at: String,
    /// The repository hook scripts the owner allowed to run, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_hooks: Vec<RepoHookScript>,
    /// The repository hook scripts the owner declined, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub declined_hooks: Vec<RepoHookScript>,
    /// The daemon has yet to take over into `allowed_hooks` the scripts already
    /// in use in this project.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hooks_takeover: bool,
    /// What the owner set on the project's sandbox, if anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<ProjectSandbox>,
}

impl ProjectRecord {
    /// The project's stable, derived id (`"p-"` + FNV-1a of the canonical key).
    #[must_use]
    pub fn id(&self) -> String {
        project_id(&self.git_common_dir)
    }

    /// The project's display label: the custom name, else the repo-root basename
    /// (the bare git common dir's basename for a bare repo, which has no
    /// checkout). Empty only for a pathological root-only path.
    #[must_use]
    pub fn label(&self) -> String {
        if let Some(name) = &self.custom_name {
            return name.clone();
        }
        self.repo_root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

/// Outcome of resolving a `<id|label>` project reference against the store.
///
/// The reference resolves to an `id` first ([`ProjectRecord::id`]), then to a
/// `label` ([`ProjectRecord::label`]); a label shared by several projects is
/// [`Ambiguous`](Self::Ambiguous) and the caller disambiguates with an `id`
/// (design Decision 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectResolution {
    /// Exactly one project matched (by id, or by a unique label).
    Found(ProjectRecord),
    /// No project matched the reference.
    NotFound,
    /// Several projects share the referenced label; pick one by its `id`.
    Ambiguous(Vec<ProjectRecord>),
}

/// Desired durable outcome for one logical session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesiredState {
    /// A worker runtime should be live.
    Running,
    /// The current runtime should be terminal.
    Stopped,
    /// The runtime and logical record should be removed.
    Removed,
}

/// Durable lifecycle operation that reconciliation must finish.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransactionKind {
    /// Initial worker creation.
    Create,
    /// Explicit runtime stop.
    Stop,
    /// Explicit provider-native recovery.
    Recover,
    /// Logical session removal.
    Remove,
}

/// One in-progress idempotent lifecycle transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTransaction {
    /// Stable operation identifier used for deduplication.
    pub id: String,
    /// Operation being completed.
    pub kind: TransactionKind,
    /// Stable implementation phase.
    pub phase: String,
    /// Worker replaced by a recovery transaction, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_worker_id: Option<String>,
    /// Runtime generation replaced by a recovery transaction, when known.
    /// The persisted key stays `runtime_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(rename = "previous_runtime_id")]
    pub previous_worker_instance_id: Option<String>,
    /// Daemon instance whose in-memory work the transaction depends on.
    ///
    /// Set on the `initial_input` marker, whose input only that instance
    /// holds: reconciliation rolls back a marker only when another instance
    /// (or none) wrote it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_instance_id: Option<String>,
}

/// Phase of a committed create whose initial input is not yet delivered.
///
/// Reconciliation rolls such a create back, since the input exists only in
/// the daemon's memory and the session must not run without it.
pub const INITIAL_INPUT_PHASE: &str = "initial_input";

/// Phase of a kept create whose initial input timed out while blocked: the
/// session runs, the prompt text is held in daemon memory, and the first
/// `input_ready` after the keep delivers it exactly once.
/// Free text like [`INITIAL_INPUT_PHASE`], so persisting it needs no store
/// schema bump. A marker of another instance (or none) after a restart
/// means the held text is gone: it stays dropped with a recorded reason
/// and is never delivered.
pub const DEFERRED_INITIAL_INPUT_PHASE: &str = "initial_input_deferred";

impl SessionTransaction {
    /// Whether this is a committed create still delivering its initial input.
    #[must_use]
    pub fn is_initial_input(&self) -> bool {
        self.kind == TransactionKind::Create && self.phase == INITIAL_INPUT_PHASE
    }

    /// Whether this is a kept create holding a deferred initial prompt in
    /// daemon memory.
    #[must_use]
    pub fn is_deferred_initial_input(&self) -> bool {
        self.kind == TransactionKind::Create && self.phase == DEFERRED_INITIAL_INPUT_PHASE
    }
}

/// Last durable binding between a logical session and its worker runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeRecord {
    /// Current worker availability.
    pub state: RuntimeState,
    /// Stable worker identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    /// Stable PTY generation identity.
    /// The persisted key stays `runtime_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(rename = "runtime_id")]
    pub worker_instance_id: Option<String>,
    /// Supervisor service identifier `<session-id>.<generation>` of the
    /// current worker job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_id: Option<String>,
    /// Daemon-issued worker generation token, persisted before the job starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    /// Absolute versioned worker executable named by the job definition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<PathBuf>,
    /// Machine-readable loss or conflict reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Durable ordering key for provider-native identity reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeIdentityOrdering {
    /// Runtime generation that accepted the report.
    /// The persisted key stays `runtime_id`.
    #[serde(rename = "runtime_id")]
    pub worker_instance_id: String,
    /// Process id validated for the runtime root.
    pub pid: u32,
    /// Kernel start identity that protects against pid reuse.
    pub pid_start_identity: u64,
    /// Highest accepted `session.report_native_id` sequence for this runtime;
    /// absent while no public report was accepted, which is not sequence 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<u64>,
    /// Highest accepted worker identity-claim sequence for this runtime.
    ///
    /// The shipped adapters stamp worker claims and public reports from
    /// different clocks, so each transport keeps its own high-water mark and
    /// a sequence is only ever compared with the mark of its own transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_sequence: Option<u64>,
}

/// Path a provider-native identity report reached the daemon by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportTransport {
    /// `session.report_native_id` on the daemon socket.
    Public,
    /// The worker's journaled identity claim, imported from its snapshot.
    Worker,
}

impl NativeIdentityOrdering {
    /// Whether a report of `transport` stamped `sequence` for runtime
    /// generation `worker_instance_id` is newer than this key.
    #[must_use]
    pub fn admits(
        &self,
        worker_instance_id: &str,
        transport: ReportTransport,
        sequence: u64,
    ) -> bool {
        if self.worker_instance_id != worker_instance_id {
            return true;
        }
        match transport {
            ReportTransport::Public => self.sequence.is_none_or(|mark| sequence > mark),
            ReportTransport::Worker => self.worker_sequence.is_none_or(|mark| sequence > mark),
        }
    }

    /// The key after accepting such a report: the high-water mark of its
    /// transport advances, the other transport's mark is kept for the same
    /// generation and starts empty for a new one.
    #[must_use]
    pub fn accepting(
        current: Option<&Self>,
        worker_instance_id: &str,
        pid: u32,
        pid_start_identity: u64,
        transport: ReportTransport,
        sequence: u64,
    ) -> Self {
        let kept = current.filter(|current| current.worker_instance_id == worker_instance_id);
        let (public, worker) =
            kept.map_or((None, None), |kept| (kept.sequence, kept.worker_sequence));
        let (public, worker) = match transport {
            ReportTransport::Public => (Some(sequence), worker),
            ReportTransport::Worker => (public, Some(sequence)),
        };
        Self {
            worker_instance_id: worker_instance_id.to_owned(),
            pid,
            pid_start_identity,
            sequence: public,
            worker_sequence: worker,
        }
    }

    /// The key after accepting a public report that the daemon ordered after
    /// the worker claim it observed, numbered `observed_worker_sequence`.
    ///
    /// The worker mark rises to the observed claim, so that claim, imported
    /// later, is older than the public report and never replaces it. The order
    /// of the two transports is fixed here, at acceptance, not compared later.
    #[must_use]
    pub fn accepting_public(
        current: Option<&Self>,
        worker_instance_id: &str,
        pid: u32,
        pid_start_identity: u64,
        sequence: u64,
        observed_worker_sequence: Option<u64>,
    ) -> Self {
        let mut key = Self::accepting(
            current,
            worker_instance_id,
            pid,
            pid_start_identity,
            ReportTransport::Public,
            sequence,
        );
        key.worker_sequence = key.worker_sequence.max(observed_worker_sequence);
        key
    }

    /// A key that names a runtime generation and holds no report mark yet, so
    /// any real report of that generation is newer than it.
    #[must_use]
    pub fn unsequenced(worker_instance_id: &str, pid: u32, pid_start_identity: u64) -> Self {
        Self {
            worker_instance_id: worker_instance_id.to_owned(),
            pid,
            pid_start_identity,
            sequence: None,
            worker_sequence: None,
        }
    }

    /// Whether `self` is ahead of `other` in at least one transport.
    fn is_ahead_of(&self, other: &Self) -> bool {
        self.sequence > other.sequence || self.worker_sequence > other.worker_sequence
    }
}

/// Durable logical session authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    /// On-disk record schema.
    pub schema_version: u32,
    /// Stable logical session identifier.
    pub session_id: String,
    /// Desired lifecycle outcome.
    pub desired_state: DesiredState,
    /// In-progress operation, when reconciliation has work to finish.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transaction: Option<SessionTransaction>,
    /// Sanitized client-facing logical snapshot.
    pub info: SessionInfo,
    /// Structural native-recovery snapshot without profile environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<ResumeBinding>,
    /// Last accepted native identity ordering key, including reports that only
    /// reaffirmed an already-known reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_identity_ordering: Option<NativeIdentityOrdering>,
    /// Last durable worker binding.
    pub runtime: RuntimeRecord,
    /// How `info.active_agent` became known. Absent when the session has no
    /// active agent and in records written before schema 10.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_agent_origin: Option<ActiveAgentOrigin>,
    /// The idempotency key the creating `session.new` carried, with the
    /// fingerprint of that request. Absent for a session created without a key
    /// and for records written before schema 14. It is never exposed on
    /// `SessionInfo`: the daemon matches a repeated key against it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_request: Option<Box<CreateRequest>>,
    /// The `[rights]` of the session's profile as they read when the session
    /// was launched. Rights only narrow from there. Absent for a session
    /// launched before schema 22.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_rights: Option<LaunchRights>,
    /// The session worker process of the runtime this record describes. The
    /// worker is the ancestor of every process of the session, so a restart
    /// that cannot reach the worker still places a caller below it. Absent for
    /// a session recorded before schema 22.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_process: Option<WorkerProcess>,
    /// Which host owns the session. Absent for a session this host has owned
    /// since it was created. Only [`Store::record_custody`],
    /// [`Store::replace_custody`] and [`Store::commit_move`] change it; every other write keeps what the store
    /// holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custody: Option<Box<Custody>>,
}

/// A process by id and start identity within one boot, so a recycled id never
/// matches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerProcess {
    pub pid: u32,
    pub start_identity: u64,
    /// The boot the start identity counts from; it restarts at every boot.
    pub boot_identity: String,
}

/// The `[rights]` a session was launched with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchRights {
    /// The session's process tree has owner rights.
    pub owner_equivalent: bool,
    /// The profiles the session may launch; absent is unrestricted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_profiles: Option<Vec<String>>,
}

/// The idempotency key of a session's creating request and its fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateRequest {
    /// `SessionNewParams::client_request_id`.
    pub id: String,
    /// `v1:` and the SHA-256 hex digest of the request's parameters; it never
    /// covers a `secret_env` value.
    pub fingerprint: String,
}

/// How a session's active agent became known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActiveAgentOrigin {
    /// A client reported it by name, which may select a host profile.
    Reported,
    /// Procwatch recognized its process by the pinned runtime definition.
    Observed,
}

/// Result of a conditional durable logical-session write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionWriteOutcome {
    /// The candidate became the durable session authority.
    Applied,
    /// The candidate is visible at the authoritative path, but syncing the
    /// parent directory failed after the atomic rename.
    AppliedDurabilityUncertain {
        /// Sanitized filesystem error describing the failed durability step.
        error: String,
    },
    /// A newer or different runtime already owns this generation on disk.
    StaleRuntime,
    /// The durable record changed after the caller captured its base snapshot.
    StaleSnapshot,
}

/// A single line of the unified store, internally tagged by `kind` so both
/// record kinds coexist in one file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Record {
    Session(Box<SessionRecord>),
    Resume(Box<ResumeBinding>),
    Worktree(WorktreeBinding),
    Project(ProjectRecord),
    Move(Box<MoveRecord>),
    Checkpoint(Box<CheckpointRecord>),
}

type StoreRecords = (
    Vec<ResumeBinding>,
    Vec<WorktreeBinding>,
    Vec<ProjectRecord>,
    Vec<SessionRecord>,
    Vec<MoveRecord>,
    Vec<CheckpointRecord>,
);

enum MetadataWriteOutcome {
    Synced,
    CommittedDurabilityUncertain(io::Error),
}

impl MetadataWriteOutcome {
    fn with_value<T>(self, value: T) -> StoreMutation<T> {
        match self {
            Self::Synced => StoreMutation::Synced(value),
            Self::CommittedDurabilityUncertain(error) => {
                warn!(
                    error = %error,
                    "metadata store mutation committed but durability is uncertain"
                );
                StoreMutation::CommittedDurabilityUncertain {
                    value,
                    error: error.to_string(),
                }
            }
        }
    }
}

/// Result of a metadata mutation whose rename may precede directory-sync failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreMutation<T> {
    /// The namespace mutation and its directory synchronization completed.
    Synced(T),
    /// The new authoritative contents are visible, but crash durability is uncertain.
    CommittedDurabilityUncertain {
        /// Value produced by the committed mutation.
        value: T,
        /// Sanitized description of the failed durability step.
        error: String,
    },
}

impl<T> StoreMutation<T> {
    /// Returns the committed value regardless of the final durability outcome.
    #[must_use]
    pub fn into_value(self) -> T {
        match self {
            Self::Synced(value) | Self::CommittedDurabilityUncertain { value, .. } => value,
        }
    }
}

/// One record of the store and the line this build writes for it.
#[derive(Debug)]
struct Entry<T> {
    record: Arc<T>,
    /// This build's serialisation of `record`, without the line terminator.
    /// `None` until the record has been serialised.
    line: Option<Arc<str>>,
    /// Whether `line` was serialised from a record a decode of that line has
    /// not yet confirmed.
    pending: bool,
}

impl<T> Clone for Entry<T> {
    fn clone(&self) -> Self {
        Self {
            record: Arc::clone(&self.record),
            line: self.line.clone(),
            pending: self.pending,
        }
    }
}

impl<T: Clone> Entry<T> {
    /// An entry that has not been serialised.
    fn new(record: T) -> Self {
        Self {
            record: Arc::new(record),
            line: None,
            pending: false,
        }
    }

    /// Replaces the record; the cached line no longer describes it.
    fn replace(&mut self, record: T) {
        *self = Self::new(record);
    }

    /// The record for editing; the cached line no longer describes it.
    fn edit(&mut self) -> &mut T {
        self.line = None;
        self.pending = false;
        Arc::make_mut(&mut self.record)
    }
}

/// The records of every kind, in file order within a kind.
#[derive(Debug, Clone, Default)]
struct Records {
    resume: Vec<Entry<ResumeBinding>>,
    worktrees: Vec<Entry<WorktreeBinding>>,
    projects: Vec<Entry<ProjectRecord>>,
    sessions: Vec<Entry<SessionRecord>>,
    moves: Vec<Entry<MoveRecord>>,
    checkpoints: Vec<Entry<CheckpointRecord>>,
}

impl Records {
    fn from_store_records(
        (resume, worktrees, projects, sessions, moves, checkpoints): StoreRecords,
    ) -> Self {
        Self {
            resume: resume.into_iter().map(Entry::new).collect(),
            worktrees: worktrees.into_iter().map(Entry::new).collect(),
            projects: projects.into_iter().map(Entry::new).collect(),
            sessions: sessions.into_iter().map(Entry::new).collect(),
            moves: moves.into_iter().map(Entry::new).collect(),
            checkpoints: checkpoints.into_iter().map(Entry::new).collect(),
        }
    }
}

/// The decoded content of the store file, valid for exactly the bytes in
/// `content`: a decode is a function of the bytes, so a snapshot stays
/// correct for any writer, in this process or outside it.
#[derive(Debug)]
struct Snapshot {
    content: String,
    records: Records,
    /// The lines no loader accepts, in file order.
    rejected: Arc<[RejectedLine]>,
}

impl Snapshot {
    fn empty() -> Self {
        Self {
            content: String::new(),
            records: Records::default(),
            rejected: Arc::from([]),
        }
    }
}

/// What a rewrite put on disk.
struct Emitted {
    outcome: MetadataWriteOutcome,
    body: String,
    records: Records,
}

/// File-backed unified metadata store.
///
/// A single internal lock is the **one writer-serialization point** for the
/// file; every mutating method rewrites the whole file under it via one atomic
/// temp+rename, so the two record kinds stay mutually consistent.
#[derive(Debug)]
pub struct Store {
    path: PathBuf,
    write_lock: Mutex<()>,
    /// The decode of the file bytes last read or written by this handle. It is
    /// only used for an access whose bytes equal the snapshot's.
    memo: Mutex<Option<Arc<Snapshot>>>,
    /// Rejected lines already warned about, so a line that stays in the store
    /// warns once per process rather than on every read.
    warned_rejected: Mutex<std::collections::HashSet<String>>,
    #[cfg(any(test, feature = "test-util"))]
    fail_parent_sync_after_rename: std::sync::atomic::AtomicUsize,
    #[cfg(any(test, feature = "test-util"))]
    fail_before_rename_countdown: std::sync::atomic::AtomicUsize,
    #[cfg(any(test, feature = "test-util"))]
    fail_terminal_session_writes: std::sync::atomic::AtomicBool,
    #[cfg(any(test, feature = "test-util"))]
    fail_binding_removal: std::sync::atomic::AtomicBool,
}

impl Store {
    /// Open a store at `path`. The file is created lazily on the first write.
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            write_lock: Mutex::new(()),
            memo: Mutex::new(None),
            warned_rejected: Mutex::new(std::collections::HashSet::new()),
            #[cfg(any(test, feature = "test-util"))]
            fail_parent_sync_after_rename: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(any(test, feature = "test-util"))]
            fail_before_rename_countdown: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(any(test, feature = "test-util"))]
            fail_terminal_session_writes: std::sync::atomic::AtomicBool::new(false),
            #[cfg(any(test, feature = "test-util"))]
            fail_binding_removal: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Makes the next [`Self::remove_worktree_binding`] fail before it writes.
    #[cfg(any(test, feature = "test-util"))]
    pub fn fail_next_binding_removal(&self) {
        self.fail_binding_removal
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn fail_next_parent_sync_after_rename(&self) {
        self.fail_parent_sync_after_renames(1);
    }

    /// Reports the next `count` committed rewrites as not surely on disk.
    #[cfg(any(test, feature = "test-util"))]
    pub fn fail_parent_sync_after_renames(&self, count: usize) {
        self.fail_parent_sync_after_rename
            .store(count, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn fail_next_write_before_rename(&self) {
        self.fail_write_before_rename_after(1);
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn fail_write_before_rename_after(&self, writes: usize) {
        self.fail_before_rename_countdown
            .store(writes, std::sync::atomic::Ordering::SeqCst);
    }

    /// Makes every conditional write of a terminal session record fail before
    /// it renames while `failing`, so a retry loop meets the same storage
    /// outage on each attempt. Other writes, such as a stop intent, succeed.
    #[cfg(any(test, feature = "test-util"))]
    pub fn fail_terminal_session_writes(&self, failing: bool) {
        self.fail_terminal_session_writes
            .store(failing, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(any(test, feature = "test-util"))]
    fn should_fail_write_before_rename(&self) -> bool {
        let mut remaining = self
            .fail_before_rename_countdown
            .load(std::sync::atomic::Ordering::SeqCst);

        loop {
            let Some(next) = remaining.checked_sub(1) else {
                return false;
            };

            match self.fail_before_rename_countdown.compare_exchange_weak(
                remaining,
                next,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            ) {
                Ok(previous) => return previous == 1,
                Err(actual) => remaining = actual,
            }
        }
    }

    /// The backing file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// All resume bindings. A missing file yields an empty list.
    pub fn load_resume(&self) -> io::Result<Vec<ResumeBinding>> {
        Ok(owned(&self.snapshot()?.records.resume))
    }

    /// All worktree bindings. A missing file yields an empty list.
    pub fn load_worktrees(&self) -> io::Result<Vec<WorktreeBinding>> {
        Ok(owned(&self.snapshot()?.records.worktrees))
    }

    /// All project records. A missing file yields an empty list.
    pub fn load_projects(&self) -> io::Result<Vec<ProjectRecord>> {
        Ok(owned(&self.snapshot()?.records.projects))
    }

    /// Loads every durable logical session.
    pub fn load_sessions(&self) -> io::Result<Vec<SessionRecord>> {
        Ok(owned(&self.snapshot()?.records.sessions))
    }

    /// The durable record of one session, or `None` when the store holds no
    /// such session. Only that record is copied out of the store.
    pub fn load_session(&self, session_id: &str) -> io::Result<Option<SessionRecord>> {
        Ok(self
            .snapshot()?
            .records
            .sessions
            .iter()
            .find(|entry| entry.record.session_id == session_id)
            .map(|entry| (*entry.record).clone()))
    }

    /// The durable records created under the client request key `key`, in
    /// store order. Only the matching records are copied out of the store.
    pub fn sessions_holding_request(&self, key: &str) -> io::Result<Vec<SessionRecord>> {
        Ok(self
            .snapshot()?
            .records
            .sessions
            .iter()
            .filter(|entry| {
                entry
                    .record
                    .create_request
                    .as_deref()
                    .is_some_and(|held| held.id == key)
            })
            .map(|entry| (*entry.record).clone())
            .collect())
    }

    /// The lines the loaders skip because no record kind accepts them. A
    /// missing file yields an empty list.
    pub fn load_rejected(&self) -> io::Result<Vec<RejectedLine>> {
        let Some(content) = self.read_content()? else {
            return Ok(Vec::new());
        };
        let lines = self.checked_lines(&content)?;
        Ok(self.partition_logged(lines).1)
    }

    /// Upserts one logical session and preserves every other record kind.
    ///
    /// A terminal record drops the session's resume binding in the same
    /// rewrite.
    pub fn record_session(&self, record: &SessionRecord) -> io::Result<SessionWriteOutcome> {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = self.snapshot()?;
        let mut records = snapshot.records.clone();
        if let Some(existing) = records
            .sessions
            .iter_mut()
            .find(|existing| existing.record.session_id == record.session_id)
        {
            if stale_runtime_snapshot(&existing.record, record) {
                return Ok(SessionWriteOutcome::StaleRuntime);
            }
            let mut replacement = stored_form(record);
            preserve_newer_native_identity(&existing.record, &mut replacement);
            keep_initial_input_settled(&existing.record, &mut replacement);
            keep_custody(&existing.record, &mut replacement);
            existing.replace(replacement);
        } else {
            records.sessions.push(Entry::new(stored_form(record)));
        }
        drop_resume_of_terminal_session(&mut records.resume, record);
        match self.write_entries(records, &snapshot)? {
            MetadataWriteOutcome::Synced => Ok(SessionWriteOutcome::Applied),
            MetadataWriteOutcome::CommittedDurabilityUncertain(error) => {
                Ok(SessionWriteOutcome::AppliedDurabilityUncertain {
                    error: error.to_string(),
                })
            }
        }
    }

    /// Conditionally replaces one session only when its durable record still
    /// equals `expected`, preventing a stale same-runtime snapshot from ever
    /// reaching the authoritative path.
    ///
    /// A terminal record drops the session's resume binding in the same
    /// rewrite.
    pub fn record_session_if_current(
        &self,
        expected: &SessionRecord,
        record: &SessionRecord,
    ) -> io::Result<SessionWriteOutcome> {
        #[cfg(any(test, feature = "test-util"))]
        if record.info.state.is_terminal()
            && self
                .fail_terminal_session_writes
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(io::Error::other("injected terminal session write failure"));
        }
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = self.snapshot()?;
        let mut records = snapshot.records.clone();
        let Some(existing) = records
            .sessions
            .iter_mut()
            .find(|existing| existing.record.session_id == record.session_id)
        else {
            return Ok(SessionWriteOutcome::StaleSnapshot);
        };
        if stale_runtime_snapshot(&existing.record, record) {
            return Ok(SessionWriteOutcome::StaleRuntime);
        }
        if *existing.record != *expected {
            return Ok(SessionWriteOutcome::StaleSnapshot);
        }
        let mut replacement = stored_form(record);
        preserve_newer_native_identity(&existing.record, &mut replacement);
        keep_initial_input_settled(&existing.record, &mut replacement);
        keep_custody(&existing.record, &mut replacement);
        existing.replace(replacement);
        drop_resume_of_terminal_session(&mut records.resume, record);
        match self.write_entries(records, &snapshot)? {
            MetadataWriteOutcome::Synced => Ok(SessionWriteOutcome::Applied),
            MetadataWriteOutcome::CommittedDurabilityUncertain(error) => {
                Ok(SessionWriteOutcome::AppliedDurabilityUncertain {
                    error: error.to_string(),
                })
            }
        }
    }

    /// Clears the `create/initial_input` (or `create/initial_input_deferred`)
    /// transaction of one session's current record and leaves every other
    /// field as persisted.
    ///
    /// The record is re-read under the write lock, so a state a concurrent
    /// stop, removal, or exit persisted is kept. Returns whether a marker was
    /// cleared; a record without it, or no record at all, is a no-op success.
    pub fn clear_initial_input(&self, session_id: &str) -> io::Result<StoreMutation<bool>> {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = self.snapshot()?;
        let mut records = snapshot.records.clone();
        let Some(entry) = records.sessions.iter_mut().find(|entry| {
            entry.record.session_id == session_id
                && entry
                    .record
                    .transaction
                    .as_ref()
                    .is_some_and(|transaction| {
                        transaction.is_initial_input() || transaction.is_deferred_initial_input()
                    })
        }) else {
            return Ok(StoreMutation::Synced(false));
        };
        entry.edit().transaction = None;
        Ok(self.write_entries(records, &snapshot)?.with_value(true))
    }

    /// Rewrites a session's `create/initial_input` marker into the kept
    /// `create/initial_input_deferred` marker, owned by
    /// `daemon_instance_id`, and leaves every other field as persisted.
    ///
    /// The record is re-read under the write lock, so a state a concurrent
    /// stop, removal, or exit persisted is kept. Only a record that still
    /// carries the delivering `initial_input` marker is rewritten; a record
    /// without it, or no record at all, is a no-op success.
    pub fn mark_initial_input_deferred(
        &self,
        session_id: &str,
        daemon_instance_id: &str,
    ) -> io::Result<StoreMutation<bool>> {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = self.snapshot()?;
        let mut records = snapshot.records.clone();
        let Some(entry) = records.sessions.iter_mut().find(|entry| {
            entry.record.session_id == session_id
                && entry
                    .record
                    .transaction
                    .as_ref()
                    .is_some_and(SessionTransaction::is_initial_input)
        }) else {
            return Ok(StoreMutation::Synced(false));
        };
        let edited = entry.edit();
        edited.transaction = Some(SessionTransaction {
            id: format!("create-{session_id}"),
            kind: TransactionKind::Create,
            phase: DEFERRED_INITIAL_INPUT_PHASE.to_owned(),
            previous_worker_id: None,
            previous_worker_instance_id: None,
            daemon_instance_id: Some(daemon_instance_id.to_owned()),
        });
        Ok(self.write_entries(records, &snapshot)?.with_value(true))
    }

    /// Replaces the owner metadata of one session's current record, in the
    /// record and in its embedded recovery binding, and leaves every other
    /// field as persisted.
    ///
    /// The record is re-read under the write lock, so a state a concurrent
    /// stop, removal, or exit persisted is kept. Returns whether a record was
    /// updated; no record at all is a no-op success.
    pub fn replace_session_metadata(
        &self,
        session_id: &str,
        metadata: &BTreeMap<String, String>,
        updated_at: &str,
    ) -> io::Result<StoreMutation<bool>> {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = self.snapshot()?;
        let mut records = snapshot.records.clone();
        let Some(entry) = records
            .sessions
            .iter_mut()
            .find(|entry| entry.record.session_id == session_id)
        else {
            return Ok(StoreMutation::Synced(false));
        };
        let record = entry.edit();
        record.info.metadata.clone_from(metadata);
        updated_at.clone_into(&mut record.info.updated_at);
        if let Some(recovery) = record.recovery.as_mut() {
            recovery.metadata.clone_from(metadata);
        }
        Ok(self.write_entries(records, &snapshot)?.with_value(true))
    }

    /// Replaces what one session's current record says of its sandbox, and
    /// leaves every other field as persisted. No record at all is a no-op
    /// success.
    pub fn replace_session_sandbox(
        &self,
        session_id: &str,
        sandbox: &SessionSandbox,
        updated_at: &str,
    ) -> io::Result<StoreMutation<bool>> {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = self.snapshot()?;
        let mut records = snapshot.records.clone();
        let Some(entry) = records
            .sessions
            .iter_mut()
            .find(|entry| entry.record.session_id == session_id)
        else {
            return Ok(StoreMutation::Synced(false));
        };
        let record = entry.edit();
        record.info.sandbox = Some(Box::new(sandbox.clone()));
        updated_at.clone_into(&mut record.info.updated_at);
        Ok(self.write_entries(records, &snapshot)?.with_value(true))
    }

    /// Records the launch rights of one session's current record when it holds
    /// none, and leaves every other field as persisted.
    ///
    /// The record is re-read under the write lock, so a stop intent, a
    /// transaction, or a state persisted meanwhile is kept, and rights a
    /// launch already recorded are never replaced. Returns whether the rights
    /// were recorded; no record at all is a no-op success.
    pub fn set_launch_rights(
        &self,
        session_id: &str,
        rights: &LaunchRights,
    ) -> io::Result<StoreMutation<bool>> {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = self.snapshot()?;
        let mut records = snapshot.records.clone();
        let Some(entry) = records.sessions.iter_mut().find(|entry| {
            entry.record.session_id == session_id && entry.record.launch_rights.is_none()
        }) else {
            return Ok(StoreMutation::Synced(false));
        };
        entry.edit().launch_rights = Some(rights.clone());
        Ok(self.write_entries(records, &snapshot)?.with_value(true))
    }

    /// Replaces the parent link of one session's current record, in the record
    /// and in its embedded recovery binding, and leaves every other field as
    /// persisted.
    ///
    /// The record is re-read under the write lock, like
    /// [`Self::replace_session_metadata`]. No record at all is a no-op
    /// success.
    pub fn replace_session_spawned_by(
        &self,
        session_id: &str,
        spawned_by: Option<&protocol::SpawnedBy>,
        updated_at: &str,
    ) -> io::Result<StoreMutation<bool>> {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = self.snapshot()?;
        let mut records = snapshot.records.clone();
        let Some(entry) = records
            .sessions
            .iter_mut()
            .find(|entry| entry.record.session_id == session_id)
        else {
            return Ok(StoreMutation::Synced(false));
        };
        let record = entry.edit();
        record.info.spawned_by = spawned_by.cloned();
        updated_at.clone_into(&mut record.info.updated_at);
        if let Some(recovery) = record.recovery.as_mut() {
            recovery.spawned_by = spawned_by.cloned();
        }
        Ok(self.write_entries(records, &snapshot)?.with_value(true))
    }

    /// Removes one logical session and preserves every other record kind.
    pub fn remove_session(&self, session_id: &str) -> io::Result<StoreMutation<bool>> {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = self.snapshot()?;
        let mut records = snapshot.records.clone();
        let before = records.sessions.len();
        records
            .sessions
            .retain(|entry| entry.record.session_id != session_id);
        if records.sessions.len() != before {
            return Ok(self.write_entries(records, &snapshot)?.with_value(true));
        }
        Ok(StoreMutation::Synced(false))
    }

    /// Upsert a resume binding (keyed by `session_id`), preserving every worktree
    /// record, and rewrite the file atomically.
    pub fn record_resume(&self, binding: &ResumeBinding) -> io::Result<StoreMutation<()>> {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = self.snapshot()?;
        let mut records = snapshot.records.clone();
        let mut replacement = binding.clone();
        if let Some(authoritative) = records
            .sessions
            .iter()
            .find(|entry| entry.record.session_id == binding.session_id)
            .and_then(|entry| entry.record.recovery.as_ref())
            .filter(|recovery| {
                recovery.native_session_id.is_some() || recovery.native_session_path.is_some()
            })
        {
            replacement
                .native_session_id
                .clone_from(&authoritative.native_session_id);
            replacement
                .native_session_path
                .clone_from(&authoritative.native_session_path);
            replacement.native_reference_provenance = authoritative.native_reference_provenance;
        }
        if let Some(existing) = records
            .resume
            .iter_mut()
            .find(|existing| existing.record.session_id == binding.session_id)
        {
            existing.replace(replacement);
        } else {
            records.resume.push(Entry::new(replacement));
        }
        Ok(self.write_entries(records, &snapshot)?.with_value(()))
    }

    /// Remove a resume binding by session id, preserving every worktree record. A
    /// missing entry is a no-op.
    pub fn remove_resume(&self, session_id: &str) -> io::Result<StoreMutation<()>> {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = self.snapshot()?;
        let mut records = snapshot.records.clone();
        let before = records.resume.len();
        records
            .resume
            .retain(|entry| entry.record.session_id != session_id);
        if records.resume.len() == before {
            return Ok(StoreMutation::Synced(()));
        }
        Ok(self.write_entries(records, &snapshot)?.with_value(()))
    }

    /// Find the active worktree binding for a `(session_id, repository,
    /// branch_slug)` triple. Deleted/merged rows are invisible (reuse filter), so
    /// a cleaned-up session re-binds fresh.
    pub fn find_worktree(
        &self,
        session_id: &str,
        repository: &Path,
        branch_slug: &str,
    ) -> io::Result<Option<WorktreeBinding>> {
        Ok(self.load_worktrees()?.into_iter().find(|binding| {
            binding.status == WorktreeStatus::Active
                && binding.session_id == session_id
                && binding.repository == repository
                && binding.branch_slug == branch_slug
        }))
    }

    /// Find the first active worktree binding owned by `session_id` (a session
    /// binds at most one worktree). Used by resume to restore a session's
    /// worktree metadata without knowing its repository/branch.
    pub fn find_worktree_for_session(
        &self,
        session_id: &str,
    ) -> io::Result<Option<WorktreeBinding>> {
        Ok(self.load_worktrees()?.into_iter().find(|binding| {
            binding.status == WorktreeStatus::Active && binding.session_id == session_id
        }))
    }

    /// Upsert a worktree binding (keyed by `(session_id, repository,
    /// branch_slug)`), preserving every resume record, and rewrite the file
    /// atomically. The triple key keeps two branches of one `(session,
    /// repository)` pair from collapsing onto a single row.
    pub fn record_worktree(&self, binding: &WorktreeBinding) -> io::Result<StoreMutation<()>> {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = self.snapshot()?;
        let mut records = snapshot.records.clone();
        if let Some(existing) = records.worktrees.iter_mut().find(|existing| {
            existing.record.session_id == binding.session_id
                && existing.record.repository == binding.repository
                && existing.record.branch_slug == binding.branch_slug
        }) {
            existing.replace(binding.clone());
        } else {
            records.worktrees.push(Entry::new(binding.clone()));
        }
        Ok(self.write_entries(records, &snapshot)?.with_value(()))
    }

    /// Remove every worktree binding owned by `session_id`, preserving every
    /// resume record. Returns the number removed (`0` is a no-op success).
    pub fn remove_worktree_session(&self, session_id: &str) -> io::Result<StoreMutation<usize>> {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = self.snapshot()?;
        let mut records = snapshot.records.clone();
        let before = records.worktrees.len();
        records
            .worktrees
            .retain(|entry| entry.record.session_id != session_id);
        let removed = before - records.worktrees.len();
        if removed > 0 {
            return Ok(self.write_entries(records, &snapshot)?.with_value(removed));
        }
        Ok(StoreMutation::Synced(0))
    }

    /// Remove the one worktree binding keyed like `binding` (`(session_id,
    /// repository, branch_slug)`), preserving every other record. Returns
    /// whether a binding was removed (`false` is a no-op success).
    pub fn remove_worktree_binding(
        &self,
        binding: &WorktreeBinding,
    ) -> io::Result<StoreMutation<bool>> {
        #[cfg(any(test, feature = "test-util"))]
        if self
            .fail_binding_removal
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(io::Error::other(
                "injected worktree binding removal failure",
            ));
        }
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = self.snapshot()?;
        let mut records = snapshot.records.clone();
        let before = records.worktrees.len();
        records.worktrees.retain(|entry| {
            entry.record.session_id != binding.session_id
                || entry.record.repository != binding.repository
                || entry.record.branch_slug != binding.branch_slug
        });
        if records.worktrees.len() != before {
            return Ok(self.write_entries(records, &snapshot)?.with_value(true));
        }
        Ok(StoreMutation::Synced(false))
    }

    /// Atomically read-modify-write the project keyed by canonical
    /// `git_common_dir`, **entirely under the store write lock** so a concurrent
    /// edit cannot be clobbered by a stale snapshot. This is the safe alternative
    /// to the `load_projects()` → mutate a detached copy → `record_project()`
    /// pattern, which reads outside the lock and so races: two callers can each
    /// read the same record, each mutate a different field, and the second write
    /// reverts the first.
    ///
    /// `mutate` receives the current record (`None` when the project is absent)
    /// and returns the record to store, or `None` to leave the store untouched.
    /// A returned record is upserted by `git_common_dir` (inserted when absent),
    /// so the closure expresses both create-if-missing (return `Some` for a
    /// `None` input) and update-only (return `None` for a `None` input) policies.
    /// Returns the stored record, or `None` when `mutate` declined to write.
    pub fn mutate_project<F>(
        &self,
        git_common_dir: &Path,
        mutate: F,
    ) -> io::Result<StoreMutation<Option<ProjectRecord>>>
    where
        F: FnOnce(Option<ProjectRecord>) -> Option<ProjectRecord>,
    {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = self.snapshot()?;
        let mut records = snapshot.records.clone();
        let pos = records
            .projects
            .iter()
            .position(|existing| existing.record.git_common_dir == git_common_dir);
        let current = pos.map(|index| (*records.projects[index].record).clone());
        let Some(updated) = mutate(current) else {
            return Ok(StoreMutation::Synced(None));
        };
        match pos {
            Some(index) => records.projects[index].replace(updated.clone()),
            None => records.projects.push(Entry::new(updated.clone())),
        }
        Ok(self
            .write_entries(records, &snapshot)?
            .with_value(Some(updated)))
    }

    /// Upsert a project record (keyed by canonical `git_common_dir`), preserving
    /// every resume and worktree record, and rewrite the file atomically.
    /// Re-detecting (or re-adding) the same repository updates the existing record
    /// in place — never duplicates — because the git common dir is the natural
    /// key. The caller supplies an already-canonical key (detection and
    /// `project add` both canonicalize), so matching is exact-path, mirroring how
    /// worktree records key on the canonicalized repository.
    ///
    /// Prefer [`Self::mutate_project`] when the new value depends on the current
    /// record (read-modify-write); this whole-record overwrite is for callers that
    /// already hold the complete intended record.
    pub fn record_project(&self, record: &ProjectRecord) -> io::Result<StoreMutation<()>> {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = self.snapshot()?;
        let mut records = snapshot.records.clone();
        if let Some(existing) = records
            .projects
            .iter_mut()
            .find(|existing| existing.record.git_common_dir == record.git_common_dir)
        {
            existing.replace(record.clone());
        } else {
            records.projects.push(Entry::new(record.clone()));
        }
        Ok(self.write_entries(records, &snapshot)?.with_value(()))
    }

    /// Remove the project keyed by `git_common_dir`, preserving every resume and
    /// worktree record. Returns whether a record was removed (`false` is a no-op
    /// success). Only forgets the record; it never touches the on-disk repository
    /// or its worktrees.
    pub fn remove_project(&self, git_common_dir: &Path) -> io::Result<StoreMutation<bool>> {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = self.snapshot()?;
        let mut records = snapshot.records.clone();
        let before = records.projects.len();
        records
            .projects
            .retain(|entry| entry.record.git_common_dir != git_common_dir);
        if records.projects.len() != before {
            return Ok(self.write_entries(records, &snapshot)?.with_value(true));
        }
        Ok(StoreMutation::Synced(false))
    }

    /// Resolve a `<id|label>` reference to a project (design Decision 2):
    /// an exact `id` match wins; otherwise a `label` match resolves when it is
    /// unique, is [`ProjectResolution::Ambiguous`] when several share the label,
    /// and is [`ProjectResolution::NotFound`] when none match. Read-only.
    pub fn find_project(&self, reference: &str) -> io::Result<ProjectResolution> {
        let projects = self.load_projects()?;
        if let Some(found) = projects.iter().find(|project| project.id() == reference) {
            return Ok(ProjectResolution::Found(found.clone()));
        }
        let mut by_label: Vec<ProjectRecord> = projects
            .into_iter()
            .filter(|project| project.label() == reference)
            .collect();
        Ok(match by_label.len() {
            0 => ProjectResolution::NotFound,
            1 => ProjectResolution::Found(by_label.remove(0)),
            _ => ProjectResolution::Ambiguous(by_label),
        })
    }

    /// Reads the store file. A missing file or directory yields `None`.
    fn read_content(&self) -> io::Result<Option<String>> {
        let parent = parent_directory(&self.path);
        if !parent.exists() {
            return Ok(None);
        }
        let directory = TrustedDir::open_absolute(parent, OWNER_PRIVATE_DIRECTORY_MODE)
            .map_err(fs_error_to_io)?;
        let name = self.path.file_name().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "metadata store has no filename",
            )
        })?;
        let bytes =
            match directory.read_file(name, OWNER_PRIVATE_FILE_MODE, MAX_METADATA_STORE_BYTES) {
                Ok(bytes) => bytes,
                Err(error) if error.io_kind() == Some(io::ErrorKind::NotFound) => return Ok(None),
                Err(error) => return Err(fs_error_to_io(error)),
            };
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    /// Package digests that any durable session record or resume binding
    /// pinned, and how many lines may pin a package but cannot be read.
    ///
    /// Unlike [`Self::load_sessions`] and [`Self::load_resume`], which skip a
    /// damaged line so the rest still loads, this scan reports a line it
    /// cannot interpret: the line might pin a package, and a caller deciding
    /// whether content may be deleted must not treat it as absent. A line may
    /// pin unless its readable `kind` is `worktree` or `project`, which carry
    /// no pin. The unreadable line is never searched for digests.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot be read or its schema is refused.
    pub fn pinned_package_digests(&self) -> io::Result<PinnedDigests> {
        let Some(content) = self.read_content()? else {
            return Ok(PinnedDigests::default());
        };
        let mut pinned = PinnedDigests::default();
        for line in self.checked_lines(&content)? {
            let schema::ParsedLine::Record { value, .. } = line else {
                pinned.unreadable_lines += 1;
                continue;
            };
            let carries_no_pin =
                !kind_may_pin(value.get("kind").and_then(serde_json::Value::as_str));
            match serde_json::from_value::<Record>(value) {
                Ok(record) => pinned.digests.extend(record_pin(&record)),
                Err(_error) if carries_no_pin => {}
                Err(_error) => pinned.unreadable_lines += 1,
            }
        }
        Ok(pinned)
    }

    /// Splits the store text into lines and refuses a store whose schema is not
    /// the current one, before any record is interpreted.
    fn checked_lines<'a>(&self, content: &'a str) -> io::Result<Vec<schema::ParsedLine<'a>>> {
        let lines = schema::parse_lines(&self.path, content)?;
        if let schema::SchemaState::Migratable { oldest } = schema::classify(&self.path, &lines)? {
            return Err(StoreSchemaError::MigrationRequired {
                path: self.path.clone(),
                found: oldest,
                supported: STORE_SCHEMA_VERSION,
            }
            .into());
        }
        Ok(lines)
    }

    /// The decoded store as of the bytes in the file now. A missing file yields
    /// an empty snapshot; unparseable lines are skipped (a corrupt line must not
    /// block loading the rest).
    ///
    /// The file is read on every call. When its bytes equal those the last
    /// snapshot was decoded from, that snapshot is returned; otherwise the file
    /// is decoded. File metadata never proves that the bytes are unchanged.
    ///
    /// The schema version of every line is checked first: a store newer than
    /// this daemon, older without a kept migration, or not yet migrated is
    /// refused with a [`StoreSchemaError`], so no mutation can rewrite records it
    /// does not understand.
    fn snapshot(&self) -> io::Result<Arc<Snapshot>> {
        // Cloned before the read: a writer that installs its snapshot between
        // the two makes the stale decode below lose the `ptr_eq` check.
        let remembered = self
            .memo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(content) = self.read_content()? else {
            return Ok(Arc::new(Snapshot::empty()));
        };
        if let Some(snapshot) = remembered
            .as_ref()
            .filter(|snapshot| snapshot.content == content)
        {
            return Ok(Arc::clone(snapshot));
        }
        let lines = self.checked_lines(&content)?;
        let (records, rejected) = self.partition_logged(lines);
        let snapshot = Arc::new(Snapshot {
            content,
            records: Records::from_store_records(records),
            rejected: Arc::from(rejected),
        });
        // A snapshot a writer installed while this one was decoded carries
        // cached lines and stays.
        let mut memo = self
            .memo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let unchanged = match (&*memo, &remembered) {
            (Some(current), Some(read)) => Arc::ptr_eq(current, read),
            (None, None) => true,
            _ => false,
        };
        if unchanged {
            *memo = Some(Arc::clone(&snapshot));
        }
        Ok(snapshot)
    }

    /// [`partition_lines_logged`] that warns about each distinct rejected line
    /// once per store instance.
    fn partition_logged(
        &self,
        lines: Vec<schema::ParsedLine<'_>>,
    ) -> (StoreRecords, Vec<RejectedLine>) {
        let partitioned = partition_lines(lines);
        let mut warned = self
            .warned_rejected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for line in &partitioned.1 {
            if warned.insert(line.text.clone()) {
                warn_rejected(line);
            }
        }
        partitioned
    }

    /// Rewrites the store from `records` and the lines `snapshot` could not
    /// load, and remembers what was written as the new snapshot.
    ///
    /// `snapshot.rejected` is the text of every line no loader accepts, from the
    /// decode that produced the records, so a rewrite never drops a line this
    /// build cannot parse: it may be a record a newer daemon wrote, or evidence
    /// of a runtime upgrade preflight must still count.
    fn write_entries(
        &self,
        records: Records,
        snapshot: &Snapshot,
    ) -> io::Result<MetadataWriteOutcome> {
        let rejected: Vec<&str> = snapshot
            .rejected
            .iter()
            .map(|line| line.text.as_str())
            .collect();
        let Emitted {
            outcome,
            body,
            records,
        } = self.emit(records, &rejected, snapshot.content.len())?;
        self.remember(body, records, Arc::clone(&snapshot.rejected));
        Ok(outcome)
    }

    /// Serialize all records (resume, then worktree, then project, then session)
    /// and every line no loader accepts, unchanged and in file order (each ends
    /// in `\n`, whatever terminator it had), to a temp
    /// file and rename it over the store path. One `rename(2)` commits all kinds.
    ///
    /// An entry that carries a line is written from that line; the others are
    /// serialised. The bytes written are those of serialising every record. A
    /// caller that drops a rejected line takes responsibility for keeping its
    /// text elsewhere. `capacity` is the expected size of the body.
    fn emit(&self, records: Records, rejected: &[&str], capacity: usize) -> io::Result<Emitted> {
        if records
            .resume
            .iter()
            .any(|entry| !kind_is_persistable(&entry.record.agent_base))
            || records
                .sessions
                .iter()
                .any(|entry| !record_agents_are_persistable(&entry.record))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "metadata records cannot persist agent kinds that are not runtime ids",
            ));
        }
        if let Some(parent) = self.path.parent() {
            TrustedDir::open_or_create_absolute(parent, OWNER_PRIVATE_DIRECTORY_MODE)
                .map_err(fs_error_to_io)?;
        }
        let mut body = String::with_capacity(capacity + BODY_CAPACITY_SLACK);
        let records = Records {
            resume: emit_kind(&mut body, records.resume, |binding| {
                Record::Resume(Box::new(binding))
            })?,
            worktrees: emit_kind(&mut body, records.worktrees, Record::Worktree)?,
            projects: emit_kind(&mut body, records.projects, Record::Project)?,
            sessions: emit_kind(&mut body, records.sessions, |record| {
                Record::Session(Box::new(record))
            })?,
            moves: emit_kind(&mut body, records.moves, |record| {
                Record::Move(Box::new(record))
            })?,
            checkpoints: emit_kind(&mut body, records.checkpoints, |record| {
                Record::Checkpoint(Box::new(record))
            })?,
        };
        for text in rejected {
            body.push_str(text);
            body.push('\n');
        }
        let outcome = self.commit_body(&body)?;
        Ok(Emitted {
            outcome,
            body,
            records,
        })
    }

    /// Makes `body`, which was renamed over the store, the snapshot.
    ///
    /// Each record serialised for this body is replaced by its decode, the
    /// record a later read of the file produces, and keeps the serialisation of
    /// that decode as its line. If a line does not decode to one record of its
    /// kind, nothing is remembered and the next access decodes the file.
    fn remember(&self, body: String, mut records: Records, rejected: Arc<[RejectedLine]>) {
        let settled = settle(
            &self.path,
            &mut records.resume,
            |binding| Record::Resume(Box::new(binding)),
            |stored| {
                let (mut resume, worktrees, projects, sessions, moves, checkpoints) = stored;
                (checkpoints.is_empty()
                    && moves.is_empty()
                    && worktrees.is_empty()
                    && projects.is_empty()
                    && sessions.is_empty()
                    && resume.len() == 1)
                    .then(|| resume.remove(0))
            },
        ) && settle(
            &self.path,
            &mut records.worktrees,
            Record::Worktree,
            |stored| {
                let (resume, mut worktrees, projects, sessions, moves, checkpoints) = stored;
                (checkpoints.is_empty()
                    && moves.is_empty()
                    && resume.is_empty()
                    && projects.is_empty()
                    && sessions.is_empty()
                    && worktrees.len() == 1)
                    .then(|| worktrees.remove(0))
            },
        ) && settle(
            &self.path,
            &mut records.projects,
            Record::Project,
            |stored| {
                let (resume, worktrees, mut projects, sessions, moves, checkpoints) = stored;
                (checkpoints.is_empty()
                    && moves.is_empty()
                    && resume.is_empty()
                    && worktrees.is_empty()
                    && sessions.is_empty()
                    && projects.len() == 1)
                    .then(|| projects.remove(0))
            },
        ) && settle(
            &self.path,
            &mut records.sessions,
            |record| Record::Session(Box::new(record)),
            |stored| {
                let (resume, worktrees, projects, mut sessions, moves, checkpoints) = stored;
                (checkpoints.is_empty()
                    && moves.is_empty()
                    && resume.is_empty()
                    && worktrees.is_empty()
                    && projects.is_empty()
                    && sessions.len() == 1)
                    .then(|| sessions.remove(0))
            },
        ) && settle(
            &self.path,
            &mut records.moves,
            |record| Record::Move(Box::new(record)),
            |stored| {
                let (resume, worktrees, projects, sessions, mut moves, checkpoints) = stored;
                (checkpoints.is_empty()
                    && resume.is_empty()
                    && worktrees.is_empty()
                    && projects.is_empty()
                    && sessions.is_empty()
                    && moves.len() == 1)
                    .then(|| moves.remove(0))
            },
        ) && settle(
            &self.path,
            &mut records.checkpoints,
            |record| Record::Checkpoint(Box::new(record)),
            |stored| {
                let (resume, worktrees, projects, sessions, moves, mut checkpoints) = stored;
                (moves.is_empty()
                    && resume.is_empty()
                    && worktrees.is_empty()
                    && projects.is_empty()
                    && sessions.is_empty()
                    && checkpoints.len() == 1)
                    .then(|| checkpoints.remove(0))
            },
        );
        let snapshot = settled.then(|| {
            Arc::new(Snapshot {
                content: body,
                records,
                rejected,
            })
        });
        *self
            .memo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
    }

    /// Atomically replaces the store file with `body`.
    ///
    /// One `rename(2)` commits the whole body; a body over the durable read
    /// limit is refused so the store never becomes unreadable.
    fn commit_body(&self, body: &str) -> io::Result<MetadataWriteOutcome> {
        check_body_size(body)?;

        let tmp = self.temp_path();
        #[cfg(any(test, feature = "test-util"))]
        let should_fail = self.should_fail_write_before_rename();
        #[cfg(any(test, feature = "test-util"))]
        if should_fail {
            return Err(io::Error::other("injected pre-rename write failure"));
        }
        let parent = parent_directory(&self.path);
        let directory = TrustedDir::open_absolute(parent, OWNER_PRIVATE_DIRECTORY_MODE)
            .map_err(fs_error_to_io)?;
        let destination = self.path.file_name().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "metadata store has no filename",
            )
        })?;
        let temporary = tmp.file_name().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "metadata temporary has no filename",
            )
        })?;
        match directory.replace_file(
            destination,
            temporary,
            body.as_bytes(),
            OWNER_PRIVATE_FILE_MODE,
        ) {
            Ok(()) => {}
            Err(AtomicReplaceError::BeforeCommit(error)) => {
                return Err(fs_error_to_io(error));
            }
            Err(AtomicReplaceError::CommittedDurabilityUncertain(error)) => {
                return Ok(MetadataWriteOutcome::CommittedDurabilityUncertain(
                    io::Error::other(error),
                ));
            }
            Err(error) => return Err(io::Error::other(error)),
        }
        #[cfg(any(test, feature = "test-util"))]
        if self
            .fail_parent_sync_after_rename
            .try_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |left| left.checked_sub(1),
            )
            .is_ok()
        {
            return Ok(MetadataWriteOutcome::CommittedDurabilityUncertain(
                io::Error::other("injected parent directory sync failure"),
            ));
        }
        match sync_parent_directory(&self.path) {
            Ok(()) => Ok(MetadataWriteOutcome::Synced),
            Err(error) => Ok(MetadataWriteOutcome::CommittedDurabilityUncertain(error)),
        }
    }

    fn temp_path(&self) -> PathBuf {
        let store = self
            .path
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new(pohunek_platform::paths::METADATA_STORE_NAME));
        let name = pohunek_platform::paths::metadata_store_temp_name(
            store,
            std::process::id(),
            TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed),
        );
        match self.path.parent() {
            Some(parent) => parent.join(name),
            None => PathBuf::from(name),
        }
    }
}

/// Removes the resume binding of a session whose record is terminal.
///
/// A terminal session is recovered from its record, and its binding is
/// removed with the same rewrite that stores the terminal record, so no
/// reader or concurrent writer ever sees a terminal record next to the
/// binding of a run that has ended.
fn drop_resume_of_terminal_session(resume: &mut Vec<Entry<ResumeBinding>>, record: &SessionRecord) {
    if record.info.state.is_terminal() {
        resume.retain(|entry| entry.record.session_id != record.session_id);
    }
}

fn fs_error_to_io(error: FsError) -> io::Error {
    let kind = match &error {
        FsError::InvalidAbsolutePath { .. }
        | FsError::InvalidComponent { .. }
        | FsError::InvalidMode { .. }
        | FsError::UnsafeType { .. }
        | FsError::UnsafeOwner { .. }
        | FsError::UnsafeMode { .. }
        | FsError::UnsafeLinkCount { .. }
        | FsError::IdentityChanged { .. } => io::ErrorKind::InvalidInput,
        FsError::FileTooLarge { .. } => io::ErrorKind::InvalidData,
        _ if error.raw_os_error() == Some(libc::ELOOP) => io::ErrorKind::InvalidInput,
        _ => error.io_kind().unwrap_or(io::ErrorKind::Other),
    };
    io::Error::new(kind, error)
}

/// Keeps the stored custody through a general record write: a writer that built
/// its record from an older snapshot must not undo a fence or lower the epoch.
fn keep_custody(existing: &SessionRecord, replacement: &mut SessionRecord) {
    if existing.custody.is_some() {
        replacement.custody.clone_from(&existing.custody);
    }
}

/// The form of a record the store writes: `info.custody` is published from the
/// record's custody and never stored.
fn stored_form(record: &SessionRecord) -> SessionRecord {
    let mut record = record.clone();
    record.info.custody = None;
    record
}

/// Drops a pending-initial-input marker that `replacement` would re-add.
///
/// The marker is written only by the create commit, over the create's own
/// transaction, and cleared once the input is delivered. A writer that built
/// its record before that clearing must not bring the marker back, or a
/// restart would roll back a session that already received its input.
fn keep_initial_input_settled(existing: &SessionRecord, replacement: &mut SessionRecord) {
    let reintroduced = replacement.transaction.as_ref().is_some_and(|transaction| {
        transaction.is_initial_input() || transaction.is_deferred_initial_input()
    }) && existing
        .transaction
        .as_ref()
        .is_none_or(|transaction| transaction.kind != TransactionKind::Create);
    if reintroduced {
        replacement.transaction = None;
    }
}

pub fn preserve_newer_native_identity(existing: &SessionRecord, replacement: &mut SessionRecord) {
    let Some(ordering) = existing.native_identity_ordering.as_ref() else {
        return;
    };
    if replacement.runtime.worker_instance_id.as_deref()
        != Some(ordering.worker_instance_id.as_str())
    {
        return;
    }
    if let Some(candidate) = replacement
        .native_identity_ordering
        .as_mut()
        .filter(|candidate| candidate.worker_instance_id == ordering.worker_instance_id)
    {
        if candidate.is_ahead_of(ordering) {
            // The writer saw something newer; marks of the transport it did
            // not advance still carry what the store already accepted.
            candidate.sequence = candidate.sequence.max(ordering.sequence);
            candidate.worker_sequence = candidate.worker_sequence.max(ordering.worker_sequence);
            return;
        }
        if !ordering.is_ahead_of(candidate) {
            replacement.native_identity_ordering = Some(ordering.clone());
            preserve_nonempty_native_identity(existing, replacement);
            return;
        }
    }

    replacement.native_identity_ordering = Some(ordering.clone());
    replacement
        .info
        .native_session_id
        .clone_from(&existing.info.native_session_id);
    replacement
        .info
        .native_session_path
        .clone_from(&existing.info.native_session_path);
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

fn preserve_nonempty_native_identity(existing: &SessionRecord, replacement: &mut SessionRecord) {
    if existing.info.native_session_id.is_some() {
        replacement
            .info
            .native_session_id
            .clone_from(&existing.info.native_session_id);
    }
    if existing.info.native_session_path.is_some() {
        replacement
            .info
            .native_session_path
            .clone_from(&existing.info.native_session_path);
    }
    match (replacement.recovery.as_mut(), existing.recovery.as_ref()) {
        (Some(replacement), Some(existing)) => {
            if existing.native_session_id.is_some() {
                replacement
                    .native_session_id
                    .clone_from(&existing.native_session_id);
            }
            if existing.native_session_path.is_some() {
                replacement
                    .native_session_path
                    .clone_from(&existing.native_session_path);
            }
            if existing.native_session_id.is_some() || existing.native_session_path.is_some() {
                replacement.native_reference_provenance = existing.native_reference_provenance;
            }
        }
        (None, Some(existing)) => replacement.recovery = Some(existing.clone()),
        _ => {}
    }
}

/// Fills the snapshot's worker instance id from the record's runtime, which
/// is the persisted authority for it.
///
/// `info.runtime` is serialized with the public field name, while the runtime
/// record keeps the key `runtime_id` so stored sessions stay readable by the
/// supervision paths that compare the two.
fn mirror_worker_instance_id(record: &mut SessionRecord) {
    if let Some(runtime) = record.info.runtime.as_mut() {
        if runtime.worker_instance_id.is_none() {
            runtime
                .worker_instance_id
                .clone_from(&record.runtime.worker_instance_id);
        }
    }
}

/// Whether `existing` is an ended record whose two copies of the runtime
/// instance disagree. Its rewrite in the same generation is the repair, so
/// the instance comparison does not defend it.
fn has_split_ended_identity(existing: &SessionRecord) -> bool {
    let Some(current) = existing.info.runtime.as_ref() else {
        return false;
    };
    existing.info.state.is_terminal()
        && matches!(
            current.state,
            protocol::RuntimeState::Lost | protocol::RuntimeState::Terminal
        )
        && existing.runtime.worker_instance_id.is_some()
        && current.worker_instance_id.is_some()
        && existing.runtime.worker_instance_id != current.worker_instance_id
}

fn stale_runtime_snapshot(existing: &SessionRecord, replacement: &SessionRecord) -> bool {
    let (Some(current), Some(candidate)) = (
        existing.info.runtime.as_ref(),
        replacement.info.runtime.as_ref(),
    ) else {
        return false;
    };
    if candidate.runtime_generation < current.runtime_generation {
        return true;
    }
    if candidate.runtime_generation > current.runtime_generation {
        return false;
    }

    if has_split_ended_identity(existing) {
        return false;
    }

    let current_id = existing
        .runtime
        .worker_instance_id
        .as_deref()
        .or(current.worker_instance_id.as_deref());
    let candidate_id = replacement
        .runtime
        .worker_instance_id
        .as_deref()
        .or(candidate.worker_instance_id.as_deref());
    current_id.is_some() && candidate_id != current_id
}

/// A store body larger than the durable read limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("metadata store exceeds the {MAX_METADATA_STORE_BYTES}-byte durable read limit")]
pub struct StoreBodyTooLarge {
    /// Size of the refused body.
    pub size: usize,
}

impl StoreBodyTooLarge {
    /// The size error carried by `error`, when it came from [`check_body_size`].
    #[must_use]
    pub fn from_io(error: &io::Error) -> Option<&Self> {
        error.get_ref()?.downcast_ref::<Self>()
    }
}

/// Refuses a body the store could not read back, so it never becomes unreadable.
///
/// Writes and the dry run of the startup migration apply the same limit.
fn check_body_size(body: &str) -> io::Result<()> {
    if body.len() > MAX_METADATA_STORE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            StoreBodyTooLarge { size: body.len() },
        ));
    }
    Ok(())
}

/// The package digests the store pins and the lines that may pin one but cannot
/// be read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PinnedDigests {
    /// Digests a readable session record or resume binding pins.
    pub digests: Vec<protocol::PackageDigest>,
    /// Lines that may pin a package and no loader accepts. Each stays in the
    /// store, and the set of pinned digests is incomplete while one exists.
    pub unreadable_lines: usize,
}

/// A store line that is not part of any loaded record list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedLine {
    /// The record kind the line names, when it is a JSON object that does.
    pub kind: Option<String>,
    /// The session the line names, when it does.
    pub session_id: Option<String>,
    /// Whether the session the line holds may own a live runtime. A line whose
    /// state cannot be read counts as live.
    pub may_own_runtime: bool,
    /// Whether the line names a removal intent (`desired_state` `removed`).
    /// Reconciliation finishes such a removal, so the session keeps no
    /// recovery an upgrade must preserve.
    pub removal_intent: bool,
    /// Why the line was rejected.
    pub reason: String,
    /// The line as stored, without its terminator.
    pub text: String,
    /// The package digests a line that still decodes as a record pins. Such a
    /// line is rejected only because its agent kind is not a runtime id, so
    /// its pins are as readable as those of a loaded record.
    pub decoded_pins: Vec<protocol::PackageDigest>,
    /// Whether the line decodes as a record at all.
    pub decodable: bool,
}

impl RejectedLine {
    /// Whether the line may pin a runtime package and the pin cannot be read:
    /// its kind may pin (see [`kind_may_pin`]) and it does not decode. This is
    /// the line count [`Store::pinned_package_digests`] reports as unreadable.
    #[must_use]
    pub fn pin_unreadable(&self) -> bool {
        kind_may_pin(self.kind.as_deref()) && !self.decodable
    }
}

/// Partitions the lines of a store at the current schema into its record
/// lists, and returns every line that was skipped.
///
/// A skipped line never blocks the rest: a skipped resume line means a session
/// never comes back, a skipped worktree line loses its restored metadata, and a
/// skipped project line forgets a known repo. The rewrite keeps every skipped
/// line, so it is skipped by the loaders only.
fn partition_lines(lines: Vec<schema::ParsedLine<'_>>) -> (StoreRecords, Vec<RejectedLine>) {
    let mut resume = Vec::new();
    let mut worktrees = Vec::new();
    let mut projects = Vec::new();
    let mut moves = Vec::new();
    let mut checkpoints = Vec::new();
    let mut sessions = Vec::new();
    let mut rejected = Vec::new();
    for line in lines {
        let (text, hint, parsed) = match line {
            schema::ParsedLine::Record { text, value, .. } => {
                let hint = rejected_hint(&value);
                (
                    text,
                    hint,
                    serde_json::from_value::<Record>(value).map_err(|e| e.to_string()),
                )
            }
            schema::ParsedLine::Corrupt { text, error } => {
                (text, (None, None, false, false), Err(error))
            }
        };
        let mut decoded_pins = Vec::new();
        let mut decodable = false;
        let reason = match parsed {
            Ok(Record::Session(mut record)) if record_agents_are_persistable(&record) => {
                mirror_worker_instance_id(&mut record);
                // Sessions cannot be forked, so a stored flag never survives a load.
                record.info.capabilities.fork = false;
                sessions.push(*record);
                continue;
            }
            Ok(Record::Resume(binding)) if kind_is_persistable(&binding.agent_base) => {
                resume.push(*binding);
                continue;
            }
            Ok(record @ (Record::Session(_) | Record::Resume(_))) => {
                decodable = true;
                decoded_pins = record_pin(&record);
                "the agent kind is not a runtime id".to_owned()
            }
            Ok(Record::Worktree(binding)) => {
                worktrees.push(binding);
                continue;
            }
            Ok(Record::Move(record)) => {
                moves.push(*record);
                continue;
            }
            Ok(Record::Checkpoint(record)) => {
                checkpoints.push(*record);
                continue;
            }
            Ok(Record::Project(record)) => {
                projects.push(record);
                continue;
            }
            Err(error) => error,
        };
        let (kind, session_id, may_own_runtime, removal_intent) = hint;
        rejected.push(RejectedLine {
            kind,
            session_id,
            may_own_runtime,
            removal_intent,
            reason,
            text: text.to_owned(),
            decoded_pins,
            decodable,
        });
    }
    (
        (resume, worktrees, projects, sessions, moves, checkpoints),
        rejected,
    )
}

/// [`partition_lines`] that warns for every skipped line.
fn partition_lines_logged(lines: Vec<schema::ParsedLine<'_>>) -> (StoreRecords, Vec<RejectedLine>) {
    let partitioned = partition_lines(lines);
    for line in &partitioned.1 {
        warn_rejected(line);
    }
    partitioned
}

/// Warns about one skipped line.
///
/// The store holds no secrets, so logging the offending line is safe and aids
/// debugging. The line stays in the store and every rewrite re-emits it
/// unchanged. Editing the file while the daemon runs is unsafe, because a
/// half-written read drops the lines after the cut at the next rewrite: stop
/// the daemon before removing a line.
fn warn_rejected(line: &RejectedLine) {
    warn!(
        reason = %line.reason,
        line = %line.text,
        "skipping a metadata-store line this build cannot load; the line stays in the store unchanged; to stop this warning, stop the daemon and remove the line (docs/knowledge/runbooks/runtime-package-recovery.md)"
    );
}

/// Record kinds that never hold a session.
const NON_SESSION_KINDS: [&str; 5] = ["resume", "worktree", "project", "move", "checkpoint"];

/// Whether a rejected line with this `kind` may hold a session record: one
/// whose discriminator is missing or unreadable still may.
#[must_use]
pub fn may_hold_session(kind: Option<&str>) -> bool {
    kind.is_none_or(|kind| !NON_SESSION_KINDS.contains(&kind))
}

/// Whether a line with this `kind` may pin a runtime package. Only a
/// `worktree` or `project` record carries no pin; a `resume` record pins, and a
/// missing or unreadable discriminator may.
#[must_use]
pub fn kind_may_pin(kind: Option<&str>) -> bool {
    !matches!(kind, Some("worktree" | "project" | "move" | "checkpoint"))
}

/// The package digests `record` pins: the launch binding and the context
/// package of its recovery for a session, of the binding itself for a resume
/// binding.
fn record_pin(record: &Record) -> Vec<protocol::PackageDigest> {
    let pins = |binding: &ResumeBinding| {
        let runtime = match binding
            .launch_binding
            .binding()
            .map(|binding| &binding.provenance)
        {
            Some(protocol::BindingProvenance::Package { package_digest, .. }) => {
                Some(package_digest.clone())
            }
            _ => None,
        };
        runtime
            .into_iter()
            .chain(binding.context_pin.clone())
            .collect()
    };
    match record {
        Record::Session(record) => record.recovery.as_ref().map(pins).unwrap_or_default(),
        Record::Resume(binding) => pins(binding),
        Record::Worktree(_) | Record::Project(_) | Record::Move(_) | Record::Checkpoint(_) => {
            Vec::new()
        }
    }
}

/// The kind, session id, liveness and removal intent a rejected line still names.
/// The kind of a line, classified by the same internal `kind` tag [`Record`] is
/// deserialized with, so a line the loader rejects is classified as the loader
/// would classify it.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum LineKind {
    Session(serde::de::IgnoredAny),
    Resume(serde::de::IgnoredAny),
    Worktree(serde::de::IgnoredAny),
    Project(serde::de::IgnoredAny),
}

/// The kind `value` classifies as, or `None` for a line that names no kind the
/// loader knows.
fn line_kind(value: &serde_json::Value) -> Option<LineKind> {
    LineKind::deserialize(value).ok()
}

fn rejected_hint(value: &serde_json::Value) -> (Option<String>, Option<String>, bool, bool) {
    let text = |key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned)
    };
    let kind = text("kind");
    let ended = |state: Option<&str>| matches!(state, Some("lost" | "terminal"));
    let may_own_runtime = may_hold_session(kind.as_deref())
        && !ended(
            value
                .pointer("/runtime/state")
                .and_then(serde_json::Value::as_str),
        )
        && value
            .get("info")
            .and_then(|info| serde_json::from_value::<SessionInfo>(info.clone()).ok())
            .is_none_or(|info| info.may_own_runtime());
    // Reconciliation finishes a removal of a session record only, so the intent
    // is read from session-kind lines alone, with the loader's own tags and
    // state spelling.
    let removal_intent = matches!(line_kind(value), Some(LineKind::Session(_)))
        && value
            .get("desired_state")
            .and_then(|state| DesiredState::deserialize(state).ok())
            == Some(DesiredState::Removed);
    (kind, text("session_id"), may_own_runtime, removal_intent)
}

fn record_agents_are_persistable(record: &SessionRecord) -> bool {
    kind_is_persistable(&record.info.agent_base)
        && record
            .info
            .active_agent_base
            .as_ref()
            .is_none_or(kind_is_persistable)
        && record
            .recovery
            .as_ref()
            .is_none_or(|binding| kind_is_persistable(&binding.agent_base))
}

/// Serialize one record as a single JSON line without its terminator. Our own
/// types serialize infallibly; any error is mapped to io for the caller.
fn serialize_line(record: &Record) -> io::Result<String> {
    let mut value = serde_json::to_value(record)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    schema::stamp_current_schema(&mut value)?;
    serde_json::to_string(&value).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// Appends one record to `body` as a single JSON line.
#[cfg(test)]
fn append_line(body: &mut String, record: &Record) -> io::Result<()> {
    body.push_str(&serialize_line(record)?);
    body.push('\n');
    Ok(())
}

/// Appends the line of every entry to `body`, serialising the entries that have
/// none, and returns the entries with their lines.
fn emit_kind<T: Clone>(
    body: &mut String,
    entries: Vec<Entry<T>>,
    wrap: fn(T) -> Record,
) -> io::Result<Vec<Entry<T>>> {
    let mut written = Vec::with_capacity(entries.len());
    for mut entry in entries {
        let line = if let Some(line) = entry.line.clone() {
            line
        } else {
            let line: Arc<str> = Arc::from(serialize_line(&wrap((*entry.record).clone()))?);
            entry.line = Some(Arc::clone(&line));
            entry.pending = true;
            line
        };
        body.push_str(&line);
        body.push('\n');
        written.push(entry);
    }
    Ok(written)
}

/// Replaces each pending entry's record with the decode of its line and caches
/// the serialisation of that decode. `false` when a line does not decode to
/// exactly one record of the entry's kind.
fn settle<T: Clone>(
    path: &Path,
    entries: &mut [Entry<T>],
    wrap: fn(T) -> Record,
    pick: fn(StoreRecords) -> Option<T>,
) -> bool {
    for entry in entries.iter_mut().filter(|entry| entry.pending) {
        let Some(line) = entry.line.clone() else {
            return false;
        };
        let Ok(parsed) = schema::parse_lines(path, &line) else {
            return false;
        };
        let (stored, rejected) = partition_lines(parsed);
        if !rejected.is_empty() {
            return false;
        }
        let Some(decoded) = pick(stored) else {
            return false;
        };
        let Ok(serialised) = serialize_line(&wrap(decoded.clone())) else {
            return false;
        };
        entry.record = Arc::new(decoded);
        if *serialised != *line {
            entry.line = Some(Arc::from(serialised));
        }
        entry.pending = false;
    }
    true
}

/// Copies the records out of `entries`.
fn owned<T: Clone>(entries: &[Entry<T>]) -> Vec<T> {
    entries
        .iter()
        .map(|entry| (*entry.record).clone())
        .collect()
}

/// Write a file with owner-only permissions (`0600`).
#[cfg(test)]
fn write_owner_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = owner_private_replace_options().open(path)?;
    set_owner_private_file_permissions(path)?;
    file.write_all(bytes)?;
    pohunek_platform::filesystem::sync_file(&file).map_err(io::Error::other)
}

/// Persist the directory entry created by the atomic rename.
#[cfg(unix)]
fn sync_parent_directory(path: &Path) -> io::Result<()> {
    let directory = fs::File::open(parent_directory(path))?;
    pohunek_platform::filesystem::sync_file(&directory).map_err(io::Error::other)
}

/// Directory handles are not portably openable outside Unix.
#[cfg(not(unix))]
fn sync_parent_directory(_path: &Path) -> io::Result<()> {
    Ok(())
}

fn parent_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

#[cfg(test)]
fn owner_private_replace_options() -> fs::OpenOptions {
    let mut options = fs::OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(OWNER_PRIVATE_FILE_MODE)
            .custom_flags(libc::O_NOFOLLOW);
    };
    options
}

#[cfg(unix)]
#[cfg(test)]
fn set_owner_private_file_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(OWNER_PRIVATE_FILE_MODE))
}

#[cfg(not(unix))]
#[cfg(test)]
fn set_owner_private_file_permissions(_path: &Path) -> io::Result<()> {
    Ok(())
}
