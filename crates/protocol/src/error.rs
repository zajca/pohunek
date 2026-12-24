//! Typed protocol errors.
//!
//! Error envelopes carry a `class` (broad category), a machine-readable `code`,
//! a human `msg`, and an optional `recover` hint. The classes mirror the error
//! taxonomy in `docs/architecture.md` "Error Handling": configuration, daemon,
//! transport, runtime, discovery. Keeping them typed lets `--json` consumers and
//! operator agents branch on the failure instead of string-matching messages.
//!
//! The delegated task layer (`docs/design/delegated-task-runs-rfc.md` section
//! 13.1) has its own constructor family. Those errors take no arguments: their
//! message and recovery hint are fixed text, so they can never echo a prompt,
//! answer, path, task id or secret back to the caller.

use serde::{Deserialize, Serialize};

use crate::{
    agent_options::AgentOptionUnavailable,
    project::HookReview,
    runtime_id::{PackageId, RuntimeId},
    session::SessionId,
    version::{ProtocolVersion, ProtocolVersionRange},
};

/// Error code of a keyed `session.new` whose create has not settled.
pub const SESSION_REQUEST_IN_PROGRESS_CODE: &str = "session_request_in_progress";
/// Error code of a keyed `session.new` whose key names a session created with
/// different parameters.
pub const SESSION_REQUEST_CONFLICT_CODE: &str = "session_request_conflict";
/// Error code a client raises when the daemon cannot honor `client_request_id`.
pub const SESSION_NEW_REQUEST_ID_UNSUPPORTED_CODE: &str = "session_new_request_id_unsupported";
/// Error code a client raises when the daemon cannot honor `fetch_ref`.
pub const SESSION_NEW_FETCH_REF_UNSUPPORTED_CODE: &str = "session_new_fetch_ref_unsupported";
/// Error code of a resume whose recorded agent option choice the profile no
/// longer declares.
pub const AGENT_OPTION_CHOICE_MISSING_CODE: &str = "agent_option_choice_missing";
/// Error code a client raises when the daemon cannot honor `agent_options`.
pub const SESSION_NEW_AGENT_OPTIONS_UNSUPPORTED_CODE: &str =
    "session_new_agent_options_unsupported";
/// Error code a client raises when the daemon cannot honor `skip_repo_hooks`.
pub const SESSION_NEW_SKIP_REPO_HOOKS_UNSUPPORTED_CODE: &str =
    "session_new_skip_repo_hooks_unsupported";
/// Error code of a sandboxed `session.new` that the daemon, or the client for
/// it, cannot honor.
pub const SESSION_NEW_SANDBOX_UNSUPPORTED_CODE: &str = "session_new_sandbox_unsupported";
/// Error code of a host that cannot run a sandbox.
pub const SANDBOX_UNAVAILABLE_CODE: &str = "sandbox_unavailable";
/// The session's sandbox holds work that was not taken out of it.
pub const SANDBOX_WORK_NOT_TAKEN_CODE: &str = "sandbox_work_not_taken";
/// Error code of a machine that started without a required protection and was
/// stopped.
pub const SANDBOX_NOT_APPLIED_CODE: &str = "sandbox_not_applied";
/// Error code of a launch on the host of a session whose project requires a
/// sandbox.
pub const SANDBOX_REQUIRED_CODE: &str = "sandbox_required";
/// Error code of a session that asks for something a sandbox cannot run.
pub const SANDBOX_AGENT_UNSUPPORTED_CODE: &str = "sandbox_agent_unsupported";
/// Error code of a `session.new` with `skip_repo_hooks` whose `hooks.required`
/// names an event that only the skipped in-repo layer could run.
pub const HOOK_REQUIRED_SKIPPED_CODE: &str = "hook_required_skipped";
/// Error code of a `session.new` or `session.resume` with `ask_repo_hooks` that
/// a script without an answer stops before anything is made; the details carry
/// the scripts in `hook_review`.
pub const HOOK_ANSWER_NEEDED_CODE: &str = "hook_answer_needed";
/// Error code of a create whose `hooks.required` names an event for which the
/// checkout has a script the owner has not allowed.
pub const HOOK_REQUIRED_NOT_ALLOWED_CODE: &str = "hook_required_not_allowed";
/// Error code of a launch with `skip_repo_hooks` whose agent environment
/// carries `GIT_CONFIG_PARAMETERS` or a `GIT_CONFIG_COUNT` that is not a
/// number, or in which git cannot list the configured hooks (or names one
/// that is not UTF-8), so the daemon cannot turn git's own hooks off for the
/// agent.
pub const GIT_HOOKS_ENV_CONFLICT_CODE: &str = "git_hooks_env_conflict";
/// Error code a client raises when the daemon cannot isolate the attention of
/// descendants of a session flagged with the reserved attention metadata key.
pub const SESSION_ATTENTION_ISOLATION_UNSUPPORTED_CODE: &str =
    "session_attention_isolation_unsupported";
/// Error code a client raises when the daemon cannot honor tree list filters.
pub const SESSION_LIST_TREE_FILTERS_UNSUPPORTED_CODE: &str =
    "session_list_tree_filters_unsupported";
/// Error code a client raises when the daemon cannot honor a retention sweep selector.
pub const SESSION_RETENTION_SELECTOR_UNSUPPORTED_CODE: &str =
    "session_retention_selector_unsupported";
/// Error code a client raises when the daemon does not serve `session.loss_groups`.
pub const SESSION_LOSS_GROUPS_UNSUPPORTED_CODE: &str = "session_loss_groups_unsupported";
/// Error code a client raises when the daemon cannot honor `session.remove_tree`.
pub const SESSION_REMOVE_TREE_UNSUPPORTED_CODE: &str = "session_remove_tree_unsupported";
/// Error code a client raises when the daemon does not serve `session.search`.
pub const SESSION_SEARCH_UNSUPPORTED_CODE: &str = "session_search_unsupported";
/// Error code a client raises when the daemon does not serve `subscribe`
/// heartbeats.
pub const SUBSCRIBE_HEARTBEAT_UNSUPPORTED_CODE: &str = "subscribe_heartbeat_unsupported";
/// Error code of a `subscribe` whose `heartbeat_ms` lies outside the daemon's
/// configured bounds.
pub const HEARTBEAT_OUT_OF_RANGE_CODE: &str = "heartbeat_out_of_range";
/// Error code a client raises when the daemon cannot honor
/// `context_package_digest`.
pub const SESSION_NEW_CONTEXT_PIN_UNSUPPORTED_CODE: &str = "session_new_context_pin_unsupported";

/// Broad error category for a control-protocol error.
///
/// Serialized in lowercase snake form on the wire (e.g. `"daemon"`). Mirrors the
/// distinctions in `docs/architecture.md` "Error Handling".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ErrorClass.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum ErrorClass {
    /// Missing or invalid required configuration.
    Configuration,
    /// Daemon-level failures: unavailable, version mismatch, framing.
    Daemon,
    /// Transport failures: overlay unreachable, connection lost.
    Transport,
    /// Runtime failures: agent binary missing, PTY allocation, process exit,
    /// worktree conflict.
    Runtime,
    /// Discovery failures: overlay CLI missing, local state unavailable.
    Discovery,
    /// A class a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(ErrorClass);

impl std::fmt::Display for ErrorClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            ErrorClass::Configuration => "configuration",
            ErrorClass::Daemon => "daemon",
            ErrorClass::Transport => "transport",
            ErrorClass::Runtime => "runtime",
            ErrorClass::Discovery => "discovery",
            ErrorClass::Unknown => "unknown",
        };
        f.write_str(s)
    }
}

/// A typed control-protocol error.
///
/// This is both the body carried inside an error [`Response`](crate::Response)
/// and a Rust `Error` (via `thiserror`) so daemon code can return it directly
/// and the API layer can serialize it into the `err` field of a response.
///
/// Machine codes are stable strings; see the constructors for the canonical
/// ones used in Phase 1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProtocolError.ts"))]
#[error("{class}/{code}: {msg}")]
pub struct ProtocolError {
    /// Broad category, for coarse branching.
    pub class: ErrorClass,
    /// Stable machine-readable code, for precise branching.
    pub code: String,
    /// Human-readable message. Never contains secrets or terminal content.
    pub msg: String,
    /// Optional suggested recovery action (e.g. "install claude").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub recover: Option<String>,
    /// Structured facts a caller reads instead of parsing `msg`.
    ///
    /// `command_failed` carries the process exit, and only a client that called
    /// `command.run` can receive that error. `session_request_in_progress` and
    /// `session_request_conflict` carry the session id, and only a client that
    /// sent a `client_request_id` can receive them. `fetch_ref_commit_mismatch`
    /// carries `expected_commit`, `fetched_commit` and `source_ref`, and only a
    /// client that sent `fetch_ref` can receive it. `package_runtime_conflict`
    /// carries `holder`, the id of the package that serves the runtime id (absent
    /// when a built-in runtime serves it), and only a client that installs,
    /// links, enables, selects or binds a package can receive it. New members
    /// stay decodable for every peer in the protocol window: `details` has
    /// ignored unknown members since v0.38.1 and the oldest accepted peer
    /// speaks protocol 5 (first shipped in v0.41.0). It is boxed so the error
    /// type stays small in every `Result` that carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub details: Option<Box<ErrorDetails>>,
}

/// Typed facts attached to a [`ProtocolError`].
///
/// Deliberately not `deny_unknown_fields`, here and in its members: a later
/// kind of detail is a new optional field, and a client of this build keeps
/// decoding the error that carries it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ErrorDetails.ts"))]
pub struct ErrorDetails {
    /// How the process of a failed package command ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub process_exit: Option<ProcessExit>,
    /// The session a request key already names, on `session_request_in_progress`
    /// and `session_request_conflict`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub session_id: Option<SessionId>,
    /// The expected commit for `fetch_ref_commit_mismatch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub expected_commit: Option<String>,
    /// The fetched commit for `fetch_ref_commit_mismatch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub fetched_commit: Option<String>,
    /// The source ref for `fetch_ref_commit_mismatch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub source_ref: Option<String>,
    /// The package that serves the runtime id on `package_runtime_conflict`.
    /// Absent when a built-in runtime serves the id; a package id only, never
    /// archive or catalog content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub holder: Option<PackageId>,
    /// The host that owns the session, on `session_moved` and
    /// `session_remove_newer_work`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub owner_host: Option<crate::HostRef>,
    /// The repository hook scripts without an answer, on `hook_answer_needed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub hook_review: Option<HookReview>,
}

/// How a process ended abnormally: exactly one of the fields is set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProcessExit.ts"))]
pub struct ProcessExit {
    /// The non-zero exit status the process returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub exit_code: Option<i32>,
    /// The signal that ended the process, when the daemon did not send it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub signal: Option<i32>,
}

