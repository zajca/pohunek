//! Detection diagnostics: the payloads of `session.detection`.

use serde::{Deserialize, Serialize};

use crate::{
    envelope::StateSource,
    session::{AgentActivity, SessionId},
};

/// Detection region supported by the manifest engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "DetectionRegionKind.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum DetectionRegionKind {
    /// Latest OSC terminal title.
    OscTitle,
    /// Latest OSC progress payload.
    OscProgress,
    /// Whole recent visible screen.
    WholeRecent,
    /// Bounded visible rows counted from the bottom.
    BottomLines,
    /// Bounded non-empty rows counted from the bottom.
    BottomNonEmptyLines,
    /// Bounded non-empty rows counted from the top.
    TopNonEmptyLines,
    /// Nearest non-empty row above a prompt box.
    LastNonEmptyAbovePromptBox,
    /// Visible text after the last prompt marker.
    AfterLastPromptMarker,
    /// Visible text inside the prompt box.
    PromptBoxBody,
    /// Visible text after the last horizontal rule.
    AfterLastHorizontalRule,
    /// Canonical form of the held OSC 7501 program-status record. The daemon
    /// returns no preview of it while this enum is strict for older clients.
    ProgramStatus,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(DetectionRegionKind);

impl DetectionRegionKind {
    /// All region kinds accepted by this protocol implementation.
    pub const ALL: [Self; 11] = [
        Self::OscTitle,
        Self::OscProgress,
        Self::WholeRecent,
        Self::BottomLines,
        Self::BottomNonEmptyLines,
        Self::TopNonEmptyLines,
        Self::LastNonEmptyAbovePromptBox,
        Self::AfterLastPromptMarker,
        Self::PromptBoxBody,
        Self::AfterLastHorizontalRule,
        Self::ProgramStatus,
    ];
}

/// One active manifest region rendered for diagnosis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "DetectionRegionPreview.ts"))]
pub struct DetectionRegionPreview {
    /// Region kind independent of any parameterized count.
    pub kind: DetectionRegionKind,
    /// Canonical manifest syntax, including a count when parameterized.
    pub region: String,
    /// Current rendered text supplied to matchers.
    pub text: String,
}

/// Decodes `supported_regions`, dropping every region a newer daemon sent that
/// this build does not know.
fn deserialize_known_regions<'de, D>(deserializer: D) -> Result<Vec<DetectionRegionKind>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let regions = Vec::<DetectionRegionKind>::deserialize(deserializer)?;
    Ok(regions
        .into_iter()
        .filter(|region| *region != DetectionRegionKind::Unknown)
        .collect())
}

/// Parameters for `session.detection`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionDetectionParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct SessionDetectionParams {
    /// Session whose active detector should be inspected.
    session_id: SessionId,
}

impl SessionDetectionParams {
    /// Creates a detector-diagnostic request.
    #[must_use]
    pub const fn new(session_id: SessionId) -> Self {
        Self { session_id }
    }

    /// Returns the requested logical session.
    #[must_use]
    pub const fn session_id(&self) -> &SessionId {
        &self.session_id
    }
}

/// Where the active detection manifest came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ManifestOrigin.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum ManifestOrigin {
    /// A runtime package.
    Package,
    /// An owner file that overrides the package manifest for one profile.
    ProfileOverride,
    /// A manifest compiled into the daemon.
    Builtin,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(ManifestOrigin);

/// How the detector reached its current reading of the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ExplainOutcome.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum ExplainOutcome {
    /// A rule won and its state is the screen reading.
    RuleMatched,
    /// A rule won but did not decide the state; `suppression` says why.
    RuleSuppressed,
    /// The manifest has rules and none matched; the byte fallback decides.
    NoRuleMatched,
    /// The session runs without a manifest.
    NoManifest,
    /// The manifest has no rules and no process matchers, so detection is off.
    DetectionDisabled,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(ExplainOutcome);

