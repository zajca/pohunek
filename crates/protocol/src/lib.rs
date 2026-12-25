//! pohunek control protocol.
//!
//! This crate defines the typed control envelopes exchanged between the CLI and
//! the daemon over the local Unix socket (and, in Phase 2, over `NetBird` TCP).
//! The wire format is newline-delimited JSON: exactly one JSON value per line
//! (see `docs/architecture.md` "Transport and Control Protocol").
//!
//! It is deliberately shared so the CLI and daemon cannot drift, and so Phase 2's
//! `NetBird` transport reuses it unchanged.
//!
//! Design rules carried from the plan:
//! - Requests carry a supported `v` range. Responses and events carry the
//!   highest mutually selected exact version.
//! - The strict public params reject unknown fields (see the field-policy
//!   table in `tests/field_policy.rs`) and invalid cursor coordinates before
//!   dispatch.
//! - Requests carry an `id` correlating the response and any related events.
//! - Errors are typed (class + machine code + human message + optional recovery
//!   hint) so `--json` consumers and operator agents can branch on them.

#![forbid(unsafe_code)]

mod agent_options;
mod assistant;
mod attach_ownership;
mod attach_stream;
mod capabilities;
mod command;
pub mod compat;
mod condition;
mod custody;
mod decimal;
mod detection;
mod discovery;
mod doctor;
mod envelope;
mod error;
mod governance;
mod handover;
mod integration;
mod limits;
pub mod method;
mod notification;
mod package;
mod project;
mod recovery;
mod recovery_note;
mod repository;
mod runtime_id;
mod sandbox;
pub mod sandbox_login;
mod sandbox_setup;
mod sandbox_take;
mod secret_env;
mod session;
mod session_diff;
mod session_new;
mod session_retention_hold;
mod session_tree;
mod session_warning;
mod setup;
mod store;
mod subscription;
pub mod template;
pub mod tolerant;
mod turn_wait;
mod version;

