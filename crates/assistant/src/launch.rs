//! Client-side assistant launch orchestration.
//!
//! Agent selection, knowledge materialization, prompt composition and the
//! `session.new` call shared by every pohunek client. The daemon only sees
//! ordinary protocol requests.

// Rust guideline compliant 2026-10-03

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use knowledge::{PromptContract, POHUNEK_VERSION};
use pohunek_client::{session_new_request_deadline, Client, ClientError, DEFAULT_REQUEST_TIMEOUT};
use protocol::{
    method, AssistantMaterializeParams, AssistantMaterializeResult, ConceptIntent, ConceptMeta,
    HostCapabilities, ProtocolError, RuntimeRef, SessionInfo, SessionNewParams, SessionNewResult,
};
use serde::Serialize;

use crate::{
    connect_client, runtime_is_assistant_capable, AssistantError, ConnectionOptions, HostConfig,
    HostTransport,
};

/// Assistant launch intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    Setup,
    Project,
    Update,
    Debug,
    Help,
}

impl Intent {
    /// Return the stable lowercase label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Setup => "setup",
            Self::Project => "project",
            Self::Update => "update",
            Self::Debug => "debug",
            Self::Help => "help",
        }
    }

    const fn as_concept_intent(self) -> ConceptIntent {
        match self {
            Self::Setup => ConceptIntent::Setup,
            Self::Project => ConceptIntent::Project,
            Self::Update => ConceptIntent::Update,
            Self::Debug => ConceptIntent::Debug,
            Self::Help => ConceptIntent::Help,
        }
    }
}

impl std::fmt::Display for Intent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Inputs for preparing and launching an assistant session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchParams {
    pub intent: Intent,
    pub request: Option<String>,
    pub agent: Option<String>,
    pub project: Option<String>,
    pub repo: Option<PathBuf>,
    pub branch: Option<String>,
    pub base_branch: Option<String>,
    pub branch_source: Option<protocol::BranchSource>,
    pub on_diverged: Option<protocol::OnDiverged>,
    pub cols: u16,
    pub rows: u16,
    pub no_snapshot: bool,
    pub auto_started_daemon: bool,
    /// Local assistant working directory the session starts in. `Some` for
    /// local launches (`<data_dir>/assistant`, ensured by the launcher);
    /// `None` for remote launches, which keep the target rule.
    pub workdir: Option<PathBuf>,
    /// Caller-chosen idempotency key of the launch, to resume an earlier launch
    /// whose outcome was unknown. `None` lets a daemon that supports keys get a
    /// generated one.
    pub request_id: Option<String>,
}

/// Materialized assistant knowledge description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeInfo {
    pub bundle_path: Option<String>,
    pub snapshot_path: String,
    pub version: String,
    /// Version of the daemon that serves the bundle.
    pub daemon_version: String,
    /// The version the serving daemon's verified stored index lists for
    /// its own core, or why it lists none; `None` from a daemon that
    /// predates the listing.
    pub listed: Option<protocol::AssistantListing>,
    pub label: &'static str,
}

/// Prepared prompt and session parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedLaunch {
    pub intent: Intent,
    pub selection: AgentSelection,
    pub knowledge: KnowledgeInfo,
    pub prompt: String,
    pub session_params: SessionNewParams,
    pub snapshot_included: bool,
    pub auto_started_daemon: bool,
}

/// Assistant metadata returned with a launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchMeta {
    pub intent: Intent,
    pub agent: String,
    pub knowledge_bundle_version: String,
    /// Version of the daemon that serves the bundle.
    pub daemon_version: String,
    /// The version the serving daemon's verified stored index lists for
    /// its own core, or why it lists none; `None` from a daemon that
    /// predates the listing.
    pub listed: Option<protocol::AssistantListing>,
    pub snapshot_included: bool,
    pub auto_started_daemon: bool,
    pub knowledge: &'static str,
}

/// Result of starting an assistant session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchResult {
    pub session: SessionInfo,
    pub applied_input: Option<bool>,
    pub worktree_source: Option<protocol::WorktreeSource>,
    /// The daemon answered with a session an earlier attempt of the same
    /// request had created, so no new session exists.
    pub replayed: bool,
    pub assistant: LaunchMeta,
}

/// Selected assistant agent runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSelection {
    pub name: String,
    pub reason: String,
}

