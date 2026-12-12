//! Round-trip serialize/deserialize tests and version-negotiation tests for the
//! control protocol (milestone 1 checkpoint: "round-trip serde unit tests pass").

use std::{collections::BTreeMap, path::PathBuf};

use proptest::prelude::*;
use protocol::{
    event, method, negotiate, ActivityRevision, AgentActivity, AgentRuntime, AgentStateEvent,
    ApprovalKeyReference, AssistantListing, AssistantMaterializeParams, AssistantMaterializeResult,
    AttachHeader, BackgroundItem, BackgroundKind, BackgroundRevision, BackgroundStatus,
    BlockedKind, ConceptDeprecation, ConceptIntent, ConceptMeta, ConceptType, CwdSource,
    DaemonDoctorResult, DetectionRegionKind, DetectionRegionPreview, DoctorCheck, DoctorReport,
    DoctorStatus, EnrollmentInfo, EnrollmentRevision, EnrollmentStatus, ErrorClass, Event,
    ExpectedPin, HostApprovalSignature, HostCapabilities, HostGovernanceStatus, HostHookScripts,
    HostId, HostOwner, IntegrationAgentDoctor, IntegrationAgentStatus, IntegrationDoctorParams,
    IntegrationDoctorResult, IntegrationFinding, IntegrationFindingCode,
    IntegrationFindingSeverity, IntegrationInstallState, IntegrationRecovery,
    IntegrationUninstallState, NotificationCreateParams, NotificationCreateResult,
    NotificationCreatedEvent, NotificationDeletedEvent, NotificationId, NotificationKind,
    NotificationListParams, NotificationRecord, NotificationSeverity, NotificationSource,
    NotificationStatus, NotificationUpdatedEvent, ObservationParamsError, OutputOffset,
    OwnerRevision, PackageBindProfileParams, PackageBindStatus, PackageFault, PackageFindingKind,
    PackageInstallStatus, PackageOrigin, PackageSelectionBlockReason, PackageTrust, PrincipalId,
    ProcessStartIdentity, ProfileAudience, ProjectSource, ProposalExpiry, ProposalId,
    ProposalNonce, ProtocolError, ProtocolVersion, ProtocolVersionRange, ProviderKind,
    QuarantineReason, RecoveryNoteState, RelayId, ReportSequence, Request, Response,
    RuntimeGeneration, RuntimeId, RuntimeInventoryEntry, RuntimeInventoryStatus, RuntimeRef,
    RuntimeState, ScreenModelId, SessionAttachResult, SessionBackground, SessionCapabilities,
    SessionDetachParams, SessionDetachResult, SessionDetectionParams, SessionDetectionResult,
    SessionId, SessionInfo, SessionInputParams, SessionInputResult, SessionInputWait,
    SessionListFilter, SessionListParams, SessionNewParams, SessionOutputGap, SessionOutputParams,
    SessionOutputResult, SessionReadFormat, SessionReadParams, SessionReadResult,
    SessionReadSource, SessionReleaseAgentParams, SessionReleaseAgentResult, SessionRemoveResult,
    SessionReportAgentParams, SessionReportAgentResult, SessionReportNativeIdParams,
    SessionReportNativeIdResult, SessionResizeParams, SessionResizeResult, SessionResumeParams,
    SessionRetentionCandidate, SessionRetentionHold, SessionRetentionReason, SessionRuntime,
    SessionRuntimeIdentity, SessionScreenParams, SessionScreenResult, SessionSecretEnv,
    SessionSetMetadataParams, SessionSetMetadataResult, SessionState, SessionStopResult,
    SessionWaitParams, SessionWaitReason, SessionWaitResult, SessionWaitTurnReason, SessionWarning,
    SessionWarningKind, ShareSuspensionIntent, SignedTransferOutcome, StateSource, SubagentInfo,
    SubagentLifecycle, SubagentRevision, TeamId, TerminalCursor, TerminalDimensions,
    TerminalWatermark, TransferCoordinates, TransferOutcomeCandidate, TransferOutcomeId,
    TransferProposal, UnconfirmedProcess, GOVERNANCE_ID_PAYLOAD_BYTES, MAX_CONTROL_LINE_BYTES,
    MAX_REQUEST_ID_BYTES, MAX_SESSION_ID_BYTES, MAX_SESSION_INPUT_BYTES, MAX_SESSION_OUTPUT_BYTES,
    MAX_SESSION_READ_LINES, MAX_SESSION_SCREEN_RESPONSE_BYTES, MAX_SESSION_SECRET_ENV_ENTRIES,
    MAX_SESSION_SECRET_ENV_VALUE_BYTES, MAX_SESSION_WAIT_MS, MAX_WORKER_INSTANCE_ID_BYTES,
    OBSERVATION_RESPONSE_ENVELOPE_HEADROOM_BYTES, PROTOCOL_VERSION,
    SESSION_OUTPUT_METADATA_HEADROOM_BYTES,
};
use serde_json::{json, Value};

/// Serialize a value to a single JSON line, then parse it back.
fn line_roundtrip<T>(value: &T) -> T
where
    T: serde::Serialize + serde::de::DeserializeOwned,
{
    let line = serde_json::to_string(value).expect("serialize");
    assert!(
        !line.contains('\n'),
        "wire form must be a single line (newline-delimited framing): {line}"
    );
    serde_json::from_str(&line).expect("deserialize")
}

fn metadata(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

fn governance_id(prefix: &str) -> String {
    format!("{prefix}{}", "A".repeat(GOVERNANCE_ID_PAYLOAD_BYTES))
}

#[expect(
    clippy::too_many_arguments,
    reason = "the helper varies independent output invariants in focused tests"
)]
fn output_result(
    session_id: String,
    worker_instance_id: String,
    data_base64: String,
    history_start: u64,
    start: u64,
    next: u64,
    runtime_end: u64,
    gap: Option<SessionOutputGap>,
    has_more: bool,
) -> Result<SessionOutputResult, ObservationParamsError> {
    SessionOutputResult::new(
        SessionId(session_id),
        SessionRuntimeIdentity::new(worker_instance_id, RuntimeGeneration::new(1))?,
        OutputOffset::new(history_start),
        OutputOffset::new(start),
        OutputOffset::new(next),
        OutputOffset::new(runtime_end),
        data_base64,
        gap,
        has_more,
        false,
    )
}

fn running_shell_session(exit_code: Option<i32>) -> SessionInfo {
    SessionInfo {
        blocked_kind: None,
        agent_error: None,
        activity_epoch: None,
        activity_revision: None,
        spawned_by: None,
        attention_isolated_by: None,
        name: None,
        id: SessionId("s-42".to_owned()),
        external: Some(false),
        capabilities: SessionCapabilities::default(),
        agent: "shell".to_owned(),
        agent_base: RuntimeRef::shell(),
        agent_display_name: None,
        cwd: PathBuf::from("/workspace/project"),
        cwd_source: Some(CwdSource::Launch),
        pid: 4242,
        runtime: None,
        cols: 120,
        rows: 40,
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
        created_at: "2026-06-17T10:00:00Z".to_owned(),
        updated_at: "2026-06-17T10:01:00Z".to_owned(),
        ended_at: None,
        exit_code,
        agent_options: std::collections::BTreeMap::new(),
        skip_repo_hooks: false,
        initial_input: None,
        recovery_note: None,
    }
}

fn notification_source() -> NotificationSource {
    NotificationSource {
        provider: "codex".to_owned(),
        provider_event: "PermissionRequest".to_owned(),
        host_local_source_id: "hook-42".to_owned(),
    }
}

fn notification_record() -> NotificationRecord {
    NotificationRecord {
        id: NotificationId("n-42".to_owned()),
        source: notification_source(),
        kind: NotificationKind::ApprovalRequired,
        severity: NotificationSeverity::ActionRequired,
        status: NotificationStatus::Unread,
        title: "Approval required".to_owned(),
        body: "Codex is waiting for a tool approval.".to_owned(),
        metadata: BTreeMap::new(),
        created_at: "2026-07-03T09:00:00Z".to_owned(),
        session_id: None,
        agent_kind: None,
        source_id: None,
        dedupe_key: None,
        project_id: None,
        read_at: None,
        acked_at: None,
        archived_at: None,
        deleted_at: None,
        superseded_by: None,
        turn_started_at: None,
        turn_duration_ms: None,
        session_metadata: BTreeMap::new(),
        hook_admitted: false,
    }
}

#[test]
fn runtime_ref_json_shape_roundtrips() {
    let cases = [
        (RuntimeRef::shell(), json!("shell")),
        (RuntimeRef::codex(), json!("codex")),
        (RuntimeRef::claude(), json!("claude")),
        (RuntimeRef::hermes(), json!("hermes")),
    ];

    for (agent, expected) in cases {
        let value = serde_json::to_value(&agent).expect("serialize agent");
        assert_eq!(value, expected);

        let back = line_roundtrip(&agent);
        assert_eq!(back, agent);
    }
}

#[test]
fn grammar_valid_runtime_ref_roundtrips_as_an_id() {
    let agent: RuntimeRef = serde_json::from_value(json!("future-agent")).expect("deserialize");
    assert_eq!(
        agent,
        RuntimeRef::Id(RuntimeId::parse("future-agent").unwrap())
    );
    assert_eq!(
        serde_json::to_value(&agent).expect("serialize"),
        json!("future-agent")
    );
}

#[test]
fn public_enum_string_helpers_match_wire_shapes() {
    macro_rules! assert_wire_label {
        ($value:expr, $label:literal) => {{
            let value = $value;
            assert_eq!(value.as_str(), $label);
            assert_eq!(
                serde_json::to_value(&value).expect("serialize enum"),
                json!($label)
            );
        }};
    }

    assert_wire_label!(ProjectSource::Auto, "auto");
    assert_wire_label!(ProjectSource::Manual, "manual");
    assert_wire_label!(SessionState::Starting, "starting");
    assert_wire_label!(SessionState::Running, "running");
    assert_wire_label!(SessionState::Stopped, "stopped");
    assert_wire_label!(SessionState::Done, "done");
    assert_wire_label!(SessionState::Failed, "failed");
    assert_wire_label!(AgentActivity::Working, "working");
    assert_wire_label!(AgentActivity::Blocked, "blocked");
    assert_wire_label!(AgentActivity::Idle, "idle");
    assert_wire_label!(DoctorStatus::Ok, "ok");
    assert_wire_label!(DoctorStatus::Warn, "warn");
    assert_wire_label!(DoctorStatus::Fail, "fail");
    assert_wire_label!(ProviderKind::LinearIssue, "linear_issue");
    assert_wire_label!(ProviderKind::GithubPr, "github_pr");
    assert_wire_label!(ProviderKind::None, "none");
    assert_wire_label!(CwdSource::Launch, "launch");
    assert_wire_label!(CwdSource::Procwatch, "procwatch");
    assert_wire_label!(CwdSource::Osc7, "osc7");
}

#[test]
fn notification_kind_json_shape_roundtrips() {
    let cases = [
        (NotificationKind::AgentBlocked, json!("agent_blocked")),
        (
            NotificationKind::ApprovalRequired,
            json!("approval_required"),
        ),
        (NotificationKind::TurnCompleted, json!("turn_completed")),
        (NotificationKind::SessionFinished, json!("session_finished")),
        (NotificationKind::Error, json!("error")),
        (NotificationKind::System, json!("system")),
    ];

    for (kind, expected) in cases {
        let value = serde_json::to_value(kind).expect("serialize notification kind");
        assert_eq!(value, expected);

        let back = line_roundtrip(&kind);
        assert_eq!(back, kind);
        assert_eq!(kind.as_str(), expected.as_str().expect("string label"));
    }
}

#[test]
fn notification_severity_json_shape_roundtrips() {
    let cases = [
        (NotificationSeverity::Info, json!("info")),
        (NotificationSeverity::Success, json!("success")),
        (NotificationSeverity::Warning, json!("warning")),
        (NotificationSeverity::Error, json!("error")),
        (
            NotificationSeverity::ActionRequired,
            json!("action_required"),
        ),
    ];

    for (severity, expected) in cases {
        let value = serde_json::to_value(severity).expect("serialize notification severity");
        assert_eq!(value, expected);

        let back = line_roundtrip(&severity);
        assert_eq!(back, severity);
        assert_eq!(severity.as_str(), expected.as_str().expect("string label"));
    }
}

#[test]
fn notification_status_json_shape_roundtrips() {
    let cases = [
        (NotificationStatus::Unread, json!("unread")),
        (NotificationStatus::Read, json!("read")),
        (NotificationStatus::Acknowledged, json!("acknowledged")),
        (NotificationStatus::Archived, json!("archived")),
        (NotificationStatus::Deleted, json!("deleted")),
    ];

    for (status, expected) in cases {
        let value = serde_json::to_value(status).expect("serialize notification status");
        assert_eq!(value, expected);

        let back = line_roundtrip(&status);
        assert_eq!(back, status);
        assert_eq!(status.as_str(), expected.as_str().expect("string label"));
    }
}

#[test]
fn notification_record_json_shape_roundtrips() {
    let record = notification_record();

    let value = serde_json::to_value(&record).expect("serialize notification record");
    assert_eq!(
        value,
        json!({
            "id": "n-42",
            "source": {
                "provider": "codex",
                "provider_event": "PermissionRequest",
                "host_local_source_id": "hook-42"
            },
            "kind": "approval_required",
            "severity": "action_required",
            "status": "unread",
            "title": "Approval required",
            "body": "Codex is waiting for a tool approval.",
            "created_at": "2026-07-03T09:00:00Z"
        })
    );

    let back = line_roundtrip(&record);
    assert_eq!(back, record);
}

#[test]
fn notification_record_metadata_roundtrips_when_present() {
    let mut record = notification_record();
    record.metadata = metadata(&[("provider", "codex"), ("reason", "approval")]);

    let value = serde_json::to_value(&record).expect("serialize notification record");
    assert_eq!(
        value["metadata"],
        json!({
            "provider": "codex",
            "reason": "approval"
        })
    );

    let back = line_roundtrip(&record);
    assert_eq!(back, record);
}

#[test]
fn notification_create_params_json_shape_roundtrips() {
    let params = NotificationCreateParams {
        source: notification_source(),
        kind: NotificationKind::ApprovalRequired,
        severity: NotificationSeverity::ActionRequired,
        title: "Approval required".to_owned(),
        body: "Codex is waiting for a tool approval.".to_owned(),
        session_id: Some(SessionId("s-42".to_owned())),
        agent_kind: Some(RuntimeRef::codex()),
        source_id: Some("provider-event-7".to_owned()),
        dedupe_key: None,
        project_id: Some("p-42".to_owned()),
        metadata: BTreeMap::new(),
        retryable_admission: false,
    };

    let value = serde_json::to_value(&params).expect("serialize notification create params");
    assert_eq!(
        value,
        json!({
            "source": {
                "provider": "codex",
                "provider_event": "PermissionRequest",
                "host_local_source_id": "hook-42"
            },
            "kind": "approval_required",
            "severity": "action_required",
            "title": "Approval required",
            "body": "Codex is waiting for a tool approval.",
            "session_id": "s-42",
            "agent_kind": "codex",
            "source_id": "provider-event-7",
            "project_id": "p-42"
        })
    );

    let back = line_roundtrip(&params);
    assert_eq!(back, params);

    let waiting = SessionInputParams {
        session_id: SessionId("s-42".to_owned()),
        text: "write tests first".to_owned(),
        wait: Some(SessionInputWait {
            until: Some(vec![AgentActivity::Idle, AgentActivity::Blocked]),
            timeout_ms: Some(MAX_SESSION_WAIT_MS),
            allow_prompt_accepted: None,
        }),
    };
    let value = serde_json::to_value(&waiting).expect("serialize waiting input params");
    assert_eq!(
        value,
        json!({
            "session_id": "s-42",
            "text": "write tests first",
            "wait": {
                "until": ["idle", "blocked"],
                "timeout_ms": 8000
            }
        })
    );
    assert_eq!(line_roundtrip(&waiting), waiting);

    let opted_in = SessionInputParams {
        session_id: SessionId("s-42".to_owned()),
        text: "write tests first".to_owned(),
        wait: Some(SessionInputWait {
            until: Some(vec![AgentActivity::Working]),
            timeout_ms: None,
            allow_prompt_accepted: Some(true),
        }),
    };
    assert_eq!(
        serde_json::to_value(&opted_in).expect("serialize opted-in input params")["wait"],
        json!({ "until": ["working"], "allow_prompt_accepted": true })
    );
    assert_eq!(line_roundtrip(&opted_in), opted_in);

    let absent_until: SessionInputParams = serde_json::from_value(json!({
        "session_id": "s-42",
        "text": "write tests first",
        "wait": { "timeout_ms": 1000 }
    }))
    .expect("absent wait targets use the serde default");
    assert_eq!(
        absent_until.wait.expect("wait contract").until,
        None,
        "the SDK layer normalizes absent targets before sending"
    );

    let overflow = json!({
        "session_id": "s-42",
        "text": "write tests first",
        "wait": { "until": ["idle"], "timeout_ms": 4_294_967_296_u64 }
    });
    serde_json::from_value::<SessionInputParams>(overflow)
        .expect_err("input wait timeout must stay bounded to an unsigned 32-bit integer");
}

#[test]
fn notification_create_params_metadata_roundtrips_when_present() {
    let params = NotificationCreateParams {
        source: notification_source(),
        kind: NotificationKind::ApprovalRequired,
        severity: NotificationSeverity::ActionRequired,
        title: "Approval required".to_owned(),
        body: "Codex is waiting for a tool approval.".to_owned(),
        session_id: Some(SessionId("s-42".to_owned())),
        agent_kind: Some(RuntimeRef::codex()),
        source_id: Some("provider-event-7".to_owned()),
        dedupe_key: None,
        project_id: Some("p-42".to_owned()),
        metadata: metadata(&[("provider", "codex"), ("reason", "approval")]),
        retryable_admission: false,
    };

    let value = serde_json::to_value(&params).expect("serialize notification create params");
    assert_eq!(
        value["metadata"],
        json!({
            "provider": "codex",
            "reason": "approval"
        })
    );

    let back = line_roundtrip(&params);
    assert_eq!(back, params);
}

#[test]
fn notification_create_params_carries_source_independent_dedupe_key() {
    let params = NotificationCreateParams {
        source: notification_source(),
        kind: NotificationKind::AgentBlocked,
        severity: NotificationSeverity::Warning,
        title: "Agent blocked".to_owned(),
        body: "The agent is waiting for input.".to_owned(),
        session_id: Some(SessionId("s-42".to_owned())),
        agent_kind: Some(RuntimeRef::codex()),
        source_id: Some("provider-event-7".to_owned()),
        dedupe_key: Some("attention:s-42:approval".to_owned()),
        project_id: Some("p-42".to_owned()),
        metadata: BTreeMap::new(),
        retryable_admission: false,
    };

    let value = serde_json::to_value(&params).expect("serialize notification create params");
    assert_eq!(value["dedupe_key"], json!("attention:s-42:approval"));

    let back = line_roundtrip(&params);
    assert_eq!(back.dedupe_key.as_deref(), Some("attention:s-42:approval"));
}

#[test]
fn notification_create_result_can_return_existing_record() {
    let result = NotificationCreateResult {
        created: false,
        record: notification_record(),
    };

    let value = serde_json::to_value(&result).expect("serialize notification create result");
    assert_eq!(value["created"], json!(false));
    assert_eq!(value["record"]["id"], json!("n-42"));

    let back = line_roundtrip(&result);
    assert_eq!(back, result);
}

#[test]
fn notification_list_params_json_shape_roundtrips() {
    let params = NotificationListParams {
        status: Some(NotificationStatus::Unread),
        kind: Some(NotificationKind::ApprovalRequired),
        severity: Some(NotificationSeverity::ActionRequired),
        provider: Some("codex".to_owned()),
        session_id: Some(SessionId("s-42".to_owned())),
        created_after: Some("2026-07-03T08:00:00Z".to_owned()),
        created_before: Some("2026-07-03T10:00:00Z".to_owned()),
        limit: Some(50),
        cursor: Some("page-2".to_owned()),
    };

    let value = serde_json::to_value(&params).expect("serialize notification list params");
    assert_eq!(
        value,
        json!({
            "status": "unread",
            "kind": "approval_required",
            "severity": "action_required",
            "provider": "codex",
            "session_id": "s-42",
            "created_after": "2026-07-03T08:00:00Z",
            "created_before": "2026-07-03T10:00:00Z",
            "limit": 50,
            "cursor": "page-2"
        })
    );

    let back = line_roundtrip(&params);
    assert_eq!(back, params);
}

#[test]
fn notification_created_event_carries_record_in_flattened_payload() {
    let event = Event::new(
        PROTOCOL_VERSION,
        event::NOTIFICATION_CREATED,
        serde_json::to_value(NotificationCreatedEvent {
            record: notification_record(),
        })
        .expect("serialize notification created event"),
    )
    .expect("valid event");

    let back = line_roundtrip(&event);
    assert_eq!(event, back);
    assert_eq!(back.event(), event::NOTIFICATION_CREATED);

    let value = serde_json::to_value(&event).expect("serialize event");
    assert_eq!(value["event"], json!("notification_created"));
    assert_eq!(value["record"]["id"], json!("n-42"));
    assert!(
        !value
            .as_object()
            .expect("event object")
            .contains_key("payload"),
        "event payload fields must be flattened: {value}"
    );
}

#[test]
fn notification_updated_event_carries_record_in_flattened_payload() {
    let mut record = notification_record();
    record.status = NotificationStatus::Acknowledged;
    record.acked_at = Some("2026-07-03T09:05:00Z".to_owned());

    let event = Event::new(
        PROTOCOL_VERSION,
        event::NOTIFICATION_UPDATED,
        serde_json::to_value(NotificationUpdatedEvent { record })
            .expect("serialize notification updated event"),
    )
    .expect("valid event");

    let back = line_roundtrip(&event);
    assert_eq!(event, back);
    assert_eq!(back.event(), event::NOTIFICATION_UPDATED);

    let value = serde_json::to_value(&event).expect("serialize event");
    assert_eq!(value["event"], json!("notification_updated"));
    assert_eq!(value["record"]["status"], json!("acknowledged"));
    assert!(
        !value
            .as_object()
            .expect("event object")
            .contains_key("payload"),
        "event payload fields must be flattened: {value}"
    );
}

#[test]
fn notification_deleted_event_carries_id_in_flattened_payload() {
    let event = Event::new(
        PROTOCOL_VERSION,
        event::NOTIFICATION_DELETED,
        serde_json::to_value(NotificationDeletedEvent {
            notification_id: NotificationId("n-42".to_owned()),
        })
        .expect("serialize notification deleted event"),
    )
    .expect("valid event");

    let back = line_roundtrip(&event);
    assert_eq!(event, back);
    assert_eq!(back.event(), event::NOTIFICATION_DELETED);

    let value = serde_json::to_value(&event).expect("serialize event");
    assert_eq!(
        value,
        json!({
            "v": PROTOCOL_VERSION,
            "event": "notification_deleted",
            "notification_id": "n-42"
        })
    );
    assert!(
        !value
            .as_object()
            .expect("event object")
            .contains_key("payload"),
        "event payload fields must be flattened: {value}"
    );
}

#[test]
fn session_new_params_json_shape_roundtrips() {
    let params = SessionNewParams {
        client_request_id: None,
        agent: "shell".to_owned(),
        name: None,
        cwd: Some(PathBuf::from("/workspace/project")),
        cols: 120,
        rows: 40,
        project: None,
        repo: None,
        branch: None,
        base_branch: None,
        input: None,
        extended_input_ready_wait: None,
        branch_source: None,
        on_diverged: None,
        input_ack_timeout_ms: None,
        metadata: BTreeMap::new(),
        secret_env: protocol::SessionSecretEnv::default(),
        context_package_digest: None,
        fetch_ref: None,
        agent_options: std::collections::BTreeMap::new(),
        skip_repo_hooks: false,
    };

    let value = serde_json::to_value(&params).expect("serialize params");
    assert_eq!(
        value,
        json!({
            "agent": "shell",
            "cwd": "/workspace/project",
            "cols": 120,
            "rows": 40
        })
    );

    let back = line_roundtrip(&params);
    assert_eq!(back, params);
}

#[test]
fn session_new_params_roundtrips_with_metadata() {
    let params = SessionNewParams {
        client_request_id: None,
        agent: "shell".to_owned(),
        name: None,
        cwd: Some(PathBuf::from("/workspace/project")),
        cols: 120,
        rows: 40,
        project: None,
        repo: None,
        branch: None,
        base_branch: None,
        input: None,
        extended_input_ready_wait: None,
        branch_source: None,
        on_diverged: None,
        input_ack_timeout_ms: None,
        metadata: metadata(&[("owner", "cli"), ("ticket", "DMD-1356")]),
        secret_env: protocol::SessionSecretEnv::default(),
        context_package_digest: None,
        fetch_ref: None,
        agent_options: std::collections::BTreeMap::new(),
        skip_repo_hooks: false,
    };

    let value = serde_json::to_value(&params).expect("serialize params");
    assert_eq!(
        value,
        json!({
            "agent": "shell",
            "cwd": "/workspace/project",
            "cols": 120,
            "rows": 40,
            "metadata": {
                "owner": "cli",
                "ticket": "DMD-1356"
            }
        })
    );

    let back = line_roundtrip(&params);
    assert_eq!(back, params);
}

#[test]
fn session_new_params_roundtrips_with_worktree_fields() {
    let params = SessionNewParams {
        client_request_id: None,
        agent: "claude".to_owned(),
        name: None,
        cwd: None,
        cols: 80,
        rows: 24,
        project: None,
        repo: Some(PathBuf::from("/workspace/project")),
        branch: Some("feature/login".to_owned()),
        base_branch: Some("main".to_owned()),
        input: None,
        extended_input_ready_wait: None,
        branch_source: None,
        on_diverged: None,
        input_ack_timeout_ms: None,
        metadata: BTreeMap::new(),
        secret_env: protocol::SessionSecretEnv::default(),
        context_package_digest: None,
        fetch_ref: None,
        agent_options: std::collections::BTreeMap::new(),
        skip_repo_hooks: false,
    };

    let value = serde_json::to_value(&params).expect("serialize params");
    assert_eq!(
        value,
        json!({
            "agent": "claude",
            "cols": 80,
            "rows": 24,
            "repo": "/workspace/project",
            "branch": "feature/login",
            "base_branch": "main"
        })
    );

    let back = line_roundtrip(&params);
    assert_eq!(back, params);
}

#[test]
fn session_initial_input_drop_roundtrips_every_reason() {
    for reason in [
        protocol::SessionInitialInputDrop::DaemonRestart,
        protocol::SessionInitialInputDrop::SessionStopped,
        protocol::SessionInitialInputDrop::SessionExited,
        protocol::SessionInitialInputDrop::DeliveryFailed,
    ] {
        let info = protocol::SessionInitialInput {
            state: protocol::SessionInitialInputState::Dropped,
            reason: Some(reason),
        };
        let value = serde_json::to_value(info).expect("serialize initial input");
        assert_eq!(
            value,
            serde_json::json!({
                "state": "dropped",
                "reason": value["reason"],
            }),
            "the drop reason serializes as snake_case: {reason:?}"
        );
        let back: protocol::SessionInitialInput =
            serde_json::from_value(value).expect("deserialize initial input");
        assert_eq!(back, info);
    }
}

#[test]
fn session_new_params_roundtrips_with_initial_input() {
    let params = SessionNewParams {
        client_request_id: None,
        agent: "shell".to_owned(),
        name: None,
        cwd: Some(PathBuf::from("/workspace/project")),
        cols: 120,
        rows: 40,
        project: None,
        repo: None,
        branch: None,
        base_branch: None,
        input: Some("run tests".to_owned()),
        extended_input_ready_wait: None,
        branch_source: None,
        on_diverged: None,
        input_ack_timeout_ms: None,
        metadata: BTreeMap::new(),
        secret_env: protocol::SessionSecretEnv::default(),
        context_package_digest: None,
        fetch_ref: None,
        agent_options: std::collections::BTreeMap::new(),
        skip_repo_hooks: false,
    };

    let value = serde_json::to_value(&params).expect("serialize params");
    assert_eq!(
        value,
        json!({
            "agent": "shell",
            "cwd": "/workspace/project",
            "cols": 120,
            "rows": 40,
            "input": "run tests"
        })
    );

    let back = line_roundtrip(&params);
    assert_eq!(back, params);
}

#[test]
fn session_new_params_roundtrips_with_fetch_ref() {
    let params = SessionNewParams {
        client_request_id: None,
        agent: "claude".to_owned(),
        name: None,
        cwd: None,
        cols: 80,
        rows: 24,
        project: None,
        repo: Some(PathBuf::from("/workspace/project")),
        branch: Some("feature/pr-42".to_owned()),
        base_branch: None,
        input: None,
        extended_input_ready_wait: None,
        branch_source: None,
        on_diverged: None,
        input_ack_timeout_ms: None,
        metadata: BTreeMap::new(),
        secret_env: protocol::SessionSecretEnv::default(),
        context_package_digest: None,
        fetch_ref: Some(protocol::FetchRefRequest {
            source_ref: "refs/pull/42/head".to_owned(),
            commit: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        }),
        agent_options: std::collections::BTreeMap::new(),
        skip_repo_hooks: false,
    };

    let value = serde_json::to_value(&params).expect("serialize params");
    assert_eq!(
        value,
        json!({
            "agent": "claude",
            "cols": 80,
            "rows": 24,
            "repo": "/workspace/project",
            "branch": "feature/pr-42",
            "fetch_ref": {
                "source_ref": "refs/pull/42/head",
                "commit": "0123456789abcdef0123456789abcdef01234567"
            }
        })
    );

    let back = line_roundtrip(&params);
    assert_eq!(back, params);
}