#[doc(inline)]
pub use agent_options::{AgentOption, AgentOptionChoice, AgentOptionUnavailable};
#[doc(inline)]
pub use assistant::{
    AssistantListing, AssistantListingUnavailable, AssistantMaterializeParams,
    AssistantMaterializeResult, ConceptDeprecation, ConceptIntent, ConceptMeta, ConceptType,
    ASSISTANT_CONTEXT_PACKAGE_ID,
};
#[doc(inline)]
pub use attach_ownership::{
    AttachOwnershipEvent, SessionAttachClient, SessionAttachOwnership, SessionClaimOwnershipParams,
    SessionClaimOwnershipResult,
};
#[doc(inline)]
pub use attach_stream::{
    AttachFrameError, AttachRepaintFragment, AttachSnapshot, AttachStreamFrame,
    AttachStreamFrameKind, MAX_ATTACH_FRAME_BYTES, MAX_ATTACH_FRAME_PAYLOAD_BYTES,
};
#[doc(inline)]
pub use capabilities::{
    AgentRuntime, HostCapabilities, HostHookScripts, HostInspectParams, ProfileAudience,
};
#[doc(inline)]
pub use command::{CommandErrorKind, CommandRunParams, CommandRunResult};
#[doc(inline)]
pub use condition::{SessionCondition, SessionRecovery};
#[doc(inline)]
pub use custody::{
    CustodyState, HostRef, MoveAwaits, MoveSituation, MoveStep, PreparedSession, SessionCustody,
    SessionKeepResult, SessionMoveCancelParams, SessionMoveCancelResult, SessionMoveParams,
    SessionMoveResult, SessionPreparation, SessionPreparedResult, SessionRemoveParams,
    SessionTakeBackParams, SessionTakeBackResult, SessionTakeOverParams, SessionTakeOverResult,
    MOVE_CLAIMED_ELSEWHERE, MOVE_COMMIT_UNANSWERED, MOVE_CONVERSATION_EXPIRED,
    MOVE_NEWER_WORK_DROPPED, MOVE_NEWER_WORK_HERE,
};
#[doc(inline)]
pub use decimal::{
    ActivityRevision, BackgroundRevision, DecimalWireError, OutputOffset, ProcessStartIdentity,
    ReportSequence, RuntimeGeneration, SubagentRevision, TerminalWatermark,
};
#[doc(inline)]
pub use detection::{
    AuthorityGate, AuthorityGateReason, DetectionExplain, DetectionRegionKind,
    DetectionRegionPreview, DetectionStatus, ExplainOutcome, ExplainPending, ExplainRule,
    ExplainRuleResult, ExplainSuppression, ManifestIdentity, ManifestOrigin, ProgramStatusFallback,
    RuleFlags, RuleOutcome, SessionDetectionParams, SessionDetectionResult, SuppressionReason,
};
#[doc(inline)]
pub use discovery::{
    HostClass, HostDiscoverParams, HostRecord, HostResolution, HostResolveParams,
    MAX_HOST_DAEMON_VERSION_BYTES, MAX_HOST_FQDN_BYTES, MAX_HOST_NAME_BYTES,
    MAX_HOST_PEER_ID_BYTES, MAX_HOST_REASON_BYTES, REASON_ADDRESS_AMBIGUOUS,
    REASON_DAEMON_VERSION_TOO_LARGE, REASON_IDENTITY_TOO_LARGE, REASON_LOCAL_DAEMON_ERROR,
    REASON_LOCAL_PROBE_FAILED, REASON_LOCAL_PROBE_TIMEOUT,
};
#[doc(inline)]
pub use doctor::{DaemonDoctorResult, DaemonHealthResult, DoctorCheck, DoctorReport, DoctorStatus};
#[doc(inline)]
pub use envelope::{EnvelopeError, Event, Request, Response, StateSource};
#[doc(inline)]
pub use error::{
    official_package_id, official_package_install_only_step, official_package_install_step,
    ErrorClass, ErrorDetails, InputNotSubmittedReason, ProcessExit, ProtocolError,
    AGENT_OPTION_CHOICE_MISSING_CODE, GIT_HOOKS_ENV_CONFLICT_CODE, HEARTBEAT_OUT_OF_RANGE_CODE,
    HOOK_ANSWER_NEEDED_CODE, HOOK_REQUIRED_NOT_ALLOWED_CODE, HOOK_REQUIRED_SKIPPED_CODE,
    SANDBOX_AGENT_UNSUPPORTED_CODE, SANDBOX_NOT_APPLIED_CODE, SANDBOX_REQUIRED_CODE,
    SANDBOX_UNAVAILABLE_CODE, SESSION_ATTENTION_ISOLATION_UNSUPPORTED_CODE,
    SESSION_LIST_TREE_FILTERS_UNSUPPORTED_CODE, SESSION_LOSS_GROUPS_UNSUPPORTED_CODE,
    SESSION_NEW_AGENT_OPTIONS_UNSUPPORTED_CODE, SESSION_NEW_CONTEXT_PIN_UNSUPPORTED_CODE,
    SESSION_NEW_FETCH_REF_UNSUPPORTED_CODE, SESSION_NEW_REQUEST_ID_UNSUPPORTED_CODE,
    SESSION_NEW_SANDBOX_UNSUPPORTED_CODE, SESSION_NEW_SKIP_REPO_HOOKS_UNSUPPORTED_CODE,
    SESSION_REMOVE_TREE_UNSUPPORTED_CODE, SESSION_REQUEST_CONFLICT_CODE,
    SESSION_REQUEST_IN_PROGRESS_CODE, SESSION_RETENTION_SELECTOR_UNSUPPORTED_CODE,
    SESSION_SEARCH_UNSUPPORTED_CODE, SUBSCRIBE_HEARTBEAT_UNSUPPORTED_CODE,
};
#[doc(inline)]
pub use governance::{
    ApprovalKeyReference, EnrollmentInfo, EnrollmentRevision, EnrollmentStatus,
    GovernanceWireError, HostApprovalAlgorithm, HostApprovalSignature, HostGovernanceStatus,
    HostId, HostOwner, HostOwnerKind, OwnerRevision, PrincipalId, ProposalExpiry, ProposalId,
    ProposalNonce, QuarantineReason, RelayId, ShareSuspensionIntent, SignedTransferOutcome, TeamId,
    TransferCoordinates, TransferOutcomeCandidate, TransferOutcomeError, TransferOutcomeId,
    TransferProposal,
};
#[doc(inline)]
pub use handover::{
    HandoverCheckParams, HandoverCheckResult, HandoverHookScript, HandoverOpenParams,
    HandoverOpenResult, HandoverOutcome, HandoverPrepareCompleteParams,
    HandoverPrepareCompleteResult, HandoverPrepareDropParams, HandoverPrepareDropResult,
    HandoverPrepareParams, HandoverResolveParams, HandoverResolveResult, HandoverStageParams,
    HandoverStageResult, HandoverStreamReply, HandoverSupersedeParams, HandoverSupersedeResult,
    HandoverTakenOver, MoveAllowSourceParams, MoveAllowTargetParams, MoveFinding, MovePeer,
    MovePeersResult, MoveRequestedBy, MoveSendEntry, MoveTargetLimits, SessionMovePolicy,
    SupersedeEffect,
};
#[doc(inline)]
#[doc(inline)]
pub use integration::{
    AgentSkillChange, AgentSkillRemoval, AgentSkillReport, AgentSkillState, AgentSkillStatus,
    IntegrationAgentDoctor, IntegrationAgentStatus, IntegrationDoctorParams,
    IntegrationDoctorResult, IntegrationFinding, IntegrationFindingCode,
    IntegrationFindingSeverity, IntegrationHome, IntegrationHomeFailure, IntegrationInstallParams,
    IntegrationInstallReport, IntegrationInstallResult, IntegrationInstallState,
    IntegrationRecovery, IntegrationSelector, IntegrationStatusParams, IntegrationStatusResult,
    IntegrationUninstallParams, IntegrationUninstallReport, IntegrationUninstallResult,
    IntegrationUninstallState, ENV_DAEMON_ID, ENV_FLAG, ENV_HOOK_ADMISSION_RETRY,
    ENV_HOOK_RETRY_BACKOFF_MAX_MS, ENV_HOOK_RETRY_BACKOFF_MS, ENV_HOOK_RETRY_DEADLINE_MS,
    ENV_HOOK_TRACE_MAX_BYTES, ENV_HOOK_TRACE_PATH, ENV_PROTOCOL_VERSION, ENV_SESSION_ID,
    ENV_SOCKET_PATH, ENV_TEST_CORE_VERSION, ENV_WORKER_ID, ENV_WORKER_PROTOCOL_VERSION,
    ENV_WORKER_SOCKET_PATH, EXPECTED_INTEGRATION_VERSION,
};
#[doc(inline)]
pub use limits::{
    DEFAULT_SESSION_SEARCH_MAX_HITS, DEFAULT_SESSION_SEARCH_MAX_HITS_PER_SESSION,
    DEFAULT_SESSION_SEARCH_TIMEOUT_MS, ED25519_SIGNATURE_BYTES, ED25519_SIGNATURE_PAYLOAD_BYTES,
    GOVERNANCE_ID_PAYLOAD_BYTES, LIST_WALK_MAX_BYTES, LIST_WALK_MAX_ITEMS,
    MAX_COMMAND_OUTPUT_BYTES, MAX_COMMAND_TIMEOUT_MS, MAX_CONFIG_NAME_BYTES,
    MAX_CONTROL_LINE_BYTES, MAX_IDENTITY_CLAIM_TTL_SECS, MAX_PROFILE_DISPLAY_NAME_BYTES,
    MAX_PROFILE_OPTIONS, MAX_PROFILE_OPTION_CHOICES, MAX_PROFILE_OPTION_ID_BYTES,
    MAX_PROFILE_OPTION_LABEL_BYTES, MAX_PROJECT_NAME_BYTES, MAX_REQUEST_ID_BYTES,
    MAX_SESSION_DIFF_BYTES, MAX_SESSION_ID_BYTES, MAX_SESSION_INPUT_BYTES,
    MAX_SESSION_OUTPUT_BYTES, MAX_SESSION_READ_LINES, MAX_SESSION_READ_RESPONSE_BYTES,
    MAX_SESSION_SCREEN_RESPONSE_BYTES, MAX_SESSION_SEARCH_EXCERPT_BYTES, MAX_SESSION_SEARCH_HITS,
    MAX_SESSION_SEARCH_HITS_PER_SESSION, MAX_SESSION_SEARCH_PATTERN_BYTES,
    MAX_SESSION_SEARCH_RESULT_BYTES, MAX_SESSION_SEARCH_TARGETS, MAX_SESSION_SEARCH_TIMEOUT_MS,
    MAX_SESSION_SECRET_ENV_ENTRIES, MAX_SESSION_SECRET_ENV_NAME_BYTES,
    MAX_SESSION_SECRET_ENV_VALUE_BYTES, MAX_SESSION_TURN_CURSOR_BYTES, MAX_SESSION_WAIT_MS,
    MAX_SESSION_WAIT_TURN_MS, MAX_SESSION_WAIT_TURN_TARGETS, MAX_SUCCESS_RESPONSE_ENVELOPE_BYTES,
    MAX_WORKER_INSTANCE_ID_BYTES, OBSERVATION_RESPONSE_ENVELOPE_HEADROOM_BYTES,
    PROJECT_LIST_PAGE_SIZE, SESSION_LIST_PAGE_SIZE, SESSION_OUTPUT_METADATA_HEADROOM_BYTES,
    SESSION_SEARCH_REGEX_SIZE_LIMIT,
};
#[doc(inline)]
pub use method::Method;
#[doc(inline)]
pub use notification::{
    NotificationCreateParams, NotificationCreateResult, NotificationCreatedEvent,
    NotificationDeletedEvent, NotificationId, NotificationKind, NotificationListParams,
    NotificationListResult, NotificationRecord, NotificationSeverity, NotificationSource,
    NotificationStatus, NotificationUpdatedEvent,
};
#[doc(inline)]
pub use package::{
    CommandExposure, CommandInfo, ExpectedPin, PackageBindProfileParams, PackageBindProfileResult,
    PackageBindStatus, PackageChangeResult, PackageCreatePresetParams, PackageCreateProfileParams,
    PackageCreateProfileResult, PackageCreateProfileStatus, PackageDoctorParams,
    PackageDoctorResult, PackageErrorKind, PackageFault, PackageFinding, PackageFindingKind,
    PackageInfo, PackageInspectParams, PackageInspectResult, PackageInstallParams,
    PackageInstallResult, PackageInstallStatus, PackageLinkParams, PackageListResult,
    PackageOrigin, PackageRemoveProfileParams, PackageRemoveProfileResult, PackageRuntimeInfo,
    PackageSelectParams, PackageSelectionBlock, PackageSelectionBlockReason,
    PackageSetEnabledParams, PackageTrust, PackageUninstallParams, PackageUninstallResult,
    PluginIndexApplyParams, PluginIndexApplyResult,
};
#[doc(inline)]
pub use project::{
    ActionSummary, CandidateLimit, CandidateSessions, CandidateSource, HookReview,
    HookReviewScript, ProjectActionParams, ProjectActionResult, ProjectActionsParams,
    ProjectActionsResult, ProjectAddParams, ProjectAnswerHooksParams, ProjectCandidate,
    ProjectCandidatesParams, ProjectCandidatesResult, ProjectHookScriptsParams, ProjectInfo,
    ProjectListFilter, ProjectListParams, ProjectPromptParams, ProjectPromptResult,
    ProjectRemoveParams, ProjectRemoveResult, ProjectRenameParams, ProjectSetSandboxParams,
    ProjectShowParams, ProjectShowResult, ProjectSource, ProjectWorktree, PromptLayer,
    ProviderKind, RepoHookKind, RepoHookScript, RepoHookState, WorktreeRemoveParams,
    WorktreeRemoveResult,
};
#[doc(inline)]
pub use recovery::{
    LossGroup, RecoveryCandidate, RecoveryOutcome, RecoveryRelaunch, SessionLossGroupsParams,
    SessionLossGroupsResult, LOSS_GROUP_ID_PREFIX, MAX_LOSS_GROUP_SESSIONS,
};
#[doc(inline)]
pub use recovery_note::{
    render_recovery_note, unknown_recovery_note_variables, DEFAULT_RECOVERY_NOTE_TEMPLATE,
    RECOVERY_NOTE_VARIABLES, UNKNOWN_RECOVERY_NOTE_VALUE,
};
#[doc(inline)]
pub use repository::repository_identity;
#[doc(inline)]
pub use runtime_id::{
    BindingFieldError, BindingProvenance, CommandName, CommandNameError, DescriptorDigest,
    HistoricalRuntime, LaunchBinding, PackageDigest, PackageId, PackageIdentity, PackageVersion,
    ProfileDigest, RuntimeId, RuntimeIdError, RuntimeRef, MAX_AGENT_RUNTIME_ID_BYTES,
    MAX_COMMAND_NAME_BYTES, MAX_PACKAGE_ID_BYTES, MAX_PACKAGE_VERSION_BYTES,
};
#[doc(inline)]
pub use sandbox::{
    SandboxAttestation, SandboxKind, SandboxNetwork, SandboxProvider, SandboxRefusedConnection,
    SandboxResult, SandboxSnapshotState, SandboxTaken, SessionSandbox, MAX_SANDBOX_LEFT_OUT,
    MAX_SANDBOX_TEXT_BYTES,
};
#[doc(inline)]
pub use sandbox_login::{
    SandboxLoginAddParams, SandboxLoginAddResult, SandboxLoginAuth, SandboxLoginListResult,
    SandboxLoginProposal, SandboxLoginProtocol, SandboxLoginRemoveParams, SandboxLoginRemoveResult,
    SandboxLoginSource, SandboxLoginSummary, SandboxLoginUse, SandboxSecret,
    MAX_SANDBOX_SECRET_BYTES, MIN_SANDBOX_SECRET_BYTES, SANDBOX_LOGIN_EXISTS_CODE,
    SANDBOX_LOGIN_NEEDS_CONFIRMATION_CODE, SANDBOX_LOGIN_NOT_ENABLED_CODE,
    SANDBOX_LOGIN_REFUSED_CODE,
};
#[doc(inline)]
pub use sandbox_setup::{
    SandboxDownload, SandboxFile, SandboxLimits, SandboxPacking, SandboxSetupParams,
    SandboxSetupState, SandboxStatus,
};
#[doc(inline)]
pub use sandbox_take::{
    quoted_guest_name, SandboxName, SandboxNames, SandboxTakeOutcome, SandboxTakeParams,
    SandboxTakeResult, SandboxTakeState, MAX_SANDBOX_TAKE_NAMES, SANDBOX_BRANCH_CHECKED_OUT_CODE,
    SANDBOX_BRANCH_DIVERGED_CODE, SANDBOX_IMPORT_REFUSED_CODE, SANDBOX_RESULT_CHANGED_CODE,
    SANDBOX_TAKE_NEEDS_CONFIRMATION_CODE,
};
#[doc(inline)]
pub use secret_env::{
    SessionSecretEnv, SessionSecretEnvError, SECRET_ENV_INVALID_CODE, SECRET_ENV_INVALID_MESSAGE,
    SECRET_ENV_MISSING_CODE, SECRET_ENV_NOT_DECLARED_CODE, SESSION_NEW_SECRET_ENV_UNSUPPORTED_CODE,
};
#[doc(inline)]
pub use session::{
    AgentActivity, AgentErrorClass, AgentErrorCondition, AgentStateEvent, AttachEvent,
    AttachHeader, AttachOwnership, AttachResumePoint, AttachStreamFormat, BackgroundItem,
    BackgroundKind, BackgroundStateEvent, BackgroundStatus, BlockedKind, BranchSource, CwdSource,
    FetchRefRequest, FetchedRef, ObservationParamsError, OnDiverged, RecoveryNoteState,
    RuntimeExit, RuntimeInventoryEntry, RuntimeInventoryEvent, RuntimeInventoryStatus,
    RuntimeState, ScreenLink, ScreenLinkSource, ScreenModelId, SessionAdoptParams,
    SessionAdoptResult, SessionAttachParams, SessionAttachResult, SessionBackground,
    SessionCapabilities, SessionCapabilityRefusals, SessionDetachParams, SessionDetachResult,
    SessionEvent, SessionId, SessionInfo, SessionInitialInput, SessionInitialInputDrop,
    SessionInitialInputState, SessionInputParams, SessionInputResult, SessionInputWait,
    SessionListFilter, SessionListParams, SessionNativeRecoveredEvent, SessionNewResult,
    SessionOutputGap, SessionOutputParams, SessionOutputResult, SessionPlacement,
    SessionPlacementProcess, SessionReadFormat, SessionReadParams, SessionReadResult,
    SessionReadSource, SessionReleaseAgentParams, SessionReleaseAgentResult, SessionRemoveResult,
    SessionRemoveTreeParams, SessionRemoveTreeResult, SessionRenameParams, SessionRenameResult,
    SessionReportAgentParams, SessionReportAgentResult, SessionReportNativeIdParams,
    SessionReportNativeIdResult, SessionResizeParams, SessionResizeResult, SessionResumeParams,
    SessionResumeResult, SessionRetentionCandidate, SessionRetentionParams, SessionRetentionPolicy,
    SessionRetentionReason, SessionRetentionResult, SessionRuntime, SessionRuntimeIdentity,
    SessionScreenParams, SessionScreenResult, SessionSearchHit, SessionSearchParams,
    SessionSearchResult, SessionSearchSkip, SessionSearchSkipReason, SessionSetMetadataParams,
    SessionSetMetadataResult, SessionState, SessionStopResult, SessionTreeKeepReason,
    SessionTreeOutcome, SessionTreeRemoval, SessionWaitParams, SessionWaitReason,
    SessionWaitResult, SpawnedBy, SubagentInfo, SubagentLifecycle, SubagentStateEvent,
    TerminalCursor, TerminalDimensions, TerminalDimensionsError, UnconfirmedProcess,
    WorktreeSource, MAX_RETENTION_SELECTOR_IDS, MAX_SESSION_REMOVE_TREE_SESSIONS,
};
#[doc(inline)]
pub use session_diff::{SandboxDiffState, SessionDiffParams, SessionDiffResult};
#[doc(inline)]
pub use session_new::{
    is_valid_client_request_id, SessionNewHookQuestion, SessionNewParams,
    ATTENTION_CHILDREN_ISOLATE, ATTENTION_CHILDREN_METADATA_KEY, MAX_CLIENT_REQUEST_ID_BYTES,
};
#[doc(inline)]
pub use session_tree::{SessionTree, TreeNode};
#[doc(inline)]
pub use session_warning::{SessionWarning, SessionWarningKind};
#[doc(inline)]
pub use setup::{SetupInfo, SetupResolveParams, SetupResolveResult};
#[doc(inline)]
pub use store::{StoreRejectedLine, STORE_REJECTED_TEXT_MAX_BYTES};
#[doc(inline)]
pub use subscription::{
    HeartbeatEvent, SubscribeHeartbeatCapability, SubscribeParams, SubscriptionChannel,
    SubscriptionLaggedEvent,
};
#[doc(inline)]
pub use turn_wait::{
    SessionTurnCursor, SessionTurnEvent, SessionTurnEventKind, SessionTurnProgress,
    SessionWaitTurnParams, SessionWaitTurnReason, SessionWaitTurnResult, TurnWaitParamsError,
};
#[doc(inline)]
pub use version::{
    negotiate, ProtocolVersion, ProtocolVersionError, ProtocolVersionRange,
    CLIENT_PROTOCOL_VERSIONS, CURRENT_PROTOCOL_VERSIONS, MIN_PROTOCOL_VERSION, PROTOCOL_VERSION,
    SUPPORTED_PROTOCOL_VERSIONS,
};