/// Agents preferred for assistant sessions.
///
/// A user profile named `pohunek-assistant` is intentionally first so the
/// operator can specialize the assistant without changing launch code.
const RANKED_AGENTS: [&str; 4] = ["pohunek-assistant", "codex", "claude", "hermes"];

/// Resolve which agent should run the assistant.
///
/// An explicit choice is rejected when the host reports its version policy as
/// refusing it; other explicit names remain daemon-authoritative for profile
/// resolution and launch validation.
/// Automatic choices must be available supported non-shell runtimes.
///
/// # Errors
///
/// Returns [`ProtocolError::no_capable_agent`] when no available non-shell
/// runtime is reported by the host.
pub fn select_agent(
    capabilities: &HostCapabilities,
    requested: Option<&str>,
) -> Result<AgentSelection, ProtocolError> {
    if let Some(agent) = requested {
        if explicit_agent_is_allowed(capabilities, agent) {
            return Ok(AgentSelection {
                name: agent.to_owned(),
                reason: "selected explicitly".to_owned(),
            });
        }

        return Err(ProtocolError::no_capable_agent());
    }

    for candidate in RANKED_AGENTS {
        if is_assistant_runtime(capabilities, candidate) {
            return Ok(AgentSelection {
                name: candidate.to_owned(),
                reason: format!("highest-ranked available runtime ({candidate})"),
            });
        }
    }

    if let Some(runtime) = capabilities
        .runtimes
        .iter()
        .find(|runtime| is_assistant_runtime(capabilities, &runtime.agent))
    {
        return Ok(AgentSelection {
            name: runtime.agent.clone(),
            reason: format!("available host runtime ({})", runtime.agent),
        });
    }

    Err(ProtocolError::no_capable_agent())
}

/// Prepare an assistant launch without starting the session.
///
/// # Errors
///
/// Returns [`AssistantError`] when target validation, host inspection, snapshot
/// materialization, read preflight, or prompt construction fails.
pub async fn prepare_with_options(
    config: &HostConfig,
    params: LaunchParams,
    options: ConnectionOptions,
) -> Result<PreparedLaunch, AssistantError> {
    validate_target(config, &params)?;
    let mut client = connect_client(config, options).await?;
    let capabilities = fetch_capabilities(&mut client).await?;
    if params.branch_source.is_some() && !capabilities.session_new_branch_source_supported {
        return Err(protocol::ProtocolError::new(
            protocol::ErrorClass::Configuration,
            "session_new_branch_source_unsupported",
            format!(
                "host's daemon {} does not advertise `session_new_branch_source_supported`: \
                 --from-remote needs a daemon that advertises it; no session was created",
                capabilities.daemon_version
            ),
            Some(
                "update and restart the pohunek daemon on that host, or start without --from-remote"
                    .to_owned(),
            ),
        )
        .into());
    }
    let client_request_id = launch_request_id(config, &capabilities, params.request_id.as_deref())?;
    let selection = select_agent(&capabilities, params.agent.as_deref())?;
    let (snapshot, orientation) = if params.no_snapshot {
        skipped_snapshot(config, &params, &selection.name)
    } else {
        collect_snapshot(config, &mut client, &params, &selection.name)
    };

    let materialized = materialize(
        &mut client,
        &snapshot,
        client_request_id.as_deref(),
        is_remote(config),
    )
    .await?;
    let context_package_digest = context_pin(&capabilities, &materialized)?;
    let contract = prompt_contract(&materialized)?;
    let prompt = compose(&ComposeParams {
        contract: &contract,
        intent: params.intent,
        request: params.request.as_deref(),
        concepts: &materialized.concepts,
        bundle_path: &materialized.bundle_path,
        snapshot_path: &materialized.snapshot_path,
        orientation: &orientation,
        version: &materialized.version,
    });
    let knowledge = KnowledgeInfo {
        bundle_path: Some(materialized.bundle_path.clone()),
        snapshot_path: materialized.snapshot_path.clone(),
        version: materialized.version.clone(),
        daemon_version: capabilities.daemon_version.clone(),
        listed: materialized.listed,
        label: "materialized",
    };

    let session_params = SessionNewParams {
        client_request_id,
        agent: selection.name.clone(),
        name: None,
        cwd: params.workdir.clone(),
        cols: params.cols,
        rows: params.rows,
        project: params.project,
        repo: params.repo,
        branch: params.branch,
        base_branch: params.base_branch,
        input: Some(prompt.clone()),
        extended_input_ready_wait: None,
        branch_source: params.branch_source,
        on_diverged: params.on_diverged,
        input_ack_timeout_ms: None,
        metadata: std::collections::BTreeMap::new(),
        secret_env: protocol::SessionSecretEnv::default(),
        context_package_digest,
        fetch_ref: None,
        agent_options: std::collections::BTreeMap::new(),
        skip_repo_hooks: false,
        sandbox: false,
        sandbox_login: None,
    };

    Ok(PreparedLaunch {
        intent: params.intent,
        selection,
        knowledge,
        prompt,
        session_params,
        snapshot_included: !params.no_snapshot,
        auto_started_daemon: params.auto_started_daemon,
    })
}

