//! Typed payloads for hook integration installation.
//!
//! The `integration.install` control method asks the daemon to install the
//! per-agent `SessionStart` hook that captures each agent's native session id
//! for resume (see `docs/architecture.md` "PTY/TUI Agent Runtime"). The daemon owns
//! the install because it runs as the same user and writes into the agent's
//! config dir (`~/.claude`, `~/.codex`).

use serde::{Deserialize, Serialize};

use crate::{ProtocolError, RuntimeRef};

/// Gate flag the daemon sets so the agent hook knows it was launched by pohunek.
///
/// These `ENV_*` names are the daemon↔agent↔hook handshake contract, so they
/// live in `protocol` (the shared contract crate) as the single source of truth:
/// the daemon injects them into each agent PTY, the installed hook reads them to
/// call home, and the CLI reads [`ENV_SESSION_ID`] to detect a self-feeding
/// attach (a `pohunek attach` launched from inside the very session it targets).
pub const ENV_FLAG: &str = "POHUNEK_ENV";
/// Control-socket path the hook dials to report the native session id.
pub const ENV_SOCKET_PATH: &str = "POHUNEK_SOCKET_PATH";
/// The pohunek session id the agent was launched under. Present in every process
/// running inside a session's PTY, so a CLI invoked there can tell the daemon
/// which session it originates from (self-feeding-attach guard).
pub const ENV_SESSION_ID: &str = "POHUNEK_SESSION_ID";
/// Opaque per-daemon-instance id, injected into every session PTY alongside
/// [`ENV_SESSION_ID`]. The CLI echoes it back as the attach origin so the daemon
/// can pin a self-feeding attach to **its own** running instance — distinguishing
/// "attaching to the session I am inside" (same id AND same instance → reject)
/// from a different daemon that merely reuses the same session-id string, and
/// from a stale value left by a previous daemon process (different instance →
/// allow). Regenerated on every daemon start; never persisted.
pub const ENV_DAEMON_ID: &str = "POHUNEK_DAEMON_ID";
/// Stable worker identity inherited by every process in a managed PTY.
pub const ENV_WORKER_ID: &str = "POHUNEK_WORKER_ID";
/// Owner-private worker endpoint used by durable identity hooks.
pub const ENV_WORKER_SOCKET_PATH: &str = "POHUNEK_WORKER_SOCKET_PATH";
/// Private worker-hook protocol version injected at runtime.
pub const ENV_WORKER_PROTOCOL_VERSION: &str = "POHUNEK_WORKER_PROTOCOL_VERSION";
/// Wire protocol version the hook must stamp on its request envelope.
///
/// Injected (rather than baked into the asset) so the hook never hardcodes the
/// protocol version: [`PROTOCOL_VERSION`](crate::PROTOCOL_VERSION) is the single
/// source of truth.
pub const ENV_PROTOCOL_VERSION: &str = "POHUNEK_PROTOCOL_VERSION";
/// Set to `1` in a session's environment by a daemon that answers a hook
/// report with the retryable `hook_schema_unavailable` error when the report
/// opts in with `retryable_admission`. A reporter sends the opt-in only when
/// this is set, because an older daemon rejects the unknown field.
pub const ENV_HOOK_ADMISSION_RETRY: &str = "POHUNEK_HOOK_ADMISSION_RETRY";
/// Milliseconds a reporter keeps retrying a hook report that got
/// `hook_schema_unavailable`, counted from the start of the invocation.
pub const ENV_HOOK_RETRY_DEADLINE_MS: &str = "POHUNEK_HOOK_RETRY_DEADLINE_MS";
/// First pause in milliseconds between two retries of a hook report.
pub const ENV_HOOK_RETRY_BACKOFF_MS: &str = "POHUNEK_HOOK_RETRY_BACKOFF_MS";
/// Longest pause in milliseconds between two retries of a hook report.
pub const ENV_HOOK_RETRY_BACKOFF_MAX_MS: &str = "POHUNEK_HOOK_RETRY_BACKOFF_MAX_MS";
/// Absolute path of the shared hook failure trace in the pohunek log directory.
///
/// The worker injects it into every managed PTY; the state hooks append one
/// bounded line per traced failure exit there, and write nothing when it is
/// absent or not absolute.
pub const ENV_HOOK_TRACE_PATH: &str = "POHUNEK_HOOK_TRACE_PATH";
/// Size in bytes at which the state hooks rotate the hook failure trace.
///
/// Injected beside [`ENV_HOOK_TRACE_PATH`] so the hooks never hardcode the
/// bound; the hooks write no trace unless it is a positive integer.
pub const ENV_HOOK_TRACE_MAX_BYTES: &str = "POHUNEK_HOOK_TRACE_MAX_BYTES";
/// Test-only override of the core version a test-util daemon or CLI build
/// matches package entry ranges against.
///
/// This name is an env contract between the three readers: ready-made test
/// harnesses set it on spawned processes, and a `test-util` daemon and CLI
/// read it only when built with that feature. A release binary neither
/// reads nor accepts it. The value must be a semantic version; a test-util
/// daemon fails closed at startup on any other value. The single definition
/// lives here because the daemon, the CLI and the test harnesses all depend
/// on `protocol` already, so no reader hardcodes the literal.
pub const ENV_TEST_CORE_VERSION: &str = "POHUNEK_TEST_CORE_VERSION";