/// What one manifest rule did in the current evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "RuleOutcome.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum RuleOutcome {
    /// The rule matched and has the highest priority.
    Won,
    /// The rule matched but a rule that comes first or ranks higher won.
    Outranked,
    /// The rule's matchers did not match its region text.
    NoMatch,
    /// The rule's region has no text in the evaluated context.
    RegionAbsent,
    /// The rule reads the prompt-box fact and the screen does not provide it.
    ComposerFactUnknown,
    /// The rule overrides a program-status record and none is held.
    NeedsHeldRecord,
    /// The rule serves releases below the authority gate and the gate is open.
    AuthorityOpen,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(RuleOutcome);

/// Why a winning rule did not decide the state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SuppressionReason.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SuppressionReason {
    /// The winner is a viewer overlay (`skip_state_update`): the previous
    /// state stays.
    SkipStateUpdate,
    /// A held program-status record decided instead of the screen winner.
    ProgramStatusRecord,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(SuppressionReason);

/// The detection manifest a session runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ManifestIdentity.ts"))]
pub struct ManifestIdentity {
    /// Where the manifest came from.
    pub origin: ManifestOrigin,
    /// `sha256:<64 hex digits>` of the manifest source.
    pub digest: String,
    /// Number of rules the manifest declares.
    pub rule_count: u32,
}

/// The behaviour flags of a rule.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "RuleFlags.ts"))]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent manifest rule flags mirrored from the manifest keys"
)]
pub struct RuleFlags {
    /// The rule names a dialog the user must answer.
    #[serde(default)]
    pub visible_blocker: bool,
    /// The rule beats a non-blocked held program-status record.
    #[serde(default)]
    pub overrides_program_status: bool,
    /// The rule serves releases below the authority gate only.
    #[serde(default)]
    pub below_authority: bool,
    /// The rule marks a viewer overlay that keeps the previous state.
    #[serde(default)]
    pub skip_state_update: bool,
}

/// The winning rule of the current evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ExplainRule.ts"))]
pub struct ExplainRule {
    /// The rule id, cut at a character boundary when it is very long.
    pub rule_id: String,
    /// The rule priority.
    pub priority: i32,
    /// Canonical region syntax, such as `bottom_lines(11)`.
    pub region: String,
    /// The state the rule names.
    pub state: AgentActivity,
    /// The rule's flags.
    #[serde(default)]
    pub flags: RuleFlags,
}

/// One rule's outcome in the current evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ExplainRuleResult.ts"))]
pub struct ExplainRuleResult {
    /// The rule id, cut at a character boundary when it is very long.
    pub rule_id: String,
    /// The rule priority.
    pub priority: i32,
    /// Canonical region syntax.
    pub region: String,
    /// What the rule did.
    pub outcome: RuleOutcome,
}

/// Why a winning rule did not decide the state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ExplainSuppression.ts"))]
pub struct ExplainSuppression {
    /// What kept the winner from deciding.
    pub reason: SuppressionReason,
    /// The suppressed winner, when a rule won.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub rule_id: Option<String>,
}

/// A debounced candidate that has not published yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ExplainPending.ts"))]
pub struct ExplainPending {
    /// The activity the candidate would publish.
    pub activity: AgentActivity,
    /// The source of the candidate's evidence.
    pub source: StateSource,
    /// Confirmations counted so far.
    pub confirmations: u32,
    /// Confirmations that publish the candidate.
    pub required_confirmations: u32,
    /// Milliseconds since the candidate was first seen.
    pub first_seen_age_ms: u64,
    /// Milliseconds of startup grace left; zero once the grace has elapsed.
    pub startup_grace_remaining_ms: u64,
}

/// Why the detector holds its current activity, returned by
/// `session.detection`.
///
/// It carries rule ids, regions, numbers and enums only: terminal text stays
/// in the previews.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "DetectionExplain.ts"))]
pub struct DetectionExplain {
    /// The activity the detector's state machine has published, when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub activity: Option<AgentActivity>,
    /// The manifest the session runs; absent without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub manifest: Option<ManifestIdentity>,
    /// How the screen reading was reached.
    pub outcome: ExplainOutcome,
    /// The winning rule, for `rule_matched` and `rule_suppressed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub winner: Option<ExplainRule>,
    /// Why the winner did not decide the state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub suppression: Option<ExplainSuppression>,
    /// The candidate that has not published yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub pending: Option<ExplainPending>,
    /// Every rule of the manifest in manifest order.
    #[serde(default)]
    pub rules: Vec<ExplainRuleResult>,
}

