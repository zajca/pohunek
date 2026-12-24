//! Typed payloads for the `project.*` method family.
//!
//! A **project** is a git repository the daemon has seen on its host, keyed
//! internally by the canonical `git_common_dir` (see `docs/design/projects.md`).
//! These shared types define the JSON shapes the CLI and daemon exchange inside
//! the generic request/response envelopes for project lifecycle methods, mirroring
//! the role [`crate::SessionInfo`] plays for sessions.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// How a project entered the store.
///
/// `Auto` records accrue as a side effect of starting sessions inside a work
/// tree; `Manual` records are added explicitly via `pohunek project add`.
/// Re-adding an `Auto` project flips it to `Manual` so it is never treated as
/// stale auto data (if garbage collection is ever added).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProjectSource.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum ProjectSource {
    /// Auto-registered when a session started inside the repository's work tree.
    Auto,
    /// Added (or re-added) explicitly by the operator.
    Manual,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(ProjectSource);

impl ProjectSource {
    /// Returns the stable wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
            Self::Unknown => "unknown",
        }
    }
}

/// Lifecycle event of a repository hook script (`.pohunek/hooks/<event>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "RepoHookKind.ts"))]
#[serde(rename_all = "kebab-case", remote = "Self")]
pub enum RepoHookKind {
    /// Before `git worktree add`.
    PreCreate,
    /// After `git worktree add`; the legacy `.pohunek/setup` counts as this.
    PostCreate,
    /// Before `git worktree remove`.
    PreRemove,
    /// After `git worktree remove`.
    PostRemove,
    /// After a session's process is launched.
    SessionStart,
    /// When a session ends.
    SessionStop,
    /// When the detected agent activity changes.
    AgentState,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(RepoHookKind);

impl RepoHookKind {
    /// Every event, in the order a session meets them.
    pub const ALL: [Self; 7] = [
        Self::PreCreate,
        Self::PostCreate,
        Self::PreRemove,
        Self::PostRemove,
        Self::SessionStart,
        Self::SessionStop,
        Self::AgentState,
    ];

    /// The wire string, which is also the script's file name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PreCreate => "pre-create",
            Self::PostCreate => "post-create",
            Self::PreRemove => "pre-remove",
            Self::PostRemove => "post-remove",
            Self::SessionStart => "session-start",
            Self::SessionStop => "session-stop",
            Self::AgentState => "agent-state",
            Self::Unknown => "unknown",
        }
    }
}

/// One repository hook script the owner answered for: its event and content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "RepoHookScript.ts"))]
pub struct RepoHookScript {
    /// The event the script runs for.
    pub event: RepoHookKind,
    /// SHA-256 of the script's bytes, 64 lowercase hex digits.
    pub sha256: String,
}

/// What the owner answered for one repository hook script.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "RepoHookState.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum RepoHookState {
    /// The script runs.
    Allowed,
    /// The owner declined it; it does not run and is not asked about.
    Declined,
    /// No answer yet.
    New,
    /// No answer yet, and another content of this event is allowed.
    Changed,
    /// The script can never run.
    Unusable,
    /// Git rewrites the script on checkout, so a commit does not show what
    /// would run.
    CheckoutOnly,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(RepoHookState);

/// One hook script of a repository, as the owner reads it before answering.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "HookReviewScript.ts"))]
pub struct HookReviewScript {
    /// The event the script runs for.
    pub event: RepoHookKind,
    /// Its path below the checkout or commit it was read from.
    pub path: PathBuf,
    /// The answer on record for this content.
    pub state: RepoHookState,
    /// SHA-256 of the content; absent for a script that can never run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub sha256: Option<String>,
    /// The content, base64; absent for a script that can never run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub content_base64: Option<String>,
    /// Why the script can never run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub reason: Option<String>,
    /// Whether the host's `hooks.required` names the event.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<bool>"))]
    pub required: bool,
}