#[test]
fn session_new_result_roundtrips_with_fetched_ref() {
    let result: protocol::SessionNewResult = serde_json::from_value(json!({
        "id": "s-1", "agent": "shell", "agent_base": "shell",
        "capabilities": {"fork": false, "resume": false},
        "cwd": "/work", "pid": 1, "state": "running", "state_source": "process",
        "cols": 80, "rows": 24,
        "created_at": "2026-11-01T00:00:00Z", "updated_at": "2026-11-01T00:00:01Z",
        "fetched_ref": {
            "ref": "refs/pohunek/sessions/s-1/fetched",
            "source_ref": "refs/pull/42/head",
            "commit": "0123456789abcdef0123456789abcdef01234567"
        }
    }))
    .expect("a result with fetched_ref");
    let fetched = result.fetched_ref.as_ref().expect("fetched_ref present");
    assert_eq!(fetched.fetched_ref, "refs/pohunek/sessions/s-1/fetched");
    assert_eq!(fetched.source_ref, "refs/pull/42/head");
    assert_eq!(fetched.commit, "0123456789abcdef0123456789abcdef01234567");

    let back = line_roundtrip(&result);
    assert_eq!(back, result);
}

#[test]
fn session_resume_params_accept_the_bare_id_and_the_object_form() {
    let bare: SessionResumeParams = serde_json::from_value(json!("s-42")).expect("bare id");
    assert_eq!(bare.session_id(), &SessionId("s-42".to_owned()));
    assert!(!bare.accept_profile_change());
    assert_eq!(
        serde_json::to_value(&bare).expect("serialize"),
        json!("s-42"),
        "a bare id serializes back as a bare id"
    );

    let accepted: SessionResumeParams =
        serde_json::from_value(json!({"session_id": "s-42", "accept_profile_change": true}))
            .expect("object form");
    assert_eq!(accepted.session_id(), &SessionId("s-42".to_owned()));
    assert!(accepted.accept_profile_change());
    assert_eq!(line_roundtrip(&accepted), accepted);

    let without_flag: SessionResumeParams =
        serde_json::from_value(json!({"session_id": "s-42"})).expect("object without the flag");
    assert!(!without_flag.accept_profile_change());

    assert_eq!(
        SessionResumeParams::new(SessionId("s-42".to_owned()), false),
        bare
    );
    assert_eq!(
        SessionResumeParams::new(SessionId("s-42".to_owned()), true),
        accepted
    );
}

#[test]
fn session_resume_params_carry_the_recovery_note_opt_out() {
    let opted_out: SessionResumeParams = serde_json::from_value(json!({
        "session_id": "s-42",
        "recovery_note": false
    }))
    .expect("object with the opt-out");
    assert_eq!(opted_out.recovery_note(), Some(false));
    assert!(!opted_out.accept_profile_change());
    assert_eq!(line_roundtrip(&opted_out), opted_out);

    let opted_in: SessionResumeParams = serde_json::from_value(json!({
        "session_id": "s-42",
        "recovery_note": true
    }))
    .expect("object with the opt-in");
    assert_eq!(opted_in.recovery_note(), Some(true));

    let absent: SessionResumeParams =
        serde_json::from_value(json!({"session_id": "s-42"})).expect("object without a decision");
    assert_eq!(absent.recovery_note(), None);

    assert_eq!(
        serde_json::to_value(SessionResumeParams::new_with_recovery_note(
            SessionId("s-42".to_owned()),
            false,
            None
        ))
        .expect("serialize"),
        json!("s-42"),
        "no decision keeps the bare id shape"
    );
    assert_eq!(
        SessionResumeParams::new_with_recovery_note(
            SessionId("s-42".to_owned()),
            false,
            Some(false)
        ),
        opted_out
    );
    assert_eq!(
        SessionResumeParams::new(SessionId("s-42".to_owned()), true).recovery_note(),
        None,
        "accepting a profile change decides nothing about the note"
    );
}

#[test]
fn recovery_note_state_speaks_the_wire_words() {
    for state in [
        RecoveryNoteState::Pending,
        RecoveryNoteState::Prefilled,
        RecoveryNoteState::Submitted,
        RecoveryNoteState::Blocked,
        RecoveryNoteState::NotReady,
        RecoveryNoteState::Disabled,
        RecoveryNoteState::TemplateInvalid,
        RecoveryNoteState::Refused,
        RecoveryNoteState::Failed,
    ] {
        let wire = json!(state.as_str());
        assert_eq!(serde_json::to_value(state).expect("serialize"), wire);
        assert_eq!(
            serde_json::from_value::<RecoveryNoteState>(wire.clone()).expect("decode"),
            state,
            "{wire} must decode back to the same state"
        );
    }

    assert_eq!(
        RecoveryNoteState::Unknown.as_str(),
        "unknown",
        "the fallback serializes under its own word"
    );
    assert!(
        serde_json::from_value::<RecoveryNoteState>(json!("a_state_from_a_newer_daemon")).is_err(),
        "a plain decode (the daemon's) rejects a state it does not know"
    );
    assert_eq!(
        protocol::tolerant::from_value::<RecoveryNoteState>(json!("a_state_from_a_newer_daemon"))
            .expect("a client tolerates a state it does not know"),
        RecoveryNoteState::Unknown
    );
}

#[test]
fn session_info_carries_the_recovery_note_state_only_when_present() {
    let mut info = running_shell_session(None);
    let absent = serde_json::to_value(&info).expect("serialize without a note");
    assert!(
        absent.get("recovery_note").is_none(),
        "a session that did not recover from a loss carries no note: {absent}"
    );

    info.recovery_note = Some(RecoveryNoteState::Pending);
    let pending = serde_json::to_value(&info).expect("serialize with a note");
    assert_eq!(pending["recovery_note"], json!("pending"));
    assert_eq!(
        serde_json::from_value::<SessionInfo>(pending).expect("decode"),
        info
    );

    info.recovery_note = Some(RecoveryNoteState::Submitted);
    assert_eq!(
        serde_json::to_value(&info).expect("serialize")["recovery_note"],
        json!("submitted")
    );
}

#[test]
fn session_resume_params_reject_a_malformed_shape() {
    for malformed in [
        json!(42),
        json!({"accept_profile_change": true}),
        json!(null),
    ] {
        assert!(
            serde_json::from_value::<SessionResumeParams>(malformed.clone()).is_err(),
            "{malformed}"
        );
    }
}

#[test]
fn session_list_params_roundtrips_with_filters() {
    let params = SessionListParams {
        filters: vec![
            SessionListFilter::State(SessionState::Running),
            SessionListFilter::Agent("codex".to_owned()),
            SessionListFilter::Activity(AgentActivity::Blocked),
            SessionListFilter::Id("s-42".to_owned()),
        ],
        ..SessionListParams::default()
    };

    let value = serde_json::to_value(&params).expect("serialize params");
    assert_eq!(
        value,
        json!({
            "filters": [
                { "key": "state", "value": "running" },
                { "key": "agent", "value": "codex" },
                { "key": "activity", "value": "blocked" },
                { "key": "id", "value": "s-42" }
            ]
        })
    );

    let back = line_roundtrip(&params);
    assert_eq!(back, params);
}

#[test]
fn session_list_params_omits_empty_filters() {
    let params = SessionListParams::default();

    let value = serde_json::to_value(&params).expect("serialize params");
    assert_eq!(value, json!({}));

    let back = line_roundtrip(&params);
    assert_eq!(back, params);
}

#[test]
fn session_list_filter_unknown_key_is_a_deserialization_error() {
    // An unknown filter key must fail to deserialize (the adjacently-tagged enum
    // rejects it), so the daemon answers with a typed usage error rather than
    // silently dropping the filter and returning every session.
    let value = json!({ "filters": [{ "key": "cwd", "value": "/workspace" }] });
    assert!(
        serde_json::from_value::<SessionListParams>(value).is_err(),
        "an unknown filter key must be a deserialization error, not a dropped filter"
    );
}

#[test]
fn session_list_filter_bad_value_is_a_deserialization_error() {
    // A known key with a value outside the closed enum (here an invalid state)
    // must also fail to deserialize, not match nothing silently.
    let value = json!({ "filters": [{ "key": "state", "value": "paused" }] });
    assert!(
        serde_json::from_value::<SessionListParams>(value).is_err(),
        "an out-of-range filter value must be a deserialization error"
    );
}

#[test]
fn session_info_json_shape_roundtrips_with_activity() {
    let info = SessionInfo {
        activity: Some(AgentActivity::Working),
        ..running_shell_session(None)
    };

    let value = serde_json::to_value(&info).expect("serialize session info");
    assert_eq!(
        value,
        json!({
            "id": "s-42",
            "external": false,
            "agent": "shell",
            "agent_base": "shell",
            "capabilities": {"resume": false, "fork": false},
            "cwd": "/workspace/project",
            "cwd_source": "launch",
            "pid": 4242,
            "cols": 120,
            "rows": 40,
            "state": "running",
            "state_source": "process",
            "activity": "working",
            "created_at": "2026-06-17T10:00:00Z",
            "updated_at": "2026-06-17T10:01:00Z"
        })
    );

    let back = line_roundtrip(&info);
    assert_eq!(back, info);
}

#[test]
fn session_info_json_shape_roundtrips_with_activity_cursor() {
    let info = SessionInfo {
        activity_epoch: Some("d-epoch-1".to_owned()),
        activity_revision: Some(ActivityRevision::new(7)),
        ..running_shell_session(None)
    };

    let value = serde_json::to_value(&info).expect("serialize session info");
    assert_eq!(
        value,
        json!({
            "id": "s-42",
            "external": false,
            "agent": "shell",
            "agent_base": "shell",
            "capabilities": {"resume": false, "fork": false},
            "cwd": "/workspace/project",
            "cwd_source": "launch",
            "pid": 4242,
            "cols": 120,
            "rows": 40,
            "state": "running",
            "state_source": "process",
            "activity_epoch": "d-epoch-1",
            "activity_revision": "7",
            "created_at": "2026-06-17T10:00:00Z",
            "updated_at": "2026-06-17T10:01:00Z"
        })
    );
    let back = line_roundtrip(&info);
    assert_eq!(back, info);

    // A peer that predates the cursor decodes without it.
    let mut bare = value;
    for key in ["activity_epoch", "activity_revision"] {
        bare.as_object_mut()
            .expect("session info object")
            .remove(key);
    }
    let decoded: SessionInfo = serde_json::from_value(bare).expect("decode session info");
    assert_eq!(decoded.activity_epoch, None);
    assert_eq!(decoded.activity_revision, None);
}

#[test]
fn session_info_orders_buffered_agent_state_against_its_activity_cursor() {
    let seed_runtime = || protocol::SessionRuntime {
        state: protocol::RuntimeState::Live,
        runtime_generation: RuntimeGeneration::new(3),
        worker_id: Some("w-1".to_owned()),
        worker_instance_id: Some("runtime-42".to_owned()),
        started_at: None,
        last_connected_at: None,
        loss_reason: None,
        exit: None,
        loss_cause: None,
        loss_detected_at: None,
        loss_group: None,
        generation_recorded: None,
    };
    let event =
        |epoch: Option<&str>, revision: Option<u64>, runtime: Option<SessionRuntimeIdentity>| {
            AgentStateEvent {
                session_id: SessionId("s-42".to_owned()),
                activity: AgentActivity::Working,
                source: StateSource::Report,
                blocked_kind: None,
                agent_error: None,
                fallback: None,
                runtime,
                activity_epoch: epoch.map(str::to_owned),
                revision: revision.map(ActivityRevision::new),
            }
        };
    let seed_identity = || {
        SessionRuntimeIdentity::new("runtime-42", RuntimeGeneration::new(3))
            .expect("valid runtime identity")
    };
    let foreign_identity = || {
        SessionRuntimeIdentity::new("runtime-77", RuntimeGeneration::new(3))
            .expect("valid runtime identity")
    };
    let next_generation = || {
        SessionRuntimeIdentity::new("runtime-42", RuntimeGeneration::new(4))
            .expect("valid runtime identity")
    };
    let snapshotted = SessionInfo {
        activity_epoch: Some("d-epoch-1".to_owned()),
        activity_revision: Some(ActivityRevision::new(7)),
        runtime: Some(seed_runtime()),
        ..running_shell_session(None)
    };
    assert_eq!(
        snapshotted.activity_cursor(),
        Some(("d-epoch-1", ActivityRevision::new(7)))
    );
    assert_eq!(
        snapshotted.agent_state_is_stale(&event(Some("d-epoch-1"), Some(7), Some(seed_identity()))),
        Some(true)
    );
    assert_eq!(
        snapshotted.agent_state_is_stale(&event(Some("d-epoch-1"), Some(3), Some(seed_identity()))),
        Some(true)
    );
    assert_eq!(
        snapshotted.agent_state_is_stale(&event(Some("d-epoch-1"), Some(8), Some(seed_identity()))),
        Some(false)
    );
    // Another epoch cannot be ordered against the snapshot.
    assert_eq!(
        snapshotted.agent_state_is_stale(&event(Some("d-epoch-2"), Some(1), Some(seed_identity()))),
        None
    );
    // A resume mints a new generation under the same epoch, so a buffered
    // event from another runtime reads as unordered even at an old revision.
    assert_eq!(
        snapshotted.agent_state_is_stale(&event(
            Some("d-epoch-1"),
            Some(1),
            Some(foreign_identity())
        )),
        None
    );
    assert_eq!(
        snapshotted.agent_state_is_stale(&event(
            Some("d-epoch-1"),
            Some(1),
            Some(next_generation())
        )),
        None
    );
    // An event without a runtime identity cannot be tied to the seed.
    assert_eq!(
        snapshotted.agent_state_is_stale(&event(Some("d-epoch-1"), Some(7), None)),
        None
    );
    // Without a cursor on either side there is nothing to order by.
    assert_eq!(
        snapshotted.agent_state_is_stale(&event(None, Some(9), Some(seed_identity()))),
        None
    );
    assert_eq!(
        snapshotted.agent_state_is_stale(&event(Some("d-epoch-1"), None, Some(seed_identity()))),
        None
    );
    let bare = running_shell_session(None);
    assert_eq!(bare.activity_cursor(), None);
    assert_eq!(
        bare.agent_state_is_stale(&event(Some("d-epoch-1"), Some(1), Some(seed_identity()))),
        None
    );
}

#[test]
fn session_info_external_marker_roundtrips() {
    let managed = SessionInfo {
        external: Some(false),
        ..running_shell_session(None)
    };
    let external = SessionInfo {
        id: SessionId("ext-4242".to_owned()),
        external: Some(true),
        ..running_shell_session(None)
    };

    assert_eq!(
        serde_json::to_value(&managed).expect("serialize managed session")["external"],
        json!(false)
    );
    assert_eq!(
        serde_json::to_value(&external).expect("serialize external session")["external"],
        json!(true)
    );
    assert_eq!(line_roundtrip(&managed), managed);
    assert_eq!(line_roundtrip(&external), external);
}

#[test]
fn session_info_json_shape_roundtrips_with_metadata() {
    let info = SessionInfo {
        metadata: metadata(&[("owner", "cli"), ("ticket", "DMD-1356")]),
        ..running_shell_session(None)
    };

    let value = serde_json::to_value(&info).expect("serialize session info");
    assert_eq!(value["metadata"]["owner"], json!("cli"));
    assert_eq!(value["metadata"]["ticket"], json!("DMD-1356"));

    let back = line_roundtrip(&info);
    assert_eq!(back, info);
}

#[test]
fn session_info_json_shape_roundtrips_with_exit_code() {
    let info = SessionInfo {
        state: SessionState::Done,
        name: None,
        state_source: StateSource::OscTitle,
        exit_code: Some(0),
        ..running_shell_session(None)
    };

    let value = serde_json::to_value(&info).expect("serialize session info");
    assert_eq!(
        value,
        json!({
            "id": "s-42",
            "external": false,
            "agent": "shell",
            "agent_base": "shell",
            "capabilities": {"resume": false, "fork": false},
            "cwd": "/workspace/project",
            "cwd_source": "launch",
            "pid": 4242,
            "cols": 120,
            "rows": 40,
            "state": "done",
            "state_source": "osc_title",
            "created_at": "2026-06-17T10:00:00Z",
            "updated_at": "2026-06-17T10:01:00Z",
            "exit_code": 0
        })
    );

    let back = line_roundtrip(&info);
    assert_eq!(back, info);
}

#[test]
fn session_input_params_json_shape_roundtrips() {
    assert_eq!(MAX_SESSION_INPUT_BYTES, MAX_CONTROL_LINE_BYTES / 4);
    let params = SessionInputParams {
        session_id: SessionId("s-42".to_owned()),
        text: "write tests first".to_owned(),
        wait: None,
    };

    let value = serde_json::to_value(&params).expect("serialize input params");
    assert_eq!(
        value,
        json!({
            "session_id": "s-42",
            "text": "write tests first"
        })
    );

    let back = line_roundtrip(&params);
    assert_eq!(back, params);
}

#[test]
fn session_input_result_json_shape_roundtrips() {
    let omitted = SessionInputResult {
        accepted: true,
        activity: None,
        activity_source: None,
        runtime: None,
        activity_epoch: None,
        activity_revision: None,
        submitted: None,
        prompt_accepted: None,
    };
    let value = serde_json::to_value(&omitted).expect("serialize omitted input result");
    assert_eq!(value, json!({ "accepted": true }));
    let back = line_roundtrip(&omitted);
    assert_eq!(back, omitted);

    let populated = SessionInputResult {
        accepted: true,
        activity: Some(AgentActivity::Idle),
        activity_source: Some(StateSource::Screen),
        runtime: Some(
            SessionRuntimeIdentity::new("runtime-42", RuntimeGeneration::new(3))
                .expect("valid runtime identity"),
        ),
        activity_epoch: Some("d-epoch-1".to_owned()),
        activity_revision: Some(ActivityRevision::new(7)),
        submitted: Some(true),
        prompt_accepted: None,
    };
    let value = serde_json::to_value(&populated).expect("serialize populated input result");
    assert_eq!(
        value,
        json!({
            "accepted": true,
            "activity": "idle",
            "activity_source": "screen",
            "runtime": {
                "worker_instance_id": "runtime-42",
                "runtime_generation": "3"
            },
            "activity_epoch": "d-epoch-1",
            "activity_revision": "7",
            "submitted": true
        })
    );
    let back = line_roundtrip(&populated);
    assert_eq!(back, populated);

    let prompt_only = SessionInputResult {
        accepted: true,
        activity: None,
        activity_source: None,
        runtime: Some(
            SessionRuntimeIdentity::new("runtime-42", RuntimeGeneration::new(3))
                .expect("valid runtime identity"),
        ),
        activity_epoch: Some("d-epoch-1".to_owned()),
        activity_revision: None,
        submitted: Some(true),
        prompt_accepted: Some(true),
    };
    assert_eq!(
        serde_json::to_value(&prompt_only).expect("serialize hook-only input result"),
        json!({
            "accepted": true,
            "runtime": {
                "worker_instance_id": "runtime-42",
                "runtime_generation": "3"
            },
            "activity_epoch": "d-epoch-1",
            "submitted": true,
            "prompt_accepted": true
        })
    );
    assert_eq!(line_roundtrip(&prompt_only), prompt_only);
}

#[test]
fn session_report_agent_params_roundtrip_with_optional_native_refs() {
    let params = SessionReportAgentParams {
        session_id: SessionId("s-42".to_owned()),
        source: "pohunek:codex".to_owned(),
        agent: "codex".to_owned(),
        activity: Some(AgentActivity::Working),
        seq: Some(ReportSequence::new(123)),
        pid: Some(9001),
        agent_session_id: Some("codex-native".to_owned()),
        agent_session_path: None,
        pid_start_identity: None,
        monotonic_sequence: None,
        retryable_admission: false,
    };

    let value = serde_json::to_value(&params).expect("serialize report params");
    assert_eq!(value["session_id"], json!("s-42"));
    assert_eq!(value["source"], json!("pohunek:codex"));
    assert_eq!(value["agent"], json!("codex"));
    assert_eq!(value["activity"], json!("working"));
    assert_eq!(value["seq"], json!("123"));
    assert_eq!(value["pid"], json!(9001));
    assert_eq!(value["agent_session_id"], json!("codex-native"));
    assert!(
        !value
            .as_object()
            .expect("params object")
            .contains_key("agent_session_path"),
        "absent agent_session_path must be omitted: {value}"
    );

    let back = line_roundtrip(&params);
    assert_eq!(back, params);
}

#[test]
fn session_release_agent_params_omits_absent_sequence() {
    let params = SessionReleaseAgentParams {
        session_id: SessionId("s-42".to_owned()),
        source: "pohunek:codex".to_owned(),
        agent: "codex".to_owned(),
        seq: None,
        pid: None,
        pid_start_identity: None,
        monotonic_sequence: None,
        retryable_admission: false,
    };

    let value = serde_json::to_value(&params).expect("serialize release params");
    assert_eq!(
        value,
        json!({
            "session_id": "s-42",
            "source": "pohunek:codex",
            "agent": "codex"
        })
    );

    let back = line_roundtrip(&params);
    assert_eq!(back, params);
}

#[test]
fn session_agent_bound_fields_use_decimal_strings_and_old_params_still_decode() {
    let report = SessionReportAgentParams {
        session_id: SessionId("s-42".to_owned()),
        source: "pohunek:codex".to_owned(),
        agent: "codex".to_owned(),
        activity: None,
        seq: Some(ReportSequence::new(1)),
        pid: Some(9001),
        agent_session_id: None,
        agent_session_path: None,
        pid_start_identity: Some(ProcessStartIdentity::new(u64::MAX)),
        monotonic_sequence: Some(ReportSequence::new(1_790_000_000_123_456_789)),
        retryable_admission: false,
    };
    let value = serde_json::to_value(&report).expect("serialize report params");
    assert_eq!(value["pid_start_identity"], json!(u64::MAX.to_string()));
    assert_eq!(value["monotonic_sequence"], json!("1790000000123456789"));
    assert_eq!(line_roundtrip(&report), report);

    let release = SessionReleaseAgentParams {
        session_id: SessionId("s-42".to_owned()),
        source: "pohunek:codex".to_owned(),
        agent: "codex".to_owned(),
        seq: None,
        pid: Some(9001),
        pid_start_identity: Some(ProcessStartIdentity::new(7)),
        monotonic_sequence: Some(ReportSequence::new(8)),
        retryable_admission: false,
    };
    let value = serde_json::to_value(&release).expect("serialize release params");
    assert_eq!(value["pid"], json!(9001));
    assert_eq!(value["pid_start_identity"], json!("7"));
    assert_eq!(value["monotonic_sequence"], json!("8"));
    assert_eq!(line_roundtrip(&release), release);

    let previous: SessionReportAgentParams = serde_json::from_value(json!({
        "session_id": "s-42", "source": "pohunek:codex", "agent": "codex", "seq": "5", "pid": 9001
    }))
    .expect("params of a release without the bound fields");
    assert_eq!(previous.pid_start_identity, None);
    assert_eq!(previous.monotonic_sequence, None);
}

#[test]
fn session_report_and_release_agent_results_roundtrip() {
    for result in [
        SessionReportAgentResult { recorded: true },
        SessionReportAgentResult { recorded: false },
    ] {
        let value = serde_json::to_value(&result).expect("serialize report result");
        assert_eq!(value, json!({ "recorded": result.recorded }));
        assert_eq!(line_roundtrip(&result), result);
    }

    for result in [
        SessionReleaseAgentResult { released: true },
        SessionReleaseAgentResult { released: false },
    ] {
        let value = serde_json::to_value(&result).expect("serialize release result");
        assert_eq!(value, json!({ "released": result.released }));
        assert_eq!(line_roundtrip(&result), result);
    }
}

#[test]
fn session_report_native_id_params_roundtrips_with_transcript_path() {
    let params = SessionReportNativeIdParams::new(
        SessionId("s-42".to_owned()),
        "runtime-42",
        "claude",
        4242,
        ProcessStartIdentity::new(777),
        ReportSequence::new(3),
        "2026-07-27T12:00:10Z",
        "claude-native-abc",
        Some("/home/user/.claude/transcripts/abc.jsonl".to_owned()),
    )
    .expect("valid native identity report");

    let value = serde_json::to_value(&params).expect("serialize report params");
    assert_eq!(
        value,
        json!({
            "session_id": "s-42",
            "worker_instance_id": "runtime-42",
            "agent": "claude",
            "pid": 4242,
            "pid_start_identity": "777",
            "sequence": "3",
            "expires_at": "2026-07-27T12:00:10Z",
            "native_session_id": "claude-native-abc",
            "transcript_path": "/home/user/.claude/transcripts/abc.jsonl"
        })
    );

    let back = line_roundtrip(&params);
    assert_eq!(back, params);
}

#[test]
fn session_report_native_id_params_omits_absent_transcript_path() {
    let params = SessionReportNativeIdParams::new(
        SessionId("s-7".to_owned()),
        "runtime-7",
        "codex",
        7007,
        ProcessStartIdentity::new(700),
        ReportSequence::new(1),
        "2026-07-27T12:00:10Z",
        "codex-native-xyz",
        None,
    )
    .expect("valid native identity report");

    let value = serde_json::to_value(&params).expect("serialize report params");
    assert_eq!(
        value,
        json!({
            "session_id": "s-7",
            "worker_instance_id": "runtime-7",
            "agent": "codex",
            "pid": 7007,
            "pid_start_identity": "700",
            "sequence": "1",
            "expires_at": "2026-07-27T12:00:10Z",
            "native_session_id": "codex-native-xyz"
        })
    );
    assert!(
        !value
            .as_object()
            .expect("params object")
            .contains_key("transcript_path"),
        "absent transcript_path must be omitted: {value}"
    );

    let back = line_roundtrip(&params);
    assert_eq!(back, params);
}

#[test]
fn session_report_native_id_result_roundtrips() {
    for result in [
        SessionReportNativeIdResult { recorded: true },
        SessionReportNativeIdResult { recorded: false },
    ] {
        let value = serde_json::to_value(&result).expect("serialize report result");
        assert_eq!(value, json!({ "recorded": result.recorded }));

        let back = line_roundtrip(&result);
        assert_eq!(back, result);
    }
}

#[test]
fn session_info_roundtrips_with_native_session_id() {
    let info = SessionInfo {
        native_session_id: Some("claude-native-abc".to_owned()),
        ..running_shell_session(None)
    };

    let value = serde_json::to_value(&info).expect("serialize session info");
    assert_eq!(value["native_session_id"], json!("claude-native-abc"));

    let back = line_roundtrip(&info);
    assert_eq!(back, info);
    assert_eq!(back.native_session_id.as_deref(), Some("claude-native-abc"));
}

#[test]
fn session_info_roundtrips_with_active_agent_fields() {
    let info = SessionInfo {
        active_agent: Some("codex".to_owned()),
        active_agent_base: Some(RuntimeRef::codex()),
        active_agent_pid: Some(9001),
        active_agent_session_id: Some("codex-native".to_owned()),
        active_agent_session_path: None,
        ..running_shell_session(None)
    };

    let value = serde_json::to_value(&info).expect("serialize session info");
    assert_eq!(value["agent"], json!("shell"));
    assert_eq!(value["active_agent"], json!("codex"));
    assert_eq!(value["active_agent_base"], json!("codex"));
    assert_eq!(value["active_agent_pid"], json!(9001));
    assert_eq!(value["active_agent_session_id"], json!("codex-native"));
    assert!(
        !value
            .as_object()
            .expect("session info object")
            .contains_key("active_agent_session_path"),
        "absent active_agent_session_path must be omitted: {value}"
    );

    let back = line_roundtrip(&info);
    assert_eq!(back, info);
}

#[test]
fn session_warning_json_shape_roundtrips() {
    let cases = [
        (SessionWarningKind::Fetch, json!("fetch")),
        (
            SessionWarningKind::BaseBranchFallback,
            json!("base_branch_fallback"),
        ),
        (SessionWarningKind::SetupScript, json!("setup_script")),
        (SessionWarningKind::Hook, json!("hook")),
        (SessionWarningKind::NativeRecovery, json!("native_recovery")),
    ];
    for (kind, expected) in cases {
        let value = serde_json::to_value(kind).expect("serialize warning kind");
        assert_eq!(value, expected);
        assert_eq!(line_roundtrip(&kind), kind);
    }

    let warning = SessionWarning {
        kind: SessionWarningKind::Fetch,
        message: "Could not fetch from origin; using local base ref.".to_owned(),
        detail: Some("fatal: 'origin' does not appear to be a git repository".to_owned()),
    };
    let value = serde_json::to_value(&warning).expect("serialize warning");
    assert_eq!(
        value,
        json!({
            "kind": "fetch",
            "message": "Could not fetch from origin; using local base ref.",
            "detail": "fatal: 'origin' does not appear to be a git repository"
        })
    );
    assert_eq!(line_roundtrip(&warning), warning);
}

#[test]
fn session_warning_omits_absent_detail() {
    let warning = SessionWarning {
        kind: SessionWarningKind::SetupScript,
        message: "Repository setup script failed; the worktree was kept.".to_owned(),
        detail: None,
    };
    let value = serde_json::to_value(&warning).expect("serialize warning");
    assert!(
        !value
            .as_object()
            .expect("warning object")
            .contains_key("detail"),
        "absent detail must be omitted: {value}"
    );
    assert_eq!(line_roundtrip(&warning), warning);
}

#[test]
fn session_info_roundtrips_with_worktree_fields_and_warnings() {
    let info = SessionInfo {
        cwd: PathBuf::from("/data/worktrees/s-42-project-feature-login"),
        name: None,
        repo: Some(PathBuf::from("/workspace/project")),
        branch: Some("feature/login".to_owned()),
        worktree_path: Some(PathBuf::from("/data/worktrees/s-42-project-feature-login")),
        warnings: vec![SessionWarning {
            kind: SessionWarningKind::BaseBranchFallback,
            message: "Requested base branch \"release\" not found; used \"main\".".to_owned(),
            detail: None,
        }],
        ..running_shell_session(None)
    };

    let value = serde_json::to_value(&info).expect("serialize session info");
    assert_eq!(value["repo"], json!("/workspace/project"));
    assert_eq!(value["branch"], json!("feature/login"));
    assert_eq!(
        value["worktree_path"],
        json!("/data/worktrees/s-42-project-feature-login")
    );
    assert_eq!(value["warnings"][0]["kind"], json!("base_branch_fallback"));

    let back = line_roundtrip(&info);
    assert_eq!(back, info);
}