/// Expected integration asset version reported by `integration.status`.
///
/// Every managed daemon hook asset carries this version marker. It is exposed
/// through `protocol` because CLI and SDK consumers need the same expected value
/// without linking the daemon implementation.
pub const EXPECTED_INTEGRATION_VERSION: u32 = 19;

/// Parameters for `integration.install`.
///
/// Unknown fields are rejected so a misspelled selector cannot narrow an
/// install to the runtime's own home.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "IntegrationInstallParams.ts"))]
pub struct IntegrationInstallParams {
    /// Agent to install the hook for. When omitted, the daemon installs the
    /// hook for every supported agent whose config dir is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub agent: Option<RuntimeRef>,
    /// Install into the config home the named host profile launches with,
    /// instead of the runtime's own home. Accepted from local owner
    /// connections only. Without `agent` the profile's runtime is installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub profile: Option<String>,
    /// Install into every distinct config home of the selected runtime(s): the
    /// runtime's own home and the home of each of its host profiles. Local
    /// owner connections only; exclusive with `profile`.
    #[serde(default, skip_serializing_if = "is_false")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub all_profiles: bool,
    /// Also install the bundled agent skill into the agent's skill location
    /// of each selected home, with an ownership marker. Without it nothing
    /// skill-related is written. A client sends it only when `host.inspect`
    /// reports `HostCapabilities::integration_agent_skill_supported`; an older
    /// daemon rejects the unknown parameter.
    #[serde(default, skip_serializing_if = "is_false")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub skill: bool,
}

/// Whether a flag is unset, so it is left out of the serialized parameters and
/// a request that does not use it is byte-identical to one an older client
/// sends.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "the signature `skip_serializing_if` requires"
)]
fn is_false(value: &bool) -> bool {
    !*value
}

/// The launch selector a recovery command passes to reach a config home.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "IntegrationSelector.ts"))]
pub enum IntegrationSelector {
    /// The runtime launched without a profile (no `--profile`).
    Default,
    /// The named host profile (`--profile <name>`).
    Profile {
        /// Host profile name.
        name: String,
    },
}

/// The config home a profile-aware report describes: which launch
/// selector(s) resolve to it.
///
/// Two selectors that resolve to the same canonical directory share one home
/// and one transaction, so the report names every selector it stands for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "IntegrationHome.ts"))]
pub struct IntegrationHome {
    /// Host profiles whose environment resolves to this home, sorted by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<String>>", optional))]
    pub profiles: Vec<String>,
    /// Whether the runtime launched without a profile resolves to this home.
    #[serde(default, skip_serializing_if = "is_false")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub bare: bool,
    /// The selector the daemon verified reaches the directory the installer
    /// uses for this home. Aliases listed above can resolve through a symlink
    /// the installer refuses, so a recovery command is built from this field
    /// and never from the order of `profiles` or from `bare`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub selector: Option<IntegrationSelector>,
}

/// One config home whose transaction failed while the others ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "IntegrationHomeFailure.ts"))]
pub struct IntegrationHomeFailure {
    /// Agent whose home failed.
    pub agent: RuntimeRef,
    /// The home that failed.
    pub home: IntegrationHome,
    /// Why the transaction of this home failed; it left the home unchanged or
    /// reports its own recovery error.
    pub error: ProtocolError,
}