/// Never prints a script's content.
impl std::fmt::Debug for HookReviewScript {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HookReviewScript")
            .field("event", &self.event)
            .field("path", &self.path)
            .field("state", &self.state)
            .field("sha256", &self.sha256)
            .field("reason", &self.reason)
            .field("required", &self.required)
            .finish_non_exhaustive()
    }
}

/// The hook scripts of a project's repository: the answer of
/// `project.hook_scripts` and the details of `hook_answer_needed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "HookReview.ts"))]
pub struct HookReview {
    /// The project the answers belong to.
    pub project_id: String,
    /// The scripts, in the order a session meets their events.
    pub scripts: Vec<HookReviewScript>,
    /// Whether this caller may answer: the owner on the local control socket,
    /// outside every session.
    #[serde(default)]
    pub answerable: bool,
    /// The new branch a refused create leaves behind, when its checkout was
    /// already made for the question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub kept_branch: Option<String>,
    /// The ref that keeps the previous head of a branch a refused create had
    /// already reset to the remote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub backup_ref: Option<String>,
    /// Whether this start cannot go without a script it asks about: the host's
    /// `hooks.required` names `post-create` and the start runs it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<bool>"))]
    pub requires_post_create: bool,
}

/// Parameters for `project.hook_scripts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProjectHookScriptsParams.ts"))]
pub struct ProjectHookScriptsParams {
    /// The `<id|label>` reference to resolve.
    pub reference: String,
    /// The directory to read; the main checkout when neither this nor
    /// `commit` is given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub checkout: Option<PathBuf>,
    /// The revision to read instead of a directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub commit: Option<String>,
}

/// Parameters for `project.answer_hooks`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProjectAnswerHooksParams.ts"))]
pub struct ProjectAnswerHooksParams {
    /// The `<id|label>` reference to resolve.
    pub reference: String,
    /// The scripts the answer is for.
    pub hooks: Vec<RepoHookScript>,
    /// Whether they may run.
    pub allow: bool,
}

/// Summary of one project, the wire/list shape returned by `project.*` methods
/// (mirrors [`crate::SessionInfo`]'s role for sessions). The `id` and `label` are
/// the daemon-derived display handles; the canonical `git_common_dir` is the key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProjectInfo.ts"))]
pub struct ProjectInfo {
    /// Stable derived id (`p-…`, an FNV-1a hash of the canonical key).
    pub id: String,
    /// Display label: the custom name, else the repo-root basename.
    pub label: String,
    /// The repository's main checkout (where an in-place session runs).
    pub repo_root: PathBuf,
    /// The git common dir — the project's identity key (canonical, absolute).
    pub git_common_dir: PathBuf,
    /// The `origin` remote URL, credentials redacted; absent when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub origin_url: Option<String>,
    /// Base branch new worktrees branch from; absent ⇒ repo HEAD at creation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub default_base_branch: Option<String>,
    /// Whether the record was auto-registered or added explicitly.
    pub source: ProjectSource,
    /// Whether the repository is bare (no working tree to run in-place).
    pub is_bare: bool,
    /// Registration timestamp (RFC3339).
    pub added_at: String,
    /// Last-used timestamp (RFC3339).
    pub last_used_at: String,
    /// Whether the owner requires every session of the project to run in a
    /// sandbox. Omitted from the wire form when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<bool>"))]
    pub sandbox_required: bool,
    /// Whether the owner turned the requirement off, so that the repository's
    /// own policy file does not apply either. Omitted when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<bool>"))]
    pub sandbox_waived: bool,
}

/// Parameters for `project.list`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProjectListParams.ts"))]
pub struct ProjectListParams {
    /// Exact-match filters applied with AND semantics (mirrors `session.list`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<ProjectListFilter>,
    /// Maximum number of projects to return (at least 1). With `limit` or
    /// `cursor` the projects are ordered by id, and a page holds the first
    /// `limit` matching projects after `cursor`. Absent means the whole
    /// matching set in one response, ordered by label then id, which the
    /// daemon refuses with `project_list_too_large` when it does not fit one
    /// control line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub limit: Option<u32>,
    /// The id of the last project of the previous page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub cursor: Option<String>,
}