/// Why a waited input stopped between its body and its Enter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputNotSubmittedReason {
    /// The agent's activity became `blocked`.
    AgentBlocked,
    /// The overall input deadline elapsed.
    DeadlineElapsed,
    /// The daemon began shutting down.
    DaemonShuttingDown,
}

impl ProtocolError {
    /// Construct an error with all fields explicit.
    #[must_use]
    pub fn new(
        class: ErrorClass,
        code: impl Into<String>,
        msg: impl Into<String>,
        recover: Option<String>,
    ) -> Self {
        Self {
            class,
            code: code.into(),
            msg: msg.into(),
            recover,
            details: None,
        }
    }

    /// This error with `details` attached.
    #[must_use]
    pub fn with_details(mut self, details: ErrorDetails) -> Self {
        self.details = Some(Box::new(details));
        self
    }

    /// The canonical `daemon/version_mismatch` error.
    ///
    /// Carries both versions in the message so the operator sees exactly what to
    /// upgrade. Code is stable: `version_mismatch`.
    #[must_use]
    pub fn version_mismatch(client: ProtocolVersionRange, daemon: ProtocolVersionRange) -> Self {
        Self::new(
            ErrorClass::Daemon,
            "version_mismatch",
            format!(
                "client protocol range {}..={} does not overlap daemon protocol range {}..={}",
                client.minimum(), client.maximum(), daemon.minimum(), daemon.maximum()
            ),
            Some("upgrade the older side so the client and daemon support an overlapping protocol version".to_owned()),
        )
    }

    /// The canonical `daemon/version_adapter_failed` error.
    ///
    /// The daemon could not express a payload in the protocol version the
    /// connection negotiated. The message names only the version, never the
    /// payload. Code is stable: `version_adapter_failed`.
    #[must_use]
    pub fn version_adapter_failed(version: ProtocolVersion) -> Self {
        Self::new(
            ErrorClass::Daemon,
            "version_adapter_failed",
            format!("the daemon cannot express this payload in protocol version {version}"),
            Some(
                "upgrade the client to a build that speaks the daemon's current protocol version"
                    .to_owned(),
            ),
        )
    }

    /// The canonical `daemon/daemon_protocol_too_old` error.
    ///
    /// A client refuses a method before sending it because the connection's
    /// protocol version is below the one the method needs. `host` is the route
    /// of a remote daemon, `None` for the local daemon. Code is stable:
    /// `daemon_protocol_too_old`.
    #[must_use]
    pub fn daemon_protocol_too_old(
        host: Option<&str>,
        method: &str,
        daemon: ProtocolVersion,
        required: ProtocolVersion,
    ) -> Self {
        let target = daemon_target(host);
        Self::new(
            ErrorClass::Daemon,
            "daemon_protocol_too_old",
            format!("{target} runs protocol {daemon}, but `{method}` needs protocol {required}"),
            Some(format!(
                "upgrade pohunek on {target} to a release that speaks protocol {required}"
            )),
        )
    }

    /// The canonical `daemon/version_translation_failed` error.
    ///
    /// A client could not express a request in, or read a response of, the
    /// protocol version the connection negotiated. The message names only the
    /// target and the version, never the payload. Code is stable:
    /// `version_translation_failed`.
    #[must_use]
    pub fn version_translation_failed(host: Option<&str>, daemon: ProtocolVersion) -> Self {
        let target = daemon_target(host);
        Self::new(
            ErrorClass::Daemon,
            "version_translation_failed",
            format!("a payload cannot be translated for {target}, which runs protocol {daemon}"),
            Some(format!(
                "upgrade pohunek on {target} so both sides speak the same protocol version"
            )),
        )
    }