/// Result returned by `integration.install`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "IntegrationInstallResult.ts"))]
pub struct IntegrationInstallResult {
    /// One report per agent config home the hook was installed for.
    pub installed: Vec<IntegrationInstallReport>,
    /// Homes whose install failed while the others ran; only a request with
    /// `all_profiles` reports failures here, and each home is its own
    /// transaction with no atomicity across homes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(
        feature = "ts",
        ts(as = "Option<Vec<IntegrationHomeFailure>>", optional)
    )]
    pub failed: Vec<IntegrationHomeFailure>,
}

/// Request parameters for `integration.status`.
///
/// Unknown fields are rejected so misspelled filters cannot broaden a report.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "IntegrationStatusParams.ts"))]
pub struct IntegrationStatusParams {
    /// Restrict the read-only report to one agent. When omitted, report every
    /// supported hook agent regardless of whether its config dir exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub agent: Option<RuntimeRef>,
    /// Report the config home the named host profile launches with. The
    /// report carries paths derived from the profile's environment, so only
    /// local owner connections may set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub profile: Option<String>,
    /// Report every distinct config home of the selected runtime(s); local
    /// owner connections only; exclusive with `profile`.
    #[serde(default, skip_serializing_if = "is_false")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub all_profiles: bool,
}

/// Result returned by `integration.status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "IntegrationStatusResult.ts"))]
pub struct IntegrationStatusResult {
    /// One read-only report per requested (or supported) hook agent.
    pub agents: Vec<IntegrationAgentStatus>,
    /// Whether the daemon honors the `profile` and `all_profiles` selectors.
    /// A daemon that predates them ignores the selectors and omits this field,
    /// so a client that must not act on the wrong home checks it first.
    #[serde(default, skip_serializing_if = "is_false")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub home_selectors: bool,
}

/// Read-only installation state for one managed hook integration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "IntegrationAgentStatus.ts"))]
pub struct IntegrationAgentStatus {
    /// Agent the report describes.
    pub agent: RuntimeRef,
    /// Whether the agent's configuration directory exists.
    pub available: bool,
    /// Expected managed asset paths, including files that are absent.
    pub expected_asset_paths: Vec<String>,
    /// Managed assets present on disk. Paths never contain secret values.
    pub present_asset_paths: Vec<String>,
    /// Registration files inspected for this agent.
    pub registration_paths: Vec<String>,
    /// Common version marker found across readable managed assets.
    pub installed_version: Option<u32>,
    /// Version currently embedded in this build.
    pub expected_version: u32,
    /// Aggregate install health derived from the files above.
    pub state: IntegrationInstallState,
    /// Safe next action derived from the complete set of findings.
    pub recovery: IntegrationRecovery,
    /// Non-fatal, non-secret reasons the complete install contract is unhealthy.
    #[serde(default)]
    pub warnings: Vec<String>,
    /// The config home the report describes; present only on a profile-aware
    /// request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub home: Option<IntegrationHome>,
    /// State of the bundled agent skill in this home; present from a daemon
    /// that implements the skill install. It never feeds `state` or
    /// `recovery`, which describe the hooks only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub skill: Option<AgentSkillStatus>,
}