/// Start an already prepared assistant launch.
///
/// # Errors
///
/// Returns [`AssistantError`] when `session.new` fails.
pub async fn start_prepared_with_options(
    config: &HostConfig,
    prepared: PreparedLaunch,
    options: ConnectionOptions,
) -> Result<LaunchResult, AssistantError> {
    start_prepared_asking(config, prepared, options, false).await
}

/// [`start_prepared_with_options`] for a caller that shows the owner the
/// repository hook scripts without an answer: with `ask_repo_hooks` such a
/// launch fails with `hook_answer_needed` before anything is made.
///
/// # Errors
///
/// As [`start_prepared_with_options`].
pub async fn start_prepared_asking(
    config: &HostConfig,
    prepared: PreparedLaunch,
    options: ConnectionOptions,
    ask_repo_hooks: bool,
) -> Result<LaunchResult, AssistantError> {
    let result = create_session(config, &prepared.session_params, options, ask_repo_hooks).await?;

    Ok(LaunchResult {
        session: result.session,
        applied_input: result.applied_input,
        worktree_source: result.worktree_source,
        replayed: result.replayed == Some(true),
        assistant: LaunchMeta {
            intent: prepared.intent,
            agent: prepared.selection.name,
            knowledge_bundle_version: prepared.knowledge.version,
            daemon_version: prepared.knowledge.daemon_version,
            listed: prepared.knowledge.listed.clone(),
            snapshot_included: prepared.snapshot_included,
            auto_started_daemon: prepared.auto_started_daemon,
            knowledge: prepared.knowledge.label,
        },
    })
}

/// Sends `session.new`, once without a key and at most twice with one.
///
/// A keyed request is safe to repeat: the daemon answers a repeat with the
/// session the first one created, with `session_request_in_progress` while it
/// is still being created, or creates it when the first never arrived. One
/// budget `D` (the explicit request timeout, or the dedicated creation budget)
/// is measured from the first send. The first attempt gets `D` minus a reserve
/// of [`DEFAULT_REQUEST_TIMEOUT`] (at most half of `D`), the retry what remains,
/// and each attempt as a whole (connections, capability check and request) is
/// bounded by its share, so the two never exceed `D`. Only an unanswered attempt
/// is retried; a typed daemon error is final.
async fn create_session(
    config: &HostConfig,
    params: &SessionNewParams,
    options: ConnectionOptions,
    ask: bool,
) -> Result<SessionNewResult, AssistantError> {
    let Some(request_id) = params.client_request_id.as_deref() else {
        return attempt(config, params, options, ask).await;
    };
    let resume = ResumeHint { request_id };
    let started = tokio::time::Instant::now();
    let deadline = session_new_request_deadline(params, options.request_timeout);
    let reserve = DEFAULT_REQUEST_TIMEOUT.min(deadline / 2);
    let first = bounded_attempt(
        config,
        params,
        options,
        ask,
        deadline.saturating_sub(reserve),
    )
    .await;
    let unanswered = match first {
        Ok(result) => return Ok(result),
        Err(error) if outcome_unknown(&error) => error,
        Err(error) => return Err(resume.name(error)),
    };
    let remaining = deadline.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return Err(resume.name(unanswered));
    }
    bounded_attempt(config, params, options, ask, remaining)
        .await
        .map_err(|error| resume.name(error))
}