/// A single exact-match `project list --filter key=value` predicate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProjectListFilter.ts"))]
#[serde(tag = "key", content = "value", rename_all = "snake_case")]
pub enum ProjectListFilter {
    /// Match [`ProjectInfo::source`] (`auto`/`manual`).
    Source(ProjectSource),
    /// Match [`ProjectInfo::label`].
    Label(String),
    /// Match [`ProjectInfo::id`].
    Id(String),
}

impl ProjectListFilter {
    /// Whether this filter matches `project` exactly.
    #[must_use]
    pub fn matches(&self, project: &ProjectInfo) -> bool {
        match self {
            Self::Source(source) => project.source == *source,
            Self::Label(label) => project.label == *label,
            Self::Id(id) => project.id == *id,
        }
    }
}

/// Parameters for `project.add`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProjectAddParams.ts"))]
pub struct ProjectAddParams {
    /// Path to register, on the **target host**. `None` means the caller's `cwd`
    /// (local only); a remote add must give a path valid on that host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub path: Option<PathBuf>,
    /// Optional custom display name to set on the project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub name: Option<String>,
    /// Optional default base branch for worktrees created against the project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub base_branch: Option<String>,
}

/// Parameters for `project.show`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProjectShowParams.ts"))]
pub struct ProjectShowParams {
    /// The `<id|label>` reference to resolve against the host's store.
    pub reference: String,
}

/// Parameters for `project.rename`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProjectRenameParams.ts"))]
pub struct ProjectRenameParams {
    /// The `<id|label>` reference to resolve.
    pub reference: String,
    /// The new custom display name.
    pub name: String,
}

/// Parameters for `project.set_sandbox`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProjectSetSandboxParams.ts"))]
pub struct ProjectSetSandboxParams {
    /// The `<id|label>` reference to resolve.
    pub reference: String,
    /// Whether the project's sessions must run in a sandbox. A repository's
    /// own `.pohunek/sandbox.toml` can require one whatever this says.
    pub required: bool,
}

/// Parameters for `project.remove`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProjectRemoveParams.ts"))]
pub struct ProjectRemoveParams {
    /// The `<id|label>` reference to resolve.
    pub reference: String,
    /// Also remove pohunek-owned worktrees for the project (never the main
    /// checkout or unowned worktrees). Honored from the worktree-linkage milestone.
    #[serde(default)]
    pub prune_worktrees: bool,
}

/// One worktree of a project as seen live via `git worktree list --porcelain`,
/// enriched with pohunek's own view (whether it created the worktree, for which
/// session, and whether a live session runs in it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProjectWorktree.ts"))]
pub struct ProjectWorktree {
    /// Absolute path of the worktree.
    pub path: PathBuf,
    /// Checked-out branch; absent on a detached HEAD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub branch: Option<String>,
    /// Current HEAD commit, when git reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub head: Option<String>,
    /// Whether git reports this entry as the bare main repository.
    pub bare: bool,
    /// Whether git reports the worktree as locked.
    pub locked: bool,
    /// Whether pohunek created this worktree (a binding records it for the project).
    pub owned: bool,
    /// The id of a live pohunek session running in this worktree, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub session_id: Option<String>,
    /// The id of the session pohunek created this worktree for, whether or not
    /// that session still runs. Absent when pohunek does not own the worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub owner_session_id: Option<String>,
}

/// Result of `project.show`: the project plus its live worktrees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProjectShowResult.ts"))]
pub struct ProjectShowResult {
    /// The project record (display shape).
    pub project: ProjectInfo,
    /// Worktrees reported live by git, enriched with ownership/session info.
    pub worktrees: Vec<ProjectWorktree>,
}