/// Condition of the bundled agent skill in one agent home.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", remote = "Self")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AgentSkillState.ts"))]
pub enum AgentSkillState {
    /// No `pohunek` skill directory exists.
    Absent,
    /// The marker is valid and the skill file matches this build.
    Current,
    /// The marker is valid and the skill file matches it, but another Pohunek
    /// version wrote it.
    Stale,
    /// The marker is valid and the skill file was edited since.
    Modified,
    /// A `pohunek` skill directory or file exists without a valid marker.
    Foreign,
    /// A link, a foreign owner or a group- or world-writable directory lies on
    /// the path; nothing was followed.
    Unsafe,
    /// The runtime declares no skill location.
    Unsupported,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(AgentSkillState);

/// What an install did with the agent skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", remote = "Self")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AgentSkillChange.ts"))]
pub enum AgentSkillChange {
    /// The skill and its marker were written.
    Created,
    /// The skill already matched this build.
    Unchanged,
    /// A marked skill from another version was replaced.
    Refreshed,
    /// The skill was left as found; the report carries the reason.
    Refused,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(AgentSkillChange);

/// What an uninstall did with the agent skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", remote = "Self")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AgentSkillRemoval.ts"))]
pub enum AgentSkillRemoval {
    /// The marked skill and its marker were removed.
    Removed,
    /// No skill of this installer was present.
    NotInstalled,
    /// A skill without a valid marker, or behind an unsafe path, was left
    /// alone.
    LeftForeign,
    /// The marked skill sits in a location every home of the agent shares, and
    /// the request removed one profile's integration only.
    KeptShared,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(AgentSkillRemoval);

/// Result of installing the agent skill into one home.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AgentSkillReport.ts"))]
pub struct AgentSkillReport {
    /// What the install did.
    pub state: AgentSkillChange,
    /// The condition found before the install acted.
    pub found: AgentSkillState,
    /// Absolute path of the `SKILL.md` the install addressed.
    pub path: String,
    /// Why a refused skill was left as found; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub error: Option<ProtocolError>,
}

/// Read-only condition of the agent skill in one home.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AgentSkillStatus.ts"))]
pub struct AgentSkillStatus {
    /// The condition found.
    pub state: AgentSkillState,
    /// Absolute path of the `SKILL.md`; absent for an unsupported runtime or a
    /// location that does not resolve.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub path: Option<String>,
    /// Lowercase-hex sha256 of the installed `SKILL.md`, when one is readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub installed_sha256: Option<String>,
    /// Lowercase-hex sha256 of the skill this build installs.
    pub expected_sha256: String,
    /// Whether every home of the agent on the host shares the location.
    pub shared: bool,
}

/// Safe recovery action for one managed hook integration report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", remote = "Self")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "IntegrationRecovery.ts"))]
pub enum IntegrationRecovery {
    /// The complete managed integration contract is current.
    None,
    /// Re-running the installer can repair every reported finding.
    Reinstall,
    /// Provider configuration must be repaired before reinstalling safely.
    RepairConfiguration,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(IntegrationRecovery);

/// Derived installation health for one managed hook integration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", remote = "Self")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "IntegrationInstallState.ts"))]
pub enum IntegrationInstallState {
    /// No Pohunek-managed asset or registration was detected.
    NotInstalled,
    /// Every managed asset, registration, and trust record matches the installer.
    Current,
    /// A detected or unreadable install is incomplete, modified, or malformed.
    Outdated,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(IntegrationInstallState);

/// Per-agent record of what the installer wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "IntegrationInstallReport.ts"))]
pub struct IntegrationInstallReport {
    /// Agent the hook was installed for.
    pub agent: RuntimeRef,
    /// Absolute path of the installed hook script.
    pub hook_path: String,
    /// Config files the installer created or merged into (settings.json /
    /// hooks.json / config.toml), in the order they were touched.
    pub config_paths: Vec<String>,
    /// Quarantined originals whose deletion did not finish after the install
    /// committed, each with its quarantine path and why. The install itself
    /// succeeded; empty when cleanup completed.
    #[serde(default)]
    pub cleanup_incomplete: Vec<String>,
    /// The config home that was installed into; present only on a
    /// profile-aware request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub home: Option<IntegrationHome>,
    /// What the install did with the agent skill; present only when the
    /// request asked for it and the runtime declares a skill location.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub skill: Option<AgentSkillReport>,
}

/// Parameters for `integration.uninstall`.
///
/// Removal is destructive, so the agent is always named: a request without one
/// is rejected instead of widening to every agent, and unknown fields are
/// rejected so a misspelled selector cannot widen a removal either.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "IntegrationUninstallParams.ts")
)]
pub struct IntegrationUninstallParams {
    /// Agent to remove the managed hooks for.
    pub agent: RuntimeRef,
    /// Remove from the config home the named host profile launches with.
    /// Local owner connections only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub profile: Option<String>,
    /// Remove from every distinct config home of the runtime, one transaction
    /// per home. Local owner connections only; exclusive with `profile`.
    #[serde(default, skip_serializing_if = "is_false")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub all_profiles: bool,
    /// Remove only the installed agent skill and leave the hooks. A client
    /// sends it only when `host.inspect` reports
    /// `HostCapabilities::integration_agent_skill_supported`.
    #[serde(default, skip_serializing_if = "is_false")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub skill_only: bool,
}

/// Outcome of removing one agent's managed hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", remote = "Self")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "IntegrationUninstallState.ts"))]
pub enum IntegrationUninstallState {
    /// At least one managed asset or registration was removed.
    Removed,
    /// Nothing owned by the installer was present, so nothing changed.
    NotInstalled,
    /// The request removed only the agent skill (`skill_only`), so the
    /// managed hooks were not inspected and stay as they were.
    Unchanged,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(IntegrationUninstallState);

/// Per-agent record of what the uninstaller changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "IntegrationUninstallReport.ts")
)]
pub struct IntegrationUninstallReport {
    /// Agent whose managed hooks were removed.
    pub agent: RuntimeRef,
    /// Whether anything was removed.
    pub state: IntegrationUninstallState,
    /// Managed hook scripts that were deleted.
    pub removed_paths: Vec<String>,
    /// Provider registration files edited to drop only managed entries.
    pub updated_paths: Vec<String>,
    /// Entries at managed script paths that the installer does not own (a
    /// symlink, a non-regular file, or a file without the ownership marker)
    /// and that were therefore left untouched.
    pub preserved_paths: Vec<String>,
    /// Quarantined originals whose deletion did not finish after the removal
    /// committed, each with its quarantine path and why. The removal itself
    /// succeeded; empty when cleanup completed.
    #[serde(default)]
    pub cleanup_incomplete: Vec<String>,
    /// The config home that was removed from; present only on a profile-aware
    /// request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub home: Option<IntegrationHome>,
    /// What the removal did with the agent skill; present when the runtime
    /// declares a skill location.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub skill: Option<AgentSkillRemoval>,
}

/// Result returned by `integration.uninstall`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "IntegrationUninstallResult.ts")
)]
pub struct IntegrationUninstallResult {
    /// One report per config home the removal ran for.
    pub uninstalled: Vec<IntegrationUninstallReport>,
    /// Homes whose removal failed while the others ran; only a request with
    /// `all_profiles` reports failures here, and each home is its own
    /// transaction with no atomicity across homes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(
        feature = "ts",
        ts(as = "Option<Vec<IntegrationHomeFailure>>", optional)
    )]
    pub failed: Vec<IntegrationHomeFailure>,
}