    /// The canonical `daemon/agent_kind_unsupported` error.
    #[must_use]
    pub fn agent_kind_unsupported(agent: &str) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "agent_kind_unsupported",
            format!("agent kind `{agent}` is presentation-only and cannot be mutated or persisted"),
            Some(
                "upgrade the daemon to a version that explicitly supports this agent kind"
                    .to_owned(),
            ),
        )
    }

    /// The canonical `runtime/runtime_not_installed` error.
    ///
    /// The identity is a validated [`RuntimeId`], so echoing it is safe.
    #[must_use]
    pub fn runtime_not_installed(runtime: &RuntimeId) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "runtime_not_installed",
            format!("runtime `{runtime}` is not installed or not enabled on this host"),
            Some("install and enable the runtime, or choose an installed runtime".to_owned()),
        )
    }

    /// The canonical `runtime/runtime_incompatible` error.
    ///
    /// The runtime is installed, but the package root it launches from is
    /// missing, was modified, or no longer matches the identity recorded for
    /// the session. The state is read-only: nothing else stands in for it. The
    /// message carries no path and no reason text; the daemon log records the
    /// typed cause. The identity is a validated [`RuntimeId`], so echoing it is
    /// safe.
    #[must_use]
    pub fn runtime_incompatible(runtime: &RuntimeId) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "runtime_incompatible",
            format!("runtime `{runtime}` is installed but its package cannot be used"),
            Some("reinstall the runtime package and retry".to_owned()),
        )
    }

    /// The canonical `runtime/runtime_served_by_package` error.
    ///
    /// The session was launched from the built-in runtime of `runtime`, and an
    /// official runtime package serves that runtime, but the session cannot be
    /// adopted by it. Either the session record names no package (an unpinned
    /// record of an earlier release), or the package does not honor the
    /// session's recovery binding (its native reference kind, a hook-reported
    /// reference). Nothing is launched by this
    /// refusal and the stored session keeps its binding; a relaunch under a
    /// package that adopts the session re-pins it to that package only when
    /// the relaunch succeeds. The recovery hint names the one migration: a
    /// new session of the runtime, which the package serves. The identity is
    /// a validated [`RuntimeId`], so echoing it is safe.
    #[must_use]
    pub fn runtime_served_by_package(runtime: &RuntimeId) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "runtime_served_by_package",
            format!(
                "runtime `{runtime}` is served by an official package, but the package does not honor the recovery binding of the session, which was launched from the built-in runtime"
            ),
            Some(format!(
                "start a new session with `pohunek session new --agent {runtime}`, which the official package serves; this session cannot be adopted by the package"
            )),
        )
    }

    /// The canonical `runtime/runtime_builtin_removed` error.
    ///
    /// The session was launched from the built-in runtime of the official
    /// alias `runtime`, which this daemon does not compile in, and no package
    /// serves the alias. Nothing is launched and the stored session keeps its
    /// binding. Installing the official package adopts the session: the
    /// package then serves its input and, when it honors the session's
    /// recovery binding, its resume. Otherwise the package answers
    /// with [`Self::runtime_served_by_package`]. The recovery hint names the
    /// install and the new-session fallback. The identity is a validated
    /// [`RuntimeId`], so echoing it is safe.
    #[must_use]
    pub fn runtime_builtin_removed(runtime: &RuntimeId) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "runtime_builtin_removed",
            format!(
                "runtime `{runtime}` is not built into this daemon, and the session was launched from that built-in runtime"
            ),
            Some(format!(
                "{}; once the package serves `{runtime}`, the session is adopted by it and resumes through it, and a live session accepts input again; if the package cannot honor the session's recovery binding, continue the work in a new session with `pohunek session new --agent {runtime}`",
                official_package_install_step(runtime)
            )),
        )
    }

    /// The canonical `runtime/runtime_package_changed` error.
    ///
    /// The package version a launch resolved is no longer the one selected for
    /// its runtime, because a package change committed while the launch was
    /// starting. Nothing was launched; a new request resolves the version that
    /// is selected now. The identity is a validated [`RuntimeId`], so echoing it
    /// is safe.
    #[must_use]
    pub fn runtime_package_changed(runtime: &RuntimeId) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "runtime_package_changed",
            format!(
                "runtime `{runtime}` changed its selected package while the session was starting"
            ),
            Some("retry the request".to_owned()),
        )
    }

    /// Creates one payload-free M1 observation error.
    #[must_use]
    pub fn observation(code: &'static str, msg: &'static str) -> Self {
        Self::new(ErrorClass::Runtime, code, msg, None)
    }

    /// The canonical rejection for a `session.search` pattern that does not
    /// compile.
    ///
    /// The message names the regex compile failure; it echoes the caller's own
    /// pattern error, never any session output.
    #[must_use]
    pub fn session_search_pattern_invalid(detail: impl Into<String>) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "session_search_pattern_invalid",
            detail,
            Some("use a smaller regular expression that compiles".to_owned()),
        )
    }

    /// The canonical internal error for a daemon-side invariant that failed.
    ///
    /// The message names the invariant; it never carries session output or
    /// secrets.
    #[must_use]
    pub fn daemon_internal_error(msg: impl Into<String>) -> Self {
        Self::new(ErrorClass::Daemon, "daemon_internal_error", msg, None)
    }

    /// The canonical rejection for input outside an agent's safe-text contract.
    #[must_use]
    pub fn session_input_rejected() -> Self {
        Self::observation(
            "session_input_rejected",
            "the input does not satisfy the selected agent's safe-text contract",
        )
    }

    /// The canonical rejection for input while an agent awaits owner action.
    #[must_use]
    pub fn session_input_blocked() -> Self {
        Self::new(
            ErrorClass::Runtime,
            "session_input_blocked",
            "programmatic input is disabled while the agent awaits owner action",
            Some(
                "answer the dialog in an interactive terminal with session.attach (pohunek attach), \
                 then retry"
                    .to_owned(),
            ),
        )
    }

    /// The canonical rejection for confirmed delivery into a blocked agent.
    #[must_use]
    pub fn session_agent_blocked() -> Self {
        Self::observation(
            "session_agent_blocked",
            "the agent awaits owner action; delivery cannot be confirmed",
        )
    }

    /// The canonical rejection for a bounded input wait whose deadline elapsed.
    #[must_use]
    pub fn session_input_timeout() -> Self {
        Self::new(
            ErrorClass::Runtime,
            "session_input_timeout",
            "the overall input deadline elapsed before delivery and requested activity were confirmed",
            Some(
                "delivery outcome may be unknown; inspect the current session before deciding whether to resend, and do not retry blindly"
                    .to_owned(),
            ),
        )
    }

    /// The canonical error for a waited input whose body may sit in the agent's
    /// input box while Enter was not written.
    #[must_use]
    pub fn session_input_not_submitted(reason: InputNotSubmittedReason) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "session_input_not_submitted",
            match reason {
                InputNotSubmittedReason::AgentBlocked => {
                    "the agent turned blocked before Enter; the typed text may remain in the input and Enter was not written"
                }
                InputNotSubmittedReason::DeadlineElapsed => {
                    "the input deadline elapsed before Enter; the typed text may remain in the input and Enter was not written"
                }
                InputNotSubmittedReason::DaemonShuttingDown => {
                    "the daemon began shutting down before Enter; the typed text may remain in the input and Enter was not written"
                }
            },
            Some(
                "typed text cannot be retracted: inspect the session, and answer or clear the prompt before sending new input"
                    .to_owned(),
            ),
        )
    }

    /// The timeout of a waited input whose Enter was written and acknowledged
    /// while no requested activity followed it.
    #[must_use]
    pub fn session_input_timeout_after_enter(session_id: &str) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "session_input_timeout",
            format!(
                "Enter was written to session {session_id}, but no requested activity followed it before the input deadline"
            ),
            Some(
                "Enter was written but the agent may not have taken the text; read the screen (`pohunek session screen`) before resending or pressing Enter, and do not retry blindly"
                    .to_owned(),
            ),
        )
    }

    /// The timeout of a waited input that may be satisfied by a prompt
    /// acceptance: Enter was written and acknowledged while neither the
    /// requested activity nor the agent's prompt-submit report followed it.
    #[must_use]
    pub fn session_input_timeout_unacknowledged(session_id: &str) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "session_input_timeout",
            format!(
                "Enter was written to session {session_id}, but neither the requested activity nor a prompt acceptance followed it before the input deadline"
            ),
            Some(
                "Enter was written but the agent may not have taken the text; read the screen (`pohunek session screen`) before resending or pressing Enter, and do not retry blindly"
                    .to_owned(),
            ),
        )
    }

    /// The rejection a daemon that cannot pace delayed-submit input returns for
    /// a waited input on such framing, before any byte is written. Daemons
    /// that pace it do not return this code; clients still recognize it.
    #[must_use]
    pub fn session_input_wait_unsupported() -> Self {
        Self::new(
            ErrorClass::Runtime,
            "session_input_wait_unsupported",
            "bounded input confirmation is unavailable for agents that require delayed submit framing",
            Some(
                "use fire-and-forget input only when safe, or select a zero-delay agent profile"
                    .to_owned(),
            ),
        )
    }

    /// The canonical rejection for an agent executable that exists but fails
    /// its runtime's version probe: a failing probe, or a probe
    /// parser this daemon does not provide. A program that does not resolve is
    /// `agent_binary_missing`; a release outside the supported range, output
    /// that does not parse and a probe that ran to its deadline have their own
    /// detailed forms of this code
    /// ([`Self::agent_runtime_version_out_of_range`],
    /// [`Self::agent_runtime_version_unparseable`],
    /// [`Self::agent_runtime_probe_timed_out`]).
    #[must_use]
    pub fn agent_runtime_unsupported() -> Self {
        Self::observation(
            "agent_runtime_unsupported",
            "the selected agent executable did not pass this daemon's version check; if the configured program is a wrapper, it must answer the runtime package's version-probe arguments without the profile's fixed arguments",
        )
    }

    /// `agent_runtime_unsupported` for an executable whose probe reported a
    /// release outside its runtime's supported `[min, below)`, or below `min`
    /// when the range has no upper bound (`below` is `None`).
    ///
    /// The arguments are the normalized releases the probe parsed and the
    /// runtime declares; raw probe output never reaches the error.
    #[must_use]
    pub fn agent_runtime_version_out_of_range(
        version: &impl std::fmt::Display,
        min: &impl std::fmt::Display,
        below: Option<&impl std::fmt::Display>,
    ) -> Self {
        let msg = match below {
            Some(below) => format!(
                "the selected agent executable reports version {version}, outside its runtime's supported range [{min}, {below})"
            ),
            None => format!(
                "the selected agent executable reports version {version}, below its runtime's supported minimum {min}"
            ),
        };
        Self::new(
            ErrorClass::Runtime,
            "agent_runtime_unsupported",
            msg,
            Some(
                "install a release in the supported range, or update the runtime package"
                    .to_owned(),
            ),
        )
    }

    /// `agent_runtime_unsupported` for an executable whose probe reported a
    /// pre-release of a release its runtime supports, where only the
    /// pre-release sorts below the supported `min`: the release it leads to is
    /// supported, so the message says the suffix alone decides the refusal.
    ///
    /// The arguments are the normalized pre-release, the release it leads to
    /// and the declared minimum; raw probe output never reaches the error.
    #[must_use]
    pub fn agent_runtime_version_prerelease_below_min(
        version: &impl std::fmt::Display,
        release: &impl std::fmt::Display,
        min: &impl std::fmt::Display,
    ) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "agent_runtime_unsupported",
            format!(
                "the selected agent executable reports version {version}, a pre-release of {release} that sorts below its runtime's supported minimum {min}"
            ),
            Some(
                "the release the pre-release leads to is supported; install that release, or a pre-release of a release above the supported minimum, or update the runtime package"
                    .to_owned(),
            ),
        )
    }

    /// `agent_runtime_unsupported` for an executable whose probe reported an
    /// exact release its runtime package denies as known broken
    /// (`runtime.version_probe.deny`).
    ///
    /// The argument is the normalized denied release; raw probe output never
    /// reaches the error.
    #[must_use]
    pub fn agent_runtime_version_denied(version: &impl std::fmt::Display) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "agent_runtime_unsupported",
            format!(
                "the selected agent executable reports version {version}, which its runtime package denies as a known-broken release"
            ),
            Some(
                "install another supported release, or update the runtime package".to_owned(),
            ),
        )
    }

    /// `agent_runtime_unsupported` for an executable whose probe succeeded
    /// but printed no release in the format its runtime declares.
    #[must_use]
    pub fn agent_runtime_version_unparseable() -> Self {
        Self::new(
            ErrorClass::Runtime,
            "agent_runtime_unsupported",
            "the selected agent executable's version output does not match its runtime's declared format",
            Some(
                "the configured program must print its release in the format its runtime package declares; if the configured program is a wrapper, it must answer the runtime package's version-probe arguments without the profile's fixed arguments"
                    .to_owned(),
            ),
        )
    }

    /// `agent_runtime_unsupported` for an executable whose version probe ran
    /// to its full deadline of `deadline_secs` seconds without exiting.
    ///
    /// The probe runs in a cleared environment, so a program that reaches a
    /// network service at start can outlast the deadline where the user's own
    /// shell would not. Probe output never reaches the error.
    #[must_use]
    pub fn agent_runtime_probe_timed_out(deadline_secs: u64) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "agent_runtime_unsupported",
            format!(
                "the selected agent executable's version check did not finish within {deadline_secs} seconds"
            ),
            Some(
                "the runtime's version command must finish offline within the check's deadline in a cleared environment; if the program is a wrapper or reaches a network service at start, point the profile's program at a launcher whose version command answers without it"
                    .to_owned(),
            ),
        )
    }

    /// `agent_runtime_unsupported` for a version-manager shim whose manager
    /// names no installed release of the agent, so the version probe never
    /// ran.
    ///
    /// The version check never installs or updates a tool: only a run in the
    /// user's own login shell lets the version manager install the release
    /// the shim selects.
    #[must_use]
    pub fn agent_runtime_dispatch_unresolved() -> Self {
        Self::new(
            ErrorClass::Runtime,
            "agent_runtime_unsupported",
            "the version manager that provides the selected agent executable has no installed release of it",
            Some(
                "run the agent once in a login shell so its version manager installs it; the version check never installs or updates a tool"
                    .to_owned(),
            ),
        )
    }

    /// The canonical `runtime/session_terminal_unavailable` error.
    #[must_use]
    pub fn session_terminal_unavailable() -> Self {
        Self::observation(
            "session_terminal_unavailable",
            "the session terminal is unavailable",
        )
    }

    /// The canonical error for detection metadata that cannot fit the response budget.
    #[must_use]
    pub fn session_detection_response_too_large() -> Self {
        Self::observation(
            "session_detection_response_too_large",
            "detection metadata exceeds the public response budget",
        )
    }

    /// Stable code of [`Self::notification_list_too_large`].
    pub const NOTIFICATION_LIST_TOO_LARGE: &'static str = "notification_list_too_large";

    /// The canonical error for a `notification.list` result whose records do
    /// not fit one control line.
    #[must_use]
    pub fn notification_list_too_large() -> Self {
        Self::new(
            ErrorClass::Runtime,
            Self::NOTIFICATION_LIST_TOO_LARGE,
            "the matching notification records exceed the public response budget",
            Some("request fewer records with `limit` and follow `next_cursor`".to_owned()),
        )
    }

    /// Stable code of [`Self::session_list_too_large`].
    pub const SESSION_LIST_TOO_LARGE: &'static str = "session_list_too_large";

    /// The canonical error for a `session.list` result whose sessions do not
    /// fit one control line.
    #[must_use]
    pub fn session_list_too_large() -> Self {
        Self::new(
            ErrorClass::Runtime,
            Self::SESSION_LIST_TOO_LARGE,
            "the matching sessions exceed the public response budget",
            Some(
                "request fewer sessions with `limit` and continue with `cursor` set to the id of the last session"
                    .to_owned(),
            ),
        )
    }

    /// Stable code of [`Self::project_list_too_large`].
    pub const PROJECT_LIST_TOO_LARGE: &'static str = "project_list_too_large";

    /// The canonical error for a `project.list` result whose projects do not
    /// fit one control line.
    #[must_use]
    pub fn project_list_too_large() -> Self {
        Self::new(
            ErrorClass::Runtime,
            Self::PROJECT_LIST_TOO_LARGE,
            "the matching projects exceed the public response budget",
            Some(
                "request fewer projects with `limit` and continue with `cursor` set to the id of the last project"
                    .to_owned(),
            ),
        )
    }

    /// Stable code of [`Self::project_actions_too_large`].
    pub const PROJECT_ACTIONS_TOO_LARGE: &'static str = "project_actions_too_large";

    /// The canonical error for a `project.actions` result whose resolved
    /// actions exceed the public response budget.
    #[must_use]
    pub fn project_actions_too_large() -> Self {
        Self::new(
            ErrorClass::Runtime,
            Self::PROJECT_ACTIONS_TOO_LARGE,
            "the resolved project actions exceed the public response budget",
            Some(
                "remove actions from the project's .pohunek/actions.toml or the host actions.toml so at most 3200 resolve (action and template names are capped at 128 bytes and refused with invalid_name above that)"
                    .to_owned(),
            ),
        )
    }

    /// Stable code of [`Self::host_discover_too_large`].
    pub const HOST_DISCOVER_TOO_LARGE: &'static str = "host_discover_too_large";

    /// The canonical error for a `host.discover` result whose peer records do
    /// not fit one control line.
    #[must_use]
    pub fn host_discover_too_large() -> Self {
        Self::new(
            ErrorClass::Runtime,
            Self::HOST_DISCOVER_TOO_LARGE,
            "the discovered hosts exceed the public response budget",
            Some(
                "the configured overlay reported more peers than one reply may carry (the reply carries at most 1500 records; per-record fields are capped at build time and oversized fields are reported via the record's reason instead of echoed); shrink the overlay or configure fewer peers"
                    .to_owned(),
            ),
        )
    }

    /// The canonical `runtime/session_has_no_managed_terminal` error.
    #[must_use]
    pub fn session_has_no_managed_terminal() -> Self {
        Self::observation(
            "session_has_no_managed_terminal",
            "the session has no pohunek-managed terminal",
        )
    }

    /// The canonical `runtime/session_runtime_changed` error.
    #[must_use]
    pub fn session_runtime_changed() -> Self {
        Self::observation(
            "session_runtime_changed",
            "the session runtime changed; restart observation with the current runtime identity",
        )
    }

    /// The canonical `runtime/session_output_limit_exceeded` error.
    #[must_use]
    pub fn session_output_limit_exceeded() -> Self {
        Self::observation(
            "session_output_limit_exceeded",
            "the requested output limit exceeds the configured maximum",
        )
    }

    /// The canonical `runtime/session_wait_limit_exceeded` error.
    #[must_use]
    pub fn session_wait_limit_exceeded() -> Self {
        Self::observation(
            "session_wait_limit_exceeded",
            "the requested wait exceeds the configured maximum",
        )
    }

    /// The canonical `runtime/session_waiter_limit_reached` error.
    #[must_use]
    pub fn session_waiter_limit_reached() -> Self {
        Self::observation(
            "session_waiter_limit_reached",
            "the session waiter limit is currently reached",
        )
    }

    /// The canonical `runtime/worker_feature_unavailable` error.
    #[must_use]
    pub fn worker_feature_unavailable() -> Self {
        Self::observation(
            "worker_feature_unavailable",
            "the live worker does not support this control-plane feature",
        )
    }

    /// The canonical origin-session mutation denial.
    #[must_use]
    pub fn plugin_self_target_denied() -> Self {
        Self::observation(
            "plugin_self_target_denied",
            "a process running inside a session cannot mutate that origin session",
        )
    }

    /// The canonical `runtime/session_right_denied` error.
    ///
    /// The caller runs inside a session's process tree and the request is one
    /// its rights do not cover. `reason` is a stable machine-readable code
    /// (`not_descendant`, `parent_blocked`, `owner_only`, `profile_limited`,
    /// `spawn_profile_not_allowed`, `origin_mismatch`, `owner_terminal_only`,
    /// `unknown_caller` or `unattributed_caller`); the message carries nothing else of the request.
    #[must_use]
    pub fn session_right_denied(reason: &'static str) -> Self {
        let recover = if reason == "unattributed_caller" {
            "`pohunek doctor` names the session with no verified root (check session_rights); \
             retry once its worker reconnects, or restart the daemon job (`pohunek service status` \
             names it; `systemctl --user restart <job>` or `launchctl kickstart -k gui/$(id -u)/<label>`), which \
             reattaches every live worker"
        } else if reason == "owner_terminal_only" {
            "ask the owner to run the request in a terminal outside pohunek sessions"
        } else if reason == "profile_limited" {
            "ask the owner to run the request: this session's profile limits its rights"
        } else {
            "ask the owner to run the request, or act on a session this session spawned"
        };
        Self::new(
            ErrorClass::Runtime,
            "session_right_denied",
            format!("the caller's session rights do not cover this request (reason={reason})"),
            Some(recover.to_owned()),
        )
    }

    /// The canonical `runtime/session_adopt_refused` error.
    ///
    /// `reason` is `self_parent`, `cycle` or `tree_removal_in_progress`.
    #[must_use]
    pub fn session_adopt_refused(reason: &'static str) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "session_adopt_refused",
            format!("the session cannot be given that parent (reason={reason})"),
            None,
        )
    }

    /// The canonical `runtime/session_moving` error: a move of the session is
    /// running or its outcome is unknown, so this host may neither start it nor
    /// give it input.
    #[must_use]
    pub fn session_moving() -> Self {
        Self::new(
            ErrorClass::Runtime,
            "session_moving",
            "the session is being moved to another host",
            Some("wait for the move to finish, or take the session back".to_owned()),
        )
    }

    /// The canonical `runtime/session_moved` error: another host owns the
    /// session, or two hosts claim it and a person has to decide. `peer` is the
    /// other host of the latest move, carried in the details.
    #[must_use]
    pub fn session_moved(peer: Option<&crate::HostRef>) -> Self {
        let mut error = Self::new(
            ErrorClass::Runtime,
            "session_moved",
            "the session is not owned by this host",
            Some(peer.map_or_else(
                || "run the command on the host that owns the session".to_owned(),
                |peer| format!("run the command with --host {}", peer.label),
            )),
        );
        error.details = peer.map(|peer| {
            Box::new(ErrorDetails {
                owner_host: Some(peer.clone()),
                ..ErrorDetails::default()
            })
        });
        error
    }

    /// The canonical `runtime/session_remove_newer_work` error: the copy of
    /// `name` here holds work nothing else has. `peer` is the host that owns
    /// the session, carried in the details, `age` how long ago the state it
    /// started from was taken. The command that deletes names the session by
    /// `id`. Code is stable: `session_remove_newer_work`.
    #[must_use]
    pub fn session_remove_newer_work(
        name: &str,
        id: &crate::SessionId,
        peer: &crate::HostRef,
        age: Option<&str>,
    ) -> Self {
        // Only a take-over knows from how old a state the other host started.
        let started = age.map_or_else(String::new, |age| {
            format!(": {} was started from its state of {age}", peer.label)
        });
        let mut error = Self::new(
            ErrorClass::Runtime,
            "session_remove_newer_work",
            format!(
                "{name} holds work that {peer} does not have, and only this copy has it{started}",
                peer = peer.label
            ),
            Some(format!(
                "to remove it all the same, acknowledge the loss: `pohunek session rm {} --yes`",
                id.0
            )),
        );
        error.details = Some(Box::new(ErrorDetails {
            owner_host: Some(peer.clone()),
            ..ErrorDetails::default()
        }));
        error
    }

    /// The canonical `runtime/session_take_back_refused` error.
    ///
    /// `reason` is `not_moved`, `move_running` or `unconfirmed`.
    #[must_use]
    pub fn session_take_back_refused(reason: &'static str) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "session_take_back_refused",
            format!("the session cannot be taken back (reason={reason})"),
            None,
        )
    }

    /// The canonical `runtime/session_take_over_refused` error.
    /// Code is stable: `session_take_over_refused`.
    #[must_use]
    pub fn session_take_over_refused(reason: &'static str) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "session_take_over_refused",
            format!("the session cannot be taken over (reason={reason})"),
            None,
        )
    }

    /// The canonical `runtime/session_take_over_conflict` error: the session is
    /// stored here, and `claimant` claims it too. `running` says whether its
    /// agent runs here.
    /// Code is stable: `session_take_over_conflict`.
    #[must_use]
    pub fn session_take_over_conflict(session_id: &str, claimant: &str, running: bool) -> Self {
        let agent = if running {
            "its agent runs here"
        } else {
            "its agent was not started"
        };
        Self::new(
            ErrorClass::Runtime,
            "session_take_over_conflict",
            format!("the session is stored here and {agent}: host {claimant} claims it too"),
            Some(format!(
                "run `pohunek session take-back {session_id}` on the host that is to keep it"
            )),
        )
    }

    /// The canonical `daemon/move_peer_not_allowed` error: the caller or the
    /// named host is not admitted for session moves. `reason` names which
    /// check failed and never repeats a value the caller sent.
    /// Code is stable: `move_peer_not_allowed`.
    #[must_use]
    pub fn move_peer_not_allowed(reason: &str) -> Self {
        Self::new(
            ErrorClass::Daemon,
            "move_peer_not_allowed",
            format!("the host is not admitted for session moves (reason={reason})"),
            None,
        )
    }

    /// `runtime/session_moved` of a session that moved away so long ago that
    /// where to is no longer kept.
    #[must_use]
    pub fn session_departed() -> Self {
        Self::new(
            ErrorClass::Runtime,
            "session_moved",
            "the session moved away and is no longer known here",
            Some("look for it with `pohunek session list --all-hosts`".to_owned()),
        )
    }

    /// The canonical `daemon/method_not_found` error for an unknown method.
    #[must_use]
    pub fn method_not_found(method: &str) -> Self {
        Self::new(
            ErrorClass::Daemon,
            "method_not_found",
            format!("unknown control method: {method}"),
            None,
        )
    }

    /// The canonical `daemon/bad_request` error for a malformed request body.
    #[must_use]
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self::new(ErrorClass::Daemon, "bad_request", msg, None)
    }

    /// The canonical `runtime/agent_binary_missing` error.
    ///
    /// Names the missing binary so the operator (or an operator agent) sees
    /// exactly what to install, and carries a `recover` hint pointing at the fix.
    /// Raised both when resolving an agent binary on `PATH` before launch and when
    /// a PTY spawn fails because the program is absent (ENOENT). Code is stable:
    /// `agent_binary_missing`.
    #[must_use]
    pub fn agent_binary_missing(binary: &str) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "agent_binary_missing",
            format!("agent binary not found on PATH: {binary}"),
            Some(format!(
                "install the {binary} CLI and ensure it is on PATH; run `pohunek doctor` to verify"
            )),
        )
    }

    /// The canonical `runtime/agent_option_unknown` error: a selection names
    /// an option the agent profile does not declare. Names the option id only.
    #[must_use]
    pub fn agent_option_unknown(option: &str) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "agent_option_unknown",
            format!("the agent profile declares no option '{option}'"),
            Some("select only options the profile lists in host.inspect".to_owned()),
        )
    }

    /// The canonical `runtime/agent_option_choice_unknown` error: a selection
    /// names a choice its option does not declare. Names the ids only.
    #[must_use]
    pub fn agent_option_choice_unknown(option: &str, choice: &str) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "agent_option_choice_unknown",
            format!("option '{option}' of the agent profile has no choice '{choice}'"),
            Some("select only choices the profile lists in host.inspect".to_owned()),
        )
    }

    /// The canonical `runtime/agent_options_not_declared` error: a selection
    /// is sent for a bare runtime or a profile without options.
    #[must_use]
    pub fn agent_options_not_declared(agent: &str) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "agent_options_not_declared",
            format!("agent '{agent}' declares no options"),
            Some("start the session without agent options".to_owned()),
        )
    }

    /// The canonical `runtime/agent_options_locked` error: a selection is
    /// sent for a locked preset, whose choices a launch cannot change. Names
    /// the preset only.
    #[must_use]
    pub fn agent_options_locked(agent: &str) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "agent_options_locked",
            format!("agent preset '{agent}' is locked; its options cannot be selected"),
            Some(
                "start the session without agent options, or start the preset's parent profile"
                    .to_owned(),
            ),
        )
    }

    /// The canonical `runtime/agent_option_choice_unavailable` error: a
    /// selected choice declares a `min_runtime` the runtime does not meet, or
    /// the runtime reports no version to compare. Names the ids only.
    #[must_use]
    pub fn agent_option_choice_unavailable(
        option: &str,
        choice: &str,
        reason: AgentOptionUnavailable,
    ) -> Self {
        let why = match reason {
            AgentOptionUnavailable::RuntimeTooOld => {
                "the runtime is older than the choice's min_runtime"
            }
            AgentOptionUnavailable::RuntimeVersionUnknown => {
                "the runtime reports no version to compare with the choice's min_runtime"
            }
            AgentOptionUnavailable::Unknown => "the runtime does not meet the choice's floor",
        };
        Self::new(
            ErrorClass::Runtime,
            "agent_option_choice_unavailable",
            format!("choice '{choice}' of option '{option}' is unavailable: {why}"),
            Some("select another choice, or upgrade the runtime".to_owned()),
        )
    }

    /// The canonical `runtime/agent_option_choice_missing` error: a session
    /// recorded a choice the current agent profile no longer declares.
    ///
    /// No other choice stands in for it, even when a changed profile is
    /// accepted. Names the ids only.
    #[must_use]
    pub fn agent_option_choice_missing(option: &str, choice: &str) -> Self {
        Self::new(
            ErrorClass::Runtime,
            AGENT_OPTION_CHOICE_MISSING_CODE,
            format!("the agent profile no longer offers choice '{choice}' of option '{option}'"),
            Some("restore the choice in the profile, or start a new session".to_owned()),
        )
    }

    /// The canonical `discovery/netbird_cli_missing` error.
    ///
    /// Raised when the local `netbird` CLI cannot be found on `PATH`, so remote
    /// host discovery and remote sessions over `NetBird` are unavailable. Carries a
    /// `recover` hint pointing at installing `NetBird` and verifying with the
    /// doctor. Code is stable: `netbird_cli_missing`.
    #[must_use]
    pub fn netbird_cli_missing() -> Self {
        Self::new(
            ErrorClass::Discovery,
            "netbird_cli_missing",
            "the `netbird` CLI was not found on PATH".to_owned(),
            Some(
                "install the NetBird CLI and ensure it is on PATH; run `pohunek doctor` to verify"
                    .to_owned(),
            ),
        )
    }

    /// The canonical `discovery/netbird_state_unavailable` error.
    ///
    /// Raised when the `netbird` CLI is present but its local state could not be
    /// read (the `NetBird` daemon is down, or this host is not logged in). Carries a
    /// short `detail` in the message and a `recover` hint. Code is stable:
    /// `netbird_state_unavailable`.
    #[must_use]
    pub fn netbird_state_unavailable(detail: impl Into<String>) -> Self {
        Self::new(
            ErrorClass::Discovery,
            "netbird_state_unavailable",
            format!("NetBird local state is unavailable: {}", detail.into()),
            Some(
                "ensure the NetBird daemon is running and this host is logged in; run `pohunek doctor` to verify"
                    .to_owned(),
            ),
        )
    }

    /// The canonical `discovery/host_unknown` error.
    ///
    /// Raised when the requested host name did not match any `NetBird` peer (by
    /// fqdn, short hostname, or `NetBird` IP). Names the host so the operator sees
    /// exactly what failed to resolve. Code is stable: `host_unknown`.
    #[must_use]
    pub fn host_unknown(host: &str) -> Self {
        Self::new(
            ErrorClass::Discovery,
            "host_unknown",
            format!("host '{host}' was not found among NetBird peers"),
            Some(
                "run `pohunek host list` to see reachable peers and check the host name".to_owned(),
            ),
        )
    }

    /// The canonical `transport/host_unreachable` error.
    ///
    /// Raised when an overlay TCP connection to the host's daemon control port
    /// could not be opened (the peer is offline or the port is closed). Names the
    /// host and carries a `recover` hint. Code is stable: `host_unreachable`.
    #[must_use]
    pub fn host_unreachable(host: &str) -> Self {
        Self::new(
            ErrorClass::Transport,
            "host_unreachable",
            format!("could not open an overlay connection to host '{host}'"),
            Some("check that the host is online and its pohunek daemon is running".to_owned()),
        )
    }

    /// The canonical `daemon/remote_daemon_unavailable` error.
    ///
    /// Raised when an overlay TCP connection to the host opened, but no compatible
    /// pohunek daemon answered on the control port. Names the host so the
    /// operator can investigate that specific peer. Code is stable:
    /// `remote_daemon_unavailable`.
    #[must_use]
    pub fn remote_daemon_unavailable(host: &str) -> Self {
        Self::new(
            ErrorClass::Daemon,
            "remote_daemon_unavailable",
            format!("connected to host '{host}' but no compatible pohunek daemon answered"),
            Some("ensure a matching pohunek daemon is running on the host".to_owned()),
        )
    }

    /// The canonical `runtime/no_capable_agent` error for assistant launch.
    ///
    /// Raised when no available runtime can satisfy the assistant's requirement
    /// for a capable coding agent. Codex, Claude and Hermes are served only by
    /// their official packages, so the hint names their install from a
    /// release archive. Code is stable: `no_capable_agent`.
    #[must_use]
    pub fn no_capable_agent() -> Self {
        Self::new(
            ErrorClass::Runtime,
            "no_capable_agent",
            "no capable assistant agent runtime is available",
            Some(format!(
                "install the official `codex`, `claude` or `hermes` package with `pohunek plugin install {RELEASE_PACKAGES_DIR}/<runtime>.tar.zst --catalog {RELEASE_CATALOG}` from an extracted release archive whose catalog lists this platform, or pass --agent with a capable host profile"
            )),
        )
    }

    /// The canonical `runtime/bundle_unavailable` error for missing assistant
    /// knowledge.
    ///
    /// Raised before session launch when the materialized bundle path is absent
    /// or otherwise unavailable. Code is stable: `bundle_unavailable`.
    #[must_use]
    pub fn bundle_unavailable(path: &str) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "bundle_unavailable",
            format!("assistant knowledge bundle is unavailable at {path}"),
            Some("rebuild or reinstall pohunek so the assistant knowledge bundle can be materialized".to_owned()),
        )
    }

    /// The canonical `runtime/assistant_package_missing` error.
    ///
    /// Raised by `assistant.materialize` when the assistant context package is
    /// not installed, not selected or disabled on the daemon host. Code is
    /// stable: `assistant_package_missing`.
    #[must_use]
    pub fn assistant_package_missing(package_id: &str, detail: &str, remedy: &str) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "assistant_package_missing",
            format!("the assistant context package `{package_id}` cannot be used: {detail}"),
            Some(remedy.to_owned()),
        )
    }

    /// Concrete text for the missing assistant package when the official index
    /// does not list it for the daemon's core version, following QA-a.
    ///
    /// Returns a copy-paste command that installs the assistant package and
    /// explains that the host must run the command again after the index lists
    /// the package. The daemon version is rendered; no placeholders remain.
    #[must_use]
    pub fn assistant_missing_hint(daemon_version: &str) -> String {
        format!("the assistant package is not available for core v{daemon_version} yet; run `pohunek assistant setup` again later")
    }

    /// The canonical `runtime/assistant_daemon_outdated` error for a daemon that
    /// answers `assistant.materialize` without the prompt contract.
    ///
    /// Code is stable: `assistant_daemon_outdated`.
    #[must_use]
    pub fn assistant_daemon_outdated() -> Self {
        Self::new(
            ErrorClass::Runtime,
            "assistant_daemon_outdated",
            "the daemon answered assistant.materialize without the prompt contract",
            Some("upgrade the pohunek daemon on that host so it serves the assistant from its context package".to_owned()),
        )
    }

    /// The canonical `runtime/materialization_failed` error for assistant
    /// bundle extraction or snapshot persistence failures.
    ///
    /// Code is stable: `materialization_failed`.
    #[must_use]
    pub fn materialization_failed(path: &str, detail: &str) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "materialization_failed",
            format!("failed to materialize assistant knowledge at {path}: {detail}"),
            Some(
                "check filesystem permissions and available space, then retry the assistant launch"
                    .to_owned(),
            ),
        )
    }

    /// The canonical `runtime/agent_cannot_read_bundle` error.
    ///
    /// Raised when preflight proves the selected agent cannot read the bundle or
    /// snapshot path. Code is stable: `agent_cannot_read_bundle`.
    #[must_use]
    pub fn agent_cannot_read_bundle(path: &str, constraint: &str) -> Self {
        Self::new(
            ErrorClass::Runtime,
            "agent_cannot_read_bundle",
            format!("selected agent cannot read assistant knowledge at {path}: {constraint}"),
            Some("materialize the bundle inside the agent-readable root, relax the profile filesystem constraint, or choose another profile".to_owned()),
        )
    }

    /// The canonical `daemon/assistant_method_unsupported` error.
    ///
    /// CLI code uses this when an older daemon reports `method_not_found` for an
    /// assistant-specific method. Code is stable:
    /// `assistant_method_unsupported`.
    #[must_use]
    pub fn assistant_method_unsupported(method: &str) -> Self {
        Self::new(
            ErrorClass::Daemon,
            "assistant_method_unsupported",
            format!("daemon does not support assistant method: {method}"),
            Some(
                "upgrade the daemon to a pohunek version with universal assistant support"
                    .to_owned(),
            ),
        )
    }
}