/// Which config layer a `project.prompt`/`project.action` definition resolved from.
///
/// In-repo `<repo_root>/.pohunek/` shadows the host-default `<config_dir>/` layer
/// per name; this records which one won so a caller (and `--json`) can see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "PromptLayer.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum PromptLayer {
    /// Resolved from the repository's in-repo `.pohunek/` (travels with the repo).
    InRepo,
    /// Resolved from the host-default `~/.config/pohunek/` on the daemon's host.
    Host,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(PromptLayer);

/// Parameters for `project.prompt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProjectPromptParams.ts"))]
pub struct ProjectPromptParams {
    /// The `<id|label>` reference to resolve against the host's store.
    pub reference: String,
    /// The prompt name to resolve. A single path segment (the daemon enforces the
    /// `^[A-Za-z0-9._-]+$` name guard before any read); required — there is no
    /// "default prompt".
    pub name: String,
}

/// Result of `project.prompt`: the resolved template content (fail-closed) and the
/// layer it came from. The daemon does **not** render it — provider data and
/// rendering stay caller-side (A.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProjectPromptResult.ts"))]
pub struct ProjectPromptResult {
    /// The resolved prompt name (echoed back).
    pub name: String,
    /// The raw prompt-template content, with `${var}` placeholders intact.
    pub content: String,
    /// Which layer the prompt was resolved from.
    pub layer: PromptLayer,
}

/// Provider-specific reference type an action expects the launcher to supply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProviderKind.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum ProviderKind {
    /// A Linear issue reference; the launcher fetches Linear data caller-side.
    LinearIssue,
    /// A GitHub pull request reference; the launcher fetches GitHub data caller-side.
    GithubPr,
    /// No provider-derived branch/data; static action metadata is enough.
    None,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(ProviderKind);

impl ProviderKind {
    /// Returns the stable wire string.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::LinearIssue => "linear_issue",
            Self::GithubPr => "github_pr",
            Self::None => "none",
            Self::Unknown => "unknown",
        }
    }
}

/// Parameters for `project.action`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProjectActionParams.ts"))]
pub struct ProjectActionParams {
    /// The `<id|label>` reference to resolve against the host's store.
    pub reference: String,
    /// The action name to resolve. A single path segment enforced daemon-side.
    pub name: String,
}

/// Result of `project.action`: a resolved launch recipe plus prompt content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProjectActionResult.ts"))]
pub struct ProjectActionResult {
    /// Which provider data shape the caller should fetch/render for this action.
    pub provider: ProviderKind,
    /// Agent name to pass through verbatim to `session new --agent`.
    pub agent: String,
    /// Template-selected base branch; absent means fall through to project default / HEAD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub base_branch: Option<String>,
    /// Static branch for provider-less actions; absent when provider supplies it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub branch: Option<String>,
    /// Name of the prompt template used to populate [`Self::prompt_content`].
    pub prompt_name: String,
    /// Raw prompt-template content, with `${var}` placeholders intact.
    pub prompt_content: String,
}

/// Parameters for `project.actions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProjectActionsParams.ts"))]
pub struct ProjectActionsParams {
    /// The `<id|label>` reference to resolve against the host's store.
    pub reference: String,
}

/// Result of `project.actions`: available action summaries after layer shadowing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProjectActionsResult.ts"))]
pub struct ProjectActionsResult {
    /// Available action definitions.
    pub actions: Vec<ActionSummary>,
}

/// One available action after applying in-repo-over-host shadowing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ActionSummary.ts"))]
pub struct ActionSummary {
    /// Action name.
    pub name: String,
    /// Provider required by this action.
    pub provider: ProviderKind,
    /// Template name this action references.
    pub template: String,
    /// Winning layer for this action definition.
    pub layer: PromptLayer,
}

/// Result of `project.remove`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProjectRemoveResult.ts"))]
pub struct ProjectRemoveResult {
    /// Whether a project record was removed.
    pub removed: bool,
    /// Number of pohunek-owned worktrees pruned (`0` unless `prune_worktrees`).
    pub pruned_worktrees: usize,
    /// Ids of live sessions whose worktrees were **skipped** by the prune (a
    /// running session was using the worktree, so it was left in place). Empty
    /// unless `prune_worktrees` and a session was live in an owned worktree.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_worktrees: Vec<String>,
    /// Ids of sessions whose worktrees were skipped because another host owns
    /// the session and this copy may hold work that host does not have;
    /// `session.remove` with `lose_newer_work` removes one. Empty unless
    /// `prune_worktrees`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub newer_work_worktrees: Vec<String>,
}