#[test]
fn integration_doctor_params_and_result_roundtrip() {
    let params = IntegrationDoctorParams {
        all_profiles: false,
        profile: None,
        agent: Some(RuntimeRef::claude()),
    };
    assert_eq!(line_roundtrip(&params), params);
    assert_eq!(
        serde_json::to_value(IntegrationDoctorParams::default()).expect("serialize"),
        json!({})
    );

    let result = IntegrationDoctorResult {
        home_selectors: false,
        ok: false,
        agents: vec![IntegrationAgentDoctor {
            home: None,
            agent: RuntimeRef::codex(),
            ok: false,
            status: Some(IntegrationAgentStatus {
                skill: None,
                home: None,
                agent: RuntimeRef::codex(),
                available: true,
                expected_asset_paths: vec!["/h/.codex/pohunek-agent-state.sh".to_owned()],
                present_asset_paths: vec![],
                registration_paths: vec!["/h/.codex/hooks.json".to_owned()],
                installed_version: None,
                expected_version: protocol::EXPECTED_INTEGRATION_VERSION,
                state: IntegrationInstallState::Outdated,
                recovery: IntegrationRecovery::Reinstall,
                warnings: vec!["managed state hook is missing".to_owned()],
            }),
            findings: vec![
                IntegrationFinding {
                    code: IntegrationFindingCode::AssetMissing,
                    severity: IntegrationFindingSeverity::Error,
                    summary: "managed state hook is missing".to_owned(),
                    remediation: Some("run `pohunek integration install --agent codex`".to_owned()),
                },
                IntegrationFinding {
                    code: IntegrationFindingCode::AgentNotInstalled,
                    severity: IntegrationFindingSeverity::Info,
                    summary: "agent not installed".to_owned(),
                    remediation: None,
                },
            ],
        }],
    };
    let value = serde_json::to_value(&result).expect("serialize doctor result");
    assert_eq!(
        value["agents"][0]["findings"][0]["code"],
        json!("asset_missing")
    );
    assert!(value["agents"][0]["findings"][1]
        .as_object()
        .expect("finding object")
        .get("remediation")
        .is_none());
    assert_eq!(line_roundtrip(&result), result);
}

#[test]
fn session_stop_result_roundtrips() {
    let result = SessionStopResult { stopped: true };

    let value = serde_json::to_value(&result).expect("serialize stop result");
    assert_eq!(value, json!({ "stopped": true }));

    let back = line_roundtrip(&result);
    assert_eq!(back, result);
}

#[test]
fn session_attach_result_json_shape_roundtrips() {
    let result = SessionAttachResult {
        stream_id: "stream-1".to_owned(),
        is_owner: None,
        stream_format: None,
    };

    let value = serde_json::to_value(&result).expect("serialize attach result");
    assert_eq!(value, json!({ "stream_id": "stream-1" }));

    let back = line_roundtrip(&result);
    assert_eq!(back, result);
}

#[test]
fn session_detach_params_json_shape_roundtrips() {
    let params = SessionDetachParams {
        stream_id: "stream-1".to_owned(),
    };

    let value = serde_json::to_value(&params).expect("serialize detach params");
    assert_eq!(value, json!({ "stream_id": "stream-1" }));

    let back = line_roundtrip(&params);
    assert_eq!(back, params);
}

#[test]
fn session_detach_result_json_shape_roundtrips() {
    let result = SessionDetachResult {
        detached: true,
        error: None,
    };

    let value = serde_json::to_value(&result).expect("serialize detach result");
    assert_eq!(value, json!({ "detached": true }));

    let back = line_roundtrip(&result);
    assert_eq!(back, result);

    let failed = SessionDetachResult {
        detached: false,
        error: Some(ProtocolError::new(
            ErrorClass::Runtime,
            "worker_attach_stream_failed",
            "worker attach stream failed",
            None,
        )),
    };
    let value = serde_json::to_value(&failed).expect("serialize failed detach result");
    assert_eq!(
        value,
        json!({
            "detached": false,
            "error": {
                "class": "runtime",
                "code": "worker_attach_stream_failed",
                "msg": "worker attach stream failed"
            }
        })
    );
    assert_eq!(line_roundtrip(&failed), failed);
}

#[test]
fn session_resize_params_json_shape_roundtrips() {
    let params = SessionResizeParams {
        session_id: SessionId("s-42".to_owned()),
        cols: 120,
        rows: 40,
        attach: None,
    };

    let value = serde_json::to_value(&params).expect("serialize resize params");
    assert_eq!(
        value,
        json!({
            "session_id": "s-42",
            "cols": 120,
            "rows": 40
        })
    );

    let back = line_roundtrip(&params);
    assert_eq!(back, params);
}

#[test]
fn session_resize_result_carries_updated_session_info() {
    let session = running_shell_session(None);
    let result = SessionResizeResult { session };

    let value = serde_json::to_value(&result).expect("serialize resize result");
    assert_eq!(
        value,
        json!({
            "session": {
                "id": "s-42",
                "external": false,
                "agent": "shell",
                "agent_base": "shell",
                "capabilities": {"resume": false, "fork": false},
                "cwd": "/workspace/project",
                "cwd_source": "launch",
                "pid": 4242,
                "cols": 120,
                "rows": 40,
                "state": "running",
                "state_source": "process",
                "created_at": "2026-06-17T10:00:00Z",
                "updated_at": "2026-06-17T10:01:00Z"
            }
        })
    );

    let back = line_roundtrip(&result);
    assert_eq!(back, result);
}

#[test]
fn session_set_metadata_params_deserializes_null_to_none_and_roundtrips() {
    let value = json!({
        "session_id": "s-42",
        "metadata": {
            "owner": "cli",
            "ticket": null
        }
    });

    let params: SessionSetMetadataParams =
        serde_json::from_value(value.clone()).expect("deserialize set metadata params");
    assert_eq!(
        params
            .metadata
            .get("owner")
            .and_then(|value| value.as_deref()),
        Some("cli")
    );
    assert_eq!(params.metadata.get("ticket"), Some(&None));

    let back = line_roundtrip(&params);
    assert_eq!(back, params);
    assert_eq!(
        serde_json::to_value(&params).expect("serialize set metadata params"),
        value
    );
}

#[test]
fn session_set_metadata_params_requires_metadata_field() {
    let value = json!({ "session_id": "s-42" });

    assert!(
        serde_json::from_value::<SessionSetMetadataParams>(value).is_err(),
        "session.set_metadata params must require the metadata patch field"
    );
}

#[test]
fn session_set_metadata_params_serializes_empty_metadata_patch() {
    let params = SessionSetMetadataParams {
        session_id: SessionId("s-42".to_owned()),
        metadata: BTreeMap::new(),
    };

    let value = serde_json::to_value(&params).expect("serialize set metadata params");
    assert_eq!(
        value,
        json!({
            "session_id": "s-42",
            "metadata": {}
        })
    );

    let back = line_roundtrip(&params);
    assert_eq!(back, params);
}

#[test]
fn session_set_metadata_result_wraps_updated_session_info() {
    let session = SessionInfo {
        metadata: metadata(&[("owner", "cli"), ("ticket", "DMD-1356")]),
        ..running_shell_session(None)
    };
    let result = SessionSetMetadataResult {
        session: session.clone(),
    };

    let value = serde_json::to_value(&result).expect("serialize set metadata result");
    assert_eq!(value["session"]["metadata"]["owner"], json!("cli"));
    assert_eq!(value["session"]["metadata"]["ticket"], json!("DMD-1356"));

    let back = line_roundtrip(&result);
    assert_eq!(back, result);
    assert_eq!(back.session, session);
}

#[test]
fn attach_header_json_shape_roundtrips() {
    let header = AttachHeader {
        attach: "stream-1".to_owned(),
    };

    let value = serde_json::to_value(&header).expect("serialize attach header");
    assert_eq!(value, json!({ "attach": "stream-1" }));

    let back = line_roundtrip(&header);
    assert_eq!(back, header);
}

/// The request, response and event envelopes follow the shapes documented in
/// `docs/public-api.md`, written by hand and checked in both directions. The
/// request range is the client window of the "Upgrade window" in
/// `.agents/instructions/project.md`.
#[test]
fn envelopes_match_the_documented_wire_shapes() {
    let request = Request::new("req-7f3", method::SESSION_LIST, json!({})).expect("valid request");
    let ok = Response::ok(PROTOCOL_VERSION, "req-7f3", json!({"status": "ok"}))
        .expect("valid response id");
    let err = Response::err(
        PROTOCOL_VERSION,
        "req-7f3",
        ProtocolError::method_not_found("example.missing"),
    )
    .expect("valid response id");
    let event = Event::new(
        PROTOCOL_VERSION,
        event::AGENT_STATE,
        json!({"session_id": "s-42", "activity": "blocked", "source": "osc_title"}),
    )
    .expect("valid event")
    .with_id("req-99")
    .expect("valid event correlation id");

    let request_wire = json!({
        "v": {"minimum": 5, "maximum": 5},
        "id": "req-7f3",
        "method": "session.list",
        "params": {}
    });
    let ok_wire = json!({"v": 5, "id": "req-7f3", "ok": {"status": "ok"}});
    let err_wire = json!({
        "v": 5,
        "id": "req-7f3",
        "err": {
            "class": "daemon",
            "code": "method_not_found",
            "msg": "unknown control method: example.missing"
        }
    });
    let event_wire = json!({
        "v": 5,
        "event": "agent_state",
        "id": "req-99",
        "session_id": "s-42",
        "activity": "blocked",
        "source": "osc_title"
    });

    assert_eq!(
        serde_json::to_value(&request).expect("serialize request"),
        request_wire,
        "request"
    );
    assert_eq!(
        serde_json::from_value::<Request>(request_wire).expect("parse request"),
        request,
        "request"
    );
    assert_eq!(
        serde_json::to_value(&ok).expect("serialize ok response"),
        ok_wire,
        "ok response"
    );
    assert_eq!(
        serde_json::from_value::<Response>(ok_wire).expect("parse ok response"),
        ok,
        "ok response"
    );
    assert_eq!(
        serde_json::to_value(&err).expect("serialize err response"),
        err_wire,
        "err response"
    );
    assert_eq!(
        serde_json::from_value::<Response>(err_wire).expect("parse err response"),
        err,
        "err response"
    );
    assert_eq!(
        serde_json::to_value(&event).expect("serialize event"),
        event_wire,
        "event"
    );
    assert_eq!(
        serde_json::from_value::<Event>(event_wire).expect("parse event"),
        event,
        "event"
    );
}

#[test]
fn request_missing_params_defaults_to_null() {
    // A parameterless method may omit `params` entirely on the wire.
    let raw = r#"{"v":{"minimum":4,"maximum":4},"id":"req-1","method":"daemon.health"}"#;
    let req: Request = serde_json::from_str(raw).expect("deserialize");
    assert_eq!(req.method(), method::DAEMON_HEALTH);
    assert_eq!(req.params(), &Value::Null);
}

#[test]
fn state_source_report_json_shape_roundtrips() {
    let value = serde_json::to_value(StateSource::Report).expect("serialize state source");
    assert_eq!(value, json!("report"));
    assert_eq!(line_roundtrip(&StateSource::Report), StateSource::Report);
}

#[test]
fn request_unknown_fields_are_rejected() {
    let raw = r#"{"v":{"minimum":4,"maximum":4},"id":"req-1","method":"daemon.health","params":null,"future_field":true}"#;
    serde_json::from_str::<Request>(raw).expect_err("unknown request field must fail");
}

#[test]
fn response_and_event_coordinates_cannot_bypass_validation() {
    for invalid in [
        json!({"v":0,"id":"req-1","ok":{}}),
        json!({"v":2,"id":"","ok":{}}),
        json!({"v":2,"id":"bad id","ok":{}}),
        json!({"v":2,"id":"req-1","ok":{},"err":{"class":"runtime","code":"x","msg":"x"}}),
        json!({"v":2,"id":"req-1","ok":{},"unknown":true}),
    ] {
        serde_json::from_value::<Response>(invalid)
            .expect_err("invalid response coordinates must fail");
    }

    Event::new(PROTOCOL_VERSION, "", json!({})).expect_err("empty event name must fail");
    Event::new(PROTOCOL_VERSION, "agent_state", Value::Null)
        .expect_err("non-object event payload must fail");
    Event::new(PROTOCOL_VERSION, "agent_state", json!({"v": 99}))
        .expect_err("reserved event payload key must fail");
    Event::new(PROTOCOL_VERSION, "agent_state", json!({}))
        .expect("valid event")
        .with_id("bad id")
        .expect_err("invalid event correlation id must fail");

    for invalid in [
        json!({"v":0,"event":"agent_state"}),
        json!({"v":2,"event":""}),
        json!({"v":2,"event":"agent_state","id":"bad id"}),
    ] {
        serde_json::from_value::<Event>(invalid).expect_err("invalid event coordinates must fail");
    }
}

#[test]
fn negotiate_mismatched_versions_returns_typed_error() {
    let client = ProtocolVersionRange::new(
        ProtocolVersion::new(1).expect("valid version"),
        ProtocolVersion::new(1).expect("valid version"),
    )
    .expect("ordered range");
    let daemon = ProtocolVersionRange::new(
        ProtocolVersion::new(2).expect("valid version"),
        ProtocolVersion::new(2).expect("valid version"),
    )
    .expect("ordered range");
    let err = negotiate(client, daemon).expect_err("mismatch must error");
    assert_eq!(err.class, ErrorClass::Daemon);
    assert_eq!(err.code, "version_mismatch");
    assert!(err.recover.is_some(), "mismatch should suggest a recovery");
    // The error itself must round-trip as an error response body.
    let back = line_roundtrip(&err);
    assert_eq!(back, err);
}

#[test]
fn agent_binary_missing_names_binary_and_carries_recover_hint() {
    let err = ProtocolError::agent_binary_missing("claude");
    assert_eq!(err.class, ErrorClass::Runtime);
    assert_eq!(err.code, "agent_binary_missing");
    assert!(
        err.msg.contains("claude"),
        "message must name the missing binary: {}",
        err.msg
    );
    let recover = err.recover.as_deref().expect("recover hint present");
    assert!(
        recover.contains("claude"),
        "recover hint must name the binary: {recover}"
    );

    // The error round-trips as an error response body, recover hint included.
    let back = line_roundtrip(&err);
    assert_eq!(back, err);
}

#[test]
fn version_mismatch_message_names_both_versions_and_recover_hint() {
    let err = ProtocolError::version_mismatch(
        ProtocolVersionRange::new(
            ProtocolVersion::new(1).expect("valid version"),
            ProtocolVersion::new(1).expect("valid version"),
        )
        .expect("ordered range"),
        ProtocolVersionRange::new(
            ProtocolVersion::new(2).expect("valid version"),
            ProtocolVersion::new(2).expect("valid version"),
        )
        .expect("ordered range"),
    );
    assert_eq!(err.code, "version_mismatch");
    // Both versions must appear so the operator sees exactly what to upgrade.
    assert!(
        err.msg.contains('1') && err.msg.contains('2'),
        "msg: {}",
        err.msg
    );
    assert!(
        err.recover
            .as_deref()
            .is_some_and(|hint| hint.contains("upgrade")),
        "recover hint must mention upgrading: {:?}",
        err.recover
    );
}

#[test]
fn observation_method_names_and_limits_are_stable() {
    assert_eq!(method::SESSION_SCREEN, "session.screen");
    assert_eq!(method::SESSION_DETECTION, "session.detection");
    assert_eq!(method::SESSION_OUTPUT, "session.output");
    assert_eq!(method::SESSION_WAIT, "session.wait");
    assert_eq!(
        MAX_SESSION_SCREEN_RESPONSE_BYTES + OBSERVATION_RESPONSE_ENVELOPE_HEADROOM_BYTES,
        MAX_CONTROL_LINE_BYTES
    );
    const {
        assert!(MAX_SESSION_OUTPUT_BYTES > 0);
    }
    const {
        assert!(MAX_SESSION_OUTPUT_BYTES / 3 * 3 == MAX_SESSION_OUTPUT_BYTES);
    }
    const {
        assert!(
            MAX_SESSION_OUTPUT_BYTES / 3 * 4
                + SESSION_OUTPUT_METADATA_HEADROOM_BYTES
                + OBSERVATION_RESPONSE_ENVELOPE_HEADROOM_BYTES
                <= MAX_CONTROL_LINE_BYTES
        );
    }
    const {
        assert!(
            (MAX_SESSION_OUTPUT_BYTES + 3) / 3 * 4
                + SESSION_OUTPUT_METADATA_HEADROOM_BYTES
                + OBSERVATION_RESPONSE_ENVELOPE_HEADROOM_BYTES
                > MAX_CONTROL_LINE_BYTES
        );
    }
}

#[test]
fn session_detection_status_has_exact_wire_shape_and_an_older_result_decodes() {
    use protocol::{
        AuthorityGate, AuthorityGateReason, DetectionStatus, ProgramStatusFallback, StateSource,
    };

    let status = DetectionStatus {
        state_source: Some(StateSource::OscProgress),
        probe_answered: true,
        record_present: true,
        record_state: Some("working".to_owned()),
        gate: AuthorityGate {
            declared: true,
            open: true,
            reason: AuthorityGateReason::AtOrAbove,
            runtime_version: Some("2.1.309".to_owned()),
            authority_from: Some("2.1.309".to_owned()),
        },
        last_evidence_age_ms: Some(120),
        fallback: Some(ProgramStatusFallback {
            record_state: "blocked".to_owned(),
            record_age_ms: 31_000,
            rule_id: "live_prompt_box".to_owned(),
            screen_state: AgentActivity::Idle,
        }),
    };
    let result = SessionDetectionResult {
        session_id: SessionId("s-42".to_owned()),
        supported_regions: Vec::new(),
        previews: Vec::new(),
        status: Some(status),
        explain: None,
    };
    let expected = json!({
        "session_id": "s-42", "supported_regions": [], "previews": [],
        "status": {
            "state_source": "osc_progress",
            "probe_answered": true,
            "record_present": true,
            "record_state": "working",
            "gate": {
                "declared": true,
                "open": true,
                "reason": "at_or_above",
                "runtime_version": "2.1.309",
                "authority_from": "2.1.309"
            },
            "last_evidence_age_ms": 120,
            "fallback": {
                "record_state": "blocked",
                "record_age_ms": 31000,
                "rule_id": "live_prompt_box",
                "screen_state": "idle"
            }
        }
    });
    assert_eq!(
        serde_json::to_value(&result).expect("serialize detection result"),
        expected
    );
    assert_eq!(
        serde_json::from_value::<SessionDetectionResult>(expected).expect("parse"),
        result
    );
    // A status without `fallback` decodes as absent.
    let without = serde_json::json!({
        "session_id": "s-42", "supported_regions": [], "previews": [],
        "status": {
            "probe_answered": false,
            "record_present": false,
            "gate": { "declared": false, "open": false, "reason": "not_declared" }
        }
    });
    let decoded =
        serde_json::from_value::<SessionDetectionResult>(without).expect("parse without fallback");
    assert_eq!(
        decoded
            .status
            .as_ref()
            .and_then(|status| status.fallback.as_ref()),
        None
    );
    // A daemon that predates the field sends none.
    let older = serde_json::from_value::<SessionDetectionResult>(json!({
        "session_id": "s-42",
        "supported_regions": [],
        "previews": []
    }))
    .expect("an older result decodes");
    assert_eq!(older.status, None);
}

#[test]
fn program_status_fallback_round_trips_on_detection_and_agent_state() {
    use protocol::{AgentStateEvent, ProgramStatusFallback, SessionId};

    let fallback = || ProgramStatusFallback {
        record_state: "blocked".to_owned(),
        record_age_ms: 31_000,
        rule_id: "live_prompt_box".to_owned(),
        screen_state: AgentActivity::Idle,
    };
    let with = AgentStateEvent {
        session_id: SessionId("s-42".to_owned()),
        activity: AgentActivity::Idle,
        source: StateSource::Screen,
        blocked_kind: None,
        agent_error: None,
        runtime: None,
        activity_epoch: None,
        revision: None,
        fallback: Some(fallback()),
    };
    let value = serde_json::to_value(&with).expect("serialize agent-state event");
    assert_eq!(value["fallback"]["rule_id"], "live_prompt_box");
    assert_eq!(
        serde_json::from_value::<AgentStateEvent>(value).expect("parse agent-state event"),
        with
    );
    // An event from an older daemon (no fallback) decodes with none.
    let older = serde_json::from_value::<AgentStateEvent>(serde_json::json!({
        "session_id": "s-42",
        "activity": "idle",
        "source": "screen"
    }))
    .expect("parse older agent-state event");
    assert_eq!(older.fallback, None);
}

#[test]
fn session_detection_contract_has_exact_wire_shape() {
    let params = SessionDetectionParams::new(SessionId("s-42".to_owned()));
    assert_eq!(
        serde_json::to_value(&params).expect("serialize detection params"),
        json!({"session_id": "s-42"})
    );
    let result = SessionDetectionResult {
        session_id: SessionId("s-42".to_owned()),
        supported_regions: DetectionRegionKind::ALL.to_vec(),
        previews: vec![DetectionRegionPreview {
            kind: DetectionRegionKind::TopNonEmptyLines,
            region: "top_non_empty_lines(8)".to_owned(),
            text: "Do you trust the contents of this directory?".to_owned(),
        }],
        status: None,
        explain: None,
    };
    let expected = json!({
        "session_id": "s-42",
        "supported_regions": [
            "osc_title",
            "osc_progress",
            "whole_recent",
            "bottom_lines",
            "bottom_non_empty_lines",
            "top_non_empty_lines",
            "last_non_empty_above_prompt_box",
            "after_last_prompt_marker",
            "prompt_box_body",
            "after_last_horizontal_rule",
            "program_status"
        ],
        "previews": [{
            "kind": "top_non_empty_lines",
            "region": "top_non_empty_lines(8)",
            "text": "Do you trust the contents of this directory?"
        }]
    });

    assert_eq!(
        serde_json::to_value(&result).expect("serialize detection result"),
        expected
    );
    assert_eq!(
        serde_json::from_value::<SessionDetectionResult>(expected).expect("parse detection result"),
        result
    );
    serde_json::from_value::<SessionDetectionParams>(json!({
        "session_id": "s-42",
        "unknown": true
    }))
    .expect_err("unknown detection field must fail");
}

#[test]
fn request_id_and_full_screen_envelope_boundaries_are_exact() {
    let exact_id = "r".repeat(MAX_REQUEST_ID_BYTES);
    Request::new(&exact_id, method::DAEMON_HEALTH, Value::Null)
        .expect("maximum request id is valid");
    Request::new("", method::DAEMON_HEALTH, Value::Null).expect_err("empty request id must fail");
    Request::new(
        "r".repeat(MAX_REQUEST_ID_BYTES + 1),
        method::DAEMON_HEALTH,
        Value::Null,
    )
    .expect_err("over-limit request id must fail");
    Request::new("needs\"escaping", method::DAEMON_HEALTH, Value::Null)
        .expect_err("quoted request id must fail");
    Request::new("needs\\escaping", method::DAEMON_HEALTH, Value::Null)
        .expect_err("backslash request id must fail");

    let maximum_version = ProtocolVersion::new(u32::MAX).expect("nonzero version");
    let escaped_count = (MAX_SESSION_SCREEN_RESPONSE_BYTES - 2) / 6;
    let literal_count = (MAX_SESSION_SCREEN_RESPONSE_BYTES - 2) % 6;
    let exact_screen = format!(
        "{}{}",
        "\0".repeat(escaped_count),
        "x".repeat(literal_count)
    );
    assert_eq!(
        serde_json::to_vec(&Value::String(exact_screen.clone()))
            .expect("serialize escaped screen")
            .len(),
        MAX_SESSION_SCREEN_RESPONSE_BYTES
    );
    let exact = Response::ok(
        maximum_version,
        &exact_id,
        Value::String(exact_screen.clone()),
    )
    .expect("valid response");
    assert_eq!(
        serde_json::to_vec(&exact)
            .expect("serialize exact response")
            .len(),
        MAX_CONTROL_LINE_BYTES
    );
    let too_large = Response::ok(
        maximum_version,
        exact_id,
        Value::String(format!("{exact_screen}x")),
    )
    .expect("valid response");
    assert_eq!(
        serde_json::to_vec(&too_large)
            .expect("serialize oversized response")
            .len(),
        MAX_CONTROL_LINE_BYTES + 1
    );
}

#[test]
fn typed_output_result_fits_reserved_envelope_at_exact_raw_limit() {
    let encoded = "A".repeat(MAX_SESSION_OUTPUT_BYTES / 3 * 4);
    let history_start =
        u64::MAX - u64::try_from(MAX_SESSION_OUTPUT_BYTES).expect("output limit fits u64") - 1;
    let start = history_start;
    let next = u64::MAX - 1;
    let runtime_end = u64::MAX;
    let gap = SessionOutputGap::new(
        OutputOffset::new(history_start - 1),
        OutputOffset::new(history_start),
    )
    .expect("valid maximum-width gap");
    let result = SessionOutputResult::new(
        SessionId("\\".repeat(MAX_SESSION_ID_BYTES)),
        SessionRuntimeIdentity::new(
            "\\".repeat(MAX_WORKER_INSTANCE_ID_BYTES),
            RuntimeGeneration::new(u64::MAX),
        )
        .expect("maximum runtime id is valid"),
        OutputOffset::new(history_start),
        OutputOffset::new(start),
        OutputOffset::new(next),
        OutputOffset::new(runtime_end),
        encoded,
        Some(gap),
        true,
        false,
    )
    .expect("exact protocol output limit is valid");
    let result_value = serde_json::to_value(&result).expect("serialize typed output result");
    let result_len = serde_json::to_vec(&result_value)
        .expect("serialize typed output value")
        .len();
    let encoded_len = result.data_base64().len();
    assert!(
        result_len - encoded_len <= SESSION_OUTPUT_METADATA_HEADROOM_BYTES,
        "maximum typed output metadata must fit the reserved headroom"
    );

    let response = Response::ok(
        ProtocolVersion::new(u32::MAX).expect("nonzero version"),
        "r".repeat(MAX_REQUEST_ID_BYTES),
        result_value,
    )
    .expect("valid response");
    assert!(
        serde_json::to_vec(&response)
            .expect("serialize maximum typed output response")
            .len()
            <= MAX_CONTROL_LINE_BYTES
    );

    let over_limit = SessionOutputResult::new(
        SessionId("\\".repeat(MAX_SESSION_ID_BYTES)),
        SessionRuntimeIdentity::new(
            "\\".repeat(MAX_WORKER_INSTANCE_ID_BYTES),
            RuntimeGeneration::new(u64::MAX),
        )
        .expect("maximum runtime id is valid"),
        OutputOffset::new(history_start),
        OutputOffset::new(start),
        OutputOffset::new(runtime_end),
        OutputOffset::new(runtime_end),
        format!("{}AA==", "A".repeat(MAX_SESSION_OUTPUT_BYTES / 3 * 4)),
        Some(gap),
        false,
        false,
    )
    .expect_err("exactly one raw byte above the protocol limit must fail");
    assert!(matches!(
        over_limit,
        ObservationParamsError::OutputDataTooLarge { actual, .. }
            if actual == MAX_SESSION_OUTPUT_BYTES + 1
    ));
}