/// One attempt that ends within `limit`, connections included.
async fn bounded_attempt(
    config: &HostConfig,
    params: &SessionNewParams,
    options: ConnectionOptions,
    ask: bool,
    limit: Duration,
) -> Result<SessionNewResult, AssistantError> {
    let attempted = tokio::time::timeout(
        limit,
        attempt(config, params, options.with_request_timeout(limit), ask),
    )
    .await;
    attempted.unwrap_or_else(|_elapsed| {
        Err(AssistantError::Client(ClientError::RequestTimeout {
            host: is_remote(config).then(|| host_label(config)),
            timeout: limit,
        }))
    })
}

/// One `session.new` on a fresh connection.
async fn attempt(
    config: &HostConfig,
    params: &SessionNewParams,
    options: ConnectionOptions,
    ask: bool,
) -> Result<SessionNewResult, AssistantError> {
    let mut client = connect_client(config, options).await?;
    Ok(client.session_new_asking(params.clone(), ask).await?)
}

/// Whether `error` leaves it unknown that the daemon handled the request: a
/// deadline, a connection that failed or dropped, or a reply that cannot be
/// read. A keyed request is safe to repeat in each of these cases.
const fn outcome_unknown(error: &AssistantError) -> bool {
    matches!(
        error,
        AssistantError::Client(
            ClientError::RequestTimeout { .. }
                | ClientError::Framing(_)
                | ClientError::Io(_)
                | ClientError::Json(_)
                | ClientError::DaemonUnreachable { .. }
                | ClientError::HostUnreachable { .. }
                | ClientError::RemoteDaemonUnavailable { .. }
        )
    )
}

/// Typed `session.new` errors that can be returned after the session was
/// recorded, so the caller may need the request id to get it back.
const RECORDED_CODES: [&str; 2] = [
    "session_request_in_progress",
    "session_runtime_reconnecting",
];

/// How a launch that carried a request id tells its caller to get the session
/// back.
struct ResumeHint<'a> {
    request_id: &'a str,
}

impl ResumeHint<'_> {
    /// `error` with the request id in its message and a way to get the session
    /// back in its recovery. A typed daemon error keeps its own recovery first.
    fn name(&self, error: AssistantError) -> AssistantError {
        let unknown = outcome_unknown(&error);
        let mut error = match error {
            AssistantError::Client(source) => source.to_protocol_error(),
            AssistantError::Protocol(source) => source,
            other => return other,
        };
        error.msg = format!("{} (request id `{}`)", error.msg, self.request_id);
        let resume = self.recover_text();
        let recorded = RECORDED_CODES.contains(&error.code.as_str());
        error.recover = match (unknown, recorded, error.recover.take()) {
            (true, _, Some(own)) => Some(format!(
                "{own}; if the daemon created the session anyway, {resume}"
            )),
            (false, true, Some(own)) => Some(format!("{own}; to get the session back, {resume}")),
            (true, _, None) | (false, true, None) => {
                Some(format!("the daemon may have created the session: {resume}"))
            }
            (false, false, own) => own,
        };
        AssistantError::Protocol(error)
    }

    fn recover_text(&self) -> String {
        let id = self.request_id;
        format!(
            "rerun the same command with `--request-id {id}` to get it back (the daemon \
             answers with the same session, or with `session_request_in_progress` while it \
             is still being created); the request, target and `--meta` flags and the agent \
             must be unchanged"
        )
    }
}

/// The idempotency key the launch sends, or `None` for a daemon that cannot
/// honor one.
///
/// A caller key is checked against the daemon's capability, since an old daemon
/// would drop it silently. Without one, a daemon that supports keys gets a
/// generated key so a lost reply can be retried safely.
fn launch_request_id(
    config: &HostConfig,
    capabilities: &HostCapabilities,
    requested: Option<&str>,
) -> Result<Option<String>, AssistantError> {
    if let Some(id) = requested {
        if !protocol::is_valid_client_request_id(id) {
            return Err(ProtocolError::bad_request(
                "request id must be 1 to 128 bytes of A-Z, a-z, 0-9, '.', '_', ':' or '-'",
            )
            .into());
        }
        if !capabilities.session_new_request_id_supported {
            let host = is_remote(config).then(|| host_label(config));
            return Err(ProtocolError::session_new_request_id_unsupported(host.as_deref()).into());
        }
        return Ok(Some(id.to_owned()));
    }
    if !capabilities.session_new_request_id_supported {
        return Ok(None);
    }
    generated_request_id().map(Some)
}