/// Delegated task layer errors (task RFC section 13.1).
///
/// Every constructor is argument-free and builds its message and hint from
/// fixed text. State conflicts, limits and policy refusals use
/// [`ErrorClass::Runtime`], matching the existing worktree, waiter-limit and
/// notification-policy analogues; the only exception is
/// [`ProtocolError::task_check_unconfined`], see its documentation.
impl ProtocolError {
    /// Builds one payload-free task-layer error from fixed text.
    fn fixed(
        class: ErrorClass,
        code: &'static str,
        msg: &'static str,
        recover: Option<&'static str>,
    ) -> Self {
        Self::new(class, code, msg, recover.map(str::to_owned))
    }

    /// The canonical `runtime/task_turn_open` error.
    ///
    /// Raised by `task.continue` and `task.answer` while the task's latest turn
    /// is still open, queued or already resumed (task RFC invariant 2, section
    /// 8.2). Code is stable: `task_turn_open`.
    #[must_use]
    pub fn task_turn_open() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_turn_open",
            "the task's latest turn is still open or already resumed",
            Some("wait for the turn to settle with task.wait, then retry"),
        )
    }

    /// The canonical `runtime/task_attention_open` error.
    ///
    /// Raised by `task.continue` when the latest turn settled `attention` and
    /// was not answered (task RFC invariant 2). Code is stable:
    /// `task_attention_open`.
    #[must_use]
    pub fn task_attention_open() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_attention_open",
            "the task's latest turn awaits an answer to its attention",
            Some("answer the pending attention with task.answer, or stop the task"),
        )
    }

    /// The canonical `runtime/task_agent_busy` error.
    ///
    /// Raised by `task.continue` while the agent is still visibly working on an
    /// earlier prompt (task RFC invariant 2, section 8.4). Code is stable:
    /// `task_agent_busy`.
    #[must_use]
    pub fn task_agent_busy() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_agent_busy",
            "the agent is still working on an earlier prompt",
            Some("wait with task.wait or extend the turn with task.extend, then retry; or stop the task"),
        )
    }

    /// The canonical `runtime/task_worktree_busy` error.
    ///
    /// Raised by `task.start` (including `worktree_of`), `task.continue`,
    /// `task.answer` and `task.extend` when another task occupies the worktree,
    /// when a live non-task session is bound to it, or when a handoff cannot
    /// prove the previous occupant's process scope empty (task RFC invariant
    /// 11, section 8.7). Code is stable: `task_worktree_busy`.
    #[must_use]
    pub fn task_worktree_busy() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_worktree_busy",
            "the worktree is occupied by another task or live session",
            Some("inspect the worktree users with task.inspect and retry after the occupant settles or is stopped"),
        )
    }

    /// The canonical `runtime/worktree_busy` error.
    ///
    /// Raised by `session.input`, attach with terminal control,
    /// `session.resume` and in-place
    /// `session.new` while a task occupies the session's worktree; only
    /// observation is admitted (task RFC invariant 11 write fence). Code is
    /// stable: `worktree_busy`.
    #[must_use]
    pub fn worktree_busy() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "worktree_busy",
            "a task occupies this worktree; only observation is admitted",
            Some("observe the session read-only, or retry after the occupying task settles or is stopped"),
        )
    }

    /// The canonical `runtime/task_worktree_unavailable` error.
    ///
    /// Raised by `task.start` and `task.continue` when the shared worktree no
    /// longer exists (task RFC section 8.7). Code is stable:
    /// `task_worktree_unavailable`.
    #[must_use]
    pub fn task_worktree_unavailable() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_worktree_unavailable",
            "the shared worktree no longer exists",
            Some("start a new task with its own worktree"),
        )
    }

    /// The canonical `runtime/task_worktree_mode_conflict` error.
    ///
    /// Raised by `task.start` when `worktree_of` is combined with `in_place` or
    /// `branch`. Semantic parameter validation uses the runtime class, as
    /// `session_input_invalid_wait` does. Code is stable:
    /// `task_worktree_mode_conflict`.
    #[must_use]
    pub fn task_worktree_mode_conflict() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_worktree_mode_conflict",
            "worktree_of cannot be combined with in_place or branch",
            Some("send worktree_of alone, or in_place or branch without worktree_of"),
        )
    }

    /// The canonical `runtime/task_session_ended` error.
    ///
    /// Raised by `session.resume` and explicit session recovery
    /// when the session belongs to an `ended` task (task RFC section 6.1).
    /// Code is stable: `task_session_ended`.
    #[must_use]
    pub fn task_session_ended() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_session_ended",
            "the session belongs to an ended task and cannot be revived outside the task layer",
            Some("continue the work with task.start and worktree_of naming the ended task"),
        )
    }

    /// The canonical `runtime/task_session_unavailable` error.
    ///
    /// Raised by `task.continue` and `task.answer` when the task is `ended` or
    /// its agent runtime is not live. Code is stable:
    /// `task_session_unavailable`.
    #[must_use]
    pub fn task_session_unavailable() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_session_unavailable",
            "the task has ended or its agent runtime is not live",
            Some("inspect the task with task.inspect; continue ended work with task.start and worktree_of"),
        )
    }

    /// The canonical `runtime/task_turn_queued` error.
    ///
    /// Raised by `task.extend` on a turn queued behind a re-open window, which
    /// has no deadline until it is delivered (task RFC section 8.2). Code is
    /// stable: `task_turn_queued`.
    #[must_use]
    pub fn task_turn_queued() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_turn_queued",
            "the turn is queued and has no deadline until it is delivered",
            Some("wait for delivery with task.wait before extending the turn"),
        )
    }

    /// The canonical `runtime/task_worktree_via_investigate` error.
    ///
    /// Raised by an executor-mode `task.start` whose `worktree_of` names an
    /// investigate-mode task, so read access never becomes write access (task
    /// RFC section 8.7). Code is stable: `task_worktree_via_investigate`.
    #[must_use]
    pub fn task_worktree_via_investigate() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_worktree_via_investigate",
            "an executor task cannot join a worktree through an investigate-mode task",
            Some("name a task that is not in investigate mode in worktree_of, or start in investigate mode"),
        )
    }

    /// The canonical `runtime/task_turn_ceiling_reached` error.
    ///
    /// Raised by `task.extend` once the turn's total open time reached
    /// `tasks.turn_open_ceiling_ms` (task RFC section 6.3). Code is stable:
    /// `task_turn_ceiling_reached`.
    #[must_use]
    pub fn task_turn_ceiling_reached() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_turn_ceiling_reached",
            "the turn reached its total open-time ceiling",
            Some("answer or stop the turn, or continue with a new turn once the agent is ready"),
        )
    }

    /// The canonical `runtime/task_answer_unsupported` error.
    ///
    /// Raised by `task.answer` on a degraded attention whose detection manifest
    /// declares no input sequence for the requested approve or deny answer
    /// (task RFC section 8.5). Code is stable: `task_answer_unsupported`.
    #[must_use]
    pub fn task_answer_unsupported() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_answer_unsupported",
            "this attention cannot be answered through the task layer",
            Some("resolve the attention by terminal takeover, or stop the task"),
        )
    }

    /// The canonical `runtime/task_answer_unverifiable` error.
    ///
    /// Raised by `task.answer` for a keystroke answer sent without
    /// `allow_unverified_delivery`, because the daemon cannot prove the provider
    /// still waits on the named request (task RFC section 8.5). Code is stable:
    /// `task_answer_unverifiable`.
    #[must_use]
    pub fn task_answer_unverifiable() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_answer_unverifiable",
            "a keystroke answer cannot be verified against the provider's pending request",
            Some("set allow_unverified_delivery to accept an unverified answer, or resolve the attention in the terminal"),
        )
    }

    /// The canonical `runtime/task_payload_mismatch` error.
    ///
    /// Raised by a retried `task.start`, `task.continue` or `task.answer` whose
    /// resubmitted payload does not match the stored keyed fingerprint or
    /// ticket fingerprint; nothing is dispatched (task RFC section 8.8). Code
    /// is stable: `task_payload_mismatch`.
    #[must_use]
    pub fn task_payload_mismatch() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_payload_mismatch",
            "the resubmitted payload does not match the stored request fingerprint; nothing was dispatched",
            Some("resend the exact original payload with the same request key, or inspect the task first"),
        )
    }

    /// The canonical `runtime/task_stop_precondition_failed` error.
    ///
    /// Raised by `task.stop` when `if_latest_turn` or `require_idle` does not
    /// hold; the stop changes nothing (task RFC section 13.1). Code is stable:
    /// `task_stop_precondition_failed`.
    #[must_use]
    pub fn task_stop_precondition_failed() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_stop_precondition_failed",
            "the stop preconditions do not hold; nothing was changed",
            Some("inspect the task and retry the stop with current preconditions"),
        )
    }

    /// The canonical `runtime/worktree_users_changed` error.
    ///
    /// Raised by `session.remove` when `expected_worktree_users` differs from
    /// the current set of active user tasks (task RFC section 8.7). Code is
    /// stable: `worktree_users_changed`.
    #[must_use]
    pub fn worktree_users_changed() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "worktree_users_changed",
            "the expected worktree users differ from the current set",
            Some(
                "re-read the worktree users with task.inspect and retry with the exact current set",
            ),
        )
    }

    /// The canonical `runtime/task_attention_stale` error.
    ///
    /// Raised by `task.answer` when the named attention is not the current
    /// pending one at that settlement revision, or the provider already
    /// resolved it; nothing is written (task RFC section 8.5). Code is stable:
    /// `task_attention_stale`.
    #[must_use]
    pub fn task_attention_stale() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_attention_stale",
            "the named attention is not the current pending one; nothing was written",
            Some("inspect the task for the current attention and revision before answering again"),
        )
    }

    /// The canonical `runtime/task_result_unknown` error.
    ///
    /// Raised by `task.review` and `task.result` when no result with the given
    /// `result_id` exists (task RFC section 13.1). Code is stable:
    /// `task_result_unknown`.
    #[must_use]
    pub fn task_result_unknown() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_result_unknown",
            "no result with the requested result_id exists",
            Some("read the current result_id with task.result or task.inspect"),
        )
    }

    /// The canonical `runtime/task_snapshot_retired` error.
    ///
    /// Raised by `session.diff` with a `turn` selector when that turn's
    /// snapshots were retired with the session content (task RFC section 10).
    /// No recovery exists: retired snapshots are not reproducible. Code is
    /// stable: `task_snapshot_retired`.
    #[must_use]
    pub fn task_snapshot_retired() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_snapshot_retired",
            "the turn's snapshots were retired with the session content",
            None,
        )
    }

    /// The canonical `runtime/task_cursor_expired` error.
    ///
    /// Raised by `task.list` and `task.inspect` when the paging cursor is older
    /// than `tasks.cursor_ttl_ms` or from another daemon epoch (task RFC
    /// section 13.1). Code is stable: `task_cursor_expired`.
    #[must_use]
    pub fn task_cursor_expired() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_cursor_expired",
            "the paging cursor expired or belongs to another daemon epoch",
            Some("restart the walk from the first page without a cursor"),
        )
    }

    /// The canonical `runtime/worktree_in_use` error.
    ///
    /// Raised by `session.remove` when other active tasks use the session's
    /// worktree, including users outside the caller's host share (task RFC
    /// section 8.7), and by `worktree.remove` when a live session uses the
    /// worktree. The code is shared by both methods, so the text and the hint
    /// name no task-only remedy. Code is stable: `worktree_in_use`.
    #[must_use]
    pub fn worktree_in_use() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "worktree_in_use",
            "live sessions or active tasks use this worktree",
            Some("stop the sessions or tasks that use the worktree, then retry the removal"),
        )
    }

    /// The canonical `runtime/task_result_pending` error.
    ///
    /// Raised by `task.result` and `task.continue` while the turn settled but
    /// its checks have not finished, and by task-layer input while checks run
    /// (task RFC section 12). Code is stable: `task_result_pending`.
    #[must_use]
    pub fn task_result_pending() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_result_pending",
            "the turn settled but its checks have not finished",
            Some("wait for publication with task.wait, then retry"),
        )
    }

    /// The canonical `configuration/task_check_unconfined` error.
    ///
    /// Raised by `task.start` and `task.continue` when the platform offers no
    /// kernel-enforced containment for checks and the project's host
    /// configuration does not set `checks.allow_unconfined` (task RFC section
    /// 12). The caller's request is valid; only an owner configuration opt-in
    /// admits it, so the class is `configuration`. Code is stable:
    /// `task_check_unconfined`.
    #[must_use]
    pub fn task_check_unconfined() -> Self {
        Self::fixed(
            ErrorClass::Configuration,
            "task_check_unconfined",
            "checks cannot be contained on this platform and unconfined checks are not allowed",
            Some("run without checks, or have the host owner set checks.allow_unconfined for the project"),
        )
    }

    /// The canonical `runtime/task_check_not_permitted` error.
    ///
    /// Raised by `task.start` and `task.continue` when a requested check is not
    /// enabled for the project or not permitted for the caller's origin, before
    /// the turn is delivered (task RFC section 12). A policy refusal of the
    /// caller's request. Code is stable:
    /// `task_check_not_permitted`.
    #[must_use]
    pub fn task_check_not_permitted() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_check_not_permitted",
            "a requested check is not enabled or not permitted for this caller",
            Some("request only checks enabled for the project and permitted for this caller"),
        )
    }

    /// The canonical `runtime/task_store_full` error.
    ///
    /// Raised by `task.start`, `task.continue` and `task.review` when a task
    /// store cap (`tasks.store_max_bytes`, `tasks.max_turns_per_task`,
    /// `tasks.max_tasks_retained`, `tasks.max_active_tasks`) would be exceeded
    /// (task RFC section 14). Code is stable: `task_store_full`.
    #[must_use]
    pub fn task_store_full() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_store_full",
            "a task store cap would be exceeded",
            Some("end finished tasks or wait for retention to free space; the host owner may raise the task store caps"),
        )
    }

    /// The canonical `runtime/task_review_limit_reached` error.
    ///
    /// Raised by `task.review` when `tasks.max_reviews_per_result` distinct
    /// reviewers already hold a verdict on the result (task RFC section 13.1).
    /// A reviewer that already holds a verdict replaces it instead. Code is
    /// stable: `task_review_limit_reached`.
    #[must_use]
    pub fn task_review_limit_reached() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_review_limit_reached",
            "the result already holds verdicts from the maximum number of reviewers",
            None,
        )
    }

    /// The canonical `runtime/task_waiter_limit_reached` error.
    ///
    /// Raised by `task.wait` when the task waiter pool (`tasks.max_waiters`,
    /// `tasks.max_waiters_per_task`) is full; session waits are unaffected
    /// (task RFC section 8.3). Code is stable: `task_waiter_limit_reached`.
    #[must_use]
    pub fn task_waiter_limit_reached() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_waiter_limit_reached",
            "the task waiter limit is currently reached",
            Some("retry the wait after another task wait completes"),
        )
    }

    /// The canonical `runtime/task_fingerprint_key_missing` error.
    ///
    /// Raised by a retried `task.start`, `task.continue` or `task.answer` when
    /// the key version a stored fingerprint names is unavailable, so the
    /// comparison is not attempted and nothing is dispatched (task RFC
    /// invariant 7). Code is stable: `task_fingerprint_key_missing`.
    #[must_use]
    pub fn task_fingerprint_key_missing() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_fingerprint_key_missing",
            "the fingerprint key version of the stored request is unavailable; nothing was compared or dispatched",
            Some("inspect the task; the host owner must restore the task fingerprint key before resubmitting"),
        )
    }

    /// The canonical `runtime/task_request_conflict` error.
    ///
    /// Raised by every idempotent task method when a reused request key
    /// carries different parameters; nothing is executed (task RFC invariant
    /// 3). Code is stable: `task_request_conflict`.
    #[must_use]
    pub fn task_request_conflict() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_request_conflict",
            "the request key was already used with different parameters; nothing was executed",
            Some("use a new client_request_id for a different request, or resend the original parameters"),
        )
    }

    /// The canonical `runtime/session_request_in_progress` error.
    ///
    /// Raised by `session.new` when its `client_request_id` names a create
    /// that has not settled: the create is running, or a restart or a
    /// compensation that could not finish left its record unsettled. The
    /// session id is in the message and in [`ErrorDetails::session_id`].
    /// Code is stable: `session_request_in_progress`.
    #[must_use]
    pub fn session_request_in_progress(session_id: &SessionId) -> Self {
        Self::new(
            ErrorClass::Runtime,
            SESSION_REQUEST_IN_PROGRESS_CODE,
            format!(
                "the create for this client_request_id has not settled; it is session {}",
                session_id.0
            ),
            Some("retry the same request".to_owned()),
        )
        .with_details(ErrorDetails {
            session_id: Some(session_id.clone()),
            ..ErrorDetails::default()
        })
    }

    /// The canonical `runtime/session_request_conflict` error.
    ///
    /// Raised by `session.new` when its `client_request_id` already names a
    /// session created with different parameters; nothing is created. The
    /// session id is in the message and in [`ErrorDetails::session_id`].
    /// Code is stable: `session_request_conflict`.
    #[must_use]
    pub fn session_request_conflict(session_id: &SessionId) -> Self {
        Self::new(
            ErrorClass::Runtime,
            SESSION_REQUEST_CONFLICT_CODE,
            format!(
                "the client_request_id was already used with different parameters by session {}; nothing was created",
                session_id.0
            ),
            Some(
                "use a new client_request_id for a different request, or resend the original parameters"
                    .to_owned(),
            ),
        )
        .with_details(ErrorDetails {
            session_id: Some(session_id.clone()),
            ..ErrorDetails::default()
        })
    }

    /// The canonical `runtime/package_runtime_conflict` error.
    ///
    /// Raised when an install, link, enable, select or bind would serve a
    /// runtime id another package already serves, or a built-in runtime
    /// serves. The holder package id travels in [`ErrorDetails::holder`]
    /// and is absent when a built-in runtime serves the id, in which case
    /// there is no `details` key at all. Code is stable:
    /// `package_runtime_conflict`.
    #[must_use]
    pub fn package_runtime_conflict(holder: Option<&PackageId>) -> Self {
        let error = Self::from(crate::PackageErrorKind::RuntimeConflict);
        match holder {
            Some(holder) => error.with_details(ErrorDetails {
                holder: Some(holder.clone()),
                ..ErrorDetails::default()
            }),
            None => error,
        }
    }

    /// The `daemon/session_new_request_id_unsupported` error a client raises
    /// before it sends `session.new` to a daemon that cannot honor
    /// `client_request_id`.
    #[must_use]
    pub fn session_new_request_id_unsupported(host: Option<&str>) -> Self {
        let target = host.map_or_else(
            || "the local daemon".to_owned(),
            |route| format!("host '{route}'"),
        );
        Self::new(
            ErrorClass::Daemon,
            SESSION_NEW_REQUEST_ID_UNSUPPORTED_CODE,
            format!(
                "{target} predates client_request_id and would drop it silently; nothing was sent"
            ),
            Some("upgrade the daemon, then retry".to_owned()),
        )
    }

    /// The `daemon/session_new_fetch_ref_unsupported` error a client raises
    /// before it sends `session.new` to a daemon that cannot honor
    /// `fetch_ref`.
    #[must_use]
    pub fn session_new_fetch_ref_unsupported(host: Option<&str>) -> Self {
        let target = host.map_or_else(
            || "the local daemon".to_owned(),
            |route| format!("host '{route}'"),
        );
        Self::new(
            ErrorClass::Daemon,
            SESSION_NEW_FETCH_REF_UNSUPPORTED_CODE,
            format!("{target} predates fetch_ref and would drop it silently; nothing was sent"),
            Some("upgrade the daemon, then retry".to_owned()),
        )
    }

    /// The `daemon/session_new_agent_options_unsupported` error a client
    /// raises before it sends `session.new` to a daemon that cannot honor
    /// `agent_options`.
    #[must_use]
    pub fn session_new_agent_options_unsupported(host: Option<&str>) -> Self {
        let target = host.map_or_else(
            || "the local daemon".to_owned(),
            |route| format!("host '{route}'"),
        );
        Self::new(
            ErrorClass::Daemon,
            SESSION_NEW_AGENT_OPTIONS_UNSUPPORTED_CODE,
            format!(
                "{target} predates agent_options and would launch every option with its default; nothing was sent"
            ),
            Some("upgrade the daemon, then retry".to_owned()),
        )
    }

    /// The `daemon/session_new_skip_repo_hooks_unsupported` error a client
    /// raises before it sends `session.new` to a daemon that cannot honor
    /// `skip_repo_hooks`.
    #[must_use]
    pub fn session_new_skip_repo_hooks_unsupported(host: Option<&str>) -> Self {
        let target = host.map_or_else(
            || "the local daemon".to_owned(),
            |route| format!("host '{route}'"),
        );
        Self::new(
            ErrorClass::Daemon,
            SESSION_NEW_SKIP_REPO_HOOKS_UNSUPPORTED_CODE,
            format!(
                "{target} predates skip_repo_hooks and would run the repository's hooks; nothing was sent"
            ),
            Some("upgrade the daemon, then retry".to_owned()),
        )
    }

    /// The `daemon/session_new_sandbox_unsupported` error a client raises
    /// before it sends `session.new` to a daemon that would drop `sandbox` and
    /// start the agent on the host.
    #[must_use]
    pub fn session_new_sandbox_unsupported(host: Option<&str>) -> Self {
        let target = host.map_or_else(
            || "the local daemon".to_owned(),
            |route| format!("host '{route}'"),
        );
        Self::new(
            ErrorClass::Daemon,
            SESSION_NEW_SANDBOX_UNSUPPORTED_CODE,
            format!("{target} cannot run sandboxed sessions; nothing was sent"),
            Some("upgrade the daemon, then retry".to_owned()),
        )
    }

    /// The `daemon/session_attention_isolation_unsupported` error a client
    /// raises before it sends a `session.new` or `session.set_metadata` that
    /// would set the reserved attention metadata key to a daemon that would
    /// store the key and ignore it.
    #[must_use]
    pub fn session_attention_isolation_unsupported(host: Option<&str>) -> Self {
        let target = host.map_or_else(
            || "the local daemon".to_owned(),
            |route| format!("host '{route}'"),
        );
        Self::new(
            ErrorClass::Daemon,
            SESSION_ATTENTION_ISOLATION_UNSUPPORTED_CODE,
            format!(
                "{target} predates attention isolation and would store the flag without honoring it; nothing was sent"
            ),
            Some("upgrade the daemon, then retry".to_owned()),
        )
    }

    /// The `daemon/session_list_tree_filters_unsupported` error a client raises
    /// before it sends `session.list` with a tree filter to a daemon that
    /// cannot honor it.
    #[must_use]
    pub fn session_list_tree_filters_unsupported(host: Option<&str>) -> Self {
        let target = host.map_or_else(
            || "the local daemon".to_owned(),
            |route| format!("host '{route}'"),
        );
        Self::new(
            ErrorClass::Daemon,
            SESSION_LIST_TREE_FILTERS_UNSUPPORTED_CODE,
            format!(
                "{target} predates tree list filters and would ignore them silently; nothing was sent"
            ),
            Some("upgrade the daemon, then retry".to_owned()),
        )
    }

    /// The `daemon/session_retention_selector_unsupported` error a client raises
    /// before it sends `session.retention.sweep` with a selector to a daemon
    /// that cannot honor it.
    #[must_use]
    pub fn session_retention_selector_unsupported(host: Option<&str>) -> Self {
        let target = host.map_or_else(
            || "the local daemon".to_owned(),
            |route| format!("host '{route}'"),
        );
        Self::new(
            ErrorClass::Daemon,
            SESSION_RETENTION_SELECTOR_UNSUPPORTED_CODE,
            format!(
                "{target} predates sweep selectors and would sweep everything eligible; nothing was sent"
            ),
            Some("upgrade the daemon, then retry".to_owned()),
        )
    }

    /// The `daemon/session_loss_groups_unsupported` error a client raises
    /// before it sends `session.loss_groups` to a daemon that does not serve
    /// the method.
    #[must_use]
    pub fn session_loss_groups_unsupported(host: Option<&str>) -> Self {
        let target = host.map_or_else(
            || "the local daemon".to_owned(),
            |route| format!("host '{route}'"),
        );
        Self::new(
            ErrorClass::Daemon,
            SESSION_LOSS_GROUPS_UNSUPPORTED_CODE,
            format!("{target} predates session.loss_groups; nothing was sent"),
            Some("upgrade the daemon, then retry".to_owned()),
        )
    }

    /// The `daemon/session_remove_tree_unsupported` error a client raises
    /// before it sends `session.remove_tree` to a daemon that cannot honor
    /// it.
    #[must_use]
    pub fn session_remove_tree_unsupported(host: Option<&str>) -> Self {
        let target = host.map_or_else(
            || "the local daemon".to_owned(),
            |route| format!("host '{route}'"),
        );
        Self::new(
            ErrorClass::Daemon,
            SESSION_REMOVE_TREE_UNSUPPORTED_CODE,
            format!("{target} predates session.remove_tree; nothing was sent"),
            Some("upgrade the daemon, then retry".to_owned()),
        )
    }

    /// The `daemon/session_search_unsupported` error a client raises before it
    /// sends `session.search` to a daemon that does not serve the method.
    #[must_use]
    pub fn session_search_unsupported(host: Option<&str>) -> Self {
        let target = host.map_or_else(
            || "the local daemon".to_owned(),
            |route| format!("host '{route}'"),
        );
        Self::new(
            ErrorClass::Daemon,
            SESSION_SEARCH_UNSUPPORTED_CODE,
            format!("{target} predates session.search; nothing was sent"),
            Some("upgrade the daemon, then retry".to_owned()),
        )
    }

    /// The `daemon/subscribe_heartbeat_unsupported` error a client raises
    /// before it sends `heartbeat_ms` to a daemon that does not serve
    /// heartbeats.
    #[must_use]
    pub fn subscribe_heartbeat_unsupported(host: Option<&str>) -> Self {
        let target = host.map_or_else(
            || "the local daemon".to_owned(),
            |route| format!("host '{route}'"),
        );
        Self::new(
            ErrorClass::Daemon,
            SUBSCRIBE_HEARTBEAT_UNSUPPORTED_CODE,
            format!("{target} does not serve subscribe heartbeats; nothing was subscribed"),
            Some("upgrade the daemon, or subscribe without heartbeat_ms".to_owned()),
        )
    }

    /// The `daemon/heartbeat_out_of_range` error a daemon answers a `subscribe`
    /// whose `heartbeat_ms` is outside `min_ms..=max_ms`.
    #[must_use]
    pub fn heartbeat_out_of_range(min_ms: u32, max_ms: u32) -> Self {
        Self::new(
            ErrorClass::Daemon,
            HEARTBEAT_OUT_OF_RANGE_CODE,
            format!("heartbeat_ms must be within {min_ms}..={max_ms}"),
            Some(
                "read the bounds from host.inspect subscribe_heartbeat, or omit heartbeat_ms"
                    .to_owned(),
            ),
        )
    }

    /// The `daemon/session_new_context_pin_unsupported` error a client raises
    /// before it sends `session.new` to a daemon that cannot honor
    /// `context_package_digest`.
    #[must_use]
    pub fn session_new_context_pin_unsupported(host: Option<&str>) -> Self {
        let target = host.map_or_else(
            || "the local daemon".to_owned(),
            |route| format!("host '{route}'"),
        );
        Self::new(
            ErrorClass::Daemon,
            SESSION_NEW_CONTEXT_PIN_UNSUPPORTED_CODE,
            format!(
                "{target} predates context_package_digest and would drop it silently; nothing was sent"
            ),
            Some("upgrade the daemon, then retry".to_owned()),
        )
    }

    /// The canonical `runtime/task_investigate_no_checks` error.
    ///
    /// Raised by `task.start` and `task.continue` when `checks` or
    /// `checks_baseline` is requested for an investigate-mode task (task RFC
    /// section 12). Code is stable: `task_investigate_no_checks`.
    #[must_use]
    pub fn task_investigate_no_checks() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_investigate_no_checks",
            "investigate-mode tasks accept neither checks nor checks_baseline",
            Some("omit checks and checks_baseline and rely on the executor task's checks"),
        )
    }

    /// The canonical `runtime/task_investigate_unsupported` error.
    ///
    /// Raised by `task.start` with `mode: "investigate"` when the profile cannot
    /// enforce investigation mode; the daemon never downgrades silently (task
    /// RFC section 11.2). Code is stable: `task_investigate_unsupported`.
    #[must_use]
    pub fn task_investigate_unsupported() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "task_investigate_unsupported",
            "the selected profile cannot enforce investigation mode",
            Some("select a profile that can enforce investigation mode"),
        )
    }

    /// The canonical `runtime/check_cleanup_stuck` error.
    ///
    /// Raised by a worktree handoff (`task.start` with `worktree_of`) when a
    /// daemon-owned check process scope in the tree cannot be confirmed empty;
    /// the worktree stays occupied (task RFC invariant 11, section 12). Code is
    /// stable: `check_cleanup_stuck`.
    #[must_use]
    pub fn check_cleanup_stuck() -> Self {
        Self::fixed(
            ErrorClass::Runtime,
            "check_cleanup_stuck",
            "a daemon-owned check process in the worktree cannot be confirmed gone",
            Some("inspect the occupying task with task.inspect; the worktree stays occupied until its check processes are gone"),
        )
    }
}