#[test]
fn decimal_wire_values_are_canonical_strings_beyond_javascript_safe_integer() {
    let unsafe_in_javascript = 9_007_199_254_740_993_u64;
    let generation = RuntimeGeneration::new(unsafe_in_javascript);
    assert_eq!(
        serde_json::to_string(&generation).expect("serialize generation"),
        r#""9007199254740993""#
    );
    assert_eq!(
        serde_json::from_str::<RuntimeGeneration>(r#""9007199254740993""#)
            .expect("parse generation")
            .get(),
        unsafe_in_javascript
    );
    for invalid in [r"9007199254740993", r#""01""#, r#""+1""#, r#""""#] {
        serde_json::from_str::<RuntimeGeneration>(invalid)
            .expect_err("noncanonical decimal wire value must fail");
    }
    assert_eq!(
        serde_json::to_value(OutputOffset::new(7)).unwrap(),
        json!("7")
    );
    assert_eq!(
        serde_json::to_value(TerminalWatermark::new(8)).unwrap(),
        json!("8")
    );
    assert_eq!(
        serde_json::to_value(ReportSequence::new(9)).unwrap(),
        json!("9")
    );
    assert_eq!(
        serde_json::to_value(ProcessStartIdentity::new(10)).unwrap(),
        json!("10")
    );
}

#[cfg(feature = "ts")]
#[test]
fn decimal_wire_values_export_as_typescript_strings() {
    let config = ts_rs::Config::default();
    assert!(<RuntimeGeneration as ts_rs::TS>::decl(&config).contains("= string"));
    assert!(<OutputOffset as ts_rs::TS>::decl(&config).contains("= string"));
}

#[test]
fn session_screen_contract_has_exact_wire_shape() {
    let params = SessionScreenParams::new(SessionId("s-42".to_owned()));
    assert_eq!(
        serde_json::to_value(&params).expect("serialize screen params"),
        json!({"session_id": "s-42"})
    );
    let result = SessionScreenResult {
        session_id: SessionId("s-42".to_owned()),
        worker_id: "worker-1".to_owned(),
        runtime: SessionRuntimeIdentity::new("runtime-1", RuntimeGeneration::new(2))
            .expect("valid runtime"),
        watermark: TerminalWatermark::new(9_007_199_254_740_993),
        dimensions: TerminalDimensions::new(120, 40).expect("valid dimensions"),
        cursor: TerminalCursor {
            row: 3,
            col: 7,
            visible: true,
        },
        alternate_screen: false,
        // Absent = an N-1 worker or the fallback build: the reply keeps the
        // pre-P3 shape (issue #2538 P3a).
        screen_model: None,
        format_version: None,
        title: Some("Build".to_owned()),
        progress: None,
        visible_lines: vec!["one".to_owned(), "two".to_owned()],
        links: Vec::new(),
    };
    let expected = json!({
        "session_id": "s-42",
        "worker_id": "worker-1",
        "worker_instance_id": "runtime-1",
        "runtime_generation": "2",
        "watermark": "9007199254740993",
        "dimensions": {"cols": 120, "rows": 40},
        "cursor": {"row": 3, "col": 7, "visible": true},
        "alternate_screen": false,
        "title": "Build",
        "visible_lines": ["one", "two"]
    });
    assert_eq!(
        serde_json::to_value(&result).expect("serialize screen"),
        expected
    );
    assert_eq!(
        serde_json::from_value::<SessionScreenResult>(expected).expect("parse screen"),
        result
    );
    serde_json::from_value::<SessionScreenParams>(json!({
        "session_id": "s-42",
        "unknown": true
    }))
    .expect_err("unknown screen field must fail");
}

/// Issue #2538 P3a: `screen_model` and `format_version` are optional on
/// `session.screen`'s result. Present, they serialize as a `snake_case` model
/// id and a plain number; absent, a pre-P3 reply decodes with both `None`
/// and a new reply decodes tolerantly for an N-1 client (no deny on this
/// type).
#[test]
fn session_screen_model_and_format_version_are_optional_additive_fields() {
    let mut wire = json!({
        "session_id": "s-42",
        "worker_id": "worker-1",
        "worker_instance_id": "runtime-1",
        "runtime_generation": "2",
        "watermark": "9",
        "dimensions": {"cols": 120, "rows": 40},
        "cursor": {"row": 3, "col": 7, "visible": true},
        "alternate_screen": false,
        "screen_model": "libghostty",
        "format_version": 1,
        "visible_lines": ["one"],
    });
    let decoded = serde_json::from_value::<SessionScreenResult>(wire.clone()).expect("parse");
    assert_eq!(decoded.screen_model, Some(ScreenModelId::Libghostty));
    assert_eq!(decoded.format_version, Some(1));
    assert_eq!(
        serde_json::to_value(&decoded).expect("serialize"),
        wire,
        "present fields round-trip byte-identically"
    );
    // An N-1 daemon's reply (no model fields) decodes with both None and
    // serializes back to the same pre-P3 shape.
    let legacy = wire.as_object_mut().expect("object").remove("screen_model");
    assert_eq!(legacy, Some(json!("libghostty")));
    let legacy = wire
        .as_object_mut()
        .expect("object")
        .remove("format_version");
    assert_eq!(legacy, Some(json!(1)));
    let decoded = serde_json::from_value::<SessionScreenResult>(wire.clone()).expect("parse");
    assert_eq!(decoded.screen_model, None);
    assert_eq!(decoded.format_version, None);
    assert_eq!(serde_json::to_value(&decoded).expect("serialize"), wire);
    // An N-1 client ignores the new keys: the type has no deny_unknown_fields.
    let mut with_probe = wire.clone();
    with_probe
        .as_object_mut()
        .expect("object")
        .insert("__unknown_key_probe__".to_owned(), json!(true));
    serde_json::from_value::<SessionScreenResult>(with_probe).expect("unknown key is ignored");
}

#[test]
fn session_screen_links_have_exact_wire_shape() {
    let wire = json!({
        "session_id": "s-42",
        "worker_id": "worker-1",
        "worker_instance_id": "runtime-1",
        "runtime_generation": "2",
        "watermark": "9",
        "dimensions": {"cols": 120, "rows": 40},
        "cursor": {"row": 3, "col": 7, "visible": true},
        "alternate_screen": false,
        "visible_lines": ["open http://localhost:5173"],
        "links": [
            {"url": "http://localhost:5173", "source": "text", "row": 0, "col": 5},
            {"url": "https://example.test/a", "source": "osc8", "row": 1, "col": 0}
        ]
    });
    let result = serde_json::from_value::<SessionScreenResult>(wire.clone()).expect("parse");
    assert_eq!(result.links.len(), 2);
    assert_eq!(serde_json::to_value(&result).expect("serialize"), wire);
    assert!(!format!("{:?}", result.links[0]).contains("localhost"));
}

#[test]
fn session_output_contract_covers_tail_cursor_gap_and_validation() {
    let tail = SessionOutputParams::new(SessionId("s-42".to_owned()), None, None, 4096, None)
        .expect("valid tail request");
    assert_eq!(
        serde_json::to_value(&tail).expect("serialize tail request"),
        json!({"session_id": "s-42", "max_bytes": 4096})
    );
    let runtime =
        SessionRuntimeIdentity::new("runtime-1", RuntimeGeneration::new(9_007_199_254_740_993))
            .expect("valid runtime");
    let cursor = SessionOutputParams::new(
        SessionId("s-42".to_owned()),
        Some(runtime.clone()),
        Some(OutputOffset::new(9_007_199_254_740_994)),
        1024,
        Some(250),
    )
    .expect("valid cursor request");
    let cursor_json = json!({
        "session_id": "s-42",
        "runtime": {
            "worker_instance_id": "runtime-1",
            "runtime_generation": "9007199254740993"
        },
        "after_offset": "9007199254740994",
        "max_bytes": 1024,
        "wait_ms": 250
    });
    assert_eq!(
        serde_json::to_value(&cursor).expect("serialize cursor request"),
        cursor_json
    );
    assert_eq!(
        serde_json::from_value::<SessionOutputParams>(cursor_json).expect("parse cursor request"),
        cursor
    );

    let result = SessionOutputResult::new(
        SessionId("s-42".to_owned()),
        runtime,
        OutputOffset::new(20),
        OutputOffset::new(20),
        OutputOffset::new(24),
        OutputOffset::new(30),
        "dGVzdA==",
        Some(
            SessionOutputGap::new(OutputOffset::new(10), OutputOffset::new(20))
                .expect("valid output gap"),
        ),
        true,
        false,
    )
    .expect("valid output result");
    let value = serde_json::to_value(&result).expect("serialize output result");
    assert_eq!(
        value,
        json!({
            "session_id": "s-42",
            "worker_instance_id": "runtime-1",
            "runtime_generation": "9007199254740993",
            "history_start_offset": "20",
            "start_offset": "20",
            "next_offset": "24",
            "runtime_end_offset": "30",
            "data_base64": "dGVzdA==",
            "gap": {"start_offset": "10", "end_offset": "20"},
            "has_more": true,
            "timed_out": false
        })
    );
    assert_eq!(line_roundtrip(&result), result);
}

#[test]
fn session_output_params_reject_invalid_limits_and_cursor_shapes() {
    SessionOutputParams::new(
        SessionId("s-42".to_owned()),
        None,
        None,
        u32::try_from(MAX_SESSION_OUTPUT_BYTES).expect("protocol output limit fits u32"),
        None,
    )
    .expect("exact protocol output limit is valid");
    SessionOutputParams::new(
        SessionId("s-42".to_owned()),
        None,
        None,
        u32::try_from(MAX_SESSION_OUTPUT_BYTES + 1).expect("test limit fits u32"),
        None,
    )
    .expect_err("one byte above protocol output limit must fail");

    for invalid in [
        json!({"session_id":"s-42","after_offset":"1","max_bytes":1}),
        json!({"session_id":"s-42","max_bytes":0}),
        json!({"session_id":"s-42","max_bytes":1,"wait_ms":1}),
        json!({
            "session_id":"s-42",
            "runtime":{"worker_instance_id":"runtime-1","runtime_generation":"1"},
            "after_offset":"0",
            "max_bytes":1,
            "wait_ms": MAX_SESSION_WAIT_MS + 1
        }),
        json!({"session_id":"s-42","max_bytes":1,"unknown":true}),
    ] {
        serde_json::from_value::<SessionOutputParams>(invalid)
            .expect_err("invalid output request must fail");
    }
}

#[test]
fn session_read_contract_uses_decimal_revision_and_exact_wire_shape() {
    let params = SessionReadParams::new(
        SessionId("s-42".to_owned()),
        Some(SessionReadSource::RecentUnwrapped),
        Some(20),
        Some(SessionReadFormat::Ansi),
    )
    .expect("valid read params");
    let params_json = json!({
        "session_id": "s-42",
        "source": "recent_unwrapped",
        "lines": 20,
        "format": "ansi"
    });
    assert_eq!(
        serde_json::to_value(&params).expect("serialize read params"),
        params_json
    );
    assert_eq!(
        serde_json::from_value::<SessionReadParams>(params_json).expect("parse read params"),
        params
    );
    serde_json::from_value::<SessionReadParams>(json!({
        "session_id": "s-42",
        "unknown": true
    }))
    .expect_err("unknown read field must fail");
    for lines in [0, MAX_SESSION_READ_LINES + 1] {
        serde_json::from_value::<SessionReadParams>(json!({
            "session_id": "s-42",
            "lines": lines
        }))
        .expect_err("out-of-range read lines must fail");
    }

    let result = SessionReadResult {
        text: "one\ntwo".to_owned(),
        source_used: SessionReadSource::Visible,
        runtime: SessionRuntimeIdentity::new(
            "runtime-1",
            RuntimeGeneration::new(9_007_199_254_740_993),
        )
        .expect("valid runtime"),
        revision: TerminalWatermark::new(9_007_199_254_740_994),
        alternate_screen: false,
        lines_requested: 20,
        truncated: true,
    };
    let expected = json!({
        "text": "one\ntwo",
        "source_used": "visible",
        "worker_instance_id": "runtime-1",
        "runtime_generation": "9007199254740993",
        "revision": "9007199254740994",
        "alternate_screen": false,
        "lines_requested": 20,
        "truncated": true
    });
    assert_eq!(
        serde_json::to_value(&result).expect("serialize read"),
        expected
    );
    assert_eq!(
        serde_json::from_value::<SessionReadResult>(expected).expect("parse read"),
        result
    );
    assert_eq!(line_roundtrip(&result), result);
}

#[test]
fn session_output_result_rejects_encoding_size_and_offset_invariants() {
    let valid_session = "s-42".to_owned();
    let valid_runtime = "runtime-1".to_owned();

    assert!(matches!(
        output_result(
            valid_session.clone(),
            valid_runtime.clone(),
            "dGVzdA".to_owned(),
            0,
            0,
            4,
            4,
            None,
            false,
        ),
        Err(ObservationParamsError::InvalidOutputBase64)
    ));
    assert!(matches!(
        output_result(
            valid_session.clone(),
            valid_runtime.clone(),
            format!("{}AA==", "A".repeat(MAX_SESSION_OUTPUT_BYTES / 3 * 4)),
            0,
            0,
            u64::try_from(MAX_SESSION_OUTPUT_BYTES + 1).expect("limit fits u64"),
            u64::try_from(MAX_SESSION_OUTPUT_BYTES + 1).expect("limit fits u64"),
            None,
            false,
        ),
        Err(ObservationParamsError::OutputDataTooLarge { .. })
    ));
    assert!(matches!(
        output_result(
            valid_session.clone(),
            valid_runtime.clone(),
            String::new(),
            2,
            1,
            1,
            1,
            None,
            false,
        ),
        Err(ObservationParamsError::InvalidOutputOffsetOrder)
    ));
    assert!(matches!(
        output_result(
            valid_session,
            valid_runtime,
            "dGVzdA==".to_owned(),
            0,
            0,
            3,
            3,
            None,
            false,
        ),
        Err(ObservationParamsError::OutputLengthMismatch { .. })
    ));
}

#[test]
fn session_output_result_rejects_gap_flag_and_identifier_invariants() {
    let valid_session = "s-42".to_owned();
    let valid_runtime = "runtime-1".to_owned();

    assert!(matches!(
        SessionOutputGap::new(OutputOffset::new(2), OutputOffset::new(2)),
        Err(ObservationParamsError::InvalidOutputGap)
    ));
    assert!(matches!(
        output_result(
            valid_session.clone(),
            valid_runtime.clone(),
            String::new(),
            1,
            1,
            1,
            1,
            Some(
                SessionOutputGap::new(OutputOffset::new(0), OutputOffset::new(2))
                    .expect("standalone gap is nonempty"),
            ),
            false,
        ),
        Err(ObservationParamsError::InvalidOutputGap)
    ));
    assert!(matches!(
        output_result(
            valid_session.clone(),
            valid_runtime.clone(),
            String::new(),
            0,
            0,
            0,
            1,
            None,
            false,
        ),
        Err(ObservationParamsError::InvalidOutputHasMore)
    ));
    assert!(matches!(
        output_result(
            "s".repeat(MAX_SESSION_ID_BYTES + 1),
            valid_runtime,
            String::new(),
            0,
            0,
            0,
            0,
            None,
            false,
        ),
        Err(ObservationParamsError::IdentifierTooLong {
            field: "session_id",
            ..
        })
    ));
    assert!(matches!(
        output_result(
            valid_session,
            "r".repeat(MAX_WORKER_INSTANCE_ID_BYTES + 1),
            String::new(),
            0,
            0,
            0,
            0,
            None,
            false,
        ),
        Err(ObservationParamsError::IdentifierTooLong {
            field: "worker_instance_id",
            ..
        })
    ));

    serde_json::from_value::<SessionOutputResult>(json!({
        "session_id": "s-42",
        "worker_instance_id": "runtime-1",
        "runtime_generation": "1",
        "history_start_offset": "0",
        "start_offset": "0",
        "next_offset": "0",
        "runtime_end_offset": "1",
        "data_base64": "",
        "has_more": false,
        "timed_out": false
    }))
    .expect_err("custom deserialization must enforce result invariants");
}

#[test]
fn session_wait_contract_covers_predicates_reasons_and_validation() {
    let runtime =
        SessionRuntimeIdentity::new("runtime-1", RuntimeGeneration::new(2)).expect("valid runtime");
    let params = SessionWaitParams::new(
        SessionId("s-42".to_owned()),
        Some(runtime),
        Some("2026-08-04T10:00:00Z".to_owned()),
        Some(TerminalWatermark::new(7)),
        Some(OutputOffset::new(8)),
        Some(vec![SessionState::Stopped]),
        Some(vec![AgentActivity::Blocked]),
        MAX_SESSION_WAIT_MS,
    )
    .expect("valid wait request");
    let expected = json!({
        "session_id": "s-42",
        "runtime": {"worker_instance_id": "runtime-1", "runtime_generation": "2"},
        "after_updated_at": "2026-08-04T10:00:00Z",
        "after_terminal_watermark": "7",
        "after_output_offset": "8",
        "states": ["stopped"],
        "activities": ["blocked"],
        "timeout_ms": MAX_SESSION_WAIT_MS
    });
    assert_eq!(
        serde_json::to_value(&params).expect("serialize wait"),
        expected
    );
    assert_eq!(
        serde_json::from_value::<SessionWaitParams>(expected).expect("parse wait"),
        params
    );

    let reasons = [
        (SessionWaitReason::StateMatched, "state_matched"),
        (SessionWaitReason::ActivityMatched, "activity_matched"),
        (SessionWaitReason::SessionUpdated, "session_updated"),
        (SessionWaitReason::TerminalChanged, "terminal_changed"),
        (SessionWaitReason::OutputAdvanced, "output_advanced"),
        (SessionWaitReason::RuntimeChanged, "runtime_changed"),
        (SessionWaitReason::Timeout, "timeout"),
    ];
    for (reason, wire) in reasons {
        assert_eq!(serde_json::to_value(reason).unwrap(), json!(wire));
    }
    let wait_result = SessionWaitResult {
        reason: SessionWaitReason::RuntimeChanged,
        session: running_shell_session(None),
        terminal_watermark: Some(TerminalWatermark::new(7)),
        output_offset: Some(OutputOffset::new(8)),
    };
    let session_json =
        serde_json::to_value(running_shell_session(None)).expect("serialize session");
    assert_eq!(
        serde_json::to_value(&wait_result).expect("serialize wait result"),
        json!({
            "reason": "runtime_changed",
            "session": session_json,
            "terminal_watermark": "7",
            "output_offset": "8"
        })
    );
    assert_eq!(line_roundtrip(&wait_result), wait_result);

    for invalid in [
        json!({"session_id":"s-42","states":["stopped"],"timeout_ms":0}),
        json!({"session_id":"s-42","states":["stopped"],"timeout_ms":MAX_SESSION_WAIT_MS + 1}),
        json!({"session_id":"s-42","states":[],"timeout_ms":1}),
        json!({"session_id":"s-42","activities":[],"timeout_ms":1}),
        json!({"session_id":"s-42","after_updated_at":"not-a-time","timeout_ms":1}),
        json!({"session_id":"s-42","after_output_offset":"1","timeout_ms":1}),
        json!({"session_id":"s-42","timeout_ms":1}),
        json!({"session_id":"s-42","states":["stopped"],"timeout_ms":1,"unknown":true}),
    ] {
        serde_json::from_value::<SessionWaitParams>(invalid)
            .expect_err("invalid wait request must fail");
    }
}

#[test]
fn native_report_rejects_unknown_or_invalid_fields_and_error_payloads_ignore_unknown() {
    let valid = json!({
        "session_id": "s-42",
        "worker_instance_id": "runtime-42",
        "agent": "codex",
        "pid": 42,
        "pid_start_identity": "7",
        "sequence": "1",
        "expires_at": "2026-08-04T10:00:00Z",
        "native_session_id": "native-42"
    });
    serde_json::from_value::<SessionReportNativeIdParams>(valid.clone())
        .expect("valid native report");
    let mut unknown = valid.clone();
    unknown["secret"] = json!("must-not-be-accepted");
    serde_json::from_value::<SessionReportNativeIdParams>(unknown)
        .expect_err("unknown native report field must fail");
    let mut invalid_time = valid;
    invalid_time["expires_at"] = json!("tomorrow");
    serde_json::from_value::<SessionReportNativeIdParams>(invalid_time)
        .expect_err("invalid native report timestamp must fail");

    let tolerated = serde_json::from_value::<ProtocolError>(json!({
        "class": "runtime",
        "code": "session_runtime_changed",
        "msg": "redacted",
        "terminal_content": "from a newer daemon"
    }))
    .expect("an error payload field this build does not know is ignored");
    assert_eq!(tolerated.code, "session_runtime_changed");
    assert_eq!(
        serde_json::to_value(&tolerated).expect("serialize"),
        json!({"class": "runtime", "code": "session_runtime_changed", "msg": "redacted"}),
        "an ignored field is not echoed back"
    );
    serde_json::from_value::<Response>(json!({
        "v": 5,
        "id": "req-1",
        "err": {"class":"runtime","code":"x","msg":"redacted"},
        "data_base64": "secret"
    }))
    .expect_err("unknown response field must fail");
}

#[test]
fn range_negotiation_selects_highest_overlap_and_rejects_legacy_envelope() {
    let client = ProtocolVersionRange::new(
        ProtocolVersion::new(2).expect("valid version"),
        ProtocolVersion::new(4).expect("valid version"),
    )
    .expect("ordered range");
    let daemon = ProtocolVersionRange::new(
        ProtocolVersion::new(1).expect("valid version"),
        ProtocolVersion::new(3).expect("valid version"),
    )
    .expect("ordered range");
    assert_eq!(
        negotiate(client, daemon).expect("overlap"),
        ProtocolVersion::new(3).expect("valid version")
    );
    serde_json::from_str::<Request>(
        r#"{"v":1,"id":"legacy","method":"daemon.health","params":null}"#,
    )
    .expect_err("legacy exact-version request must fail");
}

#[test]
fn native_identity_debug_redacts_sensitive_values() {
    let params = SessionReportNativeIdParams::new(
        SessionId("s-42".to_owned()),
        "runtime-42",
        "codex",
        4242,
        ProcessStartIdentity::new(7),
        ReportSequence::new(1),
        "2026-07-27T12:00:10Z",
        "secret-native-reference",
        Some("/private/transcript.jsonl".to_owned()),
    )
    .expect("valid native identity report");
    let debug = format!("{params:?}");
    assert!(!debug.contains("secret-native-reference"));
    assert!(!debug.contains("/private/transcript.jsonl"));
    assert!(debug.contains("[REDACTED]"));
}

#[test]
fn m1_observation_errors_are_stable_and_payload_free() {
    let errors = [
        ProtocolError::agent_runtime_unsupported(),
        ProtocolError::session_input_rejected(),
        ProtocolError::session_agent_blocked(),
        ProtocolError::session_terminal_unavailable(),
        ProtocolError::session_has_no_managed_terminal(),
        ProtocolError::session_runtime_changed(),
        ProtocolError::session_output_limit_exceeded(),
        ProtocolError::session_wait_limit_exceeded(),
        ProtocolError::session_waiter_limit_reached(),
        ProtocolError::worker_feature_unavailable(),
    ];
    for error in errors {
        assert_eq!(error.class, ErrorClass::Runtime);
        assert!(error.recover.is_none());
        assert!(!error.msg.contains("base64"));
        assert_eq!(line_roundtrip(&error), error);
    }

    let blocked = ProtocolError::session_input_blocked();
    assert_eq!(blocked.class, ErrorClass::Runtime);
    assert!(!blocked.msg.contains("base64"));
    assert!(blocked
        .recover
        .as_deref()
        .is_some_and(|hint| hint.contains("session.attach")));
    assert_eq!(line_roundtrip(&blocked), blocked);

    let timeout = ProtocolError::session_input_timeout();
    assert_eq!(timeout.class, ErrorClass::Runtime);
    let timeout_recovery = timeout.recover.as_deref().expect("timeout recovery hint");
    assert!(timeout_recovery.contains("inspect the current session"));
    assert!(timeout_recovery.contains("do not retry blindly"));
    assert_eq!(line_roundtrip(&timeout), timeout);

    let unsupported = ProtocolError::session_input_wait_unsupported();
    assert_eq!(unsupported.class, ErrorClass::Runtime);
    assert!(unsupported.recover.is_some());
    assert_eq!(line_roundtrip(&unsupported), unsupported);

    let response = Response::err(
        PROTOCOL_VERSION,
        "req-runtime-change",
        ProtocolError::session_runtime_changed(),
    )
    .expect("valid response");
    assert_eq!(
        serde_json::to_value(response).expect("serialize redacted error envelope"),
        json!({
            "v": 5,
            "id": "req-runtime-change",
            "err": {
                "class": "runtime",
                "code": "session_runtime_changed",
                "msg": "the session runtime changed; restart observation with the current runtime identity"
            }
        })
    );
}

#[test]
fn assistant_materialize_params_json_shape_roundtrips() {
    let params = AssistantMaterializeParams {
        snapshot: r#"{"sessions":[],"projects":[]}"#.to_owned(),
        request_id: None,
    };

    let value = serde_json::to_value(&params).expect("serialize params");
    assert_eq!(
        value,
        json!({
            "snapshot": r#"{"sessions":[],"projects":[]}"#
        })
    );

    let back = line_roundtrip(&params);
    assert_eq!(back, params);
}

#[test]
fn assistant_materialize_result_json_shape_roundtrips() {
    let result = AssistantMaterializeResult {
        bundle_path: "/cache/pohunek/knowledge/v1".to_owned(),
        snapshot_path: "/run/pohunek/assistant/launch-42/snapshot.json".to_owned(),
        version: "0.1.0".to_owned(),
        content_hash: "sha256:abc123".to_owned(),
        concepts: vec![ConceptMeta {
            r#type: ConceptType::Guide,
            id: "launcher".to_owned(),
            title: "Assistant launcher".to_owned(),
            description: "How the assistant launch flow uses materialized knowledge.".to_owned(),
            intents: Some(vec![ConceptIntent::Project, ConceptIntent::Help]),
            since: Some("0.1.0".to_owned()),
            changed_in: Some(vec!["0.2.0".to_owned()]),
            deprecated: Some(ConceptDeprecation::Details {
                version: "0.3.0".to_owned(),
                successor: Some("launcher-v2".to_owned()),
            }),
        }],
        prompt_contract: "## Safety\n- Be safe.\n".to_owned(),
        listed: Some(AssistantListing::Version {
            version: "0.2.0".to_owned(),
        }),
    };

    let value = serde_json::to_value(&result).expect("serialize result");
    assert_eq!(
        value,
        json!({
            "bundle_path": "/cache/pohunek/knowledge/v1",
            "snapshot_path": "/run/pohunek/assistant/launch-42/snapshot.json",
            "version": "0.1.0",
            "content_hash": "sha256:abc123",
            "concepts": [{
                "type": "Guide",
                "id": "launcher",
                "title": "Assistant launcher",
                "description": "How the assistant launch flow uses materialized knowledge.",
                "intents": ["project", "help"],
                "since": "0.1.0",
                "changed_in": ["0.2.0"],
                "deprecated": {
                    "version": "0.3.0",
                    "successor": "launcher-v2"
                }
            }],
            "prompt_contract": "## Safety\n- Be safe.\n",
            "listed": { "version": "0.2.0" }
        })
    );

    let back = line_roundtrip(&result);
    assert_eq!(back, result);
}

#[test]
fn assistant_listing_roundtrips_each_variant() {
    for listing in [
        AssistantListing::Version {
            version: "0.46.2".to_owned(),
        },
        AssistantListing::Unavailable {
            unavailable: protocol::AssistantListingUnavailable::NoStoredIndex,
        },
        AssistantListing::Unavailable {
            unavailable: protocol::AssistantListingUnavailable::Expired,
        },
    ] {
        let value = serde_json::to_value(&listing).expect("serialize listing");
        let back: AssistantListing = serde_json::from_value(value).expect("deserialize listing");
        assert_eq!(back, listing);
    }
    // Untouched by old clients: a pre-listing payload still decodes.
    let legacy = serde_json::json!({
        "bundle_path": "/b", "snapshot_path": "/s", "version": "0.46.0",
        "content_hash": "sha256:x", "concepts": []
    });
    let decoded: AssistantMaterializeResult =
        serde_json::from_value(legacy).expect("legacy payload decodes");
    assert_eq!(decoded.listed, None);
    assert_eq!(decoded.prompt_contract, "");
    // A future listing cause inside the untagged listing decodes
    // tolerantly to Unknown; strict decoding still rejects it.
    let future = serde_json::json!({
        "bundle_path": "/b", "snapshot_path": "/s", "version": "0.46.0",
        "content_hash": "sha256:x", "concepts": [],
        "listed": { "unavailable": "a_cause_from_a_newer_daemon" }
    });
    serde_json::from_value::<AssistantMaterializeResult>(future.clone())
        .expect_err("plain decoding rejects an unknown listing cause");
    let decoded: AssistantMaterializeResult =
        protocol::tolerant::from_value(future).expect("tolerant decode");
    assert_eq!(
        decoded.listed,
        Some(AssistantListing::Unavailable {
            unavailable: protocol::AssistantListingUnavailable::Unknown,
        })
    );
}

#[test]
fn concept_meta_omits_absent_optional_fields() {
    let concept = ConceptMeta {
        r#type: ConceptType::Concept,
        id: "architecture".to_owned(),
        title: "Architecture".to_owned(),
        description: "Assistant architecture overview.".to_owned(),
        intents: None,
        since: None,
        changed_in: None,
        deprecated: None,
    };

    let value = serde_json::to_value(&concept).expect("serialize concept");
    assert_eq!(
        value,
        json!({
            "type": "Concept",
            "id": "architecture",
            "title": "Architecture",
            "description": "Assistant architecture overview."
        })
    );

    let object = value.as_object().expect("concept object");
    for absent in ["intents", "since", "changed_in", "deprecated"] {
        assert!(
            !object.contains_key(absent),
            "absent {absent} must be omitted: {value}"
        );
    }

    let back = line_roundtrip(&concept);
    assert_eq!(back, concept);
}

#[test]
fn daemon_doctor_report_json_shape_roundtrips() {
    let result = DaemonDoctorResult {
        report: DoctorReport::from_checks(vec![
            DoctorCheck::new("bin:git", DoctorStatus::Ok, "found at /usr/bin/git"),
            DoctorCheck::new("bin:codex", DoctorStatus::Warn, "'codex' not found on PATH"),
        ]),
    };

    let value = serde_json::to_value(&result).expect("serialize doctor result");
    assert_eq!(
        value,
        json!({
            "report": {
                "checks": [
                    {
                        "name": "bin:git",
                        "status": "ok",
                        "detail": "found at /usr/bin/git"
                    },
                    {
                        "name": "bin:codex",
                        "status": "warn",
                        "detail": "'codex' not found on PATH"
                    }
                ],
                "overall": "warn"
            }
        })
    );

    let back = line_roundtrip(&result);
    assert_eq!(back, result);
}

#[test]
fn agent_runtime_json_shape_roundtrips_with_path() {
    let runtime = AgentRuntime {
        agent: "codex".to_owned(),
        agent_base: Some(RuntimeRef::codex()),
        available: true,
        path: Some("/usr/local/bin/codex".to_owned()),
        version: None,
        supported: None,
        config_home_id: None,
        display_name: None,
        audience: None,
        options: Vec::new(),
    };

    let value = serde_json::to_value(&runtime).expect("serialize agent runtime");
    assert_eq!(
        value,
        json!({
            "agent": "codex",
            "agent_base": "codex",
            "available": true,
            "path": "/usr/local/bin/codex"
        })
    );

    let back = line_roundtrip(&runtime);
    assert_eq!(back, runtime);
}

#[test]
fn agent_runtime_omits_absent_path() {
    let runtime = AgentRuntime {
        agent: "shell".to_owned(),
        agent_base: Some(RuntimeRef::shell()),
        available: true,
        path: None,
        version: None,
        supported: None,
        config_home_id: None,
        display_name: None,
        audience: None,
        options: Vec::new(),
    };

    let value = serde_json::to_value(&runtime).expect("serialize agent runtime");
    assert_eq!(
        value,
        json!({
            "agent": "shell",
            "agent_base": "shell",
            "available": true
        })
    );
    assert!(
        !value
            .as_object()
            .expect("runtime object")
            .contains_key("path"),
        "absent path must be omitted: {value}"
    );

    let back = line_roundtrip(&runtime);
    assert_eq!(back, runtime);
}

#[test]
fn agent_runtime_roundtrips_optional_version_support() {
    let runtime = AgentRuntime {
        agent: "hermes".to_owned(),
        agent_base: Some(RuntimeRef::hermes()),
        available: true,
        path: Some("/usr/local/bin/hermes".to_owned()),
        version: Some("0.20.0".to_owned()),
        supported: Some(true),
        config_home_id: None,
        display_name: None,
        audience: None,
        options: Vec::new(),
    };

    assert_eq!(
        serde_json::to_value(&runtime).expect("serialize Hermes runtime"),
        json!({
            "agent": "hermes",
            "agent_base": "hermes",
            "available": true,
            "path": "/usr/local/bin/hermes",
            "version": "0.20.0",
            "supported": true
        })
    );
    assert_eq!(line_roundtrip(&runtime), runtime);

    let legacy: AgentRuntime = serde_json::from_value(json!({
        "agent": "hermes",
        "available": true,
        "path": "/usr/local/bin/hermes"
    }))
    .expect("older runtime inventory remains readable");
    assert_eq!(legacy.version, None);
    assert_eq!(legacy.supported, None);
    assert_eq!(legacy.agent_base, None);
    assert_eq!(legacy.config_home_id, None);
}

#[test]
fn agent_runtime_config_home_id_is_additive_and_roundtrips() {
    let runtime = AgentRuntime {
        agent: "work".to_owned(),
        agent_base: Some(RuntimeRef::claude()),
        available: true,
        path: None,
        version: None,
        supported: None,
        config_home_id: Some("0123456789abcdef0123456789abcdef".to_owned()),
        display_name: None,
        audience: None,
        options: Vec::new(),
    };

    assert_eq!(
        serde_json::to_value(&runtime).expect("serialize agent runtime"),
        json!({
            "agent": "work",
            "agent_base": "claude",
            "available": true,
            "config_home_id": "0123456789abcdef0123456789abcdef"
        })
    );
    assert_eq!(line_roundtrip(&runtime), runtime);

    // An entry from a daemon without the field reads as no identifier.
    let older: AgentRuntime = serde_json::from_value(json!({
        "agent": "work",
        "available": true
    }))
    .expect("an entry without config_home_id remains readable");
    assert_eq!(older.config_home_id, None);
}

#[test]
fn agent_runtime_labels_are_additive_and_roundtrip() {
    let runtime = AgentRuntime {
        agent: "night".to_owned(),
        agent_base: Some(RuntimeRef::shell()),
        available: true,
        path: None,
        version: None,
        supported: None,
        config_home_id: None,
        display_name: Some("Night Shift".to_owned()),
        audience: Some(ProfileAudience::Agent),
        options: Vec::new(),
    };

    assert_eq!(
        serde_json::to_value(&runtime).expect("serialize agent runtime"),
        json!({
            "agent": "night",
            "agent_base": "shell",
            "available": true,
            "display_name": "Night Shift",
            "audience": "agent"
        })
    );
    assert_eq!(line_roundtrip(&runtime), runtime);

    // An entry from a daemon without the keys reads as unlabelled with the
    // owner audience, so an old daemon's inventory keeps its picker shape.
    let older: AgentRuntime = serde_json::from_value(json!({
        "agent": "night",
        "available": true
    }))
    .expect("an entry without labels remains readable");
    assert_eq!(older.display_name, None);
    assert_eq!(older.audience, None);

    // A tolerant client maps an audience from a newer daemon to Unknown.
    let newer: AgentRuntime = protocol::tolerant::from_value(json!({
        "agent": "night",
        "available": true,
        "audience": "a_value_from_a_newer_daemon"
    }))
    .expect("tolerant decode");
    assert_eq!(newer.audience, Some(ProfileAudience::Unknown));
}

#[test]
fn agent_runtime_options_are_additive_and_roundtrip() {
    let runtime = AgentRuntime {
        agent: "work".to_owned(),
        agent_base: Some(RuntimeRef::claude()),
        available: true,
        path: None,
        version: Some("2.1.0".to_owned()),
        supported: Some(true),
        config_home_id: None,
        display_name: None,
        audience: None,
        options: vec![protocol::AgentOption {
            id: "model".to_owned(),
            label: "Model".to_owned(),
            default: "opus".to_owned(),
            choices: vec![
                protocol::AgentOptionChoice {
                    id: "next".to_owned(),
                    label: "Next".to_owned(),
                    available: false,
                    reason: Some(protocol::AgentOptionUnavailable::RuntimeTooOld),
                    min_runtime: Some("2.2.0".to_owned()),
                },
                protocol::AgentOptionChoice {
                    id: "opus".to_owned(),
                    label: "Opus".to_owned(),
                    available: true,
                    reason: None,
                    min_runtime: None,
                },
            ],
        }],
    };

    assert_eq!(
        serde_json::to_value(&runtime).expect("serialize agent runtime"),
        json!({
            "agent": "work",
            "agent_base": "claude",
            "available": true,
            "version": "2.1.0",
            "supported": true,
            "options": [{
                "id": "model",
                "label": "Model",
                "default": "opus",
                "choices": [
                    {
                        "id": "next",
                        "label": "Next",
                        "available": false,
                        "reason": "runtime_too_old",
                        "min_runtime": "2.2.0"
                    },
                    { "id": "opus", "label": "Opus", "available": true }
                ]
            }]
        })
    );
    assert_eq!(line_roundtrip(&runtime), runtime);

    // An entry from a daemon without options reads as a runtime without any.
    let older: AgentRuntime = serde_json::from_value(json!({
        "agent": "work",
        "available": true
    }))
    .expect("an entry without options remains readable");
    assert!(older.options.is_empty());

    // A tolerant client maps a reason from a newer daemon to Unknown.
    let newer: AgentRuntime = protocol::tolerant::from_value(json!({
        "agent": "work",
        "available": true,
        "options": [{
            "id": "model",
            "label": "Model",
            "default": "opus",
            "choices": [{
                "id": "next",
                "label": "Next",
                "available": false,
                "reason": "a_reason_from_a_newer_daemon"
            }]
        }]
    }))
    .expect("tolerant decode");
    assert_eq!(
        newer.options[0].choices[0].reason,
        Some(protocol::AgentOptionUnavailable::Unknown)
    );
}

#[test]
fn session_new_params_carry_agent_options_only_when_set() {
    let mut params: SessionNewParams = serde_json::from_value(json!({
        "agent": "work",
        "cols": 80,
        "rows": 24
    }))
    .expect("params without agent_options decode");
    assert!(params.agent_options.is_empty());
    assert!(
        serde_json::to_value(&params)
            .expect("serialize params")
            .get("agent_options")
            .is_none(),
        "an empty selection is absent on the wire"
    );
    params.agent_options = [("model", "sonnet"), ("effort", "high")]
        .into_iter()
        .map(|(option, choice)| (option.to_owned(), choice.to_owned()))
        .collect();
    assert_eq!(
        serde_json::to_value(&params).expect("serialize params"),
        json!({
            "agent": "work",
            "cols": 80,
            "rows": 24,
            "agent_options": { "effort": "high", "model": "sonnet" }
        })
    );
    assert_eq!(line_roundtrip(&params), params);
}

/// `skip_repo_hooks` is on the wire only when true, both on the request and
/// on the recorded session.
#[test]
fn skip_repo_hooks_is_on_the_wire_only_when_true() {
    let mut params: SessionNewParams = serde_json::from_value(json!({
        "agent": "work",
        "cols": 80,
        "rows": 24
    }))
    .expect("params without skip_repo_hooks decode");
    assert!(!params.skip_repo_hooks);
    assert!(
        serde_json::to_value(&params)
            .expect("serialize params")
            .get("skip_repo_hooks")
            .is_none(),
        "an unset switch is absent on the wire"
    );
    let explicit_false: SessionNewParams = serde_json::from_value(json!({
        "agent": "work",
        "cols": 80,
        "rows": 24,
        "skip_repo_hooks": false
    }))
    .expect("an explicit false decodes");
    assert!(!explicit_false.skip_repo_hooks);
    assert!(
        serde_json::to_value(&explicit_false)
            .expect("serialize params")
            .get("skip_repo_hooks")
            .is_none(),
        "an explicit false is absent on the wire"
    );

    params.skip_repo_hooks = true;
    assert_eq!(
        serde_json::to_value(&params).expect("serialize params"),
        json!({
            "agent": "work",
            "cols": 80,
            "rows": 24,
            "skip_repo_hooks": true
        })
    );
    assert_eq!(line_roundtrip(&params), params);

    let mut info = running_shell_session(None);
    assert!(
        serde_json::to_value(&info)
            .expect("serialize session")
            .get("skip_repo_hooks")
            .is_none(),
        "a session that runs its repository hooks omits the switch"
    );
    info.skip_repo_hooks = true;
    assert_eq!(
        serde_json::to_value(&info).expect("serialize session")["skip_repo_hooks"],
        json!(true)
    );
    assert_eq!(line_roundtrip(&info), info);
}

/// A host that predates `session_new_skip_repo_hooks_supported` and
/// `host_hooks` decodes both as absent; present values round-trip with each
/// of the seven host hook presence flags kept in its own place.
#[test]
fn host_capabilities_decode_skip_repo_hooks_and_host_hooks() {
    let base = json!({
        "daemon_version": "0.1.0",
        "protocol_version": PROTOCOL_VERSION,
        "supported_agents": [],
        "runtimes": [],
        "git_available": false,
        "worktree_supported": false,
        "terminal_read_supported": false,
        "output_read_supported": false,
        "session_wait_supported": false
    });
    let predating: HostCapabilities =
        serde_json::from_value(base.clone()).expect("a host that predates both fields decodes");
    assert!(!predating.session_new_skip_repo_hooks_supported);
    assert_eq!(predating.host_hooks, None);
    let value = serde_json::to_value(&predating).expect("serialize host capabilities");
    assert!(value.get("session_new_skip_repo_hooks_supported").is_none());
    assert!(value.get("host_hooks").is_none());

    let mut advertised = base;
    advertised["session_new_skip_repo_hooks_supported"] = json!(true);
    advertised["host_hooks"] = json!({
        "pre_create": true,
        "post_create": false,
        "pre_remove": false,
        "post_remove": true,
        "session_start": true,
        "session_stop": false,
        "agent_state": true
    });
    let present: HostCapabilities =
        serde_json::from_value(advertised).expect("a host that advertises both fields decodes");
    assert!(present.session_new_skip_repo_hooks_supported);
    assert_eq!(
        present.host_hooks,
        Some(HostHookScripts {
            pre_create: true,
            post_create: false,
            pre_remove: false,
            post_remove: true,
            session_start: true,
            session_stop: false,
            agent_state: true,
        })
    );
    let value = serde_json::to_value(&present).expect("serialize host capabilities");
    assert_eq!(value["session_new_skip_repo_hooks_supported"], json!(true));
    assert_eq!(
        value["host_hooks"],
        json!({
            "pre_create": true,
            "post_create": false,
            "pre_remove": false,
            "post_remove": true,
            "session_start": true,
            "session_stop": false,
            "agent_state": true
        })
    );
    assert_eq!(line_roundtrip(&present), present);
}

/// The refusal for `skip_repo_hooks` is a daemon-class error with its wire
/// code, names the host route when there is one, and suggests an upgrade.
#[test]
fn session_new_skip_repo_hooks_refusal_is_a_daemon_error() {
    let local = ProtocolError::session_new_skip_repo_hooks_unsupported(None);
    assert_eq!(local.class, ErrorClass::Daemon);
    assert_eq!(local.code, "session_new_skip_repo_hooks_unsupported");
    assert!(local.msg.contains("the local daemon"), "{}", local.msg);
    assert!(
        local
            .recover
            .as_deref()
            .is_some_and(|recover| recover.contains("upgrade the daemon")),
        "{local:?}"
    );

    let routed = ProtocolError::session_new_skip_repo_hooks_unsupported(Some("host-a"));
    assert_eq!(routed.class, ErrorClass::Daemon);
    assert!(routed.msg.contains("host 'host-a'"), "{}", routed.msg);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one test asserts the wire shape of every host capability flag"
)]
fn host_capabilities_json_shape_roundtrips() {
    let caps = HostCapabilities {
        daemon_version: "0.1.0".to_owned(),
        protocol_version: PROTOCOL_VERSION,
        supported_agents: ["shell", "codex", "claude", "hermes"]
            .map(str::to_owned)
            .to_vec(),
        runtimes: vec![
            AgentRuntime {
                agent: "shell".to_owned(),
                agent_base: Some(RuntimeRef::shell()),
                available: true,
                path: None,
                version: None,
                supported: None,
                config_home_id: None,
                display_name: None,
                audience: None,
                options: Vec::new(),
            },
            AgentRuntime {
                agent: "codex".to_owned(),
                agent_base: Some(RuntimeRef::codex()),
                available: true,
                path: Some("/usr/local/bin/codex".to_owned()),
                version: None,
                supported: None,
                config_home_id: None,
                display_name: None,
                audience: None,
                options: Vec::new(),
            },
            AgentRuntime {
                agent: "claude".to_owned(),
                agent_base: Some(RuntimeRef::claude()),
                available: false,
                path: None,
                version: None,
                supported: None,
                config_home_id: None,
                display_name: None,
                audience: None,
                options: Vec::new(),
            },
            AgentRuntime {
                agent: "hermes".to_owned(),
                agent_base: Some(RuntimeRef::hermes()),
                available: true,
                path: Some("/usr/local/bin/hermes".to_owned()),
                version: Some("0.20.0".to_owned()),
                supported: Some(true),
                config_home_id: None,
                display_name: None,
                audience: None,
                options: Vec::new(),
            },
        ],
        git_available: true,
        worktree_supported: true,
        terminal_read_supported: true,
        output_read_supported: true,
        session_wait_supported: true,
        session_search_supported: true,
        session_wait_turn_supported: true,
        session_new_cwd_supported: true,
        session_new_input_ack_supported: true,
        session_new_secret_env_supported: true,
        session_new_request_id_supported: true,
        session_new_context_pin_supported: true,
        session_new_fetch_ref_supported: true,
        session_new_agent_options_supported: true,
        session_attention_isolation_supported: true,
        session_list_tree_filters_supported: true,
        session_retention_selector_supported: true,
        session_remove_tree_supported: false,
        session_loss_groups_supported: false,
        session_adopt_supported: false,
        session_screen_links_supported: false,
        subscribe_heartbeat: None,
        session_new_branch_source_supported: true,
        package_install_commands_supported: true,
        package_install_index_supported: false,
        package_bind_profile_expected_supported: true,
        package_install_index_context_supported: false,
        package_create_profile_supported: true,
        package_create_profile_options_supported: true,
        package_create_preset_supported: true,
        package_remove_profile_supported: true,
        integration_agent_skill_supported: true,
        package_index_apply_supported: true,
        package_setup_supported: true,
        package_create_profile_program_supported: true,
        host_hooks: None,
        runtime_api: Some(1),
        runtime_features: vec!["launch-env-v1".to_owned()],
        session_new_skip_repo_hooks_supported: false,
    };

    let value = serde_json::to_value(&caps).expect("serialize host capabilities");
    assert_eq!(
        value,
        json!({
            "daemon_version": "0.1.0",
            "protocol_version": PROTOCOL_VERSION,
            "supported_agents": ["shell", "codex", "claude", "hermes"],
            "runtimes": [
                { "agent": "shell", "agent_base": "shell", "available": true },
                { "agent": "codex", "agent_base": "codex", "available": true, "path": "/usr/local/bin/codex" },
                { "agent": "claude", "agent_base": "claude", "available": false },
                {
                    "agent": "hermes",
                    "agent_base": "hermes",
                    "available": true,
                    "path": "/usr/local/bin/hermes",
                    "version": "0.20.0",
                    "supported": true
                }
            ],
            "git_available": true,
            "worktree_supported": true,
            "terminal_read_supported": true,
            "output_read_supported": true,
            "session_wait_supported": true,
            "session_search_supported": true,
            "session_wait_turn_supported": true,
            "session_new_cwd_supported": true,
            "session_new_branch_source_supported": true,
            "session_new_input_ack_supported": true,
            "session_new_secret_env_supported": true,
            "session_new_request_id_supported": true,
            "session_new_context_pin_supported": true,
            "session_new_fetch_ref_supported": true,
            "session_new_agent_options_supported": true,
            "session_attention_isolation_supported": true,
            "session_list_tree_filters_supported": true,
            "session_retention_selector_supported": true,
            "package_install_commands_supported": true,
            "package_bind_profile_expected_supported": true,
            "package_create_profile_supported": true,
            "package_create_profile_options_supported": true,
            "package_create_preset_supported": true,
            "package_remove_profile_supported": true,
            "integration_agent_skill_supported": true,
            "package_index_apply_supported": true,
            "package_setup_supported": true,
            "package_create_profile_program_supported": true,
            "runtime_api": 1,
            "runtime_features": ["launch-env-v1"]
        })
    );

    assert_eq!(line_roundtrip(&caps), caps);
}