/// `asst-` and 128 random bits as 32 lowercase hex digits.
fn generated_request_id() -> Result<String, AssistantError> {
    let mut bytes = [0_u8; 16];
    getrandom::getrandom(&mut bytes).map_err(|error| {
        AssistantError::Protocol(ProtocolError::new(
            protocol::ErrorClass::Runtime,
            "assistant_launch_failed",
            format!("cannot generate a request id: {error}"),
            None,
        ))
    })?;
    let mut id = String::from("asst-");
    for byte in bytes {
        write!(id, "{byte:02x}").expect("writing to a String cannot fail");
    }
    Ok(id)
}

/// Prepare and start an assistant session.
///
/// # Errors
///
/// Returns [`AssistantError`] when preparation or `session.new` fails.
pub async fn launch_with_options(
    config: &HostConfig,
    params: LaunchParams,
    options: ConnectionOptions,
) -> Result<LaunchResult, AssistantError> {
    let prepared = prepare_with_options(config, params, options).await?;
    start_prepared_with_options(config, prepared, options).await
}

fn is_assistant_runtime(capabilities: &HostCapabilities, agent: &str) -> bool {
    capabilities
        .runtimes
        .iter()
        .any(|runtime| runtime.agent == agent && runtime_is_assistant_capable(runtime))
}

fn explicit_agent_is_allowed(capabilities: &HostCapabilities, agent: &str) -> bool {
    let Some(runtime) = capabilities
        .runtimes
        .iter()
        .find(|runtime| runtime.agent == agent)
    else {
        return true;
    };
    // A refused version policy or a historical base is decided by the host's
    // report; every other case stays with the daemon's own launch checks.
    // A forward-compatible untested release launches (#2917).
    (runtime.supported != Some(false) || runtime.version_untested)
        && !matches!(runtime.agent_base.as_ref(), Some(RuntimeRef::Historical(_)))
}

fn validate_target(config: &HostConfig, params: &LaunchParams) -> Result<(), AssistantError> {
    if !is_remote(config) {
        return Ok(());
    }
    let host = host_label(config);
    if params.project.is_none() && params.repo.is_none() {
        return Err(AssistantError::RemoteAssistantTargetRequired { host });
    }
    Ok(())
}

fn is_remote(config: &HostConfig) -> bool {
    !matches!(config.transport, HostTransport::Local { .. })
}

fn host_label(config: &HostConfig) -> String {
    match &config.transport {
        HostTransport::Local { .. } => "local".to_owned(),
        HostTransport::Remote { host, .. } | HostTransport::Pinned { host, .. } => host.clone(),
        HostTransport::Tcp { .. } => config.id.as_str().to_owned(),
    }
}

/// The digest the session pins for the files it reads by path, or `None` when
/// the host does not advertise `session_new_context_pin_supported` (its
/// `session.new` would drop the field and leave the files unpinned).
///
/// # Errors
///
/// Returns `materialization_failed` when a pin-capable host reports a
/// `content_hash` that is not a package digest, because the launch would
/// otherwise run unpinned without saying so.
fn context_pin(
    capabilities: &HostCapabilities,
    materialized: &AssistantMaterializeResult,
) -> Result<Option<protocol::PackageDigest>, AssistantError> {
    if !capabilities.session_new_context_pin_supported {
        return Ok(None);
    }
    protocol::PackageDigest::parse(&materialized.content_hash)
        .map(Some)
        .map_err(|error| {
            ProtocolError::materialization_failed("assistant package digest", &error.to_string())
                .into()
        })
}

async fn fetch_capabilities(client: &mut Client) -> Result<HostCapabilities, AssistantError> {
    Ok(client.call::<method::HostInspect>(()).await?)
}

/// Asks the daemon to resolve the assistant context package and persist the
/// launch snapshot, and checks that the files are readable where this process
/// runs when the daemon is local.
async fn materialize(
    client: &mut Client,
    snapshot: &str,
    request_id: Option<&str>,
    remote: bool,
) -> Result<AssistantMaterializeResult, AssistantError> {
    let result = materialize_remote(client, snapshot, request_id).await?;
    preflight_read_access(&result.bundle_path, &result.snapshot_path, remote)?;
    Ok(result)
}