/// Request parameters for `integration.doctor`.
///
/// Unknown fields are rejected so misspelled filters cannot broaden a report.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "IntegrationDoctorParams.ts"))]
pub struct IntegrationDoctorParams {
    /// Restrict the read-only diagnosis to one agent. When omitted, diagnose
    /// every supported hook agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub agent: Option<RuntimeRef>,
    /// Diagnose the config home the named host profile launches with. The
    /// diagnosis carries paths derived from the profile's environment, so only
    /// local owner connections may set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub profile: Option<String>,
    /// Diagnose every distinct config home of the selected runtime(s); local
    /// owner connections only; exclusive with `profile`.
    #[serde(default, skip_serializing_if = "is_false")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub all_profiles: bool,
}

/// Stable identifier of one doctor finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", remote = "Self")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "IntegrationFindingCode.ts"))]
pub enum IntegrationFindingCode {
    /// The optional agent's config directory does not exist on this host.
    AgentNotInstalled,
    /// The agent is present but Pohunek's managed hooks are not installed.
    HooksNotInstalled,
    /// The agent config path is unresolvable, not a directory, or unreadable.
    ConfigRootInvalid,
    /// A managed hook script is absent.
    AssetMissing,
    /// A managed hook script differs from the embedded asset or is unreadable.
    AssetModified,
    /// A managed script or its parent has an unsafe owner, mode, or type.
    AssetUnsafe,
    /// A registration entry or file is missing, duplicated, or modified.
    RegistrationDrift,
    /// A provider configuration file is malformed or has an unusable shape.
    ProviderConfigInvalid,
    /// Codex hooks are not enabled in `config.toml`.
    CodexHooksFeatureDisabled,
    /// The user's Claude settings disable all hooks (`disableAllHooks`), so
    /// neither the injected hooks nor any other hook reports to the daemon.
    ClaudeHooksDisabled,
    /// A Codex managed trust record is missing, modified, or stale.
    CodexTrustDrift,
    /// Informational: the first `python3` on the daemon's `PATH` and where it is.
    HookRuntimePythonFound,
    /// Informational: no `python3` was found on the daemon's `PATH`. The hooks
    /// run `python3` from the agent's own `PATH`, which the daemon cannot see.
    HookRuntimeMissing,
    /// Informational: the first `python3` on the daemon's `PATH` is the macOS
    /// Command Line Tools stub and no developer tools back it.
    HookRuntimeMacosShim,
    /// The daemon's own runtime socket path cannot be bound or reached.
    HookSocketPathInvalid,
    /// The installer lock file is not a regular owner-private file, so every
    /// install and uninstall fails until it is repaired.
    UnsafeInstallerLock,
    /// A quarantined original from an earlier install or removal was left in an
    /// agent config directory.
    DisplacedOriginalLeftBehind,
    /// An install or uninstall currently holds the installer lock, so nothing
    /// was scanned or concluded for this agent; run the doctor again later.
    OperationInProgress,
    /// The quarantine scan could not cover every directory entry, so leftover
    /// originals may exist that were not reported.
    QuarantineScanIncomplete,
    /// Drift that no more specific finding describes.
    InstallDrift,
    /// Hooks an earlier delivery installed are still registered in the
    /// runtime's config home, so the daemon does not inject hooks at launch.
    /// Not a failure: the installed hooks are used instead until they are
    /// uninstalled.
    LegacyHooksInstalled,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(IntegrationFindingCode);

/// Severity of one doctor finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", remote = "Self")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "IntegrationFindingSeverity.ts")
)]
pub enum IntegrationFindingSeverity {
    /// Informational; never makes the diagnosis fail or changes its exit code.
    Info,
    /// The integration cannot work until the finding is remediated.
    Error,
    /// A setup step would change what the integration does; it is never a
    /// failure and never changes `ok`.
    Warning,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(IntegrationFindingSeverity);

/// One diagnosed cause with its remediation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "IntegrationFinding.ts"))]
pub struct IntegrationFinding {
    /// Stable cause identifier.
    pub code: IntegrationFindingCode,
    /// Whether the finding fails the diagnosis.
    pub severity: IntegrationFindingSeverity,
    /// Non-secret description of what was observed.
    pub summary: String,
    /// Operator action that resolves the finding, when one exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub remediation: Option<String>,
}

/// Read-only diagnosis of one managed hook integration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "IntegrationAgentDoctor.ts"))]
pub struct IntegrationAgentDoctor {
    /// Agent the diagnosis describes.
    pub agent: RuntimeRef,
    /// Whether the diagnosis has no error finding.
    pub ok: bool,
    /// The read-only status the findings were derived from; absent when an
    /// install or uninstall held the installer lock and nothing was read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub status: Option<IntegrationAgentStatus>,
    /// Every observed cause, in a stable order.
    pub findings: Vec<IntegrationFinding>,
    /// The config home the diagnosis describes; present only on a
    /// profile-aware request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub home: Option<IntegrationHome>,
}

/// Result returned by `integration.doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "IntegrationDoctorResult.ts"))]
pub struct IntegrationDoctorResult {
    /// Whether every diagnosed agent is ok.
    pub ok: bool,
    /// One diagnosis per requested (or supported) hook agent.
    pub agents: Vec<IntegrationAgentDoctor>,
    /// Whether the daemon honors the `profile` and `all_profiles` selectors;
    /// see `IntegrationStatusResult::home_selectors`.
    #[serde(default, skip_serializing_if = "is_false")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub home_selectors: bool,
}

#[cfg(test)]
mod tests {
    use super::{IntegrationInstallState, IntegrationRecovery};