/// Directory of an extracted release archive that holds the official runtime
/// packages, one `<runtime>.tar.zst` per official runtime.
///
/// Mirrors the daemon archive layout `cargo xtask release` writes
/// (`BUNDLE_DIR`/`PACKAGES_DIR` in `crates/xtask/src/release.rs`) and
/// `docs/install.md` documents; a hint naming another path would send the
/// operator to a file the archive does not have.
const RELEASE_PACKAGES_DIR: &str = "runtime/packages";

/// Signed runtime catalog of an extracted release archive, which authorizes
/// the packages in [`RELEASE_PACKAGES_DIR`] as official.
const RELEASE_CATALOG: &str = "runtime/runtime-catalog.json";

/// The recovery step that installs the official package of `runtime` from an
/// extracted release archive with official trust.
///
/// Recovery hints name it where an official runtime id is wanted and nothing
/// serves it. Only archives of the targets the release catalog lists carry the
/// package, so the step names that condition instead of promising the file.
/// The identity is a validated [`RuntimeId`], so echoing it is safe.
#[must_use]
pub fn official_package_install_step(runtime: &RuntimeId) -> String {
    format!(
        "{} (or enable it with `pohunek plugin enable <package>` when it is installed but disabled)",
        official_package_install_only_step(runtime)
    )
}

