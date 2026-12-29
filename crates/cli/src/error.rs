//! Typed CLI errors.
//!
//! These cover CLI-side failures: missing env, local bootstrap failures, daemon
//! protocol errors constructed by CLI logic, and setup/runtime I/O. SDK transport
//! failures are wrapped through [`CliError::Client`]. Errors are rendered for
//! humans on stderr and, where a command supports `--json`, can be surfaced as
//! structured error output.
//!
//! Argument-parse failures from clap are handled here too: under `--json` they
//! are mapped to the same `{class, code, msg, recover?}` envelope (see
//! [`render_clap_error`]) so that *every* failure a script can hit — including a
//! mis-typed command — is machine-readable, not just the ones that occur after a
//! successful parse.

use std::fmt::Write as _;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use pohunek_client::ClientError as SdkClientError;
use protocol::{ErrorClass, ProtocolError};
use protocol::{SANDBOX_REQUIRED_CODE, SANDBOX_UNAVAILABLE_CODE};

/// CLI error.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CliError {
    /// A required environment variable is missing (fail fast, no invented path).
    #[error("required environment variable {var} is not set (no safe default exists)")]
    MissingEnv {
        /// The missing variable name.
        var: String,
    },

    /// A configured application path violates the shared platform contract.
    #[error("invalid application path configuration: {0}")]
    Paths(#[source] pohunek_platform::paths::PathError),

    /// The daemon socket could not be reached (likely not running).
    ///
    /// The recovery hint ("start the daemon …") is surfaced uniformly through
    /// [`CliError::recover_hint`], not embedded in this message, so human and
    /// `--json` output render hints the same way.
    #[error("cannot reach the daemon at {socket}: {source}")]
    DaemonUnreachable {
        /// The socket path that was dialed.
        socket: PathBuf,
        /// Underlying connection error.
        #[source]
        source: io::Error,
    },

    /// The owner declined a script the start cannot go without.
    #[error("{0}")]
    StartDeclined(String),

    /// The owner left the question about repository scripts without answering.
    #[error("{0}")]
    QuestionCancelled(String),

    /// The daemon returned a typed protocol error.
    #[error("daemon error: {0}")]
    Protocol(#[from] ProtocolError),

    /// A command that runs on this machine received a remote `--host`.
    #[error(
        "{command} runs on the machine whose daemon it reaches; --host {host:?} is not \
         supported"
    )]
    LocalOnlyCommand {
        /// The command that is local by definition.
        command: &'static str,
        /// The rejected effective host.
        host: String,
    },

    /// The SDK client layer returned a typed client error.
    #[error(transparent)]
    Client(#[from] SdkClientError),

    /// `session new` got no reply before its deadline, so the daemon may still
    /// finish the create. `request_id` is the key the request carried, if any.
    #[error("{source}")]
    SessionNewOutcomeUnknown {
        source: Box<SdkClientError>,
        request_id: Option<String>,
    },

    /// Prompt rendering failed before any daemon request was made.
    #[error(transparent)]
    Prompt(#[from] crate::prompt::Error),

    /// A local Hermes operator-plugin action failed without exposing local paths
    /// or controlled subprocess output.
    #[error("Hermes integration failed: {error}")]
    Hermes {
        /// Redacted lifecycle failure class.
        error: crate::hermes_integration::error::Error,
    },

    /// A `session new --meta` key was supplied more than once. Caught client-side
    /// (before any connection is dialed) because metadata travels as a flat map:
    /// a repeated key would otherwise silently collapse to whichever occurrence
    /// is applied last, which is a confusing outcome for a caller-visible flag.
    #[error("duplicate --meta key {key:?} (each key may be set once)")]
    DuplicateMetaKey {
        /// The metadata key that was named more than once.
        key: String,
    },

    /// A `session new --opt` option was supplied more than once. Caught before
    /// any connection is dialed: the selection holds one choice per option.
    #[error("duplicate --opt option {option:?} (each option takes one choice)")]
    DuplicateAgentOption {
        /// The option that was named more than once.
        option: String,
    },

    /// The daemon's reported version is not a semantic version, so the CLI
    /// cannot match the assistant package against the daemon's core.
    #[error("the daemon reports version {version:?}, which is not a semantic version")]
    HostCapProbe {
        /// The unparseable daemon version.
        version: String,
    },

    /// Input provided through stdin violated the CLI's bounded text contract.
    #[error("invalid stdin input: {detail}")]
    InvalidStdinInput {
        /// Payload-free explanation suitable for diagnostics and logs.
        detail: String,
    },

    /// Observation arguments failed the protocol's strict constructor checks.
    #[error("invalid observation arguments: {detail}")]
    InvalidObservation {
        /// Payload-free validation message.
        detail: String,
    },

    /// An exact display name identified more than one logical session.
    #[error("session name is ambiguous; matching session ids: {candidates}")]
    AmbiguousSessionName {
        /// Stable, sorted comma-separated candidate ids.
        candidates: String,
    },

    /// The daemon reports a runtime state this client does not know, so the
    /// session may still own a live PTY and the lifecycle request is not sent.
    #[error(
        "cannot {operation} session {session_id}: the daemon reports a runtime state this client does not know"
    )]
    UnknownRuntimeState {
        /// The refused lifecycle operation, `stop` or `remove`.
        operation: &'static str,
        /// Stable id of the session.
        session_id: String,
    },

    /// The daemon ended `session.wait` for a reason this client does not know,
    /// so it cannot say whether the awaited condition matched.
    #[error("the daemon ended the wait for a reason this client does not know")]
    UnknownWaitReason,

    /// A long-running observation was cancelled by a local process signal.
    #[error("operation cancelled by process signal")]
    Cancelled,

    /// A waited input was interrupted after delivery may have begun.
    #[error("input wait interrupted by process signal; delivery outcome is unknown")]
    InputWaitInterrupted,

    /// The binary was built without the embedded agent skill. Only an explicit
    /// no-default-features build reaches this; default and release builds
    /// always embed the checked-in artifact.
    #[cfg(not(feature = "embed-agent-skill"))]
    #[error(
        "the agent skill is not embedded in this build (missing the `embed-agent-skill` feature)"
    )]
    AgentSkillNotEmbedded,

    /// A remote `session new` named no target. The CLI's own directory means
    /// nothing on another host, so a remote session must be referenced by
    /// `--project` (or, for first-introduction, `--repo` with a path valid on that
    /// host); an explicit `--cwd` names a path on that host. Fails fast before any
    /// connection is dialed (design Decision 1).
    #[error(
        "starting a session on a remote host requires a --project reference \
         (or --repo with a path valid on that host)"
    )]
    RemoteTargetRequired,

    /// `session new --cwd` together with `--branch`: the session runs in its
    /// worktree, so the directory cannot be honored. Fails before any connection.
    #[error("--cwd cannot be combined with --branch: a worktree session runs in its worktree")]
    CwdWithWorktree,

    /// A remote `session new --cwd` named a relative path. The path is read on
    /// the remote host, where the CLI's own current directory means nothing.
    #[error("--cwd '{}' must be an absolute path on the remote host", cwd.display())]
    RemoteCwdNotAbsolute {
        /// The relative path as typed.
        cwd: PathBuf,
    },

    /// The local assistant working directory (`<data_dir>/assistant`) exists
    /// but cannot be used: it is not a directory owned by the invoking user,
    /// it is group- or other-writable, or it is a symlink. The launcher never
    /// chmods or replaces a path it did not create.
    #[error("assistant working directory '{}' is unusable: {reason}", path.display())]
    AssistantWorkdirUnusable {
        /// The offending path.
        path: PathBuf,
        /// Payload-free explanation of what is wrong with the path.
        reason: String,
    },

    /// The host's daemon predates `session new --input-ack-timeout-ms` and
    /// would drop it, so the outcome of the acknowledgement could not be known.
    #[error(
        "host '{host}' runs daemon {daemon_version}, which does not advertise \
         `session_new_input_ack_supported`: --input-ack-timeout-ms needs a daemon that \
         advertises it (upgrade the daemon on that host); no session was created"
    )]
    SessionNewInputAckUnsupported {
        /// The host as the user typed it.
        host: String,
        /// Version the host's daemon reported.
        daemon_version: String,
    },

    /// The host's daemon predates `session new --cwd` and would start the
    /// session in the checkout instead of the requested directory.
    #[error(
        "host '{host}' runs daemon {daemon_version}, which does not advertise \
         `session_new_cwd_supported`: --cwd needs a daemon that advertises it (upgrade the \
         daemon on that host); no session was created"
    )]
    SessionNewCwdUnsupported {
        /// The host as the user typed it.
        host: String,
        /// Version the host's daemon reported.
        daemon_version: String,
    },

    /// The host's daemon predates `session new --from-remote` and would check
    /// out the possibly stale local branch instead.
    #[error(
        "host '{host}' runs daemon {daemon_version}, which does not advertise \
         `session_new_branch_source_supported`: --from-remote needs a daemon that advertises it \
         (upgrade the daemon on that host); no session was created"
    )]
    SessionNewBranchSourceUnsupported {
        /// The host as the user typed it.
        host: String,
        /// Version the host's daemon reported.
        daemon_version: String,
    },

    /// The host's daemon predates per-session attention isolation and would
    /// store the flag as plain metadata without isolating anything, so the
    /// owner would keep seeing the descendants' attention.
    #[error(
        "host '{host}' runs daemon {daemon_version}, which does not advertise \
         `session_attention_isolation_supported`: isolating descendants \
         (`--meta pohunek.attention.children=isolate`) needs a daemon that \
         advertises it (upgrade the daemon on that host); no session was created"
    )]
    SessionAttentionIsolationUnsupported {
        /// The host as the user typed it.
        host: String,
        /// Version the host's daemon reported.
        daemon_version: String,
    },

    /// The daemon advertised `session_new_fetch_ref_supported` but omitted
    /// `fetched_ref` from a first (non-replayed) response: a contract break.
    /// The session was created; only the outcome report is unusable.
    #[error(
        "host '{host}' advertises `session_new_fetch_ref_supported` but did not report `fetched_ref`; \
         session {session_id} is running without a usable fetch outcome"
    )]
    SessionNewFetchRefMissing {
        /// The host as the user typed it.
        host: String,
        /// Id the daemon reported for the created session.
        session_id: String,
    },

    /// A remote `project add` named no PATH. A local path is meaningless on
    /// another host, so a remote add must give a path valid on that host; fails
    /// fast before any connection is dialed.
    #[error("adding a project on a remote host requires a PATH valid on that host")]
    RemoteAddPathRequired,

    /// A remote `session new` was requested under `--json` without `--yes`. The
    /// machine path must not block on an interactive prompt, so it fails fast and
    /// asks the caller to pass `--yes` explicitly.
    #[error("starting a session on a remote host requires explicit confirmation: pass --yes")]
    RemoteConfirmationRequired,

    /// The interactive confirmation for a remote `session new` was declined.
    #[error("remote session on host '{host}' was not confirmed")]
    RemoteConfirmationDeclined {
        /// The host the session would have been started on.
        host: String,
    },

    /// Bare `pohunek setup` needs the owner's consent and the run cannot ask
    /// for it (`--yes` is missing and stdin is not a terminal, or `--json`).
    /// Nothing is changed.
    #[error("setup changes this host and needs your consent; nothing was changed")]
    SetupConsentRequired,

    /// `pohunek plugin install --release` installs on a host without a daemon
    /// and needs the owner's consent, which the run cannot ask for (`--yes` is
    /// missing and stdin is not a terminal, or `--json`). Nothing is changed.
    #[error(
        "installing from a release changes this host and needs your consent; nothing was changed"
    )]
    ReleaseInstallConsentRequired,

    /// The owner declined the plan shown by `pohunek plugin install --release`.
    #[error("the release install was not confirmed; nothing was changed")]
    ReleaseInstallDeclined,

    /// `pohunek plugin install --release` stopped before its first write: the
    /// release directory is not usable, or its plan refuses the install.
    #[error("the release install stopped before any change: {detail}")]
    ReleaseInstallBlocked {
        /// The reason, with the next step.
        detail: String,
    },

    /// `pohunek plugin install --release` applied the install and the result
    /// does not hold.
    #[error("the release install did not complete: {detail}")]
    ReleaseInstallIncomplete {
        /// What was left undone, with the next step.
        detail: String,
    },

    /// The owner declined the plan shown by bare `pohunek setup`.
    #[error("setup was not confirmed; nothing was changed")]
    SetupDeclined,

    /// Bare `pohunek setup` stopped before its first write: the plan refuses
    /// it, or the installed service needs another step first.
    #[error("setup stopped before any change: {detail}")]
    SetupBlocked {
        /// The refusals or the gap that blocks the run, with the next step.
        detail: String,
    },

    /// `pohunek setup --hooks` names an agent or profile home this host does
    /// not have. Nothing is changed.
    #[error("{detail}")]
    SetupHooksUnknown {
        /// The homes that are unknown and the homes the host has.
        detail: String,
    },

    /// Bare `pohunek setup` stopped after it started changing the host. The
    /// changes made so far are kept; re-running setup completes them.
    #[error("setup did not complete: {detail}{}", changes_text(.applied))]
    SetupIncomplete {
        /// What was left undone, with the next step.
        detail: String,
        /// The changes made before the stop, in order.
        applied: Vec<String>,
    },

    /// Bare `pohunek setup` installed the service, and the plan read from the
    /// installed version does not match the preview. The installed service
    /// and the changes the install engine made are kept; a re-run plans from
    /// the installed service.
    #[error(
        "setup stopped after installing pohunek {version} at {}: {detail}{}. Nothing else was changed.",
        prefix.display(),
        changes_text(.applied)
    )]
    SetupInstalledOnly {
        /// The version that was installed.
        version: String,
        /// The prefix it was installed under.
        prefix: PathBuf,
        /// The changes made, in order: the service and the install engine's.
        applied: Vec<String>,
        /// What differs from the preview.
        detail: String,
    },

    /// Failed to spawn the daemon process.
    #[error("failed to start daemon: {0}")]
    Spawn(String),

    /// `pohunek daemon start` found no `service.toml` to run the daemon with.
    #[error("no service configuration at {}; the daemon has nothing to supervise workers with", path.display())]
    ServiceNotInstalled {
        /// The missing `service.toml`.
        path: PathBuf,
    },

    /// A `pohunek service` operation failed.
    #[error(transparent)]
    Service(#[from] crate::service::Error),

    /// `pohunek daemon start` could not verify the active version directory.
    ///
    /// Carries the service engine's error and code; only the recovery hint
    /// differs, because `daemon start` installs nothing itself.
    #[error(transparent)]
    ActiveVersion(crate::service::Error),

    /// A `pohunek plugin` command was refused or could not resolve its target.
    #[error(transparent)]
    Plugin(#[from] crate::commands::plugin::Error),

    /// A `pohunek plugin run` was refused before its program started.
    #[error(transparent)]
    PluginRun(#[from] crate::commands::plugin_run::Error),

    /// Generic I/O error.
    #[error("io error: {0}")]
    Io(#[from] io::Error),

    /// JSON (de)serialization error at the client edge.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    /// A compat translation failed while a typed CLI result was rendered.
    ///
    /// The CLI renders the current shape, which needs no translation, so no CLI
    /// path produces it.
    #[error("CLI JSON compatibility rendering failed: {0}")]
    JsonCompatibility(#[from] protocol::compat::CompatError),
}

impl CliError {
    /// Structured, serializable representation of this error.
    ///
    /// Used for `--json` error output and as the single source of recovery hints.
    /// Every variant maps to a stable `{class, code, msg, recover?}` shape so a
    /// script can branch on `code`; a daemon-returned [`CliError::Protocol`]
    /// passes through unchanged (its class/code/recover are already canonical).
    #[expect(
        clippy::too_many_lines,
        reason = "one exhaustive mapping keeps every CLI error code and recovery hint centralized"
    )]
    pub(crate) fn to_protocol_error(&self) -> ProtocolError {
        match self {
            CliError::Protocol(err) => err.clone(),
            CliError::Client(err) => err.to_protocol_error(),
            CliError::SessionNewOutcomeUnknown { source, request_id } => {
                let mut error = source.to_protocol_error();
                error.recover = Some(match request_id {
                    Some(id) => format!(
                        "the daemon may still create the session: retry with the same \
                         `--request-id {id}` (a repeat returns the session the first request \
                         created, or `session_request_in_progress` while it is still being \
                         created), or look for it with `pohunek session list --meta-eq \
                         <key>=<value>` if the request carried a `--meta` key; an empty list \
                         does not prove that nothing was created"
                    ),
                    None => "the daemon may still create the session: give each create a unique \
                             `--meta <key>=<value>` and look for it with `pohunek session list \
                             --meta-eq <key>=<value>` before retrying; an empty list does not \
                             prove that nothing was created, and a retry can create a second \
                             session, which the same key shows. The request carried no \
                             `--request-id`, so a retry under a new id cannot be matched to it; \
                             pass `--request-id <id>` on the first create to make a repeat safe"
                        .to_owned(),
                });
                error
            }
            CliError::Prompt(err) => ProtocolError::new(
                ErrorClass::Configuration,
                "prompt_render_failed",
                err.to_string(),
                None,
            ),
            CliError::Hermes { error } => ProtocolError::new(
                hermes_error_class(error),
                hermes_error_code(error),
                error.to_string(),
                Some(error.recovery_hint().to_owned()),
            ),
            CliError::MissingEnv { var } => ProtocolError::new(
                ErrorClass::Configuration,
                "missing_env",
                format!("required environment variable {var} is not set (no safe default exists)"),
                None,
            ),
            CliError::Paths(error) => ProtocolError::new(
                ErrorClass::Configuration,
                "paths_unavailable",
                error.to_string(),
                Some(
                    "use absolute owner-controlled XDG paths or remove the invalid override"
                        .to_owned(),
                ),
            ),
            CliError::DaemonUnreachable { socket, source } => ProtocolError::new(
                ErrorClass::Daemon,
                "daemon_unreachable",
                format!("cannot reach the daemon at {}: {source}", socket.display()),
                Some("start the daemon with `pohunek daemon start`".to_owned()),
            ),
            CliError::DuplicateMetaKey { key } => ProtocolError::new(
                ErrorClass::Configuration,
                // Same stable code as a clap usage failure: from a script's
                // perspective this is the same family of mistake ("I mis-invoked
                // the CLI"), just caught after clap's own parse succeeds.
                "cli_usage",
                format!("duplicate --meta key {key:?} (each key may be set once)"),
                Some("pass --meta only once per key; a repeated key would be ambiguous".to_owned()),
            ),
            CliError::DuplicateAgentOption { option } => ProtocolError::new(
                ErrorClass::Configuration,
                "cli_usage",
                format!("duplicate --opt option {option:?} (each option takes one choice)"),
                Some("pass --opt only once per option".to_owned()),
            ),
            CliError::HostCapProbe { version } => ProtocolError::new(
                ErrorClass::Configuration,
                "host_cap_probe_failed",
                format!("the daemon reports version {version:?}, which is not a semantic version"),
                Some("upgrade the daemon to a release with a semantic version, then retry".to_owned()),
            ),
            CliError::InvalidStdinInput { detail } => ProtocolError::new(
                ErrorClass::Configuration,
                "cli_usage",
                format!("invalid stdin input: {detail}"),
                Some("pass bounded UTF-8 text without disallowed control characters".to_owned()),
            ),
            CliError::InvalidObservation { detail } => ProtocolError::new(
                ErrorClass::Configuration,
                "cli_usage",
                format!("invalid observation arguments: {detail}"),
                Some(
                    "check cursor/runtime pairing, nonzero limits, and wait predicates".to_owned(),
                ),
            ),
            CliError::AmbiguousSessionName { candidates } => ProtocolError::new(
                ErrorClass::Configuration,
                "ambiguous_session_name",
                format!("session name is ambiguous; matching session ids: {candidates}"),
                Some("retry with one of the listed full session ids".to_owned()),
            ),
            CliError::UnknownRuntimeState {
                operation,
                session_id,
            } => ProtocolError::new(
                ErrorClass::Runtime,
                "session_runtime_state_unknown",
                format!(
                    "cannot {operation} session {session_id}: the daemon reports a runtime state this client does not know"
                ),
                Some("upgrade this client to the daemon's version, then retry".to_owned()),
            ),
            CliError::UnknownWaitReason => ProtocolError::new(
                ErrorClass::Runtime,
                "session_wait_reason_unknown",
                "the daemon ended the wait for a reason this client does not know".to_owned(),
                Some("upgrade this client to the daemon's version, then retry".to_owned()),
            ),
            CliError::StartDeclined(_) => ProtocolError::new(
                ErrorClass::Configuration,
                "start_declined",
                self.to_string(),
                None,
            ),
            CliError::QuestionCancelled(_) => ProtocolError::new(
                ErrorClass::Configuration,
                "hooks_question_cancelled",
                self.to_string(),
                None,
            ),
            CliError::Cancelled => ProtocolError::new(
                ErrorClass::Runtime,
                "cancelled",
                "operation cancelled by process signal".to_owned(),
                Some("retry the bounded operation when ready".to_owned()),
            ),
            CliError::InputWaitInterrupted => ProtocolError::new(
                ErrorClass::Runtime,
                "session_input_interrupted",
                "input wait interrupted by process signal; delivery outcome is unknown".to_owned(),
                None,
            ),
            #[cfg(not(feature = "embed-agent-skill"))]
            CliError::AgentSkillNotEmbedded => ProtocolError::new(
                ErrorClass::Configuration,
                "agent_skill_not_embedded",
                "the agent skill is not embedded in this build".to_owned(),
                Some("build the CLI with default features (embed-agent-skill)".to_owned()),
            ),
            CliError::RemoteTargetRequired => ProtocolError::new(
                ErrorClass::Configuration,
                "remote_target_required",
                "starting a session on a remote host requires a --project reference".to_owned(),
                Some(
                    "pass --project <id|label> from `pohunek --host <host> project list` \
                     (or --repo with a path valid on that host the first time)"
                        .to_owned(),
                ),
            ),
            CliError::CwdWithWorktree => ProtocolError::new(
                ErrorClass::Configuration,
                "cwd_with_worktree",
                self.to_string(),
                Some("drop --cwd, or drop --branch to run in a directory".to_owned()),
            ),
            CliError::RemoteCwdNotAbsolute { .. } => ProtocolError::new(
                ErrorClass::Configuration,
                "remote_cwd_not_absolute",
                self.to_string(),
                Some("pass an absolute --cwd path that exists on that host".to_owned()),
            ),
            CliError::AssistantWorkdirUnusable { .. } => ProtocolError::new(
                ErrorClass::Configuration,
                "assistant_workdir_unusable",
                self.to_string(),
                Some(
                    "remove the path yourself, or point XDG_DATA_HOME at an \
                     owner-controlled directory; the launcher never removes or \
                     repairs a path it did not create"
                        .to_owned(),
                ),
            ),
            CliError::SessionNewInputAckUnsupported { .. } => ProtocolError::new(
                ErrorClass::Configuration,
                "session_new_input_ack_unsupported",
                self.to_string(),
                Some(
                    "update and restart the pohunek daemon on that host to a release that advertises \
                     `session_new_input_ack_supported`, or start the session without --input-ack-timeout-ms"
                        .to_owned(),
                ),
            ),
            CliError::SessionNewCwdUnsupported { .. } => ProtocolError::new(
                ErrorClass::Configuration,
                "session_new_cwd_unsupported",
                self.to_string(),
                Some(
                    "update and restart the pohunek daemon on that host to a release that advertises \
                     `session_new_cwd_supported`, or start the session without --cwd"
                        .to_owned(),
                ),
            ),
            CliError::SessionNewBranchSourceUnsupported { .. } => ProtocolError::new(
                ErrorClass::Configuration,
                "session_new_branch_source_unsupported",
                self.to_string(),
                Some(
                    "update and restart the pohunek daemon on that host to a release that advertises \
                     `session_new_branch_source_supported`, or start the session without --from-remote"
                        .to_owned(),
                ),
            ),
            // The CLI refusal mirrors the client's daemon-class refusal.
            CliError::SessionAttentionIsolationUnsupported { .. } => ProtocolError::new(
                ErrorClass::Daemon,
                "session_attention_isolation_unsupported",
                self.to_string(),
                Some(
                    "update and restart the pohunek daemon on that host to a release that advertises \
                     `session_attention_isolation_supported`, or start the session without \
                     `--meta pohunek.attention.children=isolate`"
                        .to_owned(),
                ),
            ),
            CliError::SessionNewFetchRefMissing { session_id, .. } => ProtocolError::new(
                ErrorClass::Daemon,
                "fetch_ref_outcome_missing",
                self.to_string(),
                Some(
                    "the session was created; inspect the session and the worktree before relying on the extra ref"
                        .to_owned(),
                ),
            )
            .with_details(protocol::ErrorDetails {
                session_id: Some(protocol::SessionId(session_id.clone())),
                ..protocol::ErrorDetails::default()
            }),
            CliError::RemoteAddPathRequired => ProtocolError::new(
                ErrorClass::Configuration,
                "remote_add_path_required",
                "adding a project on a remote host requires a PATH valid on that host".to_owned(),
                Some("pass `pohunek --host <host> project add <path-on-that-host>`".to_owned()),
            ),
            CliError::RemoteConfirmationRequired => ProtocolError::new(
                ErrorClass::Configuration,
                "confirmation_required",
                "starting a session on a remote host requires explicit confirmation".to_owned(),
                Some("re-run with `--yes` to confirm the remote session".to_owned()),
            ),
            CliError::SetupConsentRequired => ProtocolError::new(
                ErrorClass::Configuration,
                "setup_consent_required",
                "setup changes this host and needs your consent; nothing was changed".to_owned(),
                Some(
                    "run `pohunek setup --dry-run --json` to see the plan without changing anything, then `pohunek setup --yes` to apply it; in a terminal, `pohunek setup` shows the plan and asks"
                        .to_owned(),
                ),
            ),
            CliError::SetupInstalledOnly {
                version,
                prefix,
                applied,
                detail,
            } => ProtocolError::new(
                ErrorClass::Configuration,
                "setup_plan_changed_after_install",
                format!(
                    "setup stopped after installing pohunek {version} at {}: {detail}{}. Nothing else was changed.",
                    prefix.display(),
                    changes_text(applied)
                ),
                Some(
                    "fix the cause named above, then re-run `pohunek setup`; it plans from the installed service and does not reinstall it"
                        .to_owned(),
                ),
            ),
            CliError::ReleaseInstallConsentRequired => ProtocolError::new(
                ErrorClass::Configuration,
                "release_install_consent_required",
                "installing from a release changes this host and needs your consent; nothing was changed"
                    .to_owned(),
                Some(
                    "run `pohunek plugin install --release <dir> --runtime <id> --yes` to apply it; in a terminal, omit `--yes` to see the plan and be asked"
                        .to_owned(),
                ),
            ),
            CliError::ReleaseInstallDeclined => ProtocolError::new(
                ErrorClass::Configuration,
                "release_install_declined",
                "the release install was not confirmed; nothing was changed".to_owned(),
                Some("re-run and confirm, or pass `--yes`".to_owned()),
            ),
            CliError::ReleaseInstallBlocked { detail } => ProtocolError::new(
                ErrorClass::Configuration,
                "release_install_blocked",
                format!("the release install stopped before any change: {detail}"),
                Some(
                    "resolve the reported refusal, then re-run `pohunek plugin install --release <dir> --runtime <id>`"
                        .to_owned(),
                ),
            ),
            CliError::ReleaseInstallIncomplete { detail } => ProtocolError::new(
                ErrorClass::Configuration,
                "release_install_incomplete",
                format!("the release install did not complete: {detail}"),
                Some("inspect `pohunek plugin list`, then re-run the install".to_owned()),
            ),
            CliError::SetupHooksUnknown { detail } => ProtocolError::new(
                ErrorClass::Configuration,
                "setup_hooks_unknown",
                detail.clone(),
                Some(
                    "pass `--hooks none`, `--hooks all`, or homes the host has; `pohunek setup --dry-run --json` lists them under `integrations` and `hermes_homes`"
                        .to_owned(),
                ),
            ),
            CliError::SetupDeclined => ProtocolError::new(
                ErrorClass::Configuration,
                "setup_declined",
                "setup was not confirmed; nothing was changed".to_owned(),
                Some("re-run `pohunek setup` and confirm, or pass `--yes`".to_owned()),
            ),
            CliError::SetupBlocked { detail } => ProtocolError::new(
                ErrorClass::Configuration,
                "setup_blocked",
                format!("setup stopped before any change: {detail}"),
                Some("resolve the reported refusal or gap, then re-run `pohunek setup`".to_owned()),
            ),
            CliError::SetupIncomplete { detail, applied } => ProtocolError::new(
                ErrorClass::Configuration,
                "setup_incomplete",
                format!("setup did not complete: {detail}{}", changes_text(applied)),
                Some("resolve the reported item, then re-run `pohunek setup`; finished steps are kept".to_owned()),
            ),
            CliError::RemoteConfirmationDeclined { host } => ProtocolError::new(
                ErrorClass::Configuration,
                "confirmation_declined",
                format!("remote session on host '{host}' was not confirmed"),
                Some("re-run and confirm, or pass `--yes` to skip the prompt".to_owned()),
            ),
            CliError::ServiceNotInstalled { path } => ProtocolError::new(
                ErrorClass::Configuration,
                "service_not_installed",
                format!(
                    "no service configuration at {}; the daemon has nothing to supervise workers with",
                    path.display()
                ),
                Some(
                    "run `pohunek service install`, or `pohunek daemon start --dev-subprocess` \
                     for development"
                        .to_owned(),
                ),
            ),
            CliError::ActiveVersion(error) => ProtocolError::new(
                service_error_class(error),
                error.code(),
                error.to_string(),
                match error {
                    crate::service::Error::UntrustedVersion { .. } => {
                        Some(ACTIVE_VERSION_HINT.to_owned())
                    }
                    other => other.hint().map(str::to_owned),
                },
            ),
            CliError::Service(error) => ProtocolError::new(
                service_error_class(error),
                error.code(),
                error.to_string(),
                error.hint().map(str::to_owned),
            ),
            CliError::Plugin(error) => ProtocolError::new(
                error.class(),
                error.code(),
                error.to_string(),
                Some(error.hint().into_owned()),
            ),
            CliError::PluginRun(error) => ProtocolError::new(
                ErrorClass::Configuration,
                error.code(),
                error.to_string(),
                Some(error.hint().to_owned()),
            ),
            CliError::LocalOnlyCommand { command, host } => ProtocolError::new(
                ErrorClass::Configuration,
                "local_only_command",
                format!(
                    "{command} runs on the machine whose daemon it reaches; --host {host:?} is \
                     not supported"
                ),
                Some(format!("run `{command}` without --host on that machine")),
            ),
            CliError::Spawn(msg) => ProtocolError::new(
                ErrorClass::Daemon,
                "daemon_spawn_failed",
                format!("failed to start daemon: {msg}"),
                None,
            ),
            CliError::Io(err) => ProtocolError::new(
                ErrorClass::Runtime,
                "io_error",
                format!("io error: {err}"),
                None,
            ),
            CliError::Json(err) => ProtocolError::new(
                ErrorClass::Daemon,
                "json_error",
                format!("json error: {err}"),
                None,
            ),
            CliError::JsonCompatibility(error) => ProtocolError::new(
                ErrorClass::Daemon,
                "cli_json_compatibility_failed",
                format!("CLI JSON compatibility rendering failed: {error}"),
                None,
            ),
        }
    }

    /// The recovery hint to surface beneath this error, when one applies.
    pub(crate) fn recover_hint(&self) -> Option<String> {
        self.to_protocol_error().recover
    }
}

/// Next step for a `daemon start` whose active version directory is untrusted
/// or missing: the upgrade with `--repair` replaces the directory from the
/// release archive, keeps `service.toml` and the live sessions, and restarts
/// only the daemon.
const ACTIVE_VERSION_HINT: &str = "the active version directory is untrusted or missing: make \
     sure nothing runs from it, then run `pohunek service upgrade --repair --from <unpacked \
     release archive of the active version>` (`pohunek service status` names the version); it \
     keeps service.toml and the live sessions and restarts only the daemon";

/// The changes a setup stop reports, as a suffix of its message: empty when
/// nothing was changed yet.
pub(crate) fn changes_text(applied: &[String]) -> String {
    if applied.is_empty() {
        String::new()
    } else {
        format!(". Changes made: {}", applied.join("; "))
    }
}

fn service_error_class(error: &crate::service::Error) -> ErrorClass {
    use crate::service::Error;

    match error {
        Error::MissingEnv { .. }
        | Error::Paths(_)
        | Error::NonUtf8Env { .. }
        | Error::InvalidPath { .. }
        | Error::Config(_)
        | Error::UntrustedDirectory { .. }
        | Error::StagedBinary { .. }
        | Error::VersionMismatch { .. }
        | Error::VersionConflict { .. }
        | Error::VersionLacksChannel { .. }
        | Error::AlreadyInstalled { .. }
        | Error::NotInstalled { .. }
        | Error::PendingInstall { .. }
        | Error::DaemonJobPresent { .. }
        | Error::VerifierMissing
        | Error::UnitVerification { .. }
        | Error::UpgradeAtRisk { .. }
        | Error::RefreshAtRisk { .. }
        | Error::UpgradeStoreUnusable { .. }
        | Error::RefreshStoreUnusable { .. }
        | Error::UpgradeRuntimesRefused { .. }
        | Error::SearchPathUnmanaged
        | Error::RefreshConfigSchema { .. }
        | Error::SearchPathRefreshFailed { .. }
        | Error::RefreshBlockedByTransaction
        | Error::DaemonJobMissing { .. }
        | Error::RefreshConfigChanged
        | Error::RefreshPending { .. }
        | Error::LiveSessions { .. } => ErrorClass::Configuration,
        Error::DaemonNotReady { .. } | Error::Control { .. } => ErrorClass::Daemon,
        _ => ErrorClass::Runtime,
    }
}

fn hermes_error_class(error: &crate::hermes_integration::error::Error) -> ErrorClass {
    use crate::hermes_integration::error::Error;

    match error {
        Error::UnsafeTarget
        | Error::RelativePath
        | Error::InvalidProfile
        | Error::ReservedProfile
        | Error::UnsafePermissions
        | Error::UnsupportedPolicySchema
        | Error::InvalidPolicy
        | Error::InvalidCliPath
        | Error::WildcardConfirmationRequired
        | Error::UnsafePolicyPath
        | Error::InvalidHermesExecutable
        | Error::InvalidHermesRuntime
        | Error::UnsupportedHermes
        | Error::ConfirmationRequired
        | Error::PackageNotInstalled
        | Error::PackageNotSelected
        | Error::PackageRevoked => ErrorClass::Configuration,
        Error::Io { .. }
        | Error::InvalidAsset
        | Error::PackageRegistryUnreadable
        | Error::Collision
        | Error::InvalidMarker
        | Error::HermesCommand
        | Error::HermesTimeout
        | Error::HermesOutputLimit
        | Error::InvalidHermesState
        | Error::StagedValidation
        | Error::InstalledProbe
        | Error::RecoveryRequired
        | Error::TransactionBusy => ErrorClass::Runtime,
    }
}

/// Returns the stable machine-readable code of one Hermes integration failure.
pub(crate) fn hermes_error_code(error: &crate::hermes_integration::error::Error) -> &'static str {
    use crate::hermes_integration::error::Error;

    match error {
        Error::UnsafeTarget => "hermes_unsafe_target",
        Error::RelativePath => "hermes_absolute_path_required",
        Error::InvalidProfile => "hermes_invalid_profile",
        Error::ReservedProfile => "hermes_reserved_profile",
        Error::UnsafePermissions => "hermes_unsafe_permissions",
        Error::Io { .. } => "hermes_io_failed",
        Error::UnsupportedPolicySchema => "hermes_unsupported_policy_schema",
        Error::InvalidPolicy => "hermes_invalid_policy",
        Error::InvalidCliPath => "hermes_invalid_pohunek_binary",
        Error::WildcardConfirmationRequired => "hermes_wildcard_confirmation_required",
        Error::UnsafePolicyPath => "hermes_unsafe_policy_path",
        Error::InvalidAsset => "hermes_invalid_asset",
        Error::PackageNotInstalled => "hermes_package_not_installed",
        Error::PackageRegistryUnreadable => "hermes_package_registry_unreadable",
        Error::PackageNotSelected => "hermes_package_not_selected",
        Error::PackageRevoked => "hermes_package_revoked",
        Error::Collision => "hermes_plugin_collision",
        Error::InvalidMarker => "hermes_invalid_marker",
        Error::HermesCommand => "hermes_command_failed",
        Error::InvalidHermesExecutable => "hermes_invalid_executable",
        Error::InvalidHermesRuntime => "hermes_invalid_runtime",
        Error::HermesTimeout => "hermes_command_timeout",
        Error::HermesOutputLimit => "hermes_command_output_limit",
        Error::InvalidHermesState => "hermes_invalid_state",
        Error::UnsupportedHermes => "hermes_unsupported_version",
        Error::ConfirmationRequired => "hermes_modified_confirmation_required",
        Error::StagedValidation => "hermes_staged_validation_failed",
        Error::InstalledProbe => "hermes_installed_probe_failed",
        Error::RecoveryRequired => "hermes_recovery_required",
        Error::TransactionBusy => "hermes_transaction_busy",
    }
}

/// Human-readable error text: the message, then an optional `hint:` line.
///
/// Returned as a string (rather than printed inline) so it is unit-testable;
/// [`render`] writes it to stderr.
pub(crate) fn human_error_text(err: &CliError) -> String {
    // An answer the owner just gave needs one plain line, not an error.
    if matches!(
        err,
        CliError::StartDeclined(_) | CliError::QuestionCancelled(_)
    ) {
        return format!("{err}\n");
    }
    let mut text = format!("pohunek: {err}\n");
    let protocol = err.to_protocol_error();
    if let Some(holder) = protocol
        .details
        .as_ref()
        .and_then(|details| details.holder.as_ref())
    {
        let _ = writeln!(text, "the runtime id is served by package {holder}");
    }
    if let Some(exit) = protocol.details.and_then(|details| details.process_exit) {
        match (exit.exit_code, exit.signal) {
            (Some(code), _) => {
                let _ = writeln!(text, "the program exited with status {code}");
            }
            (None, Some(signal)) => {
                let _ = writeln!(text, "the program was ended by signal {signal}");
            }
            (None, None) => {}
        }
    }
    if let Some(hint) = err.recover_hint() {
        let _ = writeln!(text, "hint: {hint}");
    }
    text
}

/// The daemon's code for a path git opens no repository at.
const NOT_A_GIT_REPO_CODE: &str = "not_a_git_repo";
/// The code for an assistant launch whose host reports no capable runtime.
const NO_CAPABLE_AGENT_CODE: &str = "no_capable_agent";

/// `err` of a command that reached `host`, with the host in what its step says
/// to run: without it the command would change this machine.
pub(crate) fn for_host(err: CliError, host: &str) -> CliError {
    let mut protocol = err.to_protocol_error();
    // Whatever that daemon refused with, its step is one for its own host.
    let of_the_daemon = matches!(
        err,
        CliError::Client(SdkClientError::Protocol(_) | SdkClientError::RemoteProtocol { .. })
    );
    // These also come from the command line itself, about the same host.
    let about_the_host = matches!(
        protocol.code.as_str(),
        SANDBOX_REQUIRED_CODE
            | SANDBOX_UNAVAILABLE_CODE
            | NOT_A_GIT_REPO_CODE
            | NO_CAPABLE_AGENT_CODE
    );
    let Some(step) = protocol
        .recover
        .take()
        .filter(|_step| of_the_daemon || about_the_host)
    else {
        return err;
    };
    protocol.recover = Some(step_for_host(&step, host));
    CliError::Protocol(protocol)
}

/// The `pohunek` commands that act on the machine they run on.
const ACTS_WHERE_IT_RUNS: [&str; 8] = [
    "assistant",
    "daemon",
    "doctor",
    "integration",
    "plugin",
    "sandbox setup",
    "service",
    "setup",
];

/// Whether `command`, what follows `pohunek`, is one of them.
fn acts_where_it_runs(command: &str) -> bool {
    ACTS_WHERE_IT_RUNS.iter().any(|local| {
        command
            .strip_prefix(local)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    })
}

/// `step` with `host` at each command between backticks. A `pohunek` command
/// reaches the host with `--host`; one that acts where it runs, and a command
/// of another program, have to be run on it, which the words beside them say.
/// So has a step that takes root without backticks.
fn step_for_host(step: &str, host: &str) -> String {
    let there = format!(" on {host}");
    let other_there = format!("(on {host}) ");
    let parts: Vec<&str> = step.split('`').collect();
    let mut shown = String::new();
    for (index, part) in parts.iter().enumerate() {
        // The text between an odd and an even backtick is a command.
        if index % 2 == 0 {
            shown.push_str(part);
        } else if part
            .strip_prefix("pohunek ")
            .is_some_and(acts_where_it_runs)
        {
            let _ = write!(shown, "`{part}`");
            let said = step.contains("on that host")
                || parts
                    .get(index + 1)
                    .is_some_and(|after| after.starts_with(&there));
            if !said {
                shown.push_str(&there);
            }
        } else if let Some(command) = part.strip_prefix("pohunek ") {
            // A target written `host:session` or `host/session` reaches the
            // host by itself.
            if command.contains(&format!("{host}/")) || command.contains("--host ") {
                let _ = write!(shown, "`{part}`");
            } else {
                let _ = write!(shown, "`pohunek --host {host} {command}`");
            }
        } else if part.starts_with("git ") || part.starts_with("rm ") {
            if !shown.ends_with(&other_there) {
                shown.push_str(&other_there);
            }
            let _ = write!(shown, "`{part}`");
        } else {
            let _ = write!(shown, "`{part}`");
        }
    }
    if parts.len() == 1 && step.contains("sudo ") {
        return format!("on {host}: {shown}");
    }
    shown
}

/// Render a CLI error for the user.
///
/// Under `--json`, emits exactly one structured JSON document
/// (`{class, code, msg, recover?}`) to stdout so a script gets a single parseable
/// document and can branch on `code`. Otherwise writes a human message — plus any
/// recovery hint — to stderr. The caller exits non-zero either way.
pub(crate) fn render(err: &CliError, json: bool) {
    if json {
        print_json_error(&err.to_protocol_error());
    } else {
        eprint!("{}", human_error_text(err));
    }
}

/// Print a structured error document (`{class, code, msg, recover?}`) to stdout.
///
/// The single `--json` error sink: every JSON failure path (typed [`CliError`]
/// and clap usage errors alike) funnels through here so automation always
/// receives exactly one parseable document on stdout and nothing human leaks.
fn print_json_error(err: &ProtocolError) {
    match crate::commands::render_json_error(err) {
        Ok(doc) => print!("{doc}"),
        // Serializing our own typed error cannot fail in practice; fall back
        // to a minimal hand-built document rather than printing nothing.
        Err(_) => println!(
            "{}",
            serde_json::json!({
                "cli_version": env!("CARGO_PKG_VERSION"),
                "protocol": protocol::CLIENT_PROTOCOL_VERSIONS,
                "err": {
                    "class": "daemon",
                    "code": "serialize_failed",
                    "msg": "failed to serialize error"
                }
            })
        ),
    }
}

/// Process exit code for a CLI usage error.
///
/// Mirrors clap's own usage exit status (`2`) so that toggling `--json` changes
/// only the output *format*, never the exit code a script observes.
const CLI_USAGE_EXIT_CODE: u8 = 2;

/// Process exit statuses of `pohunek host command run`, one per `command_*`
/// error class.
///
/// The block 40..=54 is distinct from the generic failure (`1`), the usage error
/// (`2`). A status never carries the
/// program's own exit code: that travels in the `--json` error's
/// `details.process_exit`.
pub(crate) mod command_exit {
    /// The daemon does not implement `command.run`.
    pub(crate) const UNSUPPORTED: u8 = 40;
    /// No version of the package is installed.
    pub(crate) const PACKAGE_NOT_INSTALLED: u8 = 41;
    /// Versions are installed but none is selected.
    pub(crate) const NOT_SELECTED: u8 = 42;
    /// The selected version is disabled.
    pub(crate) const PACKAGE_DISABLED: u8 = 43;
    /// The selected version declares no command of that name.
    pub(crate) const NOT_DECLARED: u8 = 44;
    /// The command is not callable over the overlay.
    pub(crate) const NOT_EXPOSED: u8 = 45;
    /// The command already runs, or the host-wide limit is reached.
    pub(crate) const BUSY: u8 = 46;
    /// The program exited non-zero or was ended by a signal.
    pub(crate) const FAILED: u8 = 47;
    /// The deadline passed.
    pub(crate) const TIMED_OUT: u8 = 48;
    /// Stdout exceeded the cap.
    pub(crate) const OUTPUT_TOO_LARGE: u8 = 49;
    /// Stdout is not valid UTF-8.
    pub(crate) const OUTPUT_NOT_UTF8: u8 = 50;
    /// The command could not be run on the host.
    pub(crate) const UNAVAILABLE: u8 = 51;
    /// A `command_*` error code this build does not know, from a newer daemon.
    pub(crate) const UNRECOGNIZED: u8 = 52;
    /// The selected version declares no setup entry of that name.
    pub(crate) const SETUP_NOT_DECLARED: u8 = 53;
    /// The setup entry was asked for over the overlay or a relay path.
    pub(crate) const SETUP_NOT_LOCAL: u8 = 54;
}

/// The exit status of a `command.run` error, or `None` for any other error.
///
/// Every [`protocol::CommandErrorKind`] has its own status. A `command_*` code
/// no kind of this build carries exits [`command_exit::UNRECOGNIZED`], so a
/// script can tell a newer daemon's refusal from an unreachable host (`1`).
pub(crate) fn command_exit_code(error: &ProtocolError) -> Option<u8> {
    use protocol::CommandErrorKind as Kind;
    let known = Kind::ALL.into_iter().find(|kind| kind.code() == error.code);
    match known {
        Some(kind) => Some(command_kind_status(kind)),
        None => error
            .code
            .starts_with(COMMAND_CODE_PREFIX)
            .then_some(command_exit::UNRECOGNIZED),
    }
}

/// Prefix of every `command.run` error code.
const COMMAND_CODE_PREFIX: &str = "command_";

/// The status of `kind`; a kind added to the protocol later exits
/// [`command_exit::UNRECOGNIZED`] until it gets its own.
fn command_kind_status(kind: protocol::CommandErrorKind) -> u8 {
    use protocol::CommandErrorKind as Kind;
    match kind {
        Kind::Unsupported => command_exit::UNSUPPORTED,
        Kind::PackageNotInstalled => command_exit::PACKAGE_NOT_INSTALLED,
        Kind::NotSelected => command_exit::NOT_SELECTED,
        Kind::PackageDisabled => command_exit::PACKAGE_DISABLED,
        Kind::NotDeclared => command_exit::NOT_DECLARED,
        Kind::NotExposed => command_exit::NOT_EXPOSED,
        Kind::Busy => command_exit::BUSY,
        Kind::Failed => command_exit::FAILED,
        Kind::TimedOut => command_exit::TIMED_OUT,
        Kind::OutputTooLarge => command_exit::OUTPUT_TOO_LARGE,
        Kind::OutputNotUtf8 => command_exit::OUTPUT_NOT_UTF8,
        Kind::Unavailable => command_exit::UNAVAILABLE,
        Kind::SetupNotDeclared => command_exit::SETUP_NOT_DECLARED,
        Kind::SetupNotLocal => command_exit::SETUP_NOT_LOCAL,
        _ => command_exit::UNRECOGNIZED,
    }
}

/// Whether a raw argv requested `--json`.
///
/// `--json` is a per-command flag, so on a *successful* parse we read it from the
/// typed [`crate::Commands`]. But a clap parse failure aborts before a typed
/// `Cli` exists, yet we still want to honor `--json` when rendering that failure.
/// We therefore scan the raw arguments. Scanning stops at the `--` end-of-options
/// separator so a literal `--json` *value* (e.g. the text passed to `session
/// input`) is never mistaken for the flag.
pub(crate) fn args_request_json<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let json_flag = std::ffi::OsStr::new("--json");
    let end_of_opts = std::ffi::OsStr::new("--");
    args.into_iter()
        .skip(1) // argv[0] is the program name, never a flag.
        .take_while(|arg| arg.as_ref() != end_of_opts)
        .any(|arg| arg.as_ref() == json_flag)
}