    #[test]
    fn requests_without_the_home_selectors_keep_their_pre_existing_wire_shape() {
        use super::{
            IntegrationDoctorParams, IntegrationInstallParams, IntegrationStatusParams,
            IntegrationUninstallParams,
        };
        use crate::RuntimeRef;

        // An older client sends neither selector, and a request that sets none
        // serializes to exactly what that client sends.
        assert_eq!(
            serde_json::to_value(IntegrationInstallParams::default()).expect("serialize"),
            serde_json::json!({})
        );
        assert_eq!(
            serde_json::to_value(IntegrationStatusParams::default()).expect("serialize"),
            serde_json::json!({})
        );
        assert_eq!(
            serde_json::to_value(IntegrationDoctorParams::default()).expect("serialize"),
            serde_json::json!({})
        );
        assert_eq!(
            serde_json::to_value(IntegrationUninstallParams {
                skill_only: false,
                agent: RuntimeRef::claude(),
                profile: None,
                all_profiles: false,
            })
            .expect("serialize"),
            serde_json::json!({ "agent": "claude" })
        );
        for old in [
            serde_json::json!({}),
            serde_json::json!({ "agent": "codex" }),
        ] {
            let install: IntegrationInstallParams =
                serde_json::from_value(old.clone()).expect("an older install request parses");
            assert_eq!((install.profile, install.all_profiles), (None, false));
            let status: IntegrationStatusParams =
                serde_json::from_value(old.clone()).expect("an older status request parses");
            assert_eq!((status.profile, status.all_profiles), (None, false));
            let doctor: IntegrationDoctorParams =
                serde_json::from_value(old).expect("an older doctor request parses");
            assert_eq!((doctor.profile, doctor.all_profiles), (None, false));
        }
        let uninstall: IntegrationUninstallParams =
            serde_json::from_value(serde_json::json!({ "agent": "claude" }))
                .expect("an older uninstall request parses");
        assert_eq!((uninstall.profile, uninstall.all_profiles), (None, false));
    }