/// Control-protocol event names.
///
/// These are the `event` values published on subscription connections. The
/// payload remains an open JSON object at the envelope layer.
pub mod event {
    /// Static TypeScript metadata for one protocol event payload.
    ///
    /// `cargo xtask ts generate` consumes this table to emit the discriminated
    /// event union from the same source that declares the wire event names.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct EventSpec {
        /// Wire event name.
        pub name: &'static str,
        /// TypeScript payload type exported by the generated protocol bindings.
        pub payload_ts: &'static str,
    }

    const fn payload_ts<T>(name: &'static str) -> &'static str {
        let _ = core::mem::size_of::<Option<fn() -> T>>();
        name
    }

    macro_rules! event_table {
        (
            $(
                $constant:ident,
                $name:literal,
                $payload:ty,
                $payload_ts:literal
            );+ $(;)?
        ) => {
            $(
                pub const $constant: &str = $name;
            )+

            /// Event metadata used by TypeScript binding generation.
            pub const EVENT_SPECS: &[EventSpec] = &[
                $(
                    EventSpec {
                        name: $constant,
                        payload_ts: payload_ts::<$payload>($payload_ts),
                    },
                )+
            ];
        };
    }

    event_table!(
        AGENT_STATE, "agent_state", crate::AgentStateEvent, "AgentStateEvent";
        SUBAGENT_STATE, "subagent_state", crate::SubagentStateEvent, "SubagentStateEvent";
        BACKGROUND_STATE, "background_state", crate::BackgroundStateEvent, "BackgroundStateEvent";
        ATTACH_OPENED, "attach_opened", crate::AttachEvent, "AttachEvent";
        ATTACH_CLOSED, "attach_closed", crate::AttachEvent, "AttachEvent";
        ATTACH_OWNERSHIP, "attach_ownership", crate::AttachOwnershipEvent, "AttachOwnershipEvent";
        NOTIFICATION_CREATED, "notification_created", crate::NotificationCreatedEvent, "NotificationCreatedEvent";
        NOTIFICATION_UPDATED, "notification_updated", crate::NotificationUpdatedEvent, "NotificationUpdatedEvent";
        NOTIFICATION_DELETED, "notification_deleted", crate::NotificationDeletedEvent, "NotificationDeletedEvent";
        SESSION_CREATED, "session_created", crate::SessionEvent, "SessionEvent";
        SESSION_UPDATED, "session_updated", crate::SessionEvent, "SessionEvent";
        SESSION_STOPPED, "session_stopped", crate::SessionEvent, "SessionEvent";
        SESSION_REMOVED, "session_removed", crate::SessionEvent, "SessionEvent";
        SESSION_RUNTIME_RECONNECTED, "session_runtime_reconnected", crate::SessionEvent, "SessionEvent";
        SESSION_RUNTIME_LOST, "session_runtime_lost", crate::SessionEvent, "SessionEvent";
        SESSION_RUNTIME_CONFLICT, "session_runtime_conflict", crate::SessionEvent, "SessionEvent";
        SESSION_RUNTIME_DISCOVERED, "session_runtime_discovered", crate::RuntimeInventoryEvent, "RuntimeInventoryEvent";
        SESSION_NATIVE_RECOVERED, "session_native_recovered", crate::SessionNativeRecoveredEvent, "SessionNativeRecoveredEvent";
        SUBSCRIPTION_LAGGED, "subscription_lagged", crate::SubscriptionLaggedEvent, "SubscriptionLaggedEvent";
        HEARTBEAT, "heartbeat", crate::HeartbeatEvent, "HeartbeatEvent";
    );

    #[cfg(test)]
    mod tests {
        use std::collections::BTreeSet;

        use super::*;

        #[test]
        fn event_specs_have_unique_wire_names() {
            let mut names = BTreeSet::new();
            for spec in EVENT_SPECS {
                assert!(
                    names.insert(spec.name),
                    "duplicate event spec {}",
                    spec.name
                );
            }
            assert_eq!(names.len(), EVENT_SPECS.len());
        }
    }
}
#[doc(inline)]
pub use error::SANDBOX_WORK_NOT_TAKEN_CODE;
#[doc(inline)]
pub use sandbox::SessionRemoveDiscardingWorkParams;
#[doc(inline)]
pub use session_retention_hold::SessionRetentionHold;