#[test]
fn the_index_install_flag_is_on_the_wire_only_when_true() {
    let mut caps: HostCapabilities = serde_json::from_value(json!({
        "daemon_version": "0.1.0",
        "protocol_version": PROTOCOL_VERSION,
        "supported_agents": [],
        "runtimes": [],
        "git_available": false,
        "worktree_supported": false,
        "terminal_read_supported": false,
        "output_read_supported": false,
        "session_wait_supported": false
    }))
    .expect("a host that predates the flag decodes");
    assert!(!caps.package_install_index_supported);
    let value = serde_json::to_value(&caps).expect("serialize host capabilities");
    assert!(value.get("package_install_index_supported").is_none());

    caps.package_install_index_supported = true;
    let value = serde_json::to_value(&caps).expect("serialize host capabilities");
    assert_eq!(value["package_install_index_supported"], json!(true));
    assert_eq!(line_roundtrip(&caps), caps);
}

/// The context-index flag is additive: a host that predates it decodes as
/// `false`, `false` is omitted on the wire, and `true` is serialized.
#[test]
fn the_context_index_flag_is_additive() {
    let mut caps: HostCapabilities = serde_json::from_value(json!({
        "daemon_version": "0.1.0",
        "protocol_version": PROTOCOL_VERSION,
        "supported_agents": [],
        "runtimes": [],
        "git_available": false,
        "worktree_supported": false,
        "terminal_read_supported": false,
        "output_read_supported": false,
        "session_wait_supported": false,
        "package_install_index_supported": true
    }))
    .expect("a host that predates the context flag decodes");
    assert!(caps.package_install_index_supported);
    assert!(!caps.package_install_index_context_supported);
    let value = serde_json::to_value(&caps).expect("serialize host capabilities");
    assert!(value
        .get("package_install_index_context_supported")
        .is_none());

    caps.package_install_index_context_supported = true;
    let value = serde_json::to_value(&caps).expect("serialize host capabilities");
    assert_eq!(
        value["package_install_index_context_supported"],
        json!(true)
    );
    assert_eq!(line_roundtrip(&caps), caps);
}

#[test]
fn the_index_trust_kind_is_tagged_and_strict() {
    let trust = PackageTrust::Index {
        index_path: "/var/index.json".to_owned(),
    };
    let value = serde_json::to_value(&trust).expect("serialize the trust");
    assert_eq!(
        value,
        json!({ "kind": "index", "index_path": "/var/index.json" })
    );
    assert_eq!(line_roundtrip(&trust), trust);
    serde_json::from_value::<PackageTrust>(
        json!({ "kind": "index", "index_path": "/i", "extra": 1 }),
    )
    .expect_err("an unknown field is refused");
}

#[test]
fn host_capabilities_ignores_unknown_fields_for_additive_evolution() {
    // A newer host may add capability fields; an older peer must still parse it.
    let raw = r#"{
        "daemon_version": "0.2.0",
        "protocol_version": 5,
        "supported_agents": ["shell"],
        "runtimes": [],
        "git_available": false,
        "worktree_supported": false,
        "terminal_read_supported": false,
        "output_read_supported": false,
        "session_wait_supported": false,
        "future_capability": true
    }"#;
    let caps: HostCapabilities = serde_json::from_str(raw).expect("must ignore unknown fields");
    assert_eq!(caps.daemon_version, "0.2.0");
    assert_eq!(caps.protocol_version, PROTOCOL_VERSION);
    assert!(!caps.git_available);
    assert!(caps.runtimes.is_empty());
    assert!(
        !caps.session_wait_turn_supported,
        "a host that omits the turn-wait flag does not serve session.wait_turn"
    );
    assert!(
        !caps.session_search_supported,
        "a host that omits the search flag does not serve session.search"
    );
    assert!(
        !caps.session_new_cwd_supported,
        "a host that omits the cwd flag ignores cwd on a project-bound session.new"
    );
    assert!(
        !caps.session_new_input_ack_supported,
        "a host that omits the ack flag drops input_ack_timeout_ms"
    );
    assert!(
        !caps.session_new_secret_env_supported,
        "a host that omits the secret_env flag drops secret_env"
    );
    assert!(
        !caps.session_new_request_id_supported,
        "a host that omits the request-id flag drops client_request_id"
    );
    assert!(
        !caps.package_install_commands_supported,
        "a host that omits the commands flag rejects accept_commands"
    );
    assert!(
        !caps.package_install_index_supported,
        "a host that omits the index flag rejects the index trust kind"
    );
    assert!(
        !caps.package_install_index_context_supported,
        "a host that omits the context flag cannot authorize a context package"
    );
    assert!(
        !caps.package_bind_profile_expected_supported,
        "a host that omits the expected-pin flag rejects expected_previous"
    );
    assert!(
        !caps.package_create_profile_supported,
        "a host that omits the create-profile flag answers package.create_profile with method_not_found"
    );
    assert!(
        !caps.package_create_profile_options_supported,
        "a host that omits the create-options flag rejects options_toml"
    );
    assert!(
        !caps.package_create_preset_supported,
        "a host that omits the create-preset flag answers package.create_preset with method_not_found"
    );
    assert!(
        !caps.package_remove_profile_supported,
        "a host that omits the remove-profile flag answers package.remove_profile with method_not_found"
    );
    assert!(
        !caps.integration_agent_skill_supported,
        "a host that omits the agent-skill flag rejects skill and skill_only"
    );
    assert!(
        !caps.package_setup_supported,
        "a host that omits the setup flag refuses `plugin run` with setup_unsupported"
    );
    assert!(
        !caps.package_create_profile_program_supported,
        "a host that omits the program flag gets nothing sent for `--program`"
    );
}

#[test]
fn a_profile_bind_names_the_pin_it_expects_to_replace_only_when_it_has_one() {
    let digest = format!("sha256:{}", "a".repeat(64));
    let params = |expected: serde_json::Value| {
        let mut value = json!({"profile": "work", "dry_run": false});
        if !expected.is_null() {
            value["expected_previous"] = expected;
        }
        serde_json::from_value::<PackageBindProfileParams>(value)
    };

    let unconditional = params(serde_json::Value::Null).expect("no condition");
    let unpinned = params(json!("unpinned")).expect("expects no pin");
    let pinned = params(json!({"pinned": {"digest": digest}})).expect("expects a pin");

    assert_eq!(unconditional.expected_previous, None);
    assert_eq!(unpinned.expected_previous, Some(ExpectedPin::Unpinned));
    assert!(matches!(
        pinned.expected_previous,
        Some(ExpectedPin::Pinned { .. })
    ));
    assert_eq!(
        serde_json::to_value(&unconditional).expect("serialize"),
        json!({"profile": "work", "dry_run": false}),
        "an unconditional bind is the wire shape an older daemon accepts"
    );
    assert_eq!(
        serde_json::to_value(&unpinned).expect("serialize")["expected_previous"],
        json!("unpinned")
    );
    params(json!({"pinned": {}})).expect_err("a pin needs its digest");
    params(json!("any")).expect_err("only `unpinned` is a bare word");
}

#[test]
fn netbird_cli_missing_has_discovery_class_stable_code_and_recover() {
    let err = ProtocolError::netbird_cli_missing();
    assert_eq!(err.class, ErrorClass::Discovery);
    assert_eq!(err.code, "netbird_cli_missing");
    assert!(
        err.recover.is_some(),
        "missing CLI should suggest a recovery: {err:?}"
    );
    let back = line_roundtrip(&err);
    assert_eq!(back, err);
}

#[test]
fn netbird_state_unavailable_has_discovery_class_stable_code_and_detail() {
    let err = ProtocolError::netbird_state_unavailable("daemon not running");
    assert_eq!(err.class, ErrorClass::Discovery);
    assert_eq!(err.code, "netbird_state_unavailable");
    assert!(
        err.msg.contains("daemon not running"),
        "message must carry the detail: {}",
        err.msg
    );
    assert!(
        err.recover.is_some(),
        "unavailable state should suggest a recovery: {err:?}"
    );
    let back = line_roundtrip(&err);
    assert_eq!(back, err);
}

#[test]
fn host_unknown_has_discovery_class_stable_code_and_names_host() {
    let err = ProtocolError::host_unknown("build-box");
    assert_eq!(err.class, ErrorClass::Discovery);
    assert_eq!(err.code, "host_unknown");
    assert!(
        err.msg.contains("build-box"),
        "message must name the host: {}",
        err.msg
    );
    let back = line_roundtrip(&err);
    assert_eq!(back, err);
}

#[test]
fn host_unreachable_has_transport_class_stable_code_names_host_and_recover() {
    let err = ProtocolError::host_unreachable("build-box");
    assert_eq!(err.class, ErrorClass::Transport);
    assert_eq!(err.code, "host_unreachable");
    assert!(
        err.msg.contains("build-box"),
        "message must name the host: {}",
        err.msg
    );
    assert!(
        err.recover.is_some(),
        "unreachable host should suggest a recovery: {err:?}"
    );
    let back = line_roundtrip(&err);
    assert_eq!(back, err);
}

#[test]
fn remote_daemon_unavailable_has_daemon_class_stable_code_and_names_host() {
    let err = ProtocolError::remote_daemon_unavailable("build-box");
    assert_eq!(err.class, ErrorClass::Daemon);
    assert_eq!(err.code, "remote_daemon_unavailable");
    assert!(
        err.msg.contains("build-box"),
        "message must name the host: {}",
        err.msg
    );
    let back = line_roundtrip(&err);
    assert_eq!(back, err);
}

#[test]
fn assistant_error_codes_have_expected_classes_and_recovery() {
    let no_agent = ProtocolError::no_capable_agent();
    assert_eq!(no_agent.class, ErrorClass::Runtime);
    assert_eq!(no_agent.code, "no_capable_agent");
    assert!(no_agent.recover.is_some());

    let unavailable = ProtocolError::bundle_unavailable("/cache/knowledge");
    assert_eq!(unavailable.class, ErrorClass::Runtime);
    assert_eq!(unavailable.code, "bundle_unavailable");
    assert!(unavailable.msg.contains("/cache/knowledge"));

    let materialization = ProtocolError::materialization_failed("/cache/knowledge", "denied");
    assert_eq!(materialization.class, ErrorClass::Runtime);
    assert_eq!(materialization.code, "materialization_failed");
    assert!(materialization.msg.contains("denied"));

    let unreadable = ProtocolError::agent_cannot_read_bundle("/cache/knowledge", "sandbox");
    assert_eq!(unreadable.class, ErrorClass::Runtime);
    assert_eq!(unreadable.code, "agent_cannot_read_bundle");
    assert!(unreadable.msg.contains("sandbox"));

    let unsupported = ProtocolError::assistant_method_unsupported("assistant.materialize");
    assert_eq!(unsupported.class, ErrorClass::Daemon);
    assert_eq!(unsupported.code, "assistant_method_unsupported");
    assert!(unsupported.recover.is_some());
}

#[test]
fn project_prompt_json_shape_roundtrips() {
    let result = protocol::ProjectPromptResult {
        name: "issue".to_owned(),
        content: "Process ${title}\n\n${body}".to_owned(),
        layer: protocol::PromptLayer::InRepo,
    };
    assert_eq!(line_roundtrip(&result), result);

    // PromptLayer serializes in snake_case, the contract the two clients share.
    let value: Value = serde_json::to_value(&result).expect("to_value");
    assert_eq!(value["layer"], json!("in_repo"));
    assert_eq!(
        serde_json::to_value(protocol::PromptLayer::Host).expect("to_value"),
        json!("host")
    );

    let params = protocol::ProjectPromptParams {
        reference: "ui".to_owned(),
        name: "issue".to_owned(),
    };
    assert_eq!(line_roundtrip(&params), params);
}

#[test]
fn project_action_json_shape_roundtrips() {
    let result = protocol::ProjectActionResult {
        provider: protocol::ProviderKind::GithubPr,
        agent: "codex".to_owned(),
        base_branch: Some("main".to_owned()),
        branch: None,
        prompt_name: "pr-review".to_owned(),
        prompt_content: "Review ${title}\n\n${body}".to_owned(),
    };
    assert_eq!(line_roundtrip(&result), result);

    let value: Value = serde_json::to_value(&result).expect("to_value");
    assert_eq!(
        value,
        json!({
            "provider": "github_pr",
            "agent": "codex",
            "base_branch": "main",
            "prompt_name": "pr-review",
            "prompt_content": "Review ${title}\n\n${body}"
        })
    );

    let params = protocol::ProjectActionParams {
        reference: "ui".to_owned(),
        name: "review-pr".to_owned(),
    };
    assert_eq!(line_roundtrip(&params), params);
}

#[test]
fn project_action_omits_absent_optional_fields() {
    let result = protocol::ProjectActionResult {
        provider: protocol::ProviderKind::None,
        agent: "shell".to_owned(),
        base_branch: None,
        branch: Some("feature/static".to_owned()),
        prompt_name: "task".to_owned(),
        prompt_content: "Do the task".to_owned(),
    };

    let value: Value = serde_json::to_value(&result).expect("to_value");
    assert!(
        !value
            .as_object()
            .expect("object")
            .contains_key("base_branch"),
        "absent base_branch must be omitted: {value}"
    );
    assert_eq!(value["branch"], json!("feature/static"));

    let back = line_roundtrip(&result);
    assert_eq!(back, result);
}

#[test]
fn action_summary_json_shape_roundtrips() {
    let summary = protocol::ActionSummary {
        name: "issue".to_owned(),
        provider: protocol::ProviderKind::LinearIssue,
        template: "linear".to_owned(),
        layer: protocol::PromptLayer::Host,
    };
    assert_eq!(line_roundtrip(&summary), summary);

    let value: Value = serde_json::to_value(&summary).expect("to_value");
    assert_eq!(
        value,
        json!({
            "name": "issue",
            "provider": "linear_issue",
            "template": "linear",
            "layer": "host"
        })
    );

    let result = protocol::ProjectActionsResult {
        actions: vec![summary],
    };
    assert_eq!(line_roundtrip(&result), result);

    let params = protocol::ProjectActionsParams {
        reference: "ui".to_owned(),
    };
    assert_eq!(line_roundtrip(&params), params);
}

fn host_id() -> HostId {
    HostId::parse(&governance_id("host_")).expect("valid host fixture id")
}

fn relay_id() -> RelayId {
    RelayId::parse(&governance_id("relay_")).expect("valid relay fixture id")
}