    #[test]
    fn the_home_selectors_round_trip_and_unknown_install_fields_are_rejected() {
        let install = super::IntegrationInstallParams {
            skill: false,
            agent: Some(crate::RuntimeRef::claude()),
            profile: Some("work".to_owned()),
            all_profiles: false,
        };
        let wire = serde_json::to_value(&install).expect("serialize");
        assert_eq!(
            wire,
            serde_json::json!({ "agent": "claude", "profile": "work" })
        );
        assert_eq!(
            serde_json::from_value::<super::IntegrationInstallParams>(wire).expect("parse"),
            install
        );
        let all = serde_json::to_value(super::IntegrationInstallParams {
            all_profiles: true,
            ..super::IntegrationInstallParams::default()
        })
        .expect("serialize");
        assert_eq!(all, serde_json::json!({ "all_profiles": true }));
        let error = serde_json::from_value::<super::IntegrationInstallParams>(
            serde_json::json!({ "agent": "claude", "all_profile": true }),
        )
        .expect_err("a misspelled selector must not narrow an install");
        assert!(error.to_string().contains("unknown field `all_profile`"));
    }

    #[test]
    fn results_without_labels_or_failures_keep_their_pre_existing_wire_shape() {
        let result = super::IntegrationInstallResult {
            installed: vec![super::IntegrationInstallReport {
                skill: None,
                agent: crate::RuntimeRef::claude(),
                hook_path: "/h/hooks/x.sh".to_owned(),
                config_paths: vec![],
                cleanup_incomplete: vec![],
                home: None,
            }],
            failed: vec![],
        };
        assert_eq!(
            serde_json::to_value(&result).expect("serialize"),
            serde_json::json!({
                "installed": [{
                    "agent": "claude",
                    "hook_path": "/h/hooks/x.sh",
                    "config_paths": [],
                    "cleanup_incomplete": [],
                }]
            })
        );
        let older: super::IntegrationInstallResult = serde_json::from_value(serde_json::json!({
            "installed": [{
                "agent": "claude",
                "hook_path": "/h/hooks/x.sh",
                "config_paths": [],
            }]
        }))
        .expect("a result without labels or failures parses");
        assert!(older.failed.is_empty() && older.installed[0].home.is_none());
    }

    #[test]
    fn a_result_proves_selector_support_only_when_the_marker_is_present() {
        let older: super::IntegrationStatusResult =
            serde_json::from_value(serde_json::json!({ "agents": [] })).expect("older result");
        assert!(!older.home_selectors, "an older daemon omits the marker");
        let newer = super::IntegrationStatusResult {
            agents: vec![],
            home_selectors: true,
        };
        assert_eq!(
            serde_json::to_value(&newer).expect("serialize"),
            serde_json::json!({ "agents": [], "home_selectors": true })
        );
        let doctor: super::IntegrationDoctorResult =
            serde_json::from_value(serde_json::json!({ "ok": true, "agents": [] }))
                .expect("older doctor result");
        assert!(!doctor.home_selectors);
    }