/// Package id prefix of the official runtime packages: the official package
/// of runtime `x` is `pohunek.runtime.x`, as every package under
/// `runtime-packages/` declares.
const OFFICIAL_PACKAGE_ID_PREFIX: &str = "pohunek.runtime.";

/// The package id the official package of `runtime` carries.
///
/// The installed record of an official package keeps no runtime id, so a
/// package that cannot be loaded is related to the runtime it would serve by
/// this id; it only selects a recovery hint, never what a launch runs.
#[must_use]
pub fn official_package_id(runtime: &RuntimeId) -> String {
    format!("{OFFICIAL_PACKAGE_ID_PREFIX}{runtime}")
}

/// [`official_package_install_step`] without the enable alternative.
///
/// For a caller that has already established that no package of `runtime` is
/// installed at all, so enabling an installed one cannot apply.
#[must_use]
pub fn official_package_install_only_step(runtime: &RuntimeId) -> String {
    format!(
        "install the official `{runtime}` package with `pohunek plugin install {RELEASE_PACKAGES_DIR}/{runtime}.tar.zst --catalog {RELEASE_CATALOG}` from an extracted release archive whose catalog lists this platform"
    )
}

/// Names the daemon an error is about: a remote host route or the local daemon.
fn daemon_target(host: Option<&str>) -> String {
    host.map_or_else(
        || "the local daemon".to_owned(),
        |host| format!("host '{host}'"),
    )
}

#[cfg(test)]
mod tests {
    use super::ProtocolError;
    use crate::version::{MIN_PROTOCOL_VERSION, PROTOCOL_VERSION};

    #[test]
    fn daemon_protocol_too_old_names_the_local_daemon_without_a_host() {
        let error = ProtocolError::daemon_protocol_too_old(
            None,
            "package.list",
            MIN_PROTOCOL_VERSION,
            PROTOCOL_VERSION,
        );
        assert!(
            error.msg.starts_with("the local daemon runs protocol"),
            "{}",
            error.msg
        );
    }
}
