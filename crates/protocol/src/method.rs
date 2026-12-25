//! Control-protocol method names and typed method contracts.
//!
//! The wire method remains an open string so older daemons can reject unknown
//! methods with a typed protocol error. The marker types in this module add the
//! compile-time pairing of method name, params, and result for SDK clients while
//! preserving the existing JSON envelope shape.

use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::{
    AssistantMaterializeParams, AssistantMaterializeResult, CommandRunParams, CommandRunResult,
    DaemonDoctorResult, DaemonHealthResult, HandoverCheckParams, HandoverCheckResult,
    HandoverOpenParams, HandoverOpenResult, HandoverPrepareCompleteParams,
    HandoverPrepareCompleteResult, HandoverPrepareDropParams, HandoverPrepareDropResult,
    HandoverPrepareParams, HandoverResolveParams, HandoverResolveResult, HandoverStageParams,
    HandoverStageResult, HandoverSupersedeParams, HandoverSupersedeResult, HookReview,
    HostCapabilities, HostDiscoverParams, HostGovernanceStatus, HostRecord, HostResolution,
    HostResolveParams, IntegrationDoctorParams, IntegrationDoctorResult, IntegrationInstallParams,
    IntegrationInstallResult, IntegrationStatusParams, IntegrationStatusResult,
    IntegrationUninstallParams, IntegrationUninstallResult, MoveAllowSourceParams,
    MoveAllowTargetParams, MovePeersResult, NotificationCreateParams, NotificationCreateResult,
    NotificationListParams, NotificationListResult, PackageBindProfileParams,
    PackageBindProfileResult, PackageChangeResult, PackageCreatePresetParams,
    PackageCreateProfileParams, PackageCreateProfileResult, PackageDoctorParams,
    PackageDoctorResult, PackageInspectParams, PackageInspectResult, PackageInstallParams,
    PackageInstallResult, PackageLinkParams, PackageListResult, PackageRemoveProfileParams,
    PackageRemoveProfileResult, PackageSelectParams, PackageSetEnabledParams,
    PackageUninstallParams, PackageUninstallResult, PluginIndexApplyParams, PluginIndexApplyResult,
    ProjectActionParams, ProjectActionResult, ProjectActionsParams, ProjectActionsResult,
    ProjectAddParams, ProjectAnswerHooksParams, ProjectCandidatesParams, ProjectCandidatesResult,
    ProjectHookScriptsParams, ProjectInfo, ProjectListParams, ProjectPromptParams,
    ProjectPromptResult, ProjectRemoveParams, ProjectRemoveResult, ProjectRenameParams,
    ProjectSetSandboxParams, ProjectShowParams, ProjectShowResult, SandboxLoginAddParams,
    SandboxLoginAddResult, SandboxLoginListResult, SandboxLoginRemoveParams,
    SandboxLoginRemoveResult, SandboxSetupParams, SandboxStatus, SandboxTakeParams,
    SandboxTakeResult, SessionAdoptParams, SessionAdoptResult, SessionAttachParams,
    SessionAttachResult, SessionClaimOwnershipParams, SessionClaimOwnershipResult,
    SessionDetachParams, SessionDetachResult, SessionDetectionParams, SessionDetectionResult,
    SessionDiffParams, SessionDiffResult, SessionId, SessionInfo, SessionInputParams,
    SessionInputResult, SessionKeepResult, SessionListParams, SessionLossGroupsParams,
    SessionLossGroupsResult, SessionMoveCancelParams, SessionMoveCancelResult, SessionMoveParams,
    SessionMoveResult, SessionNewParams, SessionNewResult, SessionOutputParams,
    SessionOutputResult, SessionPreparedResult, SessionReadParams, SessionReadResult,
    SessionReleaseAgentParams, SessionReleaseAgentResult, SessionRemoveDiscardingWorkParams,
    SessionRemoveParams, SessionRemoveResult, SessionRemoveTreeParams, SessionRemoveTreeResult,
    SessionRenameParams, SessionRenameResult, SessionReportAgentParams, SessionReportAgentResult,
    SessionReportNativeIdParams, SessionReportNativeIdResult, SessionResizeParams,
    SessionResizeResult, SessionResumeParams, SessionResumeResult, SessionRetentionParams,
    SessionRetentionResult, SessionScreenParams, SessionScreenResult, SessionSearchParams,
    SessionSearchResult, SessionSetMetadataParams, SessionSetMetadataResult, SessionStopResult,
    SessionTakeBackParams, SessionTakeBackResult, SessionTakeOverParams, SessionTakeOverResult,
    SessionWaitParams, SessionWaitResult, SessionWaitTurnParams, SessionWaitTurnResult,
    SetupResolveParams, SetupResolveResult, WorktreeRemoveParams, WorktreeRemoveResult,
};