fn principal_id() -> PrincipalId {
    PrincipalId::parse(&governance_id("principal_")).expect("valid principal fixture id")
}

fn team_id() -> TeamId {
    TeamId::parse(&governance_id("team_")).expect("valid team fixture id")
}

fn approval_key_reference() -> ApprovalKeyReference {
    ApprovalKeyReference::from_ed25519_verifying_key_bytes([7; 32])
}

fn proposal() -> TransferProposal {
    TransferProposal::new(
        TransferCoordinates::new(
            relay_id(),
            host_id(),
            OwnerRevision::new(7).expect("nonzero revision"),
            HostOwner::Principal(principal_id()),
            HostOwner::Team(team_id()),
        ),
        ProposalId::parse(&governance_id("proposal_")).expect("valid proposal id"),
        ProposalNonce::parse(&governance_id("nonce_")).expect("valid nonce"),
        ProposalExpiry::parse("2026-09-03T10:00:00Z").expect("canonical expiry"),
    )
}

fn transfer_candidate() -> TransferOutcomeCandidate {
    let proposal = proposal();
    TransferOutcomeCandidate::new(
        TransferOutcomeId::from_proposal_id(proposal.proposal_id()),
        proposal,
        OwnerRevision::new(8).expect("next revision"),
        ShareSuspensionIntent::AllActiveShares,
        approval_key_reference(),
    )
    .expect("candidate advances exactly once")
}

fn governance_id_with_byte(prefix: &str, byte: u8) -> String {
    use base64::prelude::{Engine as _, BASE64_URL_SAFE_NO_PAD};

    format!("{prefix}{}", BASE64_URL_SAFE_NO_PAD.encode([byte; 32]))
}

#[test]
fn governance_identifiers_have_distinct_canonical_wire_types() {
    let host = host_id();
    let relay = relay_id();
    let principal = principal_id();
    let team = team_id();

    assert_eq!(
        serde_json::to_value(&host).expect("serialize host"),
        json!(host.as_str())
    );
    assert_eq!(line_roundtrip(&host), host);
    assert_eq!(line_roundtrip(&relay), relay);
    assert_eq!(line_roundtrip(&principal), principal);
    assert_eq!(line_roundtrip(&team), team);

    for invalid in [
        "host_",
        "host_A",
        &format!("host_{}", "A".repeat(GOVERNANCE_ID_PAYLOAD_BYTES - 1)),
        &format!("host_{}", "A".repeat(GOVERNANCE_ID_PAYLOAD_BYTES + 1)),
        &format!("host_{}", "a".repeat(GOVERNANCE_ID_PAYLOAD_BYTES)),
        &format!("host_{}=", "A".repeat(GOVERNANCE_ID_PAYLOAD_BYTES - 1)),
    ] {
        HostId::parse(invalid).expect_err("noncanonical host id must fail");
    }

    for wrong_type in [relay.as_str(), principal.as_str(), team.as_str()] {
        serde_json::from_value::<HostId>(json!(wrong_type))
            .expect_err("a differently tagged identifier must not substitute for HostId");
    }
    for wrong_json_kind in [json!(null), json!(7), json!([]), json!({})] {
        serde_json::from_value::<HostId>(wrong_json_kind)
            .expect_err("identifier must be a canonical JSON string");
    }
}

#[test]
fn approval_key_reference_preserves_unvalidated_ed25519_payloads() {
    let asymmetric = std::array::from_fn(|index| {
        u8::try_from(index).expect("the fixed fixture index fits in u8")
    });
    for payload in [[0; 32], [u8::MAX; 32], asymmetric] {
        let reference = ApprovalKeyReference::from_ed25519_verifying_key_bytes(payload);

        assert_eq!(reference.ed25519_verifying_key_bytes(), payload);
        assert_eq!(
            ApprovalKeyReference::parse(reference.as_str())
                .expect("canonical approval-key reference")
                .ed25519_verifying_key_bytes(),
            payload
        );
    }
    assert_eq!(
        ApprovalKeyReference::from_ed25519_verifying_key_bytes([42; 32]).as_str(),
        governance_id_with_byte("approval_key_", 42)
    );
}

#[test]
fn transfer_outcome_id_uses_the_proposal_payload_with_its_own_type_tag() {
    let proposal = ProposalId::parse("proposal_AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8")
        .expect("canonical asymmetric proposal id");
    let outcome = TransferOutcomeId::from_proposal_id(&proposal);

    assert_eq!(
        outcome.as_str(),
        "outcome_AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8"
    );
    assert_eq!(
        TransferOutcomeId::from_proposal_id(&proposal),
        outcome,
        "derivation must be deterministic"
    );
    ProposalId::parse(outcome.as_str())
        .expect_err("an outcome identifier must not substitute for a proposal identifier");
    TransferOutcomeId::parse(proposal.as_str())
        .expect_err("a proposal identifier must not substitute for an outcome identifier");
}

#[test]
fn transfer_outcome_candidate_rejects_an_identity_not_derived_from_its_proposal() {
    let proposal = proposal();
    let arbitrary = TransferOutcomeId::parse(&governance_id_with_byte("outcome_", 1))
        .expect("canonical but unrelated outcome id");

    assert!(matches!(
        TransferOutcomeCandidate::new(
            arbitrary,
            proposal,
            OwnerRevision::new(8).expect("next revision"),
            ShareSuspensionIntent::AllActiveShares,
            approval_key_reference(),
        ),
        Err(protocol::TransferOutcomeError::OutcomeId)
    ));
}

proptest! {
    #[test]
    fn approval_key_references_round_trip_every_unvalidated_32_byte_payload(bytes in prop::array::uniform32(any::<u8>())) {
        let reference = ApprovalKeyReference::from_ed25519_verifying_key_bytes(bytes);
        let parsed = ApprovalKeyReference::parse(reference.as_str())
            .expect("constructor output must remain canonical");

        prop_assert_eq!(parsed.ed25519_verifying_key_bytes(), bytes);
        prop_assert_eq!(parsed, reference);
    }

    #[test]
    fn transfer_outcome_ids_preserve_every_canonical_proposal_payload(bytes in prop::array::uniform32(any::<u8>())) {
        use base64::prelude::{Engine as _, BASE64_URL_SAFE_NO_PAD};

        let encoded = BASE64_URL_SAFE_NO_PAD.encode(bytes);
        let proposal = ProposalId::parse(&format!("proposal_{encoded}"))
            .expect("base64url encoding must form a canonical proposal id");
        let outcome = TransferOutcomeId::from_proposal_id(&proposal);
        let repeated = TransferOutcomeId::from_proposal_id(&proposal);
        let mut different_bytes = bytes;
        different_bytes[0] = different_bytes[0].wrapping_add(1);
        let different_proposal = ProposalId::parse(&format!(
            "proposal_{}",
            BASE64_URL_SAFE_NO_PAD.encode(different_bytes)
        ))
        .expect("changed payload must form a canonical proposal id");
        let different_outcome = TransferOutcomeId::from_proposal_id(&different_proposal);

        prop_assert_eq!(outcome.as_str(), format!("outcome_{encoded}"));
        prop_assert_eq!(outcome.as_str(), repeated.as_str());
        prop_assert_ne!(outcome.as_str(), proposal.as_str());
        prop_assert_ne!(outcome.as_str(), different_outcome.as_str());
        prop_assert!(TransferOutcomeId::parse(outcome.as_str()).is_ok());
        prop_assert!(ProposalId::parse(outcome.as_str()).is_err());
    }
}

fn complete_governance_status(
    enrollment_status: EnrollmentStatus,
    quarantine: Option<QuarantineReason>,
) -> HostGovernanceStatus {
    HostGovernanceStatus::new(
        host_id(),
        Some(EnrollmentInfo::new(
            relay_id(),
            enrollment_status,
            EnrollmentRevision::new(1).expect("nonzero enrollment revision"),
        )),
        Some(HostOwner::Principal(principal_id())),
        Some(OwnerRevision::new(1).expect("nonzero owner revision")),
        quarantine,
        approval_key_reference(),
    )
    .expect("complete governance state")
}

#[test]
fn governance_status_lifecycle_and_presence_matrix_is_strict() {
    let statuses = [
        (EnrollmentStatus::Disabled, None),
        (EnrollmentStatus::PendingLocalCommit, None),
        (EnrollmentStatus::Active, None),
        (EnrollmentStatus::Rotating, None),
        (
            EnrollmentStatus::Quarantined,
            Some(QuarantineReason::ProjectionConflict),
        ),
        (EnrollmentStatus::LocallyUnenrolled, None),
    ];
    let partial_coordinates = [
        (true, false, false),
        (false, true, false),
        (false, false, true),
        (true, true, false),
        (true, false, true),
        (false, true, true),
    ];

    for (enrollment_status, expected_quarantine) in statuses {
        let status = complete_governance_status(enrollment_status, expected_quarantine);
        assert_eq!(line_roundtrip(&status), status);
        assert_eq!(status.quarantine(), expected_quarantine);

        let incompatible_quarantine = if enrollment_status == EnrollmentStatus::Quarantined {
            None
        } else {
            Some(QuarantineReason::HostIdentityClone)
        };
        HostGovernanceStatus::new(
            host_id(),
            Some(EnrollmentInfo::new(
                relay_id(),
                enrollment_status,
                EnrollmentRevision::new(1).expect("nonzero enrollment revision"),
            )),
            Some(HostOwner::Principal(principal_id())),
            Some(OwnerRevision::new(1).expect("nonzero owner revision")),
            incompatible_quarantine,
            approval_key_reference(),
        )
        .expect_err("only quarantined enrollment may carry exactly one quarantine reason");

        for (has_enrollment, has_owner, has_revision) in partial_coordinates {
            HostGovernanceStatus::new(
                host_id(),
                has_enrollment.then(|| {
                    EnrollmentInfo::new(
                        relay_id(),
                        enrollment_status,
                        EnrollmentRevision::new(1).expect("nonzero enrollment revision"),
                    )
                }),
                has_owner.then(|| HostOwner::Principal(principal_id())),
                has_revision.then(|| OwnerRevision::new(1).expect("nonzero owner revision")),
                None,
                approval_key_reference(),
            )
            .expect_err("every partial enrollment, owner, and revision combination must fail");
        }
    }
}

#[test]
fn governance_status_raw_json_rejects_duplicate_missing_and_unknown_fields() {
    let status = complete_governance_status(EnrollmentStatus::Active, None);
    let wire = serde_json::to_string(&status).expect("serialize complete governance status");
    let prefix = wire
        .strip_suffix('}')
        .expect("serialized status must be an object");

    for field in [
        "owner_revision",
        "host_id",
        "enrollment",
        "owner",
        "quarantine",
        "approval_key_reference",
    ] {
        let duplicate = format!(r#"{prefix},"{field}":null}}"#);
        serde_json::from_str::<HostGovernanceStatus>(&duplicate)
            .expect_err("duplicate status field must fail before accepting its value");
    }
    let unknown = format!(r#"{prefix},"unknown":null}}"#);
    serde_json::from_str::<HostGovernanceStatus>(&unknown)
        .expect_err("unknown status field must fail closed");

    let wire_value = serde_json::to_value(status).expect("serialize status as JSON value");
    for field in [
        "host_id",
        "enrollment",
        "owner",
        "owner_revision",
        "quarantine",
        "approval_key_reference",
    ] {
        let mut missing = wire_value.clone();
        missing
            .as_object_mut()
            .expect("serialized status must be an object")
            .remove(field);
        let missing =
            serde_json::to_string(&missing).expect("serialize missing status as raw JSON");
        let error = serde_json::from_str::<HostGovernanceStatus>(&missing)
            .expect_err("required status field must not be omitted");
        assert!(
            error.to_string().contains("missing field") && error.to_string().contains(field),
            "missing {field} must use Serde's missing-field error, got {error}",
        );
    }
}

proptest! {
    #[test]
    fn canonical_host_ids_round_trip_for_every_32_byte_payload(bytes in prop::array::uniform32(any::<u8>())) {
        use base64::prelude::{Engine as _, BASE64_URL_SAFE_NO_PAD};

        let encoded = BASE64_URL_SAFE_NO_PAD.encode(bytes);
        prop_assert_eq!(encoded.len(), GOVERNANCE_ID_PAYLOAD_BYTES);
        let value = format!("host_{encoded}");
        let id = HostId::parse(&value).expect("base64url encoding must be canonical");
        prop_assert_eq!(id.as_str(), value);
        let serialized = serde_json::to_string(&id).expect("serialize host id");
        let parsed: HostId = serde_json::from_str(&serialized).expect("deserialize host id");
        prop_assert_eq!(parsed, id);
    }
}

#[test]
fn governance_revisions_are_nonzero_canonical_decimal_and_checked() {
    OwnerRevision::new(0).expect_err("zero owner revision must fail");
    EnrollmentRevision::new(0).expect_err("zero enrollment revision must fail");
    for invalid in ["0", "01", "+1", "", "18446744073709551616"] {
        OwnerRevision::parse(invalid).expect_err("noncanonical revision must fail");
    }

    let owner = OwnerRevision::new(9_007_199_254_740_993).expect("nonzero revision");
    assert_eq!(
        serde_json::to_value(owner).expect("serialize revision"),
        json!("9007199254740993")
    );
    assert_eq!(line_roundtrip(&owner), owner);
    assert_eq!(
        owner.checked_next().expect("advance revision").get(),
        owner.get() + 1
    );
    OwnerRevision::new(u64::MAX)
        .expect("maximum revision is representable")
        .checked_next()
        .expect_err("revision overflow must fail instead of wrapping");
}

#[test]
fn proposal_expiry_requires_a_canonical_rfc3339_json_string() {
    for wrong_json_kind in [json!(null), json!(7), json!([]), json!({})] {
        serde_json::from_value::<ProposalExpiry>(wrong_json_kind)
            .expect_err("proposal expiry must be a JSON string");
    }

    ProposalExpiry::parse("2026-09-03T10:00:00Z").expect("canonical UTC expiry");
    ProposalExpiry::parse("2026-09-03T10:00:00.1Z").expect("one-digit fractional UTC expiry");
    ProposalExpiry::parse("2026-09-03T10:00:00.123456789Z")
        .expect("maximum nanosecond fractional UTC expiry");
    for invalid in [
        "2026-09-03T10:00:00",
        "2026-09-03T10:00:00+00:00",
        "2026-09-03T10:00:00.000Z",
        "2026-09-03T10:00:00.1230Z",
        "2026-09-03T10:00:00.1234567890Z",
        "2026-09-03t10:00:00Z",
        "2026-09-03T10:00:00z",
        "not-a-timestamp",
    ] {
        ProposalExpiry::parse(invalid)
            .expect_err("expiry must use the exact canonical RFC3339 spelling");
    }

    let mut wire = serde_json::to_value(proposal()).expect("serialize proposal");
    wire.as_object_mut()
        .expect("proposal object")
        .remove("expiry");
    serde_json::from_value::<TransferProposal>(wire)
        .expect_err("a transfer proposal must carry an expiry");
}

#[test]
fn proposal_expiry_is_expired_at_uses_a_closed_boundary() {
    let expiry = ProposalExpiry::parse("2026-09-03T10:00:00.123456789Z")
        .expect("canonical fractional expiry");
    let parse = |value| {
        time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
            .expect("canonical comparison time")
    };

    assert!(!expiry.is_expired_at(parse("2026-09-03T10:00:00.123456788Z")));
    assert!(expiry.is_expired_at(parse("2026-09-03T10:00:00.123456789Z")));
    assert!(expiry.is_expired_at(parse("2026-09-03T10:00:00.123456790Z")));
}

#[test]
fn host_owner_and_governance_status_serialization_are_strict() {
    let owner = HostOwner::Principal(principal_id());
    assert_eq!(
        serde_json::to_value(&owner).expect("serialize owner"),
        json!({"kind":"principal", "id": governance_id("principal_")})
    );
    serde_json::from_value::<HostOwner>(json!({
        "kind": "principal",
        "id": governance_id("principal_"),
        "team_id": governance_id("team_")
    }))
    .expect_err("owner must not represent co-ownership");

    let status = quarantined_governance_status();
    assert_eq!(line_roundtrip(&status), status);
    assert!(status.enrollment().is_some());
    assert!(status.owner().is_some());
    assert_eq!(
        status.owner_revision(),
        Some(OwnerRevision::new(8).expect("nonzero owner revision"))
    );
    assert_eq!(
        status.quarantine(),
        Some(QuarantineReason::ProjectionConflict)
    );
}

#[test]
fn host_governance_status_rejects_inconsistent_coordinates() {
    let status = quarantined_governance_status();

    let mut missing_governed_revision =
        serde_json::to_value(&status).expect("serialize governed status");
    missing_governed_revision["owner_revision"] = Value::Null;
    serde_json::from_value::<HostGovernanceStatus>(missing_governed_revision)
        .expect_err("governance state must reject a null owner revision");

    HostGovernanceStatus::new(
        host_id(),
        None,
        Some(HostOwner::Team(team_id())),
        None,
        None,
        approval_key_reference(),
    )
    .expect_err("an owner without enrollment must fail");
    HostGovernanceStatus::new(
        host_id(),
        Some(EnrollmentInfo::new(
            relay_id(),
            EnrollmentStatus::Active,
            EnrollmentRevision::new(1).expect("nonzero revision"),
        )),
        Some(HostOwner::Team(team_id())),
        Some(OwnerRevision::new(1).expect("nonzero owner revision")),
        Some(QuarantineReason::HostIdentityClone),
        approval_key_reference(),
    )
    .expect_err("only quarantined enrollment may carry a quarantine reason");

    let mut unknown = serde_json::to_value(&status).expect("serialize status");
    unknown["private_key"] = json!("must-not-be-accepted");
    serde_json::from_value::<HostGovernanceStatus>(unknown)
        .expect_err("safe status must reject unknown fields");

    HostGovernanceStatus::new(
        host_id(),
        Some(EnrollmentInfo::new(
            relay_id(),
            EnrollmentStatus::Active,
            EnrollmentRevision::new(1).expect("nonzero enrollment revision"),
        )),
        Some(HostOwner::Team(team_id())),
        None,
        None,
        approval_key_reference(),
    )
    .expect_err("governance state must carry an owner revision");
    HostGovernanceStatus::new(
        host_id(),
        None,
        None,
        Some(OwnerRevision::new(1).expect("nonzero owner revision")),
        None,
        approval_key_reference(),
    )
    .expect_err("never-enrolled state must not carry an owner revision");
}

#[test]
fn never_enrolled_governance_status_requires_reference_and_null_revision() {
    let never_enrolled =
        HostGovernanceStatus::new(host_id(), None, None, None, None, approval_key_reference())
            .expect("a bootstrapped never-enrolled host remains inspectable");
    let serialized =
        serde_json::to_value(&never_enrolled).expect("serialize never-enrolled status");
    assert_eq!(serialized["enrollment"], Value::Null);
    assert_eq!(serialized["owner"], Value::Null);
    assert_eq!(serialized["owner_revision"], Value::Null);
    assert_eq!(
        serialized["approval_key_reference"],
        json!(approval_key_reference().as_str())
    );
    assert_eq!(
        serde_json::from_value::<HostGovernanceStatus>(serialized.clone())
            .expect("explicit null owner revision must remain valid when never enrolled"),
        never_enrolled
    );

    let mut missing_reference = serialized.clone();
    missing_reference
        .as_object_mut()
        .expect("governance status object")
        .remove("approval_key_reference");
    serde_json::from_value::<HostGovernanceStatus>(missing_reference)
        .expect_err("a safe inspect response must include the approval-key reference");

    let mut missing_revision = serialized.clone();
    missing_revision
        .as_object_mut()
        .expect("governance status object")
        .remove("owner_revision");
    serde_json::from_value::<HostGovernanceStatus>(missing_revision)
        .expect_err("a safe inspect response must include the owner revision");
    let mut unexpected_revision = serialized.clone();
    unexpected_revision["owner_revision"] = json!("1");
    serde_json::from_value::<HostGovernanceStatus>(unexpected_revision)
        .expect_err("never-enrolled status must reject an owner revision");
    let mut null_reference = serialized;
    null_reference["approval_key_reference"] = Value::Null;
    serde_json::from_value::<HostGovernanceStatus>(null_reference)
        .expect_err("a null approval-key reference must fail closed");
}

fn quarantined_governance_status() -> HostGovernanceStatus {
    let enrollment = EnrollmentInfo::new(
        relay_id(),
        EnrollmentStatus::Quarantined,
        EnrollmentRevision::new(4).expect("nonzero enrollment revision"),
    );
    HostGovernanceStatus::new(
        host_id(),
        Some(enrollment),
        Some(HostOwner::Principal(principal_id())),
        Some(OwnerRevision::new(8).expect("nonzero owner revision")),
        Some(QuarantineReason::ProjectionConflict),
        approval_key_reference(),
    )
    .expect("consistent governance status")
}

#[test]
fn transfer_proposal_compares_only_its_private_nonce() {
    let original = proposal();
    let same_nonce_different_proposal = TransferProposal::new(
        TransferCoordinates::new(
            relay_id(),
            host_id(),
            OwnerRevision::new(8).expect("different nonzero revision"),
            HostOwner::Team(team_id()),
            HostOwner::Principal(principal_id()),
        ),
        ProposalId::parse(&governance_id_with_byte("proposal_", 1))
            .expect("different canonical proposal id"),
        ProposalNonce::parse(&governance_id("nonce_")).expect("same canonical nonce"),
        ProposalExpiry::parse("2026-09-03T10:00:01Z").expect("different canonical expiry"),
    );
    let different_nonce_same_coordinates = TransferProposal::new(
        TransferCoordinates::new(
            original.relay_id().clone(),
            original.host_id().clone(),
            original.owner_revision(),
            original.current_owner().clone(),
            original.target().clone(),
        ),
        original.proposal_id().clone(),
        ProposalNonce::parse(&governance_id_with_byte("nonce_", 1))
            .expect("different canonical nonce"),
        original.expiry().clone(),
    );

    assert!(original.has_same_nonce(&same_nonce_different_proposal));
    assert_ne!(original, same_nonce_different_proposal);
    assert!(!original.has_same_nonce(&different_nonce_same_coordinates));
    assert_ne!(original, different_nonce_same_coordinates);

    let debug = format!("{original:?}");
    assert!(!debug.contains("nonce_"));
    assert!(debug.contains("[REDACTED]"));
    assert_eq!(
        serde_json::to_value(&original).expect("serialize proposal")["nonce"],
        json!(governance_id("nonce_")),
        "the comparison seam must not change the canonical proposal wire field"
    );
}

#[test]
fn proposal_nonce_deserializes_canonically_without_exposing_its_value() {
    let canonical = governance_id("nonce_");
    let nonce = ProposalNonce::parse(&canonical).expect("canonical nonce");
    assert_eq!(
        serde_json::to_value(&nonce).expect("serialize nonce"),
        json!(canonical),
        "nonce serialization must preserve its canonical wire value"
    );
    assert_eq!(
        serde_json::from_value::<ProposalNonce>(json!(canonical)).expect("deserialize nonce"),
        nonce,
        "nonce deserialization must retain its exact canonical value"
    );
    assert_eq!(
        format!("{nonce:?}"),
        "ProposalNonce([REDACTED])",
        "the nonce debug representation must not disclose its canonical value"
    );
    assert!(
        serde_json::from_value::<ProposalNonce>(json!(format!("{canonical}="))).is_err(),
        "padded nonce wire values must remain noncanonical"
    );
}

#[test]
fn transfer_outcome_binds_all_coordinates_and_redacts_sensitive_values() {
    let candidate = transfer_candidate();
    assert_eq!(
        candidate.outcome_id(),
        &TransferOutcomeId::from_proposal_id(candidate.proposal().proposal_id()),
        "a candidate must accept the proposal-derived outcome identity"
    );
    let payload = candidate
        .canonical_payload()
        .expect("encode canonical signing payload");
    assert_eq!(payload.as_slice(), transfer_outcome_payload_golden());
    assert_eq!(
        candidate
            .canonical_payload()
            .expect("repeat canonical payload")
            .as_slice(),
        payload.as_slice()
    );

    let signature = HostApprovalSignature::parse(&format!("sig_{}", "A".repeat(86)))
        .expect("canonical Ed25519 signature");
    let outcome = SignedTransferOutcome::new(candidate, signature);
    assert_eq!(line_roundtrip(&outcome), outcome);
    assert_eq!(
        outcome
            .canonical_payload()
            .expect("outcome payload")
            .as_slice(),
        payload.as_slice()
    );

    let debug = format!("{outcome:?}");
    assert!(!debug.contains("nonce_"));
    assert!(!debug.contains("sig_A"));
    assert!(debug.contains("[REDACTED]"));

    let mut unknown = serde_json::to_value(&outcome).expect("serialize outcome");
    unknown["relay_signature"] = json!("must-not-be-accepted");
    serde_json::from_value::<SignedTransferOutcome>(unknown)
        .expect_err("outcome must reject unknown fields");
    HostApprovalSignature::parse(&format!("sig_{}=", "A".repeat(85)))
        .expect_err("padded signature must fail");
    HostApprovalSignature::parse(&format!("sig_{}", "A".repeat(85)))
        .expect_err("short signature must fail");
    HostApprovalSignature::parse(&format!("sig_{}", "A".repeat(87)))
        .expect_err("long signature must fail");
    HostApprovalSignature::parse(&format!("sig_{}!", "A".repeat(85)))
        .expect_err("non-base64url signature must fail");
}

fn transfer_outcome_payload_golden() -> Vec<u8> {
    fn field(payload: &mut Vec<u8>, value: &str) {
        let length = u32::try_from(value.len()).expect("fixture field length fits in u32");
        payload.extend_from_slice(&length.to_be_bytes());
        payload.extend_from_slice(value.as_bytes());
    }

    let mut expected = b"pohunek.host-approval.transfer-outcome.v1\0".to_vec();
    field(&mut expected, &governance_id("outcome_"));
    field(&mut expected, &governance_id("relay_"));
    field(&mut expected, &governance_id("host_"));
    expected.extend_from_slice(&7_u64.to_be_bytes());
    expected.extend_from_slice(&8_u64.to_be_bytes());
    expected.push(1);
    field(&mut expected, &governance_id("principal_"));
    expected.push(2);
    field(&mut expected, &governance_id("team_"));
    field(&mut expected, &governance_id("proposal_"));
    field(&mut expected, &governance_id("nonce_"));
    field(&mut expected, "2026-09-03T10:00:00Z");
    expected.push(1);
    expected.push(1);
    field(&mut expected, approval_key_reference().as_str());
    expected
}

fn payload_after_wire_tamper(wire: &Value, tamper: fn(&mut Value)) -> zeroize::Zeroizing<Vec<u8>> {
    let mut tampered = wire.clone();
    tamper(&mut tampered);
    serde_json::from_value::<TransferOutcomeCandidate>(tampered)
        .expect("tampered fixture remains a valid checked candidate")
        .canonical_payload()
        .expect("encode tampered candidate")
}

fn tamper_outcome_id(value: &mut Value) {
    value["outcome_id"] = json!(governance_id_with_byte("outcome_", 1));
}

fn tamper_relay_id(value: &mut Value) {
    value["proposal"]["relay_id"] = json!(governance_id_with_byte("relay_", 2));
}

fn tamper_host_id(value: &mut Value) {
    value["proposal"]["host_id"] = json!(governance_id_with_byte("host_", 3));
}

fn tamper_checked_revisions(value: &mut Value) {
    value["proposal"]["owner_revision"] = json!("8");
    value["new_owner_revision"] = json!("9");
}

fn tamper_current_owner_value(value: &mut Value) {
    value["proposal"]["current_owner"] = json!({
        "kind": "principal",
        "id": governance_id_with_byte("principal_", 4),
    });
}

fn tamper_current_owner_kind(value: &mut Value) {
    value["proposal"]["current_owner"] = json!({
        "kind": "team",
        "id": governance_id_with_byte("team_", 5),
    });
}

fn tamper_target_owner_value(value: &mut Value) {
    value["proposal"]["target"] = json!({
        "kind": "team",
        "id": governance_id_with_byte("team_", 6),
    });
}

fn tamper_target_owner_kind(value: &mut Value) {
    value["proposal"]["target"] = json!({
        "kind": "principal",
        "id": governance_id_with_byte("principal_", 7),
    });
}

fn tamper_proposal_id(value: &mut Value) {
    let proposal_id = ProposalId::parse(&governance_id_with_byte("proposal_", 8))
        .expect("canonical tampered proposal id");
    value["proposal"]["proposal_id"] = json!(proposal_id.as_str());
    value["outcome_id"] = json!(TransferOutcomeId::from_proposal_id(&proposal_id).as_str());
}

fn tamper_nonce(value: &mut Value) {
    value["proposal"]["nonce"] = json!(governance_id_with_byte("nonce_", 9));
}

fn tamper_expiry(value: &mut Value) {
    value["proposal"]["expiry"] = json!("2026-09-03T10:00:01Z");
}

fn tamper_approval_key_reference(value: &mut Value) {
    value["approval_key_reference"] = json!(governance_id_with_byte("approval_key_", 10));
}

#[test]
fn every_independent_transfer_coordinate_changes_the_signed_payload() {
    let wire = serde_json::to_value(transfer_candidate()).expect("serialize candidate");
    let canonical = transfer_candidate()
        .canonical_payload()
        .expect("encode canonical candidate");

    for (coordinate, tamper) in [
        ("relay id", tamper_relay_id as fn(&mut Value)),
        ("host id", tamper_host_id),
        ("checked owner revisions", tamper_checked_revisions),
        ("current owner value", tamper_current_owner_value),
        ("current owner kind", tamper_current_owner_kind),
        ("target owner value", tamper_target_owner_value),
        ("target owner kind", tamper_target_owner_kind),
        ("proposal id", tamper_proposal_id),
        ("nonce", tamper_nonce),
        ("expiry", tamper_expiry),
        ("approval-key reference", tamper_approval_key_reference),
    ] {
        let tampered_payload = payload_after_wire_tamper(&wire, tamper);
        assert_ne!(
            tampered_payload.as_slice(),
            canonical.as_slice(),
            "altering {coordinate} must invalidate the signed payload"
        );
    }

    let mut outcome_id_mismatch = wire;
    tamper_outcome_id(&mut outcome_id_mismatch);
    serde_json::from_value::<TransferOutcomeCandidate>(outcome_id_mismatch)
        .expect_err("an outcome identity must derive from its proposal identity");
}

#[test]
fn canonical_payload_owns_a_zeroizing_nonce_buffer() {
    fn assert_zeroizing_buffer(_: &zeroize::Zeroizing<Vec<u8>>) {}

    let mut payload = transfer_candidate()
        .canonical_payload()
        .expect("encode canonical payload");
    assert_zeroizing_buffer(&payload);
    assert!(payload
        .windows(b"nonce_".len())
        .any(|window| window == b"nonce_"));
    zeroize::Zeroize::zeroize(&mut payload);
    assert!(
        payload.is_empty(),
        "the owned payload buffer zeroizes its nonce-bearing bytes before drop"
    );
}

#[test]
fn fixed_signing_coordinates_have_pinned_domain_version_algorithm_and_tags() {
    let payload = transfer_candidate()
        .canonical_payload()
        .expect("encode canonical payload");
    let domain = b"pohunek.host-approval.transfer-outcome.v1\0";
    assert!(
        payload.starts_with(domain),
        "signing domain and version must be pinned"
    );
    let mut cursor = domain.len();

    for expected in [
        governance_id("outcome_"),
        governance_id("relay_"),
        governance_id("host_"),
    ] {
        assert_eq!(
            read_signing_field(&payload, &mut cursor),
            expected.as_bytes()
        );
    }
    let previous_revision = take_signing_bytes(&payload, &mut cursor, size_of::<u64>());
    let new_revision = take_signing_bytes(&payload, &mut cursor, size_of::<u64>());
    assert_eq!(previous_revision, 7_u64.to_be_bytes());
    assert_eq!(new_revision, 8_u64.to_be_bytes());

    assert_eq!(take_signing_bytes(&payload, &mut cursor, 1), [1]);
    assert_eq!(
        read_signing_field(&payload, &mut cursor),
        governance_id("principal_").as_bytes()
    );
    assert_eq!(take_signing_bytes(&payload, &mut cursor, 1), [2]);
    assert_eq!(
        read_signing_field(&payload, &mut cursor),
        governance_id("team_").as_bytes()
    );
    for expected in [
        governance_id("proposal_"),
        governance_id("nonce_"),
        "2026-09-03T10:00:00Z".to_owned(),
    ] {
        assert_eq!(
            read_signing_field(&payload, &mut cursor),
            expected.as_bytes()
        );
    }
    assert_eq!(take_signing_bytes(&payload, &mut cursor, 1), [1]);
    assert_eq!(take_signing_bytes(&payload, &mut cursor, 1), [1]);
    assert_eq!(
        read_signing_field(&payload, &mut cursor),
        approval_key_reference().as_str().as_bytes()
    );
    assert_eq!(cursor, payload.len());

    for fixed_coordinate in [
        (
            "previous revision",
            b"\x00\x00\x00\x00\x00\x00\x00\x07".as_slice(),
        ),
        (
            "new revision",
            b"\x00\x00\x00\x00\x00\x00\x00\x08".as_slice(),
        ),
        ("suspension intent", &[1]),
        ("approval algorithm", &[1]),
    ] {
        assert!(
            payload
                .windows(fixed_coordinate.1.len())
                .any(|window| window == fixed_coordinate.1),
            "signed payload must contain the pinned {} coordinate",
            fixed_coordinate.0
        );
    }
}

fn read_signing_field<'a>(payload: &'a [u8], cursor: &mut usize) -> &'a [u8] {
    let length = u32::from_be_bytes(
        take_signing_bytes(payload, cursor, size_of::<u32>())
            .try_into()
            .expect("length prefix is four bytes"),
    ) as usize;
    take_signing_bytes(payload, cursor, length)
}