/// Whether a clap error is a help/version *display*, not a usage failure.
///
/// `--help` and `--version` make clap return an `Err` whose kind is one of these;
/// clap prints them to stdout and exits 0. They are explicit, successful requests
/// and must never be rendered as an error document, even under `--json`.
fn clap_kind_is_display(kind: clap::error::ErrorKind) -> bool {
    matches!(
        kind,
        clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
    )
}

/// Map a clap argument-parse failure into the structured `{class, code, msg,
/// recover}` envelope.
///
/// A single stable `code` (`cli_usage`) lets a script branch on "I mis-invoked
/// the CLI" without string-matching the message; the specific problem (missing
/// argument, bad value, unknown command) stays in `msg`. The class is
/// `configuration` — a usage error is a client-side invocation problem, the same
/// family as [`CliError::MissingEnv`].
fn clap_error_to_protocol_error(err: &clap::Error) -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Configuration,
        "cli_usage",
        // clap's `color` feature is not enabled and `StyledStr`'s `Display` never
        // emits ANSI escapes, so this rendered message is plain text safe to
        // embed in JSON. Trim the trailing newline clap appends.
        err.render().to_string().trim_end().to_owned(),
        Some(
            "check the command syntax; run `pohunek --help` or `<command> --help` for usage"
                .to_owned(),
        ),
    )
}