/// A typed control-protocol method contract.
///
/// SDK callers use this to serialize the right params shape and deserialize the
/// right success payload for a method name. The daemon still receives the generic
/// [`crate::Request`] envelope and performs its own validation.
pub trait Method {
    /// Wire method name.
    const NAME: &'static str;
    /// Method-specific request params.
    type Params: Serialize + DeserializeOwned;
    /// Method-specific success payload.
    type Output: DeserializeOwned;
}

/// Static TypeScript metadata for one control method.
///
/// The `params_ts` and `output_ts` strings are TypeScript type references used
/// by `cargo xtask ts generate` when it emits the SDK method map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MethodSpec {
    /// Wire method name.
    pub name: &'static str,
    /// TypeScript request params type.
    pub params_ts: &'static str,
    /// TypeScript success payload type.
    pub output_ts: &'static str,
}

macro_rules! method_marker {
    (
        $(#[$docs:meta])*
        $marker:ident, $constant:ident, $name:literal, $params:ty, $output:ty
    ) => {
        $(#[$docs])*
        pub const $constant: &str = $name;

        $(#[$docs])*
        #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
        pub struct $marker;

        impl Method for $marker {
            const NAME: &'static str = $constant;
            type Params = $params;
            type Output = $output;
        }
    };
}

macro_rules! method_table {
    (
        $(
            $(#[$docs:meta])*
            $marker:ident,
            $constant:ident,
            $name:literal,
            $params:ty,
            $output:ty,
            $params_ts:literal,
            $output_ts:literal
        );+ $(;)?
    ) => {
        $(
            method_marker!(
                $(#[$docs])*
                $marker,
                $constant,
                $name,
                $params,
                $output
            );
        )+

        /// TypeScript method-map metadata generated from the marker table.
        pub const METHOD_SPECS: &[MethodSpec] = &[
            $(
                MethodSpec {
                    name: $name,
                    params_ts: $params_ts,
                    output_ts: $output_ts,
                },
            )+
        ];
    };
}

/// Historical status method name. Kept as an open-string constant for
/// compatibility with older docs and consumers; current daemons answer
/// [`DAEMON_HEALTH`] for health/status checks.
pub const STATUS: &str = "status";

method_table!(
    /// Liveness/version probe.
    DaemonHealth,
    DAEMON_HEALTH,
    "daemon.health",
    (),
    DaemonHealthResult,
    "null",
    "DaemonHealthResult";

    /// Inspect stable host identity and safe local governance state.
    HostGovernanceInspect,
    HOST_GOVERNANCE_INSPECT,
    "host.governance.inspect",
    (),
    HostGovernanceStatus,
    "null",
    "HostGovernanceStatus";

    /// Start a new agent session.
    SessionNew,
    SESSION_NEW,
    "session.new",
    SessionNewParams,
    SessionNewResult,
    "SessionNewParams",
    "SessionNewResult";

    /// List sessions.
    SessionList,
    SESSION_LIST,
    "session.list",
    SessionListParams,
    Vec<SessionInfo>,
    "SessionListParams",
    "SessionInfo[]";

    /// Inspect one session.
    SessionInspect,
    SESSION_INSPECT,
    "session.inspect",
    SessionId,
    SessionInfo,
    "SessionId",
    "SessionInfo";

    /// Stop one session.
    SessionStop,
    SESSION_STOP,
    "session.stop",
    SessionId,
    SessionStopResult,
    "SessionId",
    "SessionStopResult";

    /// Relaunch a terminal session from captured native resume metadata.
    SessionResume,
    SESSION_RESUME,
    "session.resume",
    SessionResumeParams,
    SessionResumeResult,
    "SessionResumeParams",
    "SessionResumeResult";

    /// Evict a session from the registry, stopping it first if still live.
    SessionRemove,
    SESSION_REMOVE,
    "session.remove",
    SessionRemoveParams,
    SessionRemoveResult,
    "SessionRemoveParams",
    "SessionRemoveResult";

    /// Evict a session like `session.remove`, but accept the unreadable-marker
    /// processes that are the only reason the marker sweep of its runtimes is
    /// unconfirmed. Those processes are never signalled and are reported in
    /// the result; any other unconfirmed outcome still refuses the removal.
    SessionRemoveAcceptingUnconfirmed,
    SESSION_REMOVE_ACCEPTING_UNCONFIRMED,
    "session.remove_accepting_unconfirmed",
    SessionRemoveParams,
    SessionRemoveResult,
    "SessionRemoveParams",
    "SessionRemoveResult";

    /// [`SessionRemove`] that also deletes work of the session's sandbox that
    /// was not taken out. Owner only.
    SessionRemoveDiscardingWork,
    SESSION_REMOVE_DISCARDING_WORK,
    "session.remove_discarding_work",
    SessionRemoveDiscardingWorkParams,
    SessionRemoveResult,
    "SessionRemoveDiscardingWorkParams",
    "SessionRemoveResult";

    /// Remove a session together with its descendants, deepest first.
    SessionRemoveTree,
    SESSION_REMOVE_TREE,
    "session.remove_tree",
    SessionRemoveTreeParams,
    SessionRemoveTreeResult,
    "SessionRemoveTreeParams",
    "SessionRemoveTreeResult";

    /// List lost sessions by loss group, optionally with the recovery preflight.
    SessionLossGroups,
    SESSION_LOSS_GROUPS,
    "session.loss_groups",
    SessionLossGroupsParams,
    SessionLossGroupsResult,
    "SessionLossGroupsParams",
    "SessionLossGroupsResult";

    /// Give a session a new parent, owner only.
    SessionAdopt,
    SESSION_ADOPT,
    "session.adopt",
    SessionAdoptParams,
    SessionAdoptResult,
    "SessionAdoptParams",
    "SessionAdoptResult";

    /// Move a session to another host.
    SessionMove,
    SESSION_MOVE,
    "session.move",
    SessionMoveParams,
    SessionMoveResult,
    "SessionMoveParams",
    "SessionMoveResult";

    /// Withdraw a move that has not started yet.
    SessionMoveCancel,
    SESSION_MOVE_CANCEL,
    "session.move_cancel",
    SessionMoveCancelParams,
    SessionMoveCancelResult,
    "SessionMoveCancelParams",
    "SessionMoveCancelResult";

    /// Return the ownership of a moved session to this host.
    SessionTakeBack,
    SESSION_TAKE_BACK,
    "session.take_back",
    SessionTakeBackParams,
    SessionTakeBackResult,
    "SessionTakeBackParams",
    "SessionTakeBackResult";

    /// Stop saying that another host has newer work of a session.
    SessionKeep,
    SESSION_KEEP,
    "session.keep",
    SessionId,
    SessionKeepResult,
    "SessionId",
    "SessionKeepResult";

    /// Start a session here from what the host that owns it sent ahead.
    SessionTakeOver,
    SESSION_TAKE_OVER,
    "session.take_over",
    SessionTakeOverParams,
    SessionTakeOverResult,
    "SessionTakeOverParams",
    "SessionTakeOverResult";

    /// Read which sessions of other hosts can be taken over here.
    SessionPrepared,
    SESSION_PREPARED,
    "session.prepared",
    (),
    SessionPreparedResult,
    "null",
    "SessionPreparedResult";

    /// Read which hosts sessions may move to and are accepted from.
    MovePeers,
    MOVE_PEERS,
    "move.peers",
    (),
    MovePeersResult,
    "null",
    "MovePeersResult";

    /// Admit a host as a move target, owner only and local only.
    MoveAllowTarget,
    MOVE_ALLOW_TARGET,
    "move.allow_target",
    MoveAllowTargetParams,
    MovePeersResult,
    "MoveAllowTargetParams",
    "MovePeersResult";

    /// Admit a host as a move source, owner only and local only.
    MoveAllowSource,
    MOVE_ALLOW_SOURCE,
    "move.allow_source",
    MoveAllowSourceParams,
    MovePeersResult,
    "MoveAllowSourceParams",
    "MovePeersResult";

    /// Ask a target what stands in the way of a move, admitted peers only.
    HandoverCheck,
    HANDOVER_CHECK,
    "handover.check",
    HandoverCheckParams,
    HandoverCheckResult,
    "HandoverCheckParams",
    "HandoverCheckResult";

    /// Ask the target of a move for its durable answer, peer daemons only.
    HandoverResolve,
    HANDOVER_RESOLVE,
    "handover.resolve",
    HandoverResolveParams,
    HandoverResolveResult,
    "HandoverResolveParams",
    "HandoverResolveResult";

    /// Open one part of a move for a stream to carry, peer daemons only.
    HandoverOpen,
    HANDOVER_OPEN,
    "handover.open",
    HandoverOpenParams,
    HandoverOpenResult,
    "HandoverOpenParams",
    "HandoverOpenResult";

    /// Open one part of a capture sent ahead of a move, peer daemons only.
    HandoverPrepare,
    HANDOVER_PREPARE,
    "handover.prepare",
    HandoverPrepareParams,
    HandoverOpenResult,
    "HandoverPrepareParams",
    "HandoverOpenResult";

    /// Keep a capture whose parts all arrived, peer daemons only.
    HandoverPrepareComplete,
    HANDOVER_PREPARE_COMPLETE,
    "handover.prepare_complete",
    HandoverPrepareCompleteParams,
    HandoverPrepareCompleteResult,
    "HandoverPrepareCompleteParams",
    "HandoverPrepareCompleteResult";

    /// Drop what the target holds ahead of a move, peer daemons only.
    HandoverPrepareDrop,
    HANDOVER_PREPARE_DROP,
    "handover.prepare_drop",
    HandoverPrepareDropParams,
    HandoverPrepareDropResult,
    "HandoverPrepareDropParams",
    "HandoverPrepareDropResult";

    /// Import what a move sent, peer daemons only.
    HandoverStage,
    HANDOVER_STAGE,
    "handover.stage",
    HandoverStageParams,
    HandoverStageResult,
    "HandoverStageParams",
    "HandoverStageResult";

    /// Make the target the owner of the session, peer daemons only.
    HandoverCommit,
    HANDOVER_COMMIT,
    "handover.commit",
    HandoverStageParams,
    HandoverResolveResult,
    "HandoverStageParams",
    "HandoverResolveResult";

    /// Tell a host that the caller took a moved session back, peer daemons only.
    HandoverSupersede,
    HANDOVER_SUPERSEDE,
    "handover.supersede",
    HandoverSupersedeParams,
    HandoverSupersedeResult,
    "HandoverSupersedeParams",
    "HandoverSupersedeResult";

    /// Create an attach stream for a session.
    SessionAttach,
    SESSION_ATTACH,
    "session.attach",
    SessionAttachParams,
    SessionAttachResult,
    "SessionAttachParams",
    "SessionAttachResult";

    /// Claim ownership of an attached stream.
    SessionClaimOwnership,
    SESSION_CLAIM_OWNERSHIP,
    "session.claim_ownership",
    SessionClaimOwnershipParams,
    SessionClaimOwnershipResult,
    "SessionClaimOwnershipParams",
    "SessionClaimOwnershipResult";

    /// Detach an active attach stream.
    SessionDetach,
    SESSION_DETACH,
    "session.detach",
    SessionDetachParams,
    SessionDetachResult,
    "SessionDetachParams",
    "SessionDetachResult";

    /// Resize a session PTY.
    SessionResize,
    SESSION_RESIZE,
    "session.resize",
    SessionResizeParams,
    SessionResizeResult,
    "SessionResizeParams",
    "SessionResizeResult";

    /// Inject input into a session PTY.
    SessionInput,
    SESSION_INPUT,
    "session.input",
    SessionInputParams,
    SessionInputResult,
    "SessionInputParams",
    "SessionInputResult";

    /// Read a bounded point-in-time rendered terminal snapshot.
    SessionScreen,
    SESSION_SCREEN,
    "session.screen",
    SessionScreenParams,
    SessionScreenResult,
    "SessionScreenParams",
    "SessionScreenResult";

    /// Preview the regions supplied to the active detection manifest.
    SessionDetection,
    SESSION_DETECTION,
    "session.detection",
    SessionDetectionParams,
    SessionDetectionResult,
    "SessionDetectionParams",
    "SessionDetectionResult";

    /// Read bounded retained PTY output without taking attach ownership.
    SessionOutput,
    SESSION_OUTPUT,
    "session.output",
    SessionOutputParams,
    SessionOutputResult,
    "SessionOutputParams",
    "SessionOutputResult";

    /// Search the retained output rings of one or more sessions.
    SessionSearch,
    SESSION_SEARCH,
    "session.search",
    SessionSearchParams,
    SessionSearchResult,
    "SessionSearchParams",
    "SessionSearchResult";

    /// Read a bounded point-in-time terminal text capture.
    SessionRead,
    SESSION_READ,
    "session.read",
    SessionReadParams,
    SessionReadResult,
    "SessionReadParams",
    "SessionReadResult";

    /// Wait on a bounded dedicated connection for session activity.
    SessionWait,
    SESSION_WAIT,
    "session.wait",
    SessionWaitParams,
    SessionWaitResult,
    "SessionWaitParams",
    "SessionWaitResult";

    /// Wait on a dedicated connection for the next turn event of one or more
    /// sessions, bounded by an agent-chosen timeout under a daemon ceiling.
    SessionWaitTurn,
    SESSION_WAIT_TURN,
    "session.wait_turn",
    SessionWaitTurnParams,
    SessionWaitTurnResult,
    "SessionWaitTurnParams",
    "SessionWaitTurnResult";

    /// Subscribe to daemon events.
    Subscribe,
    SUBSCRIBE,
    "subscribe",
    (),
    serde_json::Value,
    "null",
    "JsonValue";

    /// Record native session metadata reported by an agent hook.
    SessionReportNativeId,
    SESSION_REPORT_NATIVE_ID,
    "session.report_native_id",
    SessionReportNativeIdParams,
    SessionReportNativeIdResult,
    "SessionReportNativeIdParams",
    "SessionReportNativeIdResult";

    /// Record active nested-agent metadata reported by an inherited hook.
    SessionReportAgent,
    SESSION_REPORT_AGENT,
    "session.report_agent",
    SessionReportAgentParams,
    SessionReportAgentResult,
    "SessionReportAgentParams",
    "SessionReportAgentResult";

    /// Release active nested-agent metadata reported by an inherited hook.
    SessionReleaseAgent,
    SESSION_RELEASE_AGENT,
    "session.release_agent",
    SessionReleaseAgentParams,
    SessionReleaseAgentResult,
    "SessionReleaseAgentParams",
    "SessionReleaseAgentResult";

    /// Merge owner-controlled metadata for a session.
    SessionSetMetadata,
    SESSION_SET_METADATA,
    "session.set_metadata",
    SessionSetMetadataParams,
    SessionSetMetadataResult,
    "SessionSetMetadataParams",
    "SessionSetMetadataResult";

    /// Set or clear a session's owner-set display name.
    SessionRename,
    SESSION_RENAME,
    "session.rename",
    SessionRenameParams,
    SessionRenameResult,
    "SessionRenameParams",
    "SessionRenameResult";

    /// Compute a unified diff of a session's worktree against its base.
    SessionDiff,
    SESSION_DIFF,
    "session.diff",
    SessionDiffParams,
    SessionDiffResult,
    "SessionDiffParams",
    "SessionDiffResult";

    /// Run one session retention sweep.
    SessionRetentionSweep,
    SESSION_RETENTION_SWEEP,
    "session.retention.sweep",
    SessionRetentionParams,
    SessionRetentionResult,
    "SessionRetentionParams",
    "SessionRetentionResult";

    /// Install per-agent native-session capture hooks.
    IntegrationInstall,
    INTEGRATION_INSTALL,
    "integration.install",
    IntegrationInstallParams,
    IntegrationInstallResult,
    "IntegrationInstallParams",
    "IntegrationInstallResult";

    /// Inspect managed Codex and Claude hook installations without mutation.
    IntegrationStatus,
    INTEGRATION_STATUS,
    "integration.status",
    IntegrationStatusParams,
    IntegrationStatusResult,
    "IntegrationStatusParams",
    "IntegrationStatusResult";

    /// Remove the managed Codex and Claude hooks, preserving foreign files.
    IntegrationUninstall,
    INTEGRATION_UNINSTALL,
    "integration.uninstall",
    IntegrationUninstallParams,
    IntegrationUninstallResult,
    "IntegrationUninstallParams",
    "IntegrationUninstallResult";

    /// Diagnose managed Codex and Claude hook installations without mutation.
    IntegrationDoctor,
    INTEGRATION_DOCTOR,
    "integration.doctor",
    IntegrationDoctorParams,
    IntegrationDoctorResult,
    "IntegrationDoctorParams",
    "IntegrationDoctorResult";

    /// Whether this host can run sandboxed sessions, and what a setup needs.
    SandboxStatusMethod,
    SANDBOX_STATUS,
    "sandbox.status",
    (),
    SandboxStatus,
    "null",
    "SandboxStatus";

    /// Check and install the files of sandboxed sessions.
    SandboxSetup,
    SANDBOX_SETUP,
    "sandbox.setup",
    SandboxSetupParams,
    SandboxStatus,
    "SandboxSetupParams",
    "SandboxStatus";

    /// Write a sandboxed session's work into a branch of the owner.
    SandboxTake,
    SANDBOX_TAKE,
    "sandbox.take",
    SandboxTakeParams,
    SandboxTakeResult,
    "SandboxTakeParams",
    "SandboxTakeResult";

    /// Propose or save one sandbox login credential.
    SandboxLoginAdd,
    SANDBOX_LOGIN_ADD,
    "sandbox.login.add",
    SandboxLoginAddParams,
    SandboxLoginAddResult,
    "SandboxLoginAddParams",
    "SandboxLoginAddResult";

    /// List saved sandbox logins, never their secrets.
    SandboxLoginList,
    SANDBOX_LOGIN_LIST,
    "sandbox.login.list",
    (),
    SandboxLoginListResult,
    "null",
    "SandboxLoginListResult";

    /// Remove one saved sandbox login by name.
    SandboxLoginRemove,
    SANDBOX_LOGIN_REMOVE,
    "sandbox.login.remove",
    SandboxLoginRemoveParams,
    SandboxLoginRemoveResult,
    "SandboxLoginRemoveParams",
    "SandboxLoginRemoveResult";

    /// Inspect live host capabilities.
    HostInspect,
    HOST_INSPECT,
    "host.inspect",
    (),
    HostCapabilities,
    "HostInspectParams | null",
    "HostCapabilities";

    /// Materialize the embedded assistant knowledge bundle on the agent host.
    AssistantMaterialize,
    ASSISTANT_MATERIALIZE,
    "assistant.materialize",
    AssistantMaterializeParams,
    AssistantMaterializeResult,
    "AssistantMaterializeParams",
    "AssistantMaterializeResult";

    /// Run daemon-local doctor checks.
    DaemonDoctor,
    DAEMON_DOCTOR,
    "daemon.doctor",
    (),
    DaemonDoctorResult,
    "null",
    "DaemonDoctorResult";

    /// Enumerate and classify the local host's `NetBird` peers.
    HostDiscover,
    HOST_DISCOVER,
    "host.discover",
    HostDiscoverParams,
    Vec<HostRecord>,
    "HostDiscoverParams",
    "HostRecord[]";

    /// Resolve a host route to this machine or to one pinned overlay peer.
    HostResolve,
    HOST_RESOLVE,
    "host.resolve",
    HostResolveParams,
    HostResolution,
    "HostResolveParams",
    "HostResolution";

    /// Create a durable notification record.
    NotificationCreate,
    NOTIFICATION_CREATE,
    "notification.create",
    NotificationCreateParams,
    NotificationCreateResult,
    "NotificationCreateParams",
    "NotificationCreateResult";

    /// List durable notification records.
    NotificationList,
    NOTIFICATION_LIST,
    "notification.list",
    NotificationListParams,
    NotificationListResult,
    "NotificationListParams",
    "NotificationListResult";

    /// List known projects on the target host.
    ProjectList,
    PROJECT_LIST,
    "project.list",
    ProjectListParams,
    Vec<ProjectInfo>,
    "ProjectListParams",
    "ProjectInfo[]";

    /// Register or re-add a project by host-local path.
    ProjectAdd,
    PROJECT_ADD,
    "project.add",
    ProjectAddParams,
    ProjectInfo,
    "ProjectAddParams",
    "ProjectInfo";

    /// Show a project plus its live worktrees.
    ProjectShow,
    PROJECT_SHOW,
    "project.show",
    ProjectShowParams,
    ProjectShowResult,
    "ProjectShowParams",
    "ProjectShowResult";

    /// Set a project's custom display name.
    ProjectRename,
    PROJECT_RENAME,
    "project.rename",
    ProjectRenameParams,
    ProjectInfo,
    "ProjectRenameParams",
    "ProjectInfo";

    /// Set whether a project's sessions must run in a sandbox.
    ProjectSetSandbox,
    PROJECT_SET_SANDBOX,
    "project.set_sandbox",
    ProjectSetSandboxParams,
    ProjectInfo,
    "ProjectSetSandboxParams",
    "ProjectInfo";

    /// Forget a project record, optionally pruning owned worktrees.
    ProjectRemove,
    PROJECT_REMOVE,
    "project.remove",
    ProjectRemoveParams,
    ProjectRemoveResult,
    "ProjectRemoveParams",
    "ProjectRemoveResult";

    /// Read the repository hook scripts of a project with the answer on each.
    ProjectHookScripts,
    PROJECT_HOOK_SCRIPTS,
    "project.hook_scripts",
    ProjectHookScriptsParams,
    HookReview,
    "ProjectHookScriptsParams",
    "HookReview";

    /// Record the owner's answer on repository hook scripts.
    ProjectAnswerHooks,
    PROJECT_ANSWER_HOOKS,
    "project.answer_hooks",
    ProjectAnswerHooksParams,
    ProjectInfo,
    "ProjectAnswerHooksParams",
    "ProjectInfo";

    /// Resolve one prompt by name to template content.
    ProjectPrompt,
    PROJECT_PROMPT,
    "project.prompt",
    ProjectPromptParams,
    ProjectPromptResult,
    "ProjectPromptParams",
    "ProjectPromptResult";

    /// Resolve one action by name to launch recipe and prompt content.
    ProjectAction,
    PROJECT_ACTION,
    "project.action",
    ProjectActionParams,
    ProjectActionResult,
    "ProjectActionParams",
    "ProjectActionResult";

    /// List available project actions after layer shadowing.
    ProjectActions,
    PROJECT_ACTIONS,
    "project.actions",
    ProjectActionsParams,
    ProjectActionsResult,
    "ProjectActionsParams",
    "ProjectActionsResult";

    /// Propose repositories from pohunek sessions and, on request, agent history metadata.
    ProjectCandidates,
    PROJECT_CANDIDATES,
    "project.candidates",
    ProjectCandidatesParams,
    ProjectCandidatesResult,
    "ProjectCandidatesParams",
    "ProjectCandidatesResult";

    /// Remove one pohunek-owned worktree by path.
    WorktreeRemove,
    WORKTREE_REMOVE,
    "worktree.remove",
    WorktreeRemoveParams,
    WorktreeRemoveResult,
    "WorktreeRemoveParams",
    "WorktreeRemoveResult";
    /// List installed runtime packages with their health (local-only).
    PackageList,
    PACKAGE_LIST,
    "package.list",
    (),
    PackageListResult,
    "null",
    "PackageListResult";

    /// Inspect one installed runtime package (local-only).
    PackageInspect,
    PACKAGE_INSPECT,
    "package.inspect",
    PackageInspectParams,
    PackageInspectResult,
    "PackageInspectParams",
    "PackageInspectResult";

    /// Verify every installed runtime package root and report problems
    /// (local-only).
    PackageDoctor,
    PACKAGE_DOCTOR,
    "package.doctor",
    PackageDoctorParams,
    PackageDoctorResult,
    "PackageDoctorParams",
    "PackageDoctorResult";

    /// Install a runtime package archive (local-only).
    PackageInstall,
    PACKAGE_INSTALL,
    "package.install",
    PackageInstallParams,
    PackageInstallResult,
    "PackageInstallParams",
    "PackageInstallResult";

    /// Copy a developer package directory into content-addressed storage
    /// (local-only).
    PackageLink,
    PACKAGE_LINK,
    "package.link",
    PackageLinkParams,
    PackageInstallResult,
    "PackageLinkParams",
    "PackageInstallResult";

    /// Enable or disable an installed runtime package (local-only).
    PackageSetEnabled,
    PACKAGE_SET_ENABLED,
    "package.set_enabled",
    PackageSetEnabledParams,
    PackageChangeResult,
    "PackageSetEnabledParams",
    "PackageChangeResult";

    /// Select the installed package bare runtime requests resolve to
    /// (local-only).
    PackageSelect,
    PACKAGE_SELECT,
    "package.select",
    PackageSelectParams,
    PackageChangeResult,
    "PackageSelectParams",
    "PackageChangeResult";

    /// Uninstall a runtime package nothing references (local-only).
    PackageUninstall,
    PACKAGE_UNINSTALL,
    "package.uninstall",
    PackageUninstallParams,
    PackageUninstallResult,
    "PackageUninstallParams",
    "PackageUninstallResult";

    /// Pin a host agent profile to an installed runtime package under the
    /// package lifecycle authority (local-only).
    PackageBindProfile,
    PACKAGE_BIND_PROFILE,
    "package.bind_profile",
    PackageBindProfileParams,
    PackageBindProfileResult,
    "PackageBindProfileParams",
    "PackageBindProfileResult";

    /// Create a host agent profile pinned to the selected package of its base
    /// runtime under the package lifecycle authority (local-only).
    PackageCreateProfile,
    PACKAGE_CREATE_PROFILE,
    "package.create_profile",
    PackageCreateProfileParams,
    PackageCreateProfileResult,
    "PackageCreateProfileParams",
    "PackageCreateProfileResult";

    /// Create a host agent preset of an existing profile under the package
    /// lifecycle authority (local-only).
    PackageCreatePreset,
    PACKAGE_CREATE_PRESET,
    "package.create_preset",
    PackageCreatePresetParams,
    PackageCreateProfileResult,
    "PackageCreatePresetParams",
    "PackageCreateProfileResult";

    /// Remove a host agent profile or preset whose file has the named digest,
    /// under the package lifecycle authority (local-only).
    PackageRemoveProfile,
    PACKAGE_REMOVE_PROFILE,
    "package.remove_profile",
    PackageRemoveProfileParams,
    PackageRemoveProfileResult,
    "PackageRemoveProfileParams",
    "PackageRemoveProfileResult";

    /// Verify and store a staged plugin index document (local-only).
    PluginIndexApply,
    PLUGIN_INDEX_APPLY,
    "plugin.index.apply",
    PluginIndexApplyParams,
    PluginIndexApplyResult,
    "PluginIndexApplyParams",
    "PluginIndexApplyResult";

    /// Run one command a package declared, once, and return its stdout.
    CommandRun,
    COMMAND_RUN,
    "command.run",
    CommandRunParams,
    CommandRunResult,
    "CommandRunParams",
    "CommandRunResult";

    /// Resolve one setup entry of a package to a verified program path
    /// (local-only); the CLI runs the program on the owner's terminal.
    PackageSetupResolve,
    PACKAGE_SETUP_RESOLVE,
    "package.setup_resolve",
    SetupResolveParams,
    SetupResolveResult,
    "SetupResolveParams",
    "SetupResolveResult";
);