fn take_signing_bytes<'a>(payload: &'a [u8], cursor: &mut usize, length: usize) -> &'a [u8] {
    let end = *cursor + length;
    let bytes = &payload[*cursor..end];
    *cursor = end;
    bytes
}

#[test]
fn session_remove_result_carries_accepted_processes_as_decimal_identities() {
    let mut result = SessionRemoveResult {
        removed: true,
        stopped: false,
        worktrees_removed: 1,
        worktrees_failed: 0,
        accepted_unconfirmed_processes: Vec::new(),
        accepted_unconfirmed_total: None,
        identity_proof_skipped: false,
        warnings: Vec::new(),
    };
    assert_eq!(
        serde_json::to_value(&result).expect("serialize remove result"),
        json!({
            "removed": true,
            "stopped": false,
            "worktrees_removed": 1,
            "worktrees_failed": 0
        }),
        "an empty accepted list is omitted"
    );
    let omitted: SessionRemoveResult = serde_json::from_value(json!({
        "removed": true,
        "stopped": false,
        "worktrees_removed": 1,
        "worktrees_failed": 0
    }))
    .expect("result without accepted processes");
    assert_eq!(omitted, result);

    result.accepted_unconfirmed_processes = vec![
        UnconfirmedProcess {
            pid: 4_242,
            start_identity: ProcessStartIdentity::new(9_007_199_254_740_993),
            command: Some("ssh-agent".to_owned()),
        },
        UnconfirmedProcess {
            pid: 7,
            start_identity: ProcessStartIdentity::new(1),
            command: None,
        },
    ];
    assert_eq!(
        serde_json::to_value(&result).expect("serialize remove result")
            ["accepted_unconfirmed_processes"],
        json!([
            { "pid": 4242, "start_identity": "9007199254740993", "command": "ssh-agent" },
            { "pid": 7, "start_identity": "1" }
        ])
    );
    assert_eq!(line_roundtrip(&result), result);

    result.accepted_unconfirmed_total = Some(335);
    assert_eq!(
        serde_json::to_value(&result).expect("serialize remove result")
            ["accepted_unconfirmed_total"],
        json!(335),
        "a total larger than the list is carried"
    );
    assert_eq!(line_roundtrip(&result), result);
    result.accepted_unconfirmed_total = None;
    let mut with_unknown = serde_json::to_value(&result).expect("serialize remove result");
    with_unknown["a_key_from_a_newer_daemon"] = json!(true);
    let decoded: SessionRemoveResult =
        serde_json::from_value(with_unknown).expect("an unknown key is ignored");
    assert_eq!(decoded, result);

    result.warnings = vec![SessionWarning {
        kind: SessionWarningKind::Hook,
        message: "pre-remove hook failed".to_owned(),
        detail: None,
    }];
    assert_eq!(
        serde_json::to_value(&result).expect("serialize remove result")["warnings"],
        json!([{ "kind": "hook", "message": "pre-remove hook failed" }])
    );
    assert_eq!(line_roundtrip(&result), result);
    let from_newer: SessionRemoveResult = serde_json::from_value(json!({
        "removed": true,
        "stopped": false,
        "worktrees_removed": 0,
        "worktrees_failed": 0,
        "warnings": [{ "kind": "from_the_future", "message": "unknown" }]
    }))
    .expect("a warning of an unknown kind is dropped, not fatal");
    assert!(from_newer.warnings.is_empty());
}

#[test]
fn session_remove_accepting_unconfirmed_is_an_additive_method_with_the_remove_shape() {
    assert_eq!(
        method::SESSION_REMOVE_ACCEPTING_UNCONFIRMED,
        "session.remove_accepting_unconfirmed"
    );
    let spec = |name: &str| {
        method::METHOD_SPECS
            .iter()
            .find(|spec| spec.name == name)
            .unwrap_or_else(|| panic!("method {name} is registered"))
    };
    let remove = spec(method::SESSION_REMOVE);
    let accepting = spec(method::SESSION_REMOVE_ACCEPTING_UNCONFIRMED);
    assert_eq!(remove.params_ts, "SessionId");
    assert_eq!(accepting.params_ts, remove.params_ts);
    assert_eq!(accepting.output_ts, remove.output_ts);
}

#[test]
fn strict_wire_types_reject_the_old_runtime_id_key() {
    serde_json::from_value::<SessionRuntimeIdentity>(
        json!({"runtime_id": "runtime-1", "runtime_generation": "1"}),
    )
    .expect_err("the old identity key must not be read");

    let native_report = json!({
        "session_id": "s-42",
        "runtime_id": "runtime-42",
        "agent": "codex",
        "pid": 42,
        "pid_start_identity": "7",
        "sequence": "1",
        "expires_at": "2026-08-04T10:00:00Z",
        "native_session_id": "native-42"
    });
    serde_json::from_value::<SessionReportNativeIdParams>(native_report)
        .expect_err("the old native report key must not be read");

    let output = json!({
        "session_id": "s-42",
        "runtime_id": "runtime-1",
        "runtime_generation": "1",
        "history_start_offset": "0",
        "start_offset": "0",
        "next_offset": "0",
        "runtime_end_offset": "0",
        "data_base64": "",
        "has_more": false,
        "timed_out": false
    });
    serde_json::from_value::<SessionOutputResult>(output)
        .expect_err("the old output result key must not be read");
}

#[test]
fn worker_instance_fields_are_written_and_read_under_one_name() {
    let runtime: SessionRuntime = serde_json::from_value(json!({
        "state": "live",
        "runtime_generation": "1",
        "worker_instance_id": "runtime-1"
    }))
    .expect("new key parses");
    assert_eq!(runtime.worker_instance_id.as_deref(), Some("runtime-1"));
    let value = serde_json::to_value(&runtime).expect("serialize runtime");
    assert_eq!(value["worker_instance_id"], "runtime-1");
    assert!(value.get("runtime_id").is_none());

    let stale: SessionRuntime = serde_json::from_value(json!({
        "state": "live",
        "runtime_generation": "1",
        "runtime_id": "runtime-1"
    }))
    .expect("an unknown key is ignored on this open object");
    assert_eq!(stale.worker_instance_id, None);

    let entry: RuntimeInventoryEntry = serde_json::from_value(json!({
        "runtime_slot": "slot-1",
        "worker_instance_id": "runtime-1",
        "status": "managed"
    }))
    .expect("new inventory key parses");
    assert_eq!(entry.worker_instance_id.as_deref(), Some("runtime-1"));
    let value = serde_json::to_value(&entry).expect("serialize inventory entry");
    assert_eq!(value["worker_instance_id"], "runtime-1");
    assert!(value.get("runtime_id").is_none());

    let stale: RuntimeInventoryEntry = serde_json::from_value(json!({
        "runtime_slot": "slot-1",
        "runtime_id": "runtime-1",
        "status": "managed"
    }))
    .expect("an unknown key is ignored on this open object");
    assert_eq!(stale.worker_instance_id, None);
}

/// One tolerant enum: its known wire values, the value a tolerant decode gives
/// an unknown string (its hidden `Unknown` variant, or an existing catch-all
/// variant), and that value's wire form.
struct TolerantEnum<T> {
    known: Vec<(&'static str, T)>,
    unknown: T,
    unknown_wire: &'static str,
}

impl<T> TolerantEnum<T>
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    fn check(&self, name: &str) {
        let newer = json!("a_value_from_a_newer_daemon");
        for (wire, value) in &self.known {
            let wire = json!(wire);
            assert_eq!(serde_json::to_value(value).expect("serialize"), wire);
            assert_eq!(
                serde_json::from_value::<T>(wire.clone()).expect("strict decode"),
                *value,
                "{name}: strict decode of a known value"
            );
            assert_eq!(
                protocol::tolerant::from_value::<T>(wire).expect("tolerant decode"),
                *value,
                "{name}: tolerant decode of a known value"
            );
        }

        serde_json::from_value::<T>(newer.clone())
            .expect_err("plain decoding rejects an unknown value");
        serde_json::from_value::<T>(json!("unknown"))
            .expect_err("plain decoding rejects the Unknown token itself");
        assert_eq!(
            protocol::tolerant::from_value::<T>(newer.clone()).expect("tolerant decode"),
            self.unknown,
            "{name}: tolerant decoding maps an unknown value to Unknown"
        );
        assert_eq!(
            protocol::tolerant::from_str::<T>(&newer.to_string()).expect("tolerant decode"),
            self.unknown
        );
        assert_eq!(
            protocol::tolerant::from_slice::<T>(newer.to_string().as_bytes())
                .expect("tolerant decode"),
            self.unknown
        );
        protocol::tolerant::from_value::<T>(json!(7))
            .expect_err("tolerance covers unknown strings only");

        let token = serde_json::to_value(&self.unknown).expect("serialize the fallback");
        assert_eq!(
            token,
            json!(self.unknown_wire),
            "{name}: the fallback serializes"
        );
        assert_eq!(
            protocol::tolerant::from_value::<T>(token).expect("tolerant round trip"),
            self.unknown,
            "{name}: the fallback survives a client round trip"
        );

        // The mode ends with the call, also when the call fails.
        let _failed = protocol::tolerant::from_value::<T>(json!(7));
        serde_json::from_value::<T>(newer)
            .expect_err("plain decoding is strict again after a tolerant call");
    }
}

#[test]
fn a_tolerant_enum_rejects_unknown_values_unless_the_client_decodes_it() {
    TolerantEnum {
        known: vec![
            ("configuration", ErrorClass::Configuration),
            ("daemon", ErrorClass::Daemon),
            ("transport", ErrorClass::Transport),
            ("runtime", ErrorClass::Runtime),
            ("discovery", ErrorClass::Discovery),
        ],
        unknown: ErrorClass::Unknown,
        unknown_wire: "unknown",
    }
    .check("ErrorClass");
    assert_eq!(ErrorClass::Unknown.to_string(), "unknown");
}

#[test]
fn session_search_skip_reason_is_tolerant_only_on_the_client() {
    use protocol::SessionSearchSkipReason;
    TolerantEnum {
        known: vec![
            (
                "search_unsupported",
                SessionSearchSkipReason::SearchUnsupported,
            ),
            ("runtime_changed", SessionSearchSkipReason::RuntimeChanged),
            ("scan_failed", SessionSearchSkipReason::ScanFailed),
            (
                "deadline_truncated",
                SessionSearchSkipReason::DeadlineTruncated,
            ),
        ],
        unknown: SessionSearchSkipReason::Unknown,
        unknown_wire: "unknown",
    }
    .check("SessionSearchSkipReason");
    assert_eq!(
        SessionSearchSkipReason::DeadlineTruncated.to_string(),
        "deadline_truncated"
    );
    assert_eq!(SessionSearchSkipReason::Unknown.to_string(), "unknown");
}

#[test]
fn an_error_with_a_class_from_a_newer_daemon_keeps_its_code_message_and_hint() {
    let document = json!({
        "class": "a_class_from_a_newer_daemon",
        "code": "quota_exhausted",
        "msg": "the quota is used up",
        "recover": "free some space",
    });

    serde_json::from_value::<ProtocolError>(document.clone())
        .expect_err("plain decoding rejects the unknown class");

    let error = protocol::tolerant::from_value::<ProtocolError>(document).expect("tolerant decode");
    assert_eq!(error.class, ErrorClass::Unknown);
    assert_eq!(error.code, "quota_exhausted");
    assert_eq!(error.msg, "the quota is used up");
    assert_eq!(error.recover.as_deref(), Some("free some space"));
    assert_eq!(
        error.to_string(),
        "unknown/quota_exhausted: the quota is used up"
    );
    let line = serde_json::to_string(&error).expect("serialize");
    assert_eq!(
        protocol::tolerant::from_str::<ProtocolError>(&line).expect("tolerant round trip"),
        error
    );

    let line = json!({
        "v": PROTOCOL_VERSION.get(),
        "id": "r1",
        "err": serde_json::to_value(&error).expect("serialize"),
    })
    .to_string();
    let response = protocol::tolerant::from_str::<protocol::Response>(&line).expect("response");
    assert_eq!(response.into_result().expect_err("error response"), error);
}

#[test]
fn agent_option_unavailable_is_tolerant_only_on_the_client() {
    TolerantEnum {
        known: vec![
            (
                "runtime_too_old",
                protocol::AgentOptionUnavailable::RuntimeTooOld,
            ),
            (
                "runtime_version_unknown",
                protocol::AgentOptionUnavailable::RuntimeVersionUnknown,
            ),
        ],
        unknown: protocol::AgentOptionUnavailable::Unknown,
        unknown_wire: "unknown",
    }
    .check("AgentOptionUnavailable");
}

#[test]
fn session_snapshot_display_enums_are_tolerant_only_on_the_client() {
    TolerantEnum {
        known: vec![
            ("working", AgentActivity::Working),
            ("blocked", AgentActivity::Blocked),
            ("idle", AgentActivity::Idle),
        ],
        unknown: AgentActivity::Unknown,
        unknown_wire: "unknown",
    }
    .check("AgentActivity");
    TolerantEnum {
        known: vec![
            ("permission", BlockedKind::Permission),
            ("question", BlockedKind::Question),
            ("auth", BlockedKind::Auth),
        ],
        unknown: BlockedKind::Unknown,
        unknown_wire: "unknown",
    }
    .check("BlockedKind");
    TolerantEnum {
        known: vec![
            ("osc_title", StateSource::OscTitle),
            ("osc_progress", StateSource::OscProgress),
            ("screen", StateSource::Screen),
            ("process", StateSource::Process),
            ("report", StateSource::Report),
        ],
        unknown: StateSource::Unknown,
        unknown_wire: "unknown",
    }
    .check("StateSource");
    TolerantEnum {
        known: vec![
            ("launch", CwdSource::Launch),
            ("procwatch", CwdSource::Procwatch),
            ("osc7", CwdSource::Osc7),
        ],
        unknown: CwdSource::Unknown,
        unknown_wire: "unknown",
    }
    .check("CwdSource");
    TolerantEnum {
        known: vec![
            ("running", SubagentLifecycle::Running),
            ("completed", SubagentLifecycle::Completed),
            ("failed", SubagentLifecycle::Failed),
            ("cancelled", SubagentLifecycle::Cancelled),
            ("lost", SubagentLifecycle::Lost),
        ],
        unknown: SubagentLifecycle::Unknown,
        unknown_wire: "unknown",
    }
    .check("SubagentLifecycle");
    TolerantEnum {
        known: vec![
            ("subagent", BackgroundKind::Subagent),
            ("workflow", BackgroundKind::Workflow),
            ("shell", BackgroundKind::Shell),
            ("monitor", BackgroundKind::Monitor),
            ("mcp_task", BackgroundKind::McpTask),
            ("teammate", BackgroundKind::Teammate),
            ("dream", BackgroundKind::Dream),
            ("auto_mode_scan", BackgroundKind::AutoModeScan),
            ("memory_import", BackgroundKind::MemoryImport),
            ("cloud_session", BackgroundKind::CloudSession),
            ("other", BackgroundKind::Other),
        ],
        unknown: BackgroundKind::Other,
        unknown_wire: "other",
    }
    .check("BackgroundKind");
    TolerantEnum {
        known: vec![
            ("owner", ProfileAudience::Owner),
            ("agent", ProfileAudience::Agent),
            ("hidden", ProfileAudience::Hidden),
        ],
        unknown: ProfileAudience::Unknown,
        unknown_wire: "unknown",
    }
    .check("ProfileAudience");
    TolerantEnum {
        known: vec![
            ("running", BackgroundStatus::Running),
            ("pending", BackgroundStatus::Pending),
            ("other", BackgroundStatus::Other),
        ],
        unknown: BackgroundStatus::Other,
        unknown_wire: "other",
    }
    .check("BackgroundStatus");
}

#[test]
fn a_session_snapshot_with_every_display_enum_unknown_decodes_only_on_the_client() {
    let info = SessionInfo {
        activity: Some(AgentActivity::Working),
        subagents: vec![SubagentInfo {
            id: "sub-1".to_owned(),
            parent_id: None,
            provider: RuntimeRef::codex(),
            agent_type: None,
            lifecycle: SubagentLifecycle::Running,
            activity: Some(AgentActivity::Working),
            revision: SubagentRevision::new(1),
            started_at_ms: 1,
            updated_at_ms: 2,
            finished_at_ms: None,
        }],
        background: Some(SessionBackground {
            revision: BackgroundRevision::new(1),
            observed_at_ms: 3,
            items: vec![BackgroundItem {
                id: "task-1".to_owned(),
                kind: BackgroundKind::Shell,
                provider_kind: None,
                status: BackgroundStatus::Running,
                agent_type: None,
                label: None,
                program: None,
                first_seen_ms: 1,
                last_seen_ms: 2,
            }],
        }),
        ..running_shell_session(None)
    };
    let mut document = serde_json::to_value(&info).expect("serialize session info");
    let newer = json!("a_value_from_a_newer_daemon");
    document["activity"] = newer.clone();
    document["state_source"] = newer.clone();
    document["cwd_source"] = newer.clone();
    document["subagents"][0]["lifecycle"] = newer.clone();
    document["subagents"][0]["activity"] = newer.clone();
    document["background"]["items"][0]["kind"] = newer.clone();
    document["background"]["items"][0]["status"] = newer;

    serde_json::from_value::<SessionInfo>(document.clone())
        .expect_err("plain decoding rejects the snapshot");
    let decoded = protocol::tolerant::from_value::<SessionInfo>(document).expect("tolerant decode");

    assert_eq!(decoded.activity, Some(AgentActivity::Unknown));
    assert_eq!(decoded.state_source, StateSource::Unknown);
    assert_eq!(decoded.cwd_source, Some(CwdSource::Unknown));
    assert_eq!(decoded.subagents[0].lifecycle, SubagentLifecycle::Unknown);
    assert_eq!(decoded.subagents[0].activity, Some(AgentActivity::Unknown));
    let item = &decoded.background.expect("background").items[0];
    assert_eq!(item.kind, BackgroundKind::Other);
    assert_eq!(item.status, BackgroundStatus::Other);
}

#[test]
fn doctor_and_integration_state_enums_are_tolerant_only_on_the_client() {
    TolerantEnum {
        known: vec![
            ("ok", DoctorStatus::Ok),
            ("warn", DoctorStatus::Warn),
            ("fail", DoctorStatus::Fail),
        ],
        unknown: DoctorStatus::Unknown,
        unknown_wire: "unknown",
    }
    .check("DoctorStatus");
    TolerantEnum {
        known: vec![
            ("none", IntegrationRecovery::None),
            ("reinstall", IntegrationRecovery::Reinstall),
            (
                "repair_configuration",
                IntegrationRecovery::RepairConfiguration,
            ),
        ],
        unknown: IntegrationRecovery::Unknown,
        unknown_wire: "unknown",
    }
    .check("IntegrationRecovery");
    TolerantEnum {
        known: vec![
            ("not_installed", IntegrationInstallState::NotInstalled),
            ("current", IntegrationInstallState::Current),
            ("outdated", IntegrationInstallState::Outdated),
        ],
        unknown: IntegrationInstallState::Unknown,
        unknown_wire: "unknown",
    }
    .check("IntegrationInstallState");
    TolerantEnum {
        known: vec![
            ("removed", IntegrationUninstallState::Removed),
            ("not_installed", IntegrationUninstallState::NotInstalled),
            ("unchanged", IntegrationUninstallState::Unchanged),
        ],
        unknown: IntegrationUninstallState::Unknown,
        unknown_wire: "unknown",
    }
    .check("IntegrationUninstallState");
}

#[test]
fn integration_finding_enums_are_tolerant_only_on_the_client() {
    TolerantEnum {
        known: vec![
            ("info", IntegrationFindingSeverity::Info),
            ("error", IntegrationFindingSeverity::Error),
            ("warning", IntegrationFindingSeverity::Warning),
        ],
        unknown: IntegrationFindingSeverity::Unknown,
        unknown_wire: "unknown",
    }
    .check("IntegrationFindingSeverity");
    TolerantEnum {
        known: vec![
            (
                "agent_not_installed",
                IntegrationFindingCode::AgentNotInstalled,
            ),
            (
                "hooks_not_installed",
                IntegrationFindingCode::HooksNotInstalled,
            ),
            (
                "config_root_invalid",
                IntegrationFindingCode::ConfigRootInvalid,
            ),
            ("asset_missing", IntegrationFindingCode::AssetMissing),
            ("asset_modified", IntegrationFindingCode::AssetModified),
            ("asset_unsafe", IntegrationFindingCode::AssetUnsafe),
            (
                "registration_drift",
                IntegrationFindingCode::RegistrationDrift,
            ),
            (
                "provider_config_invalid",
                IntegrationFindingCode::ProviderConfigInvalid,
            ),
            (
                "codex_hooks_feature_disabled",
                IntegrationFindingCode::CodexHooksFeatureDisabled,
            ),
            ("codex_trust_drift", IntegrationFindingCode::CodexTrustDrift),
            (
                "hook_runtime_python_found",
                IntegrationFindingCode::HookRuntimePythonFound,
            ),
            (
                "hook_runtime_missing",
                IntegrationFindingCode::HookRuntimeMissing,
            ),
            (
                "hook_runtime_macos_shim",
                IntegrationFindingCode::HookRuntimeMacosShim,
            ),
            (
                "hook_socket_path_invalid",
                IntegrationFindingCode::HookSocketPathInvalid,
            ),
            (
                "unsafe_installer_lock",
                IntegrationFindingCode::UnsafeInstallerLock,
            ),
            (
                "displaced_original_left_behind",
                IntegrationFindingCode::DisplacedOriginalLeftBehind,
            ),
            (
                "operation_in_progress",
                IntegrationFindingCode::OperationInProgress,
            ),
            (
                "quarantine_scan_incomplete",
                IntegrationFindingCode::QuarantineScanIncomplete,
            ),
            ("install_drift", IntegrationFindingCode::InstallDrift),
            (
                "legacy_hooks_installed",
                IntegrationFindingCode::LegacyHooksInstalled,
            ),
            (
                "claude_hooks_disabled",
                IntegrationFindingCode::ClaudeHooksDisabled,
            ),
        ],
        unknown: IntegrationFindingCode::Unknown,
        unknown_wire: "unknown",
    }
    .check("IntegrationFindingCode");
}

#[test]
fn a_doctor_report_with_an_unknown_status_decodes_only_on_the_client() {
    let document = json!({
        "checks": [
            {"name": "daemon_check", "status": "a_status_from_a_newer_daemon", "detail": "x"},
        ],
        "overall": "a_status_from_a_newer_daemon",
    });

    serde_json::from_value::<DoctorReport>(document.clone())
        .expect_err("plain decoding rejects the report");
    let report = protocol::tolerant::from_value::<DoctorReport>(document).expect("tolerant decode");

    assert_eq!(report.checks[0].status, DoctorStatus::Unknown);
    assert_eq!(report.overall, DoctorStatus::Unknown);
    assert_eq!(
        DoctorReport::from_checks(report.checks).overall,
        DoctorStatus::Warn,
        "an unknown check never makes the aggregate ok"
    );
}

#[test]
fn the_retryable_admission_opt_in_is_additive_on_every_hook_report() {
    // A native-id report without the field still parses under the strict
    // parser, reads as not opted in, and serializes without the key, so an
    // older daemon sees exactly the request it knows.
    let report = json!({
        "session_id": "s-42",
        "worker_instance_id": "runtime-42",
        "agent": "codex",
        "pid": 42,
        "pid_start_identity": "7",
        "sequence": "1",
        "expires_at": "2026-08-04T10:00:00Z",
        "native_session_id": "native-42"
    });
    let plain = serde_json::from_value::<SessionReportNativeIdParams>(report.clone())
        .expect("a report without the opt-in field");
    assert!(!plain.retryable_admission());
    assert_eq!(serde_json::to_value(&plain).expect("serialize"), report);

    let mut opted = report;
    opted["retryable_admission"] = json!(true);
    let parsed = serde_json::from_value::<SessionReportNativeIdParams>(opted.clone())
        .expect("a report with the opt-in field");
    assert!(parsed.retryable_admission());
    assert_eq!(serde_json::to_value(&parsed).expect("serialize"), opted);

    // The other three requests behave the same way.
    let agent = json!({"session_id": "s-42", "source": "pohunek:codex", "agent": "codex"});
    let agent_plain: SessionReportAgentParams =
        serde_json::from_value(agent.clone()).expect("report_agent without the field");
    assert!(!agent_plain.retryable_admission);
    assert_eq!(
        serde_json::to_value(&agent_plain).expect("serialize"),
        agent
    );
    let mut agent_opted = agent;
    agent_opted["retryable_admission"] = json!(true);
    let parsed: SessionReportAgentParams =
        serde_json::from_value(agent_opted.clone()).expect("report_agent with the field");
    assert!(parsed.retryable_admission);
    assert_eq!(
        serde_json::to_value(&parsed).expect("serialize"),
        agent_opted
    );

    let release = json!({"session_id": "s-42", "source": "pohunek:codex", "agent": "codex"});
    let release_plain: SessionReleaseAgentParams =
        serde_json::from_value(release.clone()).expect("release_agent without the field");
    assert!(!release_plain.retryable_admission);
    assert_eq!(
        serde_json::to_value(&release_plain).expect("serialize"),
        release
    );
}

#[test]
fn session_new_input_ack_json_shape_roundtrips() {
    let params: SessionNewParams = serde_json::from_value(json!({
        "agent": "shell", "cols": 80, "rows": 24, "input": "hi", "input_ack_timeout_ms": 8000
    }))
    .expect("decode acknowledged creation parameters");
    assert_eq!(params.input_ack_timeout_ms, Some(8000));
    let value = serde_json::to_value(&params).expect("serialize parameters");
    assert_eq!(value["input_ack_timeout_ms"], 8000);

    let legacy: SessionNewParams =
        serde_json::from_value(json!({"agent": "shell", "cols": 80, "rows": 24}))
            .expect("decode parameters without the window");
    let value = serde_json::to_value(&legacy).expect("serialize parameters");
    assert!(value.get("input_ack_timeout_ms").is_none(), "{value}");
}

/// Secret value the `secret_env` scenarios must never see in a rendering.
const SECRET_ENV_SENTINEL: &str = "SENTINEL_PROTOCOL_SECRET_91d2";