async fn materialize_remote(
    client: &mut Client,
    snapshot: &str,
    request_id: Option<&str>,
) -> Result<AssistantMaterializeResult, AssistantError> {
    let params = AssistantMaterializeParams {
        snapshot: snapshot.to_owned(),
        request_id: request_id.map(ToOwned::to_owned),
    };
    let result = client
        .call::<method::AssistantMaterialize>(params)
        .await
        .map_err(map_assistant_method_error)?;
    Ok(result)
}

fn map_assistant_method_error(err: pohunek_client::ClientError) -> pohunek_client::ClientError {
    match err {
        pohunek_client::ClientError::Protocol(source) if source.code == "method_not_found" => {
            pohunek_client::ClientError::Protocol(ProtocolError::assistant_method_unsupported(
                method::ASSISTANT_MATERIALIZE,
            ))
        }
        pohunek_client::ClientError::RemoteProtocol { host, source }
            if source.code == "method_not_found" =>
        {
            pohunek_client::ClientError::RemoteProtocol {
                host,
                source: ProtocolError::assistant_method_unsupported(method::ASSISTANT_MATERIALIZE),
            }
        }
        other => other,
    }
}

fn preflight_read_access(
    bundle_path: &str,
    snapshot_path: &str,
    remote: bool,
) -> Result<(), AssistantError> {
    if remote {
        return Ok(());
    }

    let bundle_index = Path::new(bundle_path).join("index.md");
    check_readable(
        &bundle_index,
        "materialized knowledge bundle is not readable",
    )?;
    check_readable(
        Path::new(snapshot_path),
        "materialized snapshot is not readable",
    )?;
    Ok(())
}

fn check_readable(path: &Path, constraint: &str) -> Result<(), AssistantError> {
    match std::fs::File::open(path) {
        Ok(_) => Ok(()),
        Err(err) => Err(ProtocolError::agent_cannot_read_bundle(
            &path.display().to_string(),
            &format!("{constraint}: {err}"),
        )
        .into()),
    }
}

