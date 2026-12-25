//! The parameters of `session.new`.
//!
//! Split from the session payloads because the request is the widest struct of
//! the protocol and its documentation belongs beside the fields a client sets.

// Rust guideline compliant 2026-12-25

use std::{collections::BTreeMap, path::PathBuf};

use serde::{Deserialize, Serialize};

use crate::session::{BranchSource, FetchRefRequest, OnDiverged};
use crate::{PackageDigest, SessionSecretEnv};

/// Parameters for `session.new`.
///
/// The daemon fingerprints a keyed request (`client_request_id`) from these
/// fields, so a new field must leave the fingerprint unchanged when unset, or
/// the fingerprint version must change.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    /// (`1..=crate::MAX_SESSION_WAIT_MS`) for `working` activity after the submit and
    /// reports the outcome as
    /// [`SessionNewResult::prompt_delivered`](crate::SessionNewResult::prompt_delivered). Requires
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
    /// session with [`SessionNewResult::replayed`](crate::SessionNewResult::replayed)
    /// instead of creating another;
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
    /// Run the session in a sandbox: a virtual machine with no network card
    /// and no shared folder, on a private copy of the repository. A daemon
    /// that does not advertise
    /// `HostCapabilities::session_new_sandbox_supported` would drop the field
    /// silently and start the agent on the host, so a client checks the flag
    /// before sending it. `false` is omitted on the wire and asks for what the
    /// project's policy says.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<bool>"))]
    pub sandbox: bool,
    /// Name of the stored login the session runs with, if any.
    ///
    /// The name is one of the logins the owner stored with
    /// `sandbox.login.add`. The session runs in a sandbox, so `sandbox` must be
    /// asked for as well; a name without a sandbox fails with `bad_request`.
    /// The daemon reads the login when the session starts and reads it again
    /// when it resumes, so a login the owner replaced runs with its new
    /// credential, and a login the owner removed fails the resume with
    /// `sandbox_login_not_enabled`. A login whose grant changed refuses the
    /// resume with `sandbox_login_refused`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub sandbox_login: Option<String>,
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
    /// Recorded as [`SessionInfo::skip_repo_hooks`](crate::SessionInfo::skip_repo_hooks). A daemon that does not
    /// advertise `HostCapabilities::session_new_skip_repo_hooks_supported`
    /// would drop the field silently and run the repository's hooks, so a
    /// client checks the flag before sending it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<bool>"))]
    pub skip_repo_hooks: bool,
}

/// The key a caller that can ask the owner adds to the params of `session.new`,
/// beside [`SessionNewParams`].
///
/// With `ask_repo_hooks` a repository hook script without an answer fails the
/// create with `hook_answer_needed` before anything is made. It is honored for
/// the owner on the local control socket outside every session, and dropped
/// for every other caller, whose create starts without such scripts. It is not
/// part of the request fingerprint. A caller that never asks omits it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionNewHookQuestion.ts"))]
pub struct SessionNewHookQuestion {
    /// The caller shows unanswered scripts and takes the answer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<bool>"))]
    pub ask_repo_hooks: bool,
}

/// Most bytes a [`SessionNewParams::client_request_id`] may hold.
pub const MAX_CLIENT_REQUEST_ID_BYTES: usize = 128;

/// Reserved metadata key that isolates a session's descendants from attention.
///
/// Setting `pohunek.attention.children` to [`ATTENTION_CHILDREN_ISOLATE`] on a
/// session stops the attention of its descendants (reachable through
/// [`SessionInfo::spawned_by`](crate::SessionInfo::spawned_by) links) from
/// reaching the flagged session or the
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