/// Active detector regions returned by `session.detection`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SessionDetectionResult.ts"))]
pub struct SessionDetectionResult {
    /// Logical session whose detector supplied the previews.
    pub session_id: SessionId,
    /// Complete region set supported by this detector engine. A region a newer
    /// daemon defines is dropped on decode.
    #[serde(deserialize_with = "deserialize_known_regions")]
    pub supported_regions: Vec<DetectionRegionKind>,
    /// Regions required by the active manifest, in manifest order.
    pub previews: Vec<DetectionRegionPreview>,
    /// Which source decided the activity and why. Absent from a daemon that
    /// predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub status: Option<DetectionStatus>,
    /// Why the detector holds its current activity. Absent from a daemon that
    /// predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub explain: Option<DetectionExplain>,
}

/// The evidence behind a session's activity, returned by `session.detection`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "DetectionStatus.ts"))]
pub struct DetectionStatus {
    /// The source of the session's current activity, as in `session.info`.
    pub state_source: Option<StateSource>,
    /// Whether the session worker answers the program's OSC 7501 probe. Not
    /// known when `gate.reason` is `version_unknown` (a launch with an unknown
    /// release, or a session re-attached after a daemon restart, whose worker
    /// keeps the probe flag it was spawned with): the value then reads `false`.
    pub probe_answered: bool,
    /// Whether an authoritative OSC 7501 root record is held.
    pub record_present: bool,
    /// The held record's state, such as `working` or `blocked`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub record_state: Option<String>,
    /// The release gate of the program-status records.
    pub gate: AuthorityGate,
    /// Milliseconds since the detector last applied evidence; absent before
    /// any evidence arrived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub last_evidence_age_ms: Option<u64>,
    /// The stale-record fallback the detector arbitrates under, while it
    /// lasts. Absent when the held record is authoritative (or none is held).
    /// Added without a protocol bump: an older reader ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub fallback: Option<ProgramStatusFallback>,
}

/// A held OSC 7501 record the screen replaced after it disagreed with it for
/// the manifest's `stale_after_ms`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProgramStatusFallback.ts"))]
pub struct ProgramStatusFallback {
    /// The held record's state, such as `blocked`.
    pub record_state: String,
    /// Age of the held record when the fallback began, in milliseconds.
    pub record_age_ms: u64,
    /// The screen rule whose reading replaced the record.
    pub rule_id: String,
    /// The activity that rule reads.
    pub screen_state: AgentActivity,
}

/// The release gate of a runtime's OSC 7501 records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AuthorityGate.ts"))]
pub struct AuthorityGate {
    /// Whether the manifest declares an `authority_from` release.
    pub declared: bool,
    /// Whether the runtime release is known and at or above it.
    pub open: bool,
    pub reason: AuthorityGateReason,
    /// The release the session's launch probed. A session re-attached after a daemon
    /// restart carries the lowest release its package accepts, when that opens the gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub runtime_version: Option<String>,
    /// The first release whose records are authoritative.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub authority_from: Option<String>,
}

/// Why an [`AuthorityGate`] is open or closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AuthorityGateReason.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum AuthorityGateReason {
    /// The manifest declares no `authority_from`; its records, if any, are
    /// authoritative for every release.
    NotDeclared,
    /// The release is at or above `authority_from`.
    AtOrAbove,
    /// The release is below `authority_from`.
    Below,
    /// `authority_from` is declared but the release is unknown.
    VersionUnknown,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(AuthorityGateReason);

impl AuthorityGateReason {
    /// Returns the stable wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotDeclared => "not_declared",
            Self::AtOrAbove => "at_or_above",
            Self::Below => "below",
            Self::VersionUnknown => "version_unknown",
            Self::Unknown => "unknown",
        }
    }
}