#[derive(Debug, Serialize)]
struct Snapshot {
    assistant: SnapshotAssistant,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
struct SnapshotAssistant {
    intent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_request: Option<String>,
    selected_host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    selected_project: Option<String>,
    selected_agent: String,
    auto_started_daemon: bool,
    pohunek_version: String,
    snapshot_collected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SnapshotOrientation {
    project: String,
    agent: String,
}

fn collect_snapshot(
    config: &HostConfig,
    _client: &mut Client,
    params: &LaunchParams,
    selected_agent: &str,
) -> (String, SnapshotOrientation) {
    let snapshot = Snapshot {
        assistant: SnapshotAssistant {
            intent: params.intent.as_str().to_owned(),
            user_request: params.request.clone(),
            selected_host: host_label(config),
            selected_project: params.project.clone(),
            selected_agent: selected_agent.to_owned(),
            auto_started_daemon: params.auto_started_daemon,
            pohunek_version: POHUNEK_VERSION.to_owned(),
            snapshot_collected: true,
        },
        warnings: Vec::new(),
    };
    let orientation = SnapshotOrientation {
        project: params
            .project
            .clone()
            .unwrap_or_else(|| "(none)".to_owned()),
        agent: selected_agent.to_owned(),
    };
    (serialize_snapshot(&snapshot), orientation)
}

fn skipped_snapshot(
    config: &HostConfig,
    params: &LaunchParams,
    selected_agent: &str,
) -> (String, SnapshotOrientation) {
    let snapshot = Snapshot {
        assistant: SnapshotAssistant {
            intent: params.intent.as_str().to_owned(),
            user_request: params.request.clone(),
            selected_host: host_label(config),
            selected_project: params.project.clone(),
            selected_agent: selected_agent.to_owned(),
            auto_started_daemon: params.auto_started_daemon,
            pohunek_version: POHUNEK_VERSION.to_owned(),
            snapshot_collected: false,
        },
        warnings: vec!["snapshot collection skipped (--no-snapshot)".to_owned()],
    };
    let orientation = SnapshotOrientation {
        project: params
            .project
            .clone()
            .unwrap_or_else(|| "(none)".to_owned()),
        agent: selected_agent.to_owned(),
    };
    (serialize_snapshot(&snapshot), orientation)
}

fn serialize_snapshot(snapshot: &Snapshot) -> String {
    serde_json::to_string_pretty(snapshot)
        .unwrap_or_else(|_| "{\"warnings\":[\"snapshot serialization failed\"]}".to_owned())
}

struct ComposeParams<'a> {
    contract: &'a knowledge::PromptContract,
    intent: Intent,
    request: Option<&'a str>,
    concepts: &'a [ConceptMeta],
    bundle_path: &'a str,
    snapshot_path: &'a str,
    orientation: &'a SnapshotOrientation,
    version: &'a str,
}

/// The prompt contract the daemon read from the assistant context package.
fn prompt_contract(result: &AssistantMaterializeResult) -> Result<PromptContract, AssistantError> {
    if result.prompt_contract.is_empty() {
        return Err(ProtocolError::assistant_daemon_outdated().into());
    }
    PromptContract::parse(&result.prompt_contract)
        .map_err(|error| contract_error(&error.to_string()))
}

fn contract_error(reason: &str) -> AssistantError {
    ProtocolError::materialization_failed("assistant prompt contract", reason).into()
}

fn write_contract_safety(prompt: &mut String, contract: &knowledge::PromptContract) {
    let _ = writeln!(prompt, "## Safety");
    for rule in &contract.safety {
        let _ = writeln!(prompt, "- {rule}");
    }
    let _ = writeln!(prompt);
}

fn compose(params: &ComposeParams<'_>) -> String {
    let mut prompt = String::with_capacity(2048);

    let _ = writeln!(prompt, "# Pohunek Assistant\n");
    let _ = writeln!(prompt, "## Mission");
    let _ = writeln!(
        prompt,
        "You are the universal assistant for configuring, updating, troubleshooting, and \
         explaining pohunek (knowledge package version {}).\n",
        params.version
    );
    write_contract_safety(&mut prompt, params.contract);
    let _ = writeln!(prompt, "## User Intent");
    let _ = writeln!(prompt, "intent: {}", params.intent.as_str());
    let _ = writeln!(
        prompt,
        "request: {}\n",
        params.request.unwrap_or("(none — orient and offer help)")
    );
    let _ = writeln!(prompt, "## Your Knowledge Base");
    let _ = writeln!(prompt, "Directory: {}\n", params.bundle_path);
    let _ = writeln!(prompt, "## Navigation");
    for (number, step) in params.contract.navigation.iter().enumerate() {
        let _ = writeln!(prompt, "{}. {step}", number + 1);
    }
    let _ = writeln!(prompt);
    let _ = writeln!(
        prompt,
        "## Relevant Concepts (intent: {})",
        params.intent.as_str()
    );
    write_toc(&mut prompt, params.intent, params.concepts);
    let _ = writeln!(prompt);
    write_snapshot_section(&mut prompt, params.orientation, params.snapshot_path);
    let _ = writeln!(prompt, "## Source Map");
    let _ = writeln!(prompt, "{}/assistant/source-map.md\n", params.bundle_path);
    let _ = write!(
        prompt,
        "Follow the navigation steps, take the next concrete action, and verify changes."
    );

    prompt
}

fn write_snapshot_section(
    prompt: &mut String,
    orientation: &SnapshotOrientation,
    snapshot_path: &str,
) {
    let _ = writeln!(prompt, "## Launch Snapshot");
    let _ = writeln!(
        prompt,
        "Orientation: project={}, agent={}",
        orientation.project, orientation.agent
    );
    let _ = writeln!(prompt, "Full file: {snapshot_path}\n");
}

fn write_toc(prompt: &mut String, intent: Intent, concepts: &[ConceptMeta]) {
    let wanted = intent.as_concept_intent();
    let mut listed = 0usize;
    for concept in concepts {
        if concept
            .intents
            .as_ref()
            .is_some_and(|intents| intents.contains(&wanted))
        {
            let _ = writeln!(prompt, "- {} — {}", concept.id, concept.description);
            listed += 1;
        }
    }

    if listed == 0 {
        for concept in concepts {
            let _ = writeln!(prompt, "- {} — {}", concept.id, concept.description);
        }
    }
}