/// The exit status of a failed command: the usage status for a mistake in how
/// the command was invoked, otherwise a plain failure.
pub(crate) fn failure_exit_code(error: &CliError) -> ExitCode {
    match error {
        CliError::Plugin(plugin) if plugin.is_usage() => ExitCode::from(CLI_USAGE_EXIT_CODE),
        CliError::PluginRun(run) if run.is_usage() => ExitCode::from(CLI_USAGE_EXIT_CODE),
        CliError::SetupHooksUnknown { .. } | CliError::DuplicateAgentOption { .. } => {
            ExitCode::from(CLI_USAGE_EXIT_CODE)
        }
        _ => ExitCode::FAILURE,
    }
}

/// Render a clap argument-parse failure, honoring `--json`.
///
/// `--help`/`--version` are delegated to clap unchanged (printed to stdout,
/// exit 0). A genuine usage error is emitted as a structured JSON document on
/// stdout under `--json` (exit [`CLI_USAGE_EXIT_CODE`]); otherwise it falls back
/// to clap's native human rendering (stderr, exit 2), so the human experience is
/// identical to a plain `Cli::parse()`. Returns the process exit code.
pub(crate) fn render_clap_error(err: &clap::Error, json: bool) -> ExitCode {
    if json && !clap_kind_is_display(err.kind()) {
        print_json_error(&clap_error_to_protocol_error(err));
        ExitCode::from(CLI_USAGE_EXIT_CODE)
    } else {
        // `clap::Error::exit` prints to the correct stream and never returns.
        err.exit()
    }
}