/// Parameters for `worktree.remove`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "WorktreeRemoveParams.ts"))]
pub struct WorktreeRemoveParams {
    /// Absolute path of the worktree to remove, as reported by `project.show`.
    /// The daemon matches it against its worktree bindings (canonicalized), so
    /// only a pohunek-owned worktree resolves; an external worktree fails closed.
    pub path: PathBuf,
}

/// Result of `worktree.remove`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "WorktreeRemoveResult.ts"))]
pub struct WorktreeRemoveResult {
    /// Whether the worktree (and its binding) was removed. Always `true` on a
    /// successful response; the failure cases (`worktree_not_owned`,
    /// `worktree_in_use`) surface as typed errors instead.
    pub removed: bool,
}

/// Where `project.candidates` looks for repositories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "CandidateSource.ts"))]
#[serde(rename_all = "snake_case")]
pub enum CandidateSource {
    /// The working directories of the host's pohunek sessions.
    Pohunek,
    /// The agent CLI history the installed runtime packages declare. Naming it
    /// is the consent to read history metadata (working directory and
    /// modification time of each history file, nothing else).
    History,
}

impl CandidateSource {
    /// Returns the stable wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pohunek => "pohunek",
            Self::History => "history",
        }
    }
}

/// Parameters for `project.candidates`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProjectCandidatesParams.ts"))]
pub struct ProjectCandidatesParams {
    /// The sources to read. Empty selects [`CandidateSource::Pohunek`] alone,
    /// so no agent history is opened unless the caller names it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<CandidateSource>,
}

/// A work bound that cut a `project.candidates` scan short.
///
/// A bound that is reached is reported, never an error: the candidates found
/// before it are returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "CandidateLimit.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum CandidateLimit {
    /// More history files exist than one scan reads.
    Files,
    /// A history directory tree has more entries than one scan lists.
    Entries,
    /// A history record is longer than one scan reads; the record is skipped.
    LineLength,
    /// The scan ran out of time.
    Time,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(CandidateLimit);

/// How many sessions of one agent worked in a candidate repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "CandidateSessions.ts"))]
pub struct CandidateSessions {
    /// Sessions pohunek owns (or owned) in the repository.
    pub owned: u32,
    /// Session files in the agent's history that name the repository; the
    /// auxiliary logs of a session are not counted.
    pub history: u32,
}

/// One repository `project.candidates` proposes.
///
/// The set of fields is closed: nothing from a history file other than the
/// working directory it names and its modification time reaches this shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProjectCandidate.ts"))]
pub struct ProjectCandidate {
    /// The repository's main checkout; one candidate per git common dir.
    pub repo_root: PathBuf,
    /// The `origin` remote URL with any userinfo removed; absent when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub origin: Option<String>,
    /// The newest activity in the repository (RFC3339): a session update or a
    /// history file modification.
    pub last_used_at: String,
    /// Session counts per agent (runtime id).
    pub sessions: std::collections::BTreeMap<String, CandidateSessions>,
    /// Whether the repository is a registered project.
    pub registered: bool,
    /// Whether `repo_root` exists on the host now.
    pub exists: bool,
}

/// Result of `project.candidates`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProjectCandidatesResult.ts"))]
pub struct ProjectCandidatesResult {
    /// The proposed repositories, newest activity first.
    pub candidates: Vec<ProjectCandidate>,
    /// Paths that were not listed: outside the user's home, no longer
    /// existing, in a temporary directory, or not in a git repository. They
    /// are counted and never named.
    pub dropped: u32,
    /// The bounds that cut the scan short; empty when none was reached.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limits_reached: Vec<CandidateLimit>,
}