#[test]
fn session_new_secret_env_round_trips_but_never_renders_a_name_or_value() {
    let wire = json!({
        "agent": "shell", "cols": 80, "rows": 24,
        "secret_env": {"METER_TOKEN": SECRET_ENV_SENTINEL}
    });
    let params: SessionNewParams = serde_json::from_value(wire.clone()).expect("typed params");
    assert_eq!(serde_json::to_value(&params).expect("serialize"), wire);

    for rendering in [
        format!("{params:?}"),
        format!("{params:#?}"),
        format!("{:?}", params.secret_env),
        format!(
            "{:?}",
            Request::new("secret-env-debug", "session.new", wire).expect("request")
        ),
    ] {
        assert!(
            !rendering.contains(SECRET_ENV_SENTINEL) && !rendering.contains("METER_TOKEN"),
            "a Debug rendering shows the secret: {rendering}"
        );
    }
    assert!(format!("{:?}", params.secret_env).contains("1 entries"));

    let without = SessionNewParams {
        secret_env: SessionSecretEnv::default(),
        ..params
    };
    assert!(
        serde_json::to_value(&without)
            .expect("serialize")
            .get("secret_env")
            .is_none(),
        "an empty map is omitted"
    );
}

#[test]
fn malformed_secret_env_is_refused_with_text_that_quotes_nothing() {
    let too_many: serde_json::Map<String, Value> = (0..=MAX_SESSION_SECRET_ENV_ENTRIES)
        .map(|index| (format!("SLOT_{index}"), json!(SECRET_ENV_SENTINEL)))
        .collect();
    let cases = [
        json!({"METER_TOKEN": 1234, "OTHER": SECRET_ENV_SENTINEL}),
        json!({"METER_TOKEN": [SECRET_ENV_SENTINEL]}),
        json!({"METER_TOKEN": null}),
        json!({"METER_TOKEN": ""}),
        json!({"METER_TOKEN": format!("{SECRET_ENV_SENTINEL}\u{0}")}),
        json!({"METER_TOKEN": "x".repeat(MAX_SESSION_SECRET_ENV_VALUE_BYTES + 1)}),
        json!({"": SECRET_ENV_SENTINEL}),
        Value::Object(too_many),
        json!([SECRET_ENV_SENTINEL]),
        json!(SECRET_ENV_SENTINEL),
    ];
    for secret_env in cases {
        let error = serde_json::from_value::<SessionNewParams>(json!({
            "agent": "shell", "cols": 80, "rows": 24, "secret_env": secret_env
        }))
        .expect_err("a malformed map is refused");
        let text = error.to_string();
        assert!(
            !text.contains(SECRET_ENV_SENTINEL) && !text.contains("METER_TOKEN"),
            "the parse error quotes the secret: {text}"
        );
    }
    let at_the_bounds: serde_json::Map<String, Value> = (0..MAX_SESSION_SECRET_ENV_ENTRIES)
        .map(|index| {
            (
                format!("SLOT_{index}"),
                json!("x".repeat(MAX_SESSION_SECRET_ENV_VALUE_BYTES)),
            )
        })
        .collect();
    let accepted: SessionNewParams = serde_json::from_value(json!({
        "agent": "shell", "cols": 80, "rows": 24, "secret_env": Value::Object(at_the_bounds)
    }))
    .expect("a map at the bounds is accepted");
    assert_eq!(accepted.secret_env.len(), MAX_SESSION_SECRET_ENV_ENTRIES);
}

/// The error body a v0.37 client decodes: strict, without `details`.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(dead_code, reason = "the fields only prove the strict decode")]
struct StrictV037Error {
    class: String,
    code: String,
    msg: String,
    recover: Option<String>,
}

#[test]
fn error_details_appear_only_on_command_failed_and_stay_forward_compatible() {
    use protocol::{CommandErrorKind, ErrorDetails, PackageErrorKind, PackageId, ProcessExit};

    // Every error other than `command_failed` serializes without the key, so a
    // strict decoder that predates `details` still reads it.
    let others = [
        ProtocolError::method_not_found("command.run"),
        ProtocolError::bad_request("bad"),
        ProtocolError::from(PackageErrorKind::LocalOnly),
        ProtocolError::from(CommandErrorKind::Unsupported),
        ProtocolError::from(CommandErrorKind::Busy),
        ProtocolError::from(CommandErrorKind::TimedOut),
        ProtocolError::from(CommandErrorKind::OutputTooLarge),
        ProtocolError::from(CommandErrorKind::NotExposed),
    ];
    for error in others {
        let value = serde_json::to_value(&error).expect("serialize");
        assert!(value.get("details").is_none(), "{}", error.code);
        serde_json::from_value::<StrictV037Error>(value).expect("a v0.37 client decodes it");
    }

    let failed = ProtocolError::command_failed(ProcessExit {
        exit_code: Some(3),
        signal: None,
    });
    assert_eq!(failed.code, "command_failed");
    let value = serde_json::to_value(&failed).expect("serialize");
    assert_eq!(
        value["details"],
        serde_json::json!({ "process_exit": { "exit_code": 3 } })
    );
    assert_eq!(
        serde_json::from_value::<ProtocolError>(value).expect("round trip"),
        failed
    );

    // A later kind of detail, or a later member of an existing one, does not
    // break this build's decode of the error that carries it.
    let future = serde_json::json!({
        "class": "runtime",
        "code": "command_failed",
        "msg": "m",
        "details": {
            "process_exit": { "exit_code": 1, "core_dumped": true },
            "future_kind": { "x": 1 }
        }
    });
    let decoded = serde_json::from_value::<ProtocolError>(future).expect("forward compatible");
    assert_eq!(
        decoded.details,
        Some(Box::new(ErrorDetails {
            process_exit: Some(ProcessExit {
                exit_code: Some(1),
                signal: None
            }),
            session_id: None,
            expected_commit: None,
            fetched_commit: None,
            source_ref: None,
            holder: None,
        }))
    );

    // A runtime-id conflict with a holder carries exactly that fact; without
    // a holder (a built-in runtime serves the id) there is no `details` key.
    let holder = PackageId::parse("pohunek.runtime.holder").expect("package id");
    let conflict = ProtocolError::package_runtime_conflict(Some(&holder));
    let value = serde_json::to_value(&conflict).expect("serialize");
    assert_eq!(
        value["details"],
        serde_json::json!({ "holder": "pohunek.runtime.holder" })
    );
    assert_eq!(
        serde_json::from_value::<ProtocolError>(value).expect("round trip"),
        conflict
    );
    let builtin = ProtocolError::package_runtime_conflict(None);
    let value = serde_json::to_value(&builtin).expect("serialize");
    assert!(
        value.get("details").is_none(),
        "no details without a holder"
    );
    assert_eq!(
        serde_json::from_value::<ProtocolError>(value).expect("round trip"),
        builtin
    );
}

#[test]
fn notification_project_and_quarantine_enums_are_tolerant_only_on_the_client() {
    use protocol::{
        NotificationSeverity, NotificationStatus, ProjectSource, PromptLayer, ProviderKind,
        QuarantineReason,
    };

    TolerantEnum {
        known: vec![
            ("info", NotificationSeverity::Info),
            ("success", NotificationSeverity::Success),
            ("warning", NotificationSeverity::Warning),
            ("error", NotificationSeverity::Error),
            ("action_required", NotificationSeverity::ActionRequired),
        ],
        unknown: NotificationSeverity::Unknown,
        unknown_wire: "unknown",
    }
    .check("NotificationSeverity");
    TolerantEnum {
        known: vec![
            ("unread", NotificationStatus::Unread),
            ("read", NotificationStatus::Read),
            ("acknowledged", NotificationStatus::Acknowledged),
            ("archived", NotificationStatus::Archived),
            ("deleted", NotificationStatus::Deleted),
        ],
        unknown: NotificationStatus::Unknown,
        unknown_wire: "unknown",
    }
    .check("NotificationStatus");
    TolerantEnum {
        known: vec![
            ("auto", ProjectSource::Auto),
            ("manual", ProjectSource::Manual),
        ],
        unknown: ProjectSource::Unknown,
        unknown_wire: "unknown",
    }
    .check("ProjectSource");
    TolerantEnum {
        known: vec![
            ("linear_issue", ProviderKind::LinearIssue),
            ("github_pr", ProviderKind::GithubPr),
            ("none", ProviderKind::None),
        ],
        unknown: ProviderKind::Unknown,
        unknown_wire: "unknown",
    }
    .check("ProviderKind");
    TolerantEnum {
        known: vec![
            ("in_repo", PromptLayer::InRepo),
            ("host", PromptLayer::Host),
        ],
        unknown: PromptLayer::Unknown,
        unknown_wire: "unknown",
    }
    .check("PromptLayer");
    TolerantEnum {
        known: vec![
            ("host_identity_clone", QuarantineReason::HostIdentityClone),
            ("projection_conflict", QuarantineReason::ProjectionConflict),
            ("enrollment_conflict", QuarantineReason::EnrollmentConflict),
        ],
        unknown: QuarantineReason::Unknown,
        unknown_wire: "unknown",
    }
    .check("QuarantineReason");
    assert_ne!(
        ProviderKind::Unknown,
        ProviderKind::None,
        "an unknown provider is never the provider-less kind"
    );
}

#[test]
fn assistant_concept_enums_are_tolerant_only_on_the_client() {
    use protocol::{ConceptIntent, ConceptType};

    TolerantEnum {
        known: vec![
            ("Concept", ConceptType::Concept),
            ("Guide", ConceptType::Guide),
            ("Runbook", ConceptType::Runbook),
            ("Troubleshooting", ConceptType::Troubleshooting),
            ("SafetyPolicy", ConceptType::SafetyPolicy),
            ("CliCommand", ConceptType::CliCommand),
            ("ConfigReference", ConceptType::ConfigReference),
            ("ProtocolMethod", ConceptType::ProtocolMethod),
            ("ProtocolEvent", ConceptType::ProtocolEvent),
            ("SetupAsset", ConceptType::SetupAsset),
            ("PromptTemplate", ConceptType::PromptTemplate),
            ("SourceMap", ConceptType::SourceMap),
            ("SnapshotTemplate", ConceptType::SnapshotTemplate),
            ("ReleaseNote", ConceptType::ReleaseNote),
        ],
        unknown: ConceptType::Unknown,
        unknown_wire: "unknown",
    }
    .check("ConceptType");
    TolerantEnum {
        known: vec![
            ("setup", ConceptIntent::Setup),
            ("project", ConceptIntent::Project),
            ("update", ConceptIntent::Update),
            ("debug", ConceptIntent::Debug),
            ("help", ConceptIntent::Help),
        ],
        unknown: ConceptIntent::Unknown,
        unknown_wire: "unknown",
    }
    .check("ConceptIntent");
}

#[test]
fn a_concept_from_a_newer_daemon_keeps_its_known_intents_and_decodes_an_unknown_type() {
    use protocol::{ConceptIntent, ConceptMeta, ConceptType};

    let concept = |intents: Value| {
        json!({
            "type": "AType_from_a_newer_daemon",
            "id": "concept-1",
            "title": "Concept",
            "description": "A concept",
            "intents": intents,
        })
    };

    serde_json::from_value::<ConceptMeta>(concept(json!(["setup"])))
        .expect_err("plain decoding rejects the unknown type");
    let mut known_type = concept(json!(["setup", "an_intent_from_a_newer_daemon"]));
    known_type["type"] = json!("Guide");
    serde_json::from_value::<ConceptMeta>(known_type.clone())
        .expect_err("plain decoding rejects the unknown intent");

    let decoded: ConceptMeta =
        protocol::tolerant::from_value(concept(json!(["setup", "an_intent_from_a_newer_daemon"])))
            .expect("tolerant decode");
    assert_eq!(decoded.r#type, ConceptType::Unknown);
    assert_eq!(decoded.intents, Some(vec![ConceptIntent::Setup]));

    let decoded: ConceptMeta = protocol::tolerant::from_value(known_type).expect("tolerant decode");
    assert_eq!(decoded.r#type, ConceptType::Guide);
    assert_eq!(decoded.intents, Some(vec![ConceptIntent::Setup]));

    let only_unknown: ConceptMeta =
        protocol::tolerant::from_value(concept(json!(["an_intent_from_a_newer_daemon"])))
            .expect("tolerant decode");
    assert_eq!(
        only_unknown.intents,
        Some(Vec::new()),
        "a concept whose intents are all unknown has intents, none of them known"
    );

    let mut without_intents = concept(json!(null));
    without_intents
        .as_object_mut()
        .expect("object")
        .remove("intents");
    let absent: ConceptMeta =
        protocol::tolerant::from_value(without_intents).expect("tolerant decode");
    assert_eq!(absent.intents, None);
}

#[test]
fn a_quarantined_status_with_a_reason_from_a_newer_daemon_still_passes_the_status_cross_check() {
    use protocol::{HostGovernanceStatus, QuarantineReason};

    let identifier = |prefix: &str| format!("{prefix}AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA");
    let quarantined = |status: protocol::EnrollmentStatus| {
        let enrollment = protocol::EnrollmentInfo::new(
            protocol::RelayId::parse(&identifier("relay_")).expect("relay id"),
            status,
            protocol::EnrollmentRevision::new(2).expect("revision"),
        );
        let mut document = serde_json::to_value(
            HostGovernanceStatus::new(
                protocol::HostId::parse(&identifier("host_")).expect("host id"),
                Some(enrollment),
                Some(protocol::HostOwner::Principal(
                    protocol::PrincipalId::parse(&identifier("principal_")).expect("principal"),
                )),
                Some(protocol::OwnerRevision::new(3).expect("owner revision")),
                (status == protocol::EnrollmentStatus::Quarantined)
                    .then_some(QuarantineReason::ProjectionConflict),
                protocol::ApprovalKeyReference::from_ed25519_verifying_key_bytes([7; 32]),
            )
            .expect("valid status"),
        )
        .expect("status JSON");
        document["quarantine"] = json!("a_reason_from_a_newer_daemon");
        document
    };

    let status: HostGovernanceStatus =
        protocol::tolerant::from_value(quarantined(protocol::EnrollmentStatus::Quarantined))
            .expect("a quarantined enrollment with an unknown reason decodes");
    assert_eq!(status.quarantine(), Some(QuarantineReason::Unknown));

    protocol::tolerant::from_value::<HostGovernanceStatus>(quarantined(
        protocol::EnrollmentStatus::Active,
    ))
    .expect_err("a quarantine reason on an active enrollment is still inconsistent");
}

#[test]
fn a_runtime_state_from_a_newer_daemon_is_possibly_live_and_never_stoppable_or_removable() {
    TolerantEnum {
        known: vec![
            ("starting", RuntimeState::Starting),
            ("live", RuntimeState::Live),
            ("reconnecting", RuntimeState::Reconnecting),
            ("terminal", RuntimeState::Terminal),
            ("lost", RuntimeState::Lost),
            ("conflict", RuntimeState::Conflict),
            ("incompatible", RuntimeState::Incompatible),
        ],
        unknown: RuntimeState::Unknown,
        unknown_wire: "unknown",
    }
    .check("RuntimeState");

    // A terminal session is the case where only the runtime keeps it live.
    let mut value = serde_json::to_value(SessionInfo {
        state: SessionState::Done,
        ..running_shell_session(None)
    })
    .expect("serialize session info");
    value["runtime"] = json!({
        "state": "a_state_from_a_newer_daemon",
        "runtime_generation": "1"
    });
    serde_json::from_value::<SessionInfo>(value.clone())
        .expect_err("plain decoding rejects the unknown runtime state");

    let session: SessionInfo = protocol::tolerant::from_value(value).expect("tolerant decode");
    assert_eq!(
        session.runtime.as_ref().map(|runtime| runtime.state),
        Some(RuntimeState::Unknown)
    );
    assert!(
        session.may_own_runtime(),
        "an unknown runtime may still be live"
    );
    assert!(!session.can_stop());
    assert!(!session.can_remove());
}

/// A client reads `can_stop`/`can_remove` off the decoded wire form: a conflict
/// that names its worker and worker instance is offered the actions the daemon
/// accepts after its identity proof, unless it reports `generation_recorded`
/// as `false`; any other conflict is not, and a result that skipped the
/// proof says so on the wire.
#[test]
fn a_conflict_naming_its_worker_is_stoppable_and_removable_to_a_client() {
    let decode = |runtime: serde_json::Value| -> SessionInfo {
        let mut value =
            serde_json::to_value(running_shell_session(None)).expect("serialize session info");
        value["runtime"] = runtime;
        serde_json::from_value(value).expect("decode session info")
    };
    let named = decode(json!({
        "state": "conflict",
        "runtime_generation": "1",
        "worker_id": "w-1",
        "worker_instance_id": "r-1",
        "loss_reason": "resume_binding_shape_mismatch"
    }));
    assert!(named.can_stop());
    assert!(named.can_remove());

    let recorded_true = decode(json!({
        "state": "conflict",
        "runtime_generation": "1",
        "worker_id": "w-1",
        "worker_instance_id": "r-1",
        "loss_reason": "resume_binding_shape_mismatch",
        "generation_recorded": true
    }));
    assert!(recorded_true.can_stop());
    assert!(recorded_true.can_remove());

    let recorded_false = decode(json!({
        "state": "conflict",
        "runtime_generation": "1",
        "worker_id": "w-1",
        "worker_instance_id": "r-1",
        "loss_reason": "resume_binding_shape_mismatch",
        "generation_recorded": false
    }));
    assert!(!recorded_false.can_stop());
    assert!(!recorded_false.can_remove());

    // The flag only acts on a conflict.
    let lost_with_flag = decode(json!({
        "state": "lost",
        "runtime_generation": "1",
        "worker_id": "w-1",
        "worker_instance_id": "r-1",
        "loss_reason": "runtime_lost",
        "generation_recorded": false
    }));
    assert_eq!(
        lost_with_flag.can_stop(),
        decode(json!({
            "state": "lost",
            "runtime_generation": "1",
            "worker_id": "w-1",
            "worker_instance_id": "r-1",
            "loss_reason": "runtime_lost"
        }))
        .can_stop()
    );

    for runtime in [
        json!({"state": "conflict", "runtime_generation": "1"}),
        json!({"state": "conflict", "runtime_generation": "1", "worker_id": "w-1"}),
        json!({"state": "conflict", "runtime_generation": "1", "worker_instance_id": "r-1"}),
    ] {
        let unnamed = decode(runtime);
        assert!(!unnamed.can_stop());
        assert!(!unnamed.can_remove());
    }

    let skipped: SessionRemoveResult = serde_json::from_value(json!({
        "removed": true,
        "stopped": false,
        "worktrees_removed": 0,
        "worktrees_failed": 0,
        "identity_proof_skipped": true
    }))
    .expect("decode a result that skipped the proof");
    assert!(skipped.identity_proof_skipped);
    assert_eq!(
        serde_json::to_value(&skipped).expect("serialize")["identity_proof_skipped"],
        json!(true)
    );
}

#[test]
fn package_enums_are_tolerant_only_on_the_client() {
    TolerantEnum {
        known: vec![
            ("official", PackageOrigin::Official),
            ("explicit_digest", PackageOrigin::ExplicitDigest),
            ("link", PackageOrigin::Link),
        ],
        unknown: PackageOrigin::Unknown,
        unknown_wire: "unknown",
    }
    .check("PackageOrigin");
    TolerantEnum {
        known: vec![
            ("root_missing", PackageFault::RootMissing),
            ("root_modified", PackageFault::RootModified),
            ("root_unsafe", PackageFault::RootUnsafe),
            ("root_unreadable", PackageFault::RootUnreadable),
            ("descriptor_missing", PackageFault::DescriptorMissing),
            ("descriptor_invalid", PackageFault::DescriptorInvalid),
            ("identity_mismatch", PackageFault::IdentityMismatch),
            ("runtime_not_claimable", PackageFault::RuntimeNotClaimable),
            ("runtime_conflict", PackageFault::RuntimeConflict),
        ],
        unknown: PackageFault::Unknown,
        unknown_wire: "unknown",
    }
    .check("PackageFault");
    TolerantEnum {
        known: vec![(
            "incompatible_with_retained",
            PackageSelectionBlockReason::IncompatibleWithRetained,
        )],
        unknown: PackageSelectionBlockReason::Unknown,
        unknown_wire: "unknown",
    }
    .check("PackageSelectionBlockReason");
    TolerantEnum {
        known: vec![
            ("preview", PackageInstallStatus::Preview),
            ("installed", PackageInstallStatus::Installed),
            ("already_installed", PackageInstallStatus::AlreadyInstalled),
            ("root_restored", PackageInstallStatus::RootRestored),
        ],
        unknown: PackageInstallStatus::Unknown,
        unknown_wire: "unknown",
    }
    .check("PackageInstallStatus");
    TolerantEnum {
        known: vec![
            ("preview", PackageBindStatus::Preview),
            ("bound", PackageBindStatus::Bound),
            ("unchanged", PackageBindStatus::Unchanged),
        ],
        unknown: PackageBindStatus::Unknown,
        unknown_wire: "unknown",
    }
    .check("PackageBindStatus");
    TolerantEnum {
        known: vec![
            ("fault", PackageFindingKind::Fault),
            ("unregistered_root", PackageFindingKind::UnregisteredRoot),
            (
                "pinned_not_installed",
                PackageFindingKind::PinnedNotInstalled,
            ),
            ("selection_blocked", PackageFindingKind::SelectionBlocked),
        ],
        unknown: PackageFindingKind::Unknown,
        unknown_wire: "unknown",
    }
    .check("PackageFindingKind");
}

#[test]
fn session_result_enums_are_tolerant_only_on_the_client() {
    TolerantEnum {
        known: vec![
            ("managed", RuntimeInventoryStatus::Managed),
            ("orphaned", RuntimeInventoryStatus::Orphaned),
            ("conflict", RuntimeInventoryStatus::Conflict),
            ("incompatible", RuntimeInventoryStatus::Incompatible),
            (
                "identity_mismatch",
                RuntimeInventoryStatus::IdentityMismatch,
            ),
        ],
        unknown: RuntimeInventoryStatus::Unknown,
        unknown_wire: "unknown",
    }
    .check("RuntimeInventoryStatus");
    TolerantEnum {
        known: vec![
            ("terminal", SessionRetentionReason::Terminal),
            ("lost", SessionRetentionReason::Lost),
        ],
        unknown: SessionRetentionReason::Unknown,
        unknown_wire: "unknown",
    }
    .check("SessionRetentionReason");
    TolerantEnum {
        known: vec![
            (
                "worktree_uncommitted",
                SessionRetentionHold::WorktreeUncommitted,
            ),
            (
                "worktree_untracked",
                SessionRetentionHold::WorktreeUntracked,
            ),
            ("worktree_unpushed", SessionRetentionHold::WorktreeUnpushed),
            ("worktree_unknown", SessionRetentionHold::WorktreeUnknown),
        ],
        unknown: SessionRetentionHold::Unknown,
        unknown_wire: "unknown",
    }
    .check("SessionRetentionHold");
    TolerantEnum {
        known: vec![
            ("state_matched", SessionWaitReason::StateMatched),
            ("activity_matched", SessionWaitReason::ActivityMatched),
            ("session_updated", SessionWaitReason::SessionUpdated),
            ("terminal_changed", SessionWaitReason::TerminalChanged),
            ("output_advanced", SessionWaitReason::OutputAdvanced),
            ("runtime_changed", SessionWaitReason::RuntimeChanged),
            ("timeout", SessionWaitReason::Timeout),
        ],
        unknown: SessionWaitReason::Unknown,
        unknown_wire: "unknown",
    }
    .check("SessionWaitReason");
    TolerantEnum {
        known: vec![
            ("event", SessionWaitTurnReason::Event),
            ("timeout", SessionWaitTurnReason::Timeout),
            ("cursor_reset", SessionWaitTurnReason::CursorReset),
            ("targets_ended", SessionWaitTurnReason::TargetsEnded),
        ],
        unknown: SessionWaitTurnReason::Unknown,
        unknown_wire: "unknown",
    }
    .check("SessionWaitTurnReason");
    TolerantEnum {
        known: vec![
            ("visible", SessionReadSource::Visible),
            ("recent", SessionReadSource::Recent),
            ("recent_unwrapped", SessionReadSource::RecentUnwrapped),
            ("detection", SessionReadSource::Detection),
        ],
        unknown: SessionReadSource::Unknown,
        unknown_wire: "unknown",
    }
    .check("SessionReadSource");
    TolerantEnum {
        known: DetectionRegionKind::ALL
            .iter()
            .map(|kind| {
                let wire = serde_json::to_value(kind).expect("serialize region");
                (
                    Box::leak(
                        wire.as_str()
                            .expect("region wire string")
                            .to_owned()
                            .into_boxed_str(),
                    ) as &'static str,
                    *kind,
                )
            })
            .collect(),
        unknown: DetectionRegionKind::Unknown,
        unknown_wire: "unknown",
    }
    .check("DetectionRegionKind");
}

#[test]
fn unknown_regions_are_dropped_and_an_unknown_hold_stays_a_hold() {
    let regions = json!({
        "session_id": "s-1",
        "supported_regions": ["osc_title", "a_region_from_a_newer_daemon"],
        "previews": [],
    });
    serde_json::from_value::<SessionDetectionResult>(regions.clone())
        .expect_err("plain decoding rejects a region this build does not know");
    let result: SessionDetectionResult =
        protocol::tolerant::from_value(regions).expect("tolerant decode");
    assert_eq!(result.supported_regions, [DetectionRegionKind::OscTitle]);

    // An unknown hold stays a hold: `None` means the sweep is free to remove.
    let candidate: SessionRetentionCandidate = protocol::tolerant::from_value(json!({
        "session_id": "s-1",
        "reason": "lost",
        "age_secs": 1,
        "hold": "a_hold_from_a_newer_daemon",
        "removed": false,
    }))
    .expect("tolerant decode");
    assert_eq!(candidate.hold, Some(SessionRetentionHold::Unknown));
}

#[test]
fn client_request_id_and_its_outcomes_have_the_documented_wire_shape() {
    let params: SessionNewParams = serde_json::from_value(json!({
        "agent": "shell", "cols": 80, "rows": 24, "client_request_id": "req-1"
    }))
    .expect("params with a key");
    assert_eq!(params.client_request_id.as_deref(), Some("req-1"));
    let unkeyed: SessionNewParams =
        serde_json::from_value(json!({ "agent": "shell", "cols": 80, "rows": 24 }))
            .expect("params without a key");
    assert!(
        serde_json::to_value(&unkeyed)
            .expect("serialize")
            .get("client_request_id")
            .is_none(),
        "an unset key is absent on the wire"
    );

    for (id, valid) in [
        ("a", true),
        ("Req_1.2:3-4", true),
        (&"k".repeat(128), true),
        ("", false),
        (&"k".repeat(129), false),
        ("with space", false),
        ("slash/id", false),
        ("naïve", false),
    ] {
        assert_eq!(protocol::is_valid_client_request_id(id), valid, "{id:?}");
    }

    let result: protocol::SessionNewResult = serde_json::from_value(json!({
        "id": "s-1", "agent": "shell", "agent_base": "shell",
        "capabilities": {"fork": false, "resume": false},
        "cwd": "/work", "pid": 1, "state": "running", "state_source": "process",
        "cols": 80, "rows": 24,
        "created_at": "2026-11-01T00:00:00Z", "updated_at": "2026-11-01T00:00:01Z",
        "replayed": true
    }))
    .expect("a replayed result");
    assert_eq!(result.replayed, Some(true));

    let conflict = serde_json::to_value(ProtocolError::session_request_conflict(&SessionId(
        "s-1".to_owned(),
    )))
    .expect("serialize");
    assert_eq!(conflict["class"], "runtime");
    assert_eq!(conflict["code"], "session_request_conflict");
    assert_eq!(conflict["details"], json!({ "session_id": "s-1" }));
    assert!(conflict["msg"]
        .as_str()
        .is_some_and(|msg| msg.contains("s-1")));
    let in_progress = serde_json::to_value(ProtocolError::session_request_in_progress(&SessionId(
        "s-2".to_owned(),
    )))
    .expect("serialize");
    assert_eq!(in_progress["code"], "session_request_in_progress");
    assert_eq!(in_progress["details"], json!({ "session_id": "s-2" }));
    assert_eq!(in_progress["recover"], "retry the same request");
}

/// A peer that predates `blocked_kind` and a peer that knows it exchange the
/// same session snapshot apart from one additive key.
#[test]
fn a_session_info_decodes_across_peers_that_do_and_do_not_know_the_blocked_kind() {
    let blocked = SessionInfo {
        activity: Some(AgentActivity::Blocked),
        blocked_kind: Some(BlockedKind::Permission),
        ..running_shell_session(None)
    };
    let wire = serde_json::to_value(&blocked).expect("serialize the blocked snapshot");
    assert_eq!(wire["blocked_kind"], "permission");

    // What a daemon that predates the field sends: the same snapshot without
    // the key. It decodes with no kind.
    let mut older = wire.clone();
    assert!(older
        .as_object_mut()
        .expect("snapshot object")
        .remove("blocked_kind")
        .is_some());
    let decoded: SessionInfo =
        serde_json::from_value(older.clone()).expect("a snapshot without the kind decodes");
    assert_eq!(decoded.activity, Some(AgentActivity::Blocked));
    assert_eq!(decoded.blocked_kind, None);

    // A snapshot without a kind never carries the key, so a reader that ignores
    // unknown keys sees exactly what a daemon without the field sends.
    let without_kind = serde_json::to_value(SessionInfo {
        blocked_kind: None,
        ..blocked.clone()
    })
    .expect("serialize");
    assert_eq!(without_kind, older);

    // The snapshot with the kind differs from the older one by that one key,
    // and decodes back to the same value.
    let keys = |value: &Value| -> Vec<String> {
        value
            .as_object()
            .expect("snapshot object")
            .keys()
            .cloned()
            .collect()
    };
    let added: Vec<String> = keys(&wire)
        .into_iter()
        .filter(|key| !keys(&older).contains(key))
        .collect();
    assert_eq!(added, ["blocked_kind"]);
    let back: SessionInfo = serde_json::from_value(wire.clone()).expect("decode the kind");
    assert_eq!(back, blocked);

    // A kind a newer daemon invents decodes on a client that tolerates it and
    // is refused by the strict decode.
    let mut newer = wire;
    newer["blocked_kind"] = json!("a_kind_from_a_newer_daemon");
    serde_json::from_value::<SessionInfo>(newer.clone()).expect_err("the strict decode refuses it");
    let tolerated: SessionInfo =
        protocol::tolerant::from_value(newer).expect("the tolerant decode maps it");
    assert_eq!(tolerated.blocked_kind, Some(BlockedKind::Unknown));
}