    #[test]
    fn the_recovery_selector_round_trips_with_a_stable_shape() {
        let home = super::IntegrationHome {
            profiles: vec!["b-real".to_owned()],
            bare: false,
            selector: Some(super::IntegrationSelector::Profile {
                name: "b-real".to_owned(),
            }),
        };
        let wire = serde_json::to_value(&home).expect("serialize");
        assert_eq!(
            wire,
            serde_json::json!({
                "profiles": ["b-real"],
                "selector": { "kind": "profile", "name": "b-real" }
            })
        );
        assert_eq!(
            serde_json::from_value::<super::IntegrationHome>(wire).expect("parse"),
            home
        );
        let default = serde_json::to_value(super::IntegrationSelector::Default).expect("ser");
        assert_eq!(default, serde_json::json!({ "kind": "default" }));
    }

    #[test]
    fn integration_install_states_use_exact_snake_case_wire_values() {
        for (state, expected) in [
            (IntegrationInstallState::NotInstalled, "\"not_installed\""),
            (IntegrationInstallState::Current, "\"current\""),
            (IntegrationInstallState::Outdated, "\"outdated\""),
        ] {
            assert_eq!(
                serde_json::to_string(&state).expect("serialize integration state"),
                expected
            );
        }
    }

    #[test]
    fn integration_recovery_uses_exact_snake_case_wire_values() {
        for (recovery, expected) in [
            (IntegrationRecovery::None, "\"none\""),
            (IntegrationRecovery::Reinstall, "\"reinstall\""),
            (
                IntegrationRecovery::RepairConfiguration,
                "\"repair_configuration\"",
            ),
        ] {
            assert_eq!(
                serde_json::to_string(&recovery).expect("serialize integration recovery"),
                expected
            );
        }
    }

    #[test]
    fn integration_finding_enums_use_exact_snake_case_wire_values() {
        use super::{IntegrationFindingCode as Code, IntegrationFindingSeverity as Severity};
        for (code, expected) in [
            (Code::AgentNotInstalled, "\"agent_not_installed\""),
            (Code::HooksNotInstalled, "\"hooks_not_installed\""),
            (Code::ConfigRootInvalid, "\"config_root_invalid\""),
            (Code::AssetMissing, "\"asset_missing\""),
            (Code::AssetModified, "\"asset_modified\""),
            (Code::AssetUnsafe, "\"asset_unsafe\""),
            (Code::RegistrationDrift, "\"registration_drift\""),
            (Code::ProviderConfigInvalid, "\"provider_config_invalid\""),
            (
                Code::CodexHooksFeatureDisabled,
                "\"codex_hooks_feature_disabled\"",
            ),
            (Code::CodexTrustDrift, "\"codex_trust_drift\""),
            (
                Code::HookRuntimePythonFound,
                "\"hook_runtime_python_found\"",
            ),
            (Code::HookRuntimeMissing, "\"hook_runtime_missing\""),
            (Code::HookRuntimeMacosShim, "\"hook_runtime_macos_shim\""),
            (Code::HookSocketPathInvalid, "\"hook_socket_path_invalid\""),
            (
                Code::DisplacedOriginalLeftBehind,
                "\"displaced_original_left_behind\"",
            ),
            (Code::UnsafeInstallerLock, "\"unsafe_installer_lock\""),
            (Code::OperationInProgress, "\"operation_in_progress\""),
            (
                Code::QuarantineScanIncomplete,
                "\"quarantine_scan_incomplete\"",
            ),
            (Code::InstallDrift, "\"install_drift\""),
        ] {
            assert_eq!(
                serde_json::to_string(&code).expect("serialize code"),
                expected
            );
        }
        for (severity, expected) in [(Severity::Info, "\"info\""), (Severity::Error, "\"error\"")] {
            assert_eq!(
                serde_json::to_string(&severity).expect("serialize severity"),
                expected
            );
        }
    }
}