#[cfg(test)]
mod tests {
    use protocol::{ProtocolVersion, ProtocolVersionRange};

    use super::*;

    #[test]
    fn sdk_descriptor_exhaustion_renders_specific_non_daemon_hint() {
        let err = CliError::Client(
            pohunek_client::ClientError::ClientFileDescriptorsExhausted {
                socket: PathBuf::from("/run/pohunek/daemon.sock"),
                source: io::Error::from_raw_os_error(libc::EMFILE),
            },
        );

        let text = human_error_text(&err);

        assert!(text.contains("client process"), "text: {text}");
        assert!(text.contains("RLIMIT_NOFILE"), "text: {text}");
        assert!(!text.contains("daemon start"), "text: {text}");
    }

    #[test]
    fn human_error_renders_recover_hint_for_version_mismatch() {
        let err = CliError::Protocol(ProtocolError::version_mismatch(
            ProtocolVersionRange::new(
                ProtocolVersion::new(1).expect("valid version"),
                ProtocolVersion::new(1).expect("valid version"),
            )
            .expect("valid range"),
            ProtocolVersionRange::new(
                ProtocolVersion::new(2).expect("valid version"),
                ProtocolVersion::new(2).expect("valid version"),
            )
            .expect("valid range"),
        ));
        let text = human_error_text(&err);
        // Names both versions (from the message) and the upgrade hint.
        assert!(text.contains('1') && text.contains('2'), "text: {text}");
        assert!(text.contains("hint:"), "text: {text}");
        assert!(text.contains("upgrade"), "text: {text}");
    }
}
