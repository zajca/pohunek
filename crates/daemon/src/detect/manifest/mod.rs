use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::str::FromStr;
use std::sync::Arc;

pub use crate::procwatch::ProcessMatchers;
use package::version_probe::ProbeVersion;
use protocol::{AgentActivity, ManifestOrigin, RuleFlags, RuleOutcome};
use sha2::{Digest as _, Sha256};

mod error;
mod matcher;
mod parser;

pub(crate) use error::{bounded_diagnostic, truncated};
pub use error::{ManifestError, MatcherKind};

use matcher::MatchEvaluation;
use parser::{compile_process_matchers, ComplexityBudget, Rule, MAX_RULES, MAX_SOURCE_BYTES};

// `MAX_MATCHER_BYTES` is only referenced by the test module (which sees it via
// `use super::*`); `MAX_SOURCE_BYTES` is already in scope for `parse_str`.
/// Largest manifest source the parser accepts, for readers that must bound a
/// file before they hold it in memory.
pub(crate) const MAX_MANIFEST_SOURCE_BYTES: usize = MAX_SOURCE_BYTES;

pub(crate) use parser::RawManifest;
#[cfg(test)]
use parser::{MAX_MATCHERS, MAX_MATCHER_BYTES};

#[derive(Debug, Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent compiled detector needs derived from the rules; a state machine would not model them better"
)]
pub struct Manifest {
    rules: Vec<Rule>,
    process: Option<ProcessMatchers>,
    program_status: Option<ProgramStatusConfig>,
    /// The source the rules and matchers were compiled from.
    source: Arc<str>,
    /// Whether the detector may latch a working sighting from inside one
    /// output chunk. Every manifest does except the generic shell one.
    latches_working: bool,
    /// Whether any rule reads the screen-wide prompt-box fact.
    uses_composer_fact: bool,
    /// Whether any rule sets `skip_state_update`.
    uses_skip_state: bool,
    /// Whether any rule sets `below_authority = true`.
    uses_below_authority: bool,
    /// Where the source came from, for diagnostics. A parse reports
    /// [`ManifestOrigin::Package`]; the other loaders mark theirs.
    origin: ManifestOrigin,
}

/// What one rule did in an explained evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuleEvaluation {
    pub(crate) rule_id: String,
    pub(crate) priority: i32,
    pub(crate) region: ManifestRegion,
    pub(crate) outcome: RuleOutcome,
}

/// The winner of an explained evaluation and every rule's outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExplainedMatch {
    pub(crate) winner: Option<(ManifestMatch, RuleFlags)>,
    pub(crate) rules: Vec<RuleEvaluation>,
}

/// A manifest compiles deterministically from its source, so two manifests
/// are equal when their sources are.
impl PartialEq for Manifest {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source
    }
}

impl Eq for Manifest {}

impl Manifest {
    pub fn parse_str(source: &str) -> Result<Self, ManifestError> {
        if source.len() > MAX_SOURCE_BYTES {
            return Err(ManifestError::SourceTooLarge {
                size: source.len(),
                max: MAX_SOURCE_BYTES,
            });
        }

        let raw = toml::from_str::<RawManifest>(source)?;
        if raw.rules.len() > MAX_RULES {
            return Err(ManifestError::TooManyRules {
                count: raw.rules.len(),
                max: MAX_RULES,
            });
        }

        let program_status = raw
            .program_status
            .map(ProgramStatusConfig::try_from_raw)
            .transpose()?;
        let mut budget = ComplexityBudget::default();
        let mut rules = Vec::with_capacity(raw.rules.len());
        for raw_rule in raw.rules {
            rules.push(Rule::try_from_raw(raw_rule, &mut budget)?);
        }
        if program_status.is_none() {
            if let Some(rule) = rules.iter().find(|rule| rule.overrides_program_status) {
                return Err(ManifestError::OverrideWithoutProgramStatus {
                    rule_id: rule.id.clone(),
                });
            }
        }
        if program_status
            .as_ref()
            .and_then(ProgramStatusConfig::authority_from)
            .is_none()
        {
            if let Some(rule) = rules.iter().find(|rule| rule.below_authority) {
                return Err(ManifestError::BelowAuthorityWithoutGate {
                    rule_id: rule.id.clone(),
                });
            }
        }
        let process = raw
            .process
            .map(|raw_process| compile_process_matchers(raw_process, &mut budget))
            .transpose()?;

        let uses_composer_fact = rules.iter().any(|rule| rule.gate.uses_composer_fact());
        let uses_skip_state = rules.iter().any(|rule| rule.skip_state_update);
        let uses_below_authority = rules.iter().any(|rule| rule.below_authority);

        Ok(Self {
            rules,
            process,
            program_status,
            source: Arc::from(source),
            latches_working: true,
            uses_composer_fact,
            uses_skip_state,
            uses_below_authority,
            origin: ManifestOrigin::Package,
        })
    }

    /// Marks where the manifest was loaded from.
    #[must_use]
    pub(crate) fn with_origin(mut self, origin: ManifestOrigin) -> Self {
        self.origin = origin;
        self
    }

    /// Where the manifest was loaded from.
    #[must_use]
    pub(crate) fn origin(&self) -> ManifestOrigin {
        self.origin
    }

    /// `sha256:<64 hex digits>` of the manifest source.
    #[must_use]
    pub(crate) fn source_digest(&self) -> String {
        let digest = Sha256::digest(self.source.as_bytes());
        let mut text = String::from("sha256:");
        for byte in digest {
            write!(text, "{byte:02x}").expect("writing to a String cannot fail");
        }
        text
    }

    /// Number of rules the manifest declares.
    #[must_use]
    pub(crate) fn rule_count(&self) -> usize {
        self.rules.len()
    }

    /// Marks the manifest as one whose working rules are too loose to latch
    /// from output that is erased within a chunk.
    #[must_use]
    pub(crate) fn without_working_latch(mut self) -> Self {
        self.latches_working = false;
        self
    }

    /// Whether a working sighting inside one output chunk counts as evidence.
    #[must_use]
    pub(crate) fn latches_working(&self) -> bool {
        self.latches_working
    }

    #[must_use]
    pub fn match_context(&self, context: &MatchContext) -> Option<ManifestMatch> {
        self.winning_rule(context).map(Rule::to_match)
    }

    /// [`Self::match_context`] with whether the winner is a viewer overlay
    /// (`skip_state_update`).
    #[must_use]
    pub(crate) fn match_with_skip(&self, context: &MatchContext) -> Option<(ManifestMatch, bool)> {
        self.winning_rule(context)
            .map(|rule| (rule.to_match(), rule.skip_state_update))
    }

    fn winning_rule(&self, context: &MatchContext) -> Option<&Rule> {
        self.evaluate(context, None)
    }

    /// The winner of `context` with what every rule did, in manifest order.
    ///
    /// It runs the loop of [`Self::match_context`], so the explanation and the
    /// matching cannot drift apart.
    #[must_use]
    pub(crate) fn explain_match(&self, context: &MatchContext) -> ExplainedMatch {
        let mut rules = Vec::with_capacity(self.rules.len());
        let winner = self.evaluate(context, Some(&mut rules));
        ExplainedMatch {
            winner: winner.map(|rule| (rule.to_match(), rule.flags())),
            rules,
        }
    }

    /// Picks the highest-priority matching rule; the first one wins a tie.
    /// With a `trace`, one entry per rule is appended in manifest order.
    fn evaluate(
        &self,
        context: &MatchContext,
        mut trace: Option<&mut Vec<RuleEvaluation>>,
    ) -> Option<&Rule> {
        let mut evaluation = MatchEvaluation::new(context);
        let mut best_match: Option<&Rule> = None;
        let mut best_entry: Option<usize> = None;

        for rule in &self.rules {
            let skipped = if rule.overrides_program_status && !context.program_status_held {
                Some(RuleOutcome::NeedsHeldRecord)
            } else if rule.below_authority && context.authority_open {
                Some(RuleOutcome::AuthorityOpen)
            } else if !evaluation.has_region_text(&rule.region) {
                Some(RuleOutcome::RegionAbsent)
            } else if self.uses_composer_fact
                && rule.gate.uses_composer_fact()
                && context.prompt_box().is_none()
            {
                Some(RuleOutcome::ComposerFactUnknown)
            } else if !rule.gate.matches(&rule.region, &mut evaluation) {
                Some(RuleOutcome::NoMatch)
            } else {
                None
            };
            let outcome = match skipped {
                Some(outcome) => outcome,
                None if best_match.is_none_or(|current| rule.priority > current.priority) => {
                    best_match = Some(rule);
                    RuleOutcome::Won
                }
                None => RuleOutcome::Outranked,
            };
            if let Some(entries) = trace.as_deref_mut() {
                if outcome == RuleOutcome::Won {
                    // The previous winner now ranks below this rule.
                    if let Some(previous) = best_entry.and_then(|index| entries.get_mut(index)) {
                        previous.outcome = RuleOutcome::Outranked;
                    }
                    best_entry = Some(entries.len());
                }
                entries.push(RuleEvaluation {
                    rule_id: rule.id.clone(),
                    priority: rule.priority,
                    region: rule.region.clone(),
                    outcome,
                });
            }
        }

        best_match
    }

    /// Whether a rule reads the screen-wide prompt-box fact (`composer_absent`),
    /// so the match context has to carry it.
    #[must_use]
    pub fn uses_composer_fact(&self) -> bool {
        self.uses_composer_fact
    }

    /// Whether a rule sets `skip_state_update`, which a package must declare
    /// through the `detect-skip-state-v1` runtime feature.
    #[must_use]
    pub fn uses_skip_state(&self) -> bool {
        self.uses_skip_state
    }

    /// Whether a rule sets `below_authority = true`, which a package must declare
    /// through the `program-status-gate-v1` runtime feature.
    #[must_use]
    pub fn uses_below_authority(&self) -> bool {
        self.uses_below_authority
    }

    #[must_use]
    pub fn required_regions(&self) -> Vec<ManifestRegion> {
        let mut regions = Vec::new();

        for rule in &self.rules {
            if !regions.contains(&rule.region) {
                regions.push(rule.region.clone());
            }
        }

        regions
    }

    /// Whether a rule reports idle from screen text, the evidence an
    /// `input.ready = "screen_idle"` runtime needs before its prompt is written.
    #[must_use]
    pub fn has_screen_idle_rule(&self) -> bool {
        self.rules.iter().any(|rule| {
            rule.activity == AgentActivity::Idle
                && !rule.skip_state_update
                && !matches!(
                    rule.region,
                    ManifestRegion::OscTitle | ManifestRegion::OscProgress
                )
        })
    }

    /// Whether an idle rule can satisfy manifest-based input readiness.
    ///
    /// `manifest_idle` accepts screen text and terminal titles. OSC progress
    /// stays ineligible, so a progress report alone cannot release a prompt.
    #[must_use]
    pub fn has_manifest_idle_rule(&self) -> bool {
        self.rules.iter().any(|rule| {
            rule.activity == AgentActivity::Idle
                && !rule.skip_state_update
                && matches!(
                    rule.region,
                    ManifestRegion::OscTitle
                        | ManifestRegion::WholeRecent
                        | ManifestRegion::BottomLines(_)
                        | ManifestRegion::BottomNonEmptyLines(_)
                        | ManifestRegion::TopNonEmptyLines(_)
                        | ManifestRegion::LastNonEmptyAbovePromptBox
                        | ManifestRegion::AfterLastPromptMarker
                        | ManifestRegion::PromptBoxBody
                        | ManifestRegion::AfterLastHorizontalRule
                )
        })
    }

    /// Returns the program-status settings when this manifest declares
    /// `[program_status]`.
    #[must_use]
    pub fn program_status(&self) -> Option<&ProgramStatusConfig> {
        self.program_status.as_ref()
    }

    /// Returns process matchers when this manifest declares `[process]`.
    #[must_use]
    pub fn process_matchers(&self) -> Option<&ProcessMatchers> {
        self.process.as_ref()
    }

    /// Whether this manifest contains no screen rules or effective process matchers.
    #[must_use]
    pub(crate) fn disables_detection(&self) -> bool {
        self.rules.is_empty() && self.process.as_ref().is_none_or(ProcessMatchers::is_empty)
    }
}

/// Upper bound of the `[program_status] stale_after_ms` window in
/// milliseconds. An hour bounds a stuck record; a longer window is not a
/// fallback.
const MAX_STALE_AFTER_MS: u64 = 3_600_000;

/// Settings compiled from a manifest `[program_status]` table.
///
/// The table opts the runtime in to OSC 7501 program-status evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramStatusConfig {
    /// The `app` name the runtime's root records carry; records of any other
    /// app are ignored.
    app: String,
    /// Whether the session worker answers the runtime's 7501 probe.
    answer_probe: bool,
    /// The first runtime release whose records are authoritative. Absent: the
    /// records are authoritative for every release.
    authority_from: Option<ProbeVersion>,
    /// How long a held record may disagree with the screen before the screen
    /// decides. Absent: a held record never expires.
    stale_after: Option<std::time::Duration>,
}

impl ProgramStatusConfig {
    fn try_from_raw(raw: parser::RawProgramStatus) -> Result<Self, ManifestError> {
        let valid = pohunek_terminal::is_valid_program_status_app(&raw.app);
        if !valid {
            return Err(ManifestError::InvalidProgramStatusApp { app: raw.app });
        }
        let authority_from = raw
            .authority_from
            .map(|value| {
                ProbeVersion::parse(&value)
                    .ok_or(ManifestError::InvalidProgramStatusAuthority { value })
            })
            .transpose()?;
        let stale_after = raw
            .stale_after_ms
            .map(|value| {
                if value == 0 || value > MAX_STALE_AFTER_MS {
                    return Err(ManifestError::InvalidProgramStatusStaleAfter { value });
                }
                Ok(std::time::Duration::from_millis(value))
            })
            .transpose()?;
        Ok(Self {
            app: raw.app,
            answer_probe: raw.answer_probe.unwrap_or(false),
            authority_from,
            stale_after,
        })
    }

    /// The first release whose records are authoritative, when declared.
    #[must_use]
    pub fn authority_from(&self) -> Option<ProbeVersion> {
        self.authority_from.clone()
    }

    /// The `app` name of the runtime's root records.
    #[must_use]
    pub fn app(&self) -> &str {
        &self.app
    }

    /// How long a held record may disagree with the screen before the
    /// screen decides. Absent: a held record never expires.
    #[must_use]
    pub fn stale_after(&self) -> Option<std::time::Duration> {
        self.stale_after
    }

    /// Whether the session worker answers the runtime's 7501 probe.
    #[must_use]
    pub fn answer_probe(&self) -> bool {
        self.answer_probe
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestMatch {
    pub rule_id: String,
    pub activity: AgentActivity,
    pub priority: i32,
    pub region: ManifestRegion,
    pub visible_blocker: bool,
    /// The rule beats a non-blocked program-status record; it is evaluated
    /// only while a record is held.
    pub overrides_program_status: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ManifestRegion {
    OscTitle,
    OscProgress,
    WholeRecent,
    BottomLines(usize),
    BottomNonEmptyLines(usize),
    TopNonEmptyLines(usize),
    LastNonEmptyAbovePromptBox,
    AfterLastPromptMarker,
    PromptBoxBody,
    AfterLastHorizontalRule,
}

impl ManifestRegion {
    /// Returns the public diagnostic kind for this manifest region.
    #[must_use]
    pub const fn kind(&self) -> protocol::DetectionRegionKind {
        match self {
            Self::OscTitle => protocol::DetectionRegionKind::OscTitle,
            Self::OscProgress => protocol::DetectionRegionKind::OscProgress,
            Self::WholeRecent => protocol::DetectionRegionKind::WholeRecent,
            Self::BottomLines(_) => protocol::DetectionRegionKind::BottomLines,
            Self::BottomNonEmptyLines(_) => protocol::DetectionRegionKind::BottomNonEmptyLines,
            Self::TopNonEmptyLines(_) => protocol::DetectionRegionKind::TopNonEmptyLines,
            Self::LastNonEmptyAbovePromptBox => {
                protocol::DetectionRegionKind::LastNonEmptyAbovePromptBox
            }
            Self::AfterLastPromptMarker => protocol::DetectionRegionKind::AfterLastPromptMarker,
            Self::PromptBoxBody => protocol::DetectionRegionKind::PromptBoxBody,
            Self::AfterLastHorizontalRule => protocol::DetectionRegionKind::AfterLastHorizontalRule,
        }
    }
}

impl fmt::Display for ManifestRegion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OscTitle => f.write_str("osc_title"),
            Self::OscProgress => f.write_str("osc_progress"),
            Self::WholeRecent => f.write_str("whole_recent"),
            Self::BottomLines(count) => write!(f, "bottom_lines({count})"),
            Self::BottomNonEmptyLines(count) => {
                write!(f, "bottom_non_empty_lines({count})")
            }
            Self::TopNonEmptyLines(count) => {
                write!(f, "top_non_empty_lines({count})")
            }
            Self::LastNonEmptyAbovePromptBox => f.write_str("last_non_empty_above_prompt_box"),
            Self::AfterLastPromptMarker => f.write_str("after_last_prompt_marker"),
            Self::PromptBoxBody => f.write_str("prompt_box_body"),
            Self::AfterLastHorizontalRule => f.write_str("after_last_horizontal_rule"),
        }
    }
}

impl FromStr for ManifestRegion {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "osc_title" => Ok(Self::OscTitle),
            "osc_progress" => Ok(Self::OscProgress),
            "whole_recent" => Ok(Self::WholeRecent),
            "after_last_prompt_marker" => Ok(Self::AfterLastPromptMarker),
            "prompt_box_body" => Ok(Self::PromptBoxBody),
            "after_last_horizontal_rule" => Ok(Self::AfterLastHorizontalRule),
            "last_non_empty_above_prompt_box" => Ok(Self::LastNonEmptyAbovePromptBox),
            _ => parse_parameterized_region(value).ok_or(()),
        }
    }
}

fn parse_parameterized_region(value: &str) -> Option<ManifestRegion> {
    parse_region_count(value, "bottom_lines")
        .map(ManifestRegion::BottomLines)
        .or_else(|| {
            parse_region_count(value, "bottom_non_empty_lines")
                .map(ManifestRegion::BottomNonEmptyLines)
        })
        .or_else(|| {
            parse_region_count(value, "top_non_empty_lines").map(ManifestRegion::TopNonEmptyLines)
        })
}

fn parse_region_count(value: &str, name: &str) -> Option<usize> {
    value
        .strip_prefix(name)?
        .strip_prefix('(')?
        .strip_suffix(')')?
        .parse()
        .ok()
}

#[derive(Debug, Default)]
pub struct MatchContext {
    regions: HashMap<ManifestRegion, String>,
    /// A program-status record is held. Rules that override a record apply
    /// only then; without one they are skipped, so the screen reads as it
    /// would without the override.
    program_status_held: bool,
    /// The program-status gate is open: rules marked `below_authority` serve
    /// releases below the gate only and are skipped.
    authority_open: bool,
    /// Whether the screen shows a prompt box; `None` when the screen is not
    /// part of the context. A rule with `composer_absent` is skipped then,
    /// like a rule whose region text is missing.
    prompt_box: Option<bool>,
}

impl MatchContext {
    #[must_use]
    pub fn with_region_text(mut self, region: ManifestRegion, text: impl Into<String>) -> Self {
        self.regions.insert(region, text.into());
        self
    }

    /// Marks whether a program-status record is held, which enables the rules
    /// with `overrides_program_status`.
    #[must_use]
    pub fn with_program_status_held(mut self, held: bool) -> Self {
        self.program_status_held = held;
        self
    }

    /// Marks the release gate as open, which skips the `below_authority` rules.
    #[must_use]
    pub fn with_authority_open(mut self, open: bool) -> Self {
        self.authority_open = open;
        self
    }

    /// Records whether the screen shows a prompt box, which `composer_absent`
    /// reads.
    #[must_use]
    pub fn with_prompt_box(mut self, present: bool) -> Self {
        self.prompt_box = Some(present);
        self
    }

    pub(super) fn prompt_box(&self) -> Option<bool> {
        self.prompt_box
    }

    pub(super) fn region_text(&self, region: &ManifestRegion) -> Option<&str> {
        self.regions.get(region).map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::procwatch::ProcessFact;

    #[test]
    fn highest_priority_matching_rule_wins() {
        let manifest = Manifest::parse_str(
            r#"
            [[rules]]
            id = "low"
            state = "idle"
            priority = 10
            region = "whole_recent"
            contains = "ready"

            [[rules]]
            id = "high"
            state = "working"
            priority = 20
            region = "whole_recent"
            contains = "ready"
            "#,
        )
        .expect("manifest should parse");

        let context =
            MatchContext::default().with_region_text(ManifestRegion::WholeRecent, "agent is ready");

        assert_eq!(
            manifest.match_context(&context),
            Some(ManifestMatch {
                rule_id: "high".to_string(),
                activity: AgentActivity::Working,
                priority: 20,
                region: ManifestRegion::WholeRecent,
                visible_blocker: false,
                overrides_program_status: false,
            })
        );
    }

    #[test]
    fn process_section_matches_comm_or_joined_cmdline() {
        let manifest = Manifest::parse_str(
            r#"
            [process]
            comm = ["^codex$"]
            cmdline = ["(^|/)codex($| )"]
            "#,
        )
        .expect("manifest should parse");
        let matchers = manifest
            .process_matchers()
            .expect("process section should compile");

        assert!(matchers.matches(&ProcessFact {
            pid: 100,
            pgid: 100,
            ppid: 1,
            start_identity: crate::procwatch::StartIdentity::new(100),
            comm: "codex".to_owned(),
            cmdline: vec!["/usr/bin/other".to_owned()],
        }));
        assert!(matchers.matches(&ProcessFact {
            pid: 101,
            pgid: 101,
            ppid: 1,
            start_identity: crate::procwatch::StartIdentity::new(101),
            comm: "sleep".to_owned(),
            cmdline: vec!["/work/tools/codex".to_owned(), "30".to_owned()],
        }));
        assert!(!matchers.matches(&ProcessFact {
            pid: 102,
            pgid: 102,
            ppid: 1,
            start_identity: crate::procwatch::StartIdentity::new(102),
            comm: "sleep".to_owned(),
            cmdline: vec!["/work/tools/not-codex".to_owned(), "30".to_owned()],
        }));
    }

    #[test]
    fn process_matchers_count_against_manifest_complexity_budget() {
        let patterns = (0..=MAX_MATCHERS)
            .map(|index| format!("\"pattern-{index}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let source = format!(
            r"
            [process]
            cmdline = [{patterns}]
            "
        );

        let err = Manifest::parse_str(&source).expect_err("manifest should exceed matcher budget");

        assert!(matches!(err, ManifestError::TooManyMatchers { .. }));
    }

    #[test]
    fn equal_priority_matching_rules_keep_first_match() {
        let manifest = Manifest::parse_str(
            r#"
            [[rules]]
            id = "first"
            state = "idle"
            priority = 10
            region = "whole_recent"
            contains = "ready"

            [[rules]]
            id = "second"
            state = "working"
            priority = 10
            region = "whole_recent"
            contains = "ready"
            "#,
        )
        .expect("manifest should parse");

        let context =
            MatchContext::default().with_region_text(ManifestRegion::WholeRecent, "agent is ready");

        assert_eq!(
            manifest
                .match_context(&context)
                .map(|matched| matched.rule_id),
            Some("first".to_string())
        );
    }

    #[test]
    fn contains_is_case_insensitive() {
        let manifest = Manifest::parse_str(
            r#"
            [[rules]]
            id = "blocked"
            state = "blocked"
            priority = 1
            region = "whole_recent"
            contains = "APPROVAL REQUIRED"
            "#,
        )
        .expect("manifest should parse");

        let context = MatchContext::default().with_region_text(
            ManifestRegion::WholeRecent,
            "approval required before running",
        );

        assert_eq!(
            manifest
                .match_context(&context)
                .map(|matched| matched.rule_id),
            Some("blocked".to_string())
        );
    }

    #[test]
    fn regex_matches_whole_region_and_line_regex_matches_per_line() {
        let manifest = Manifest::parse_str(
            r#"
            [[rules]]
            id = "whole"
            state = "working"
            priority = 5
            region = "whole_recent"
            regex = "building\\s+crate"

            [[rules]]
            id = "line"
            state = "blocked"
            priority = 10
            region = "whole_recent"
            line_regex = "^error:"
            "#,
        )
        .expect("manifest should parse");

        let context = MatchContext::default()
            .with_region_text(ManifestRegion::WholeRecent, "building crate\nerror: denied");

        assert_eq!(
            manifest
                .match_context(&context)
                .map(|matched| matched.rule_id),
            Some("line".to_string())
        );
    }

    #[test]
    fn nested_all_any_not_gates_work() {
        let manifest = Manifest::parse_str(
            r#"
            [[rules]]
            id = "nested"
            state = "working"
            priority = 1
            region = "whole_recent"

            [rules.gates]
            all = [
                { contains = "compiling" },
                { any = [
                    { contains = "crate" },
                    { contains = "workspace" },
                ] },
                { not = { contains = "error" } },
            ]
            "#,
        )
        .expect("manifest should parse");

        let matching = MatchContext::default()
            .with_region_text(ManifestRegion::WholeRecent, "Compiling workspace");
        let blocked = MatchContext::default()
            .with_region_text(ManifestRegion::WholeRecent, "Compiling workspace\nerror");

        assert!(manifest.match_context(&matching).is_some());
        assert_eq!(manifest.match_context(&blocked), None);
    }

    #[test]
    fn empty_gates_are_rejected() {
        for (rule_id, gate) in [
            ("empty-all", "all = []"),
            ("empty-any", "any = []"),
            ("not-empty-any", "not = { any = [] }"),
        ] {
            let source = format!(
                r#"
                [[rules]]
                id = "{rule_id}"
                state = "working"
                priority = 1
                region = "whole_recent"
                {gate}
                "#
            );

            let error = Manifest::parse_str(&source).expect_err(rule_id);

            assert!(
                matches!(&error, ManifestError::MissingGate { rule_id: id } if id == rule_id),
                "{rule_id}: {error:?}"
            );
        }
    }

    #[test]
    fn empty_matchers_are_rejected() {
        for (rule_id, matcher, expected_kind) in [
            ("empty-contains", r#"contains = """#, MatcherKind::Contains),
            ("empty-regex", r#"regex = """#, MatcherKind::Regex),
            (
                "empty-line-regex",
                r#"line_regex = """#,
                MatcherKind::LineRegex,
            ),
        ] {
            let source = format!(
                r#"
                [[rules]]
                id = "{rule_id}"
                state = "working"
                priority = 1
                region = "whole_recent"
                {matcher}
                "#
            );

            let error = Manifest::parse_str(&source).expect_err(rule_id);

            assert!(
                matches!(
                    &error,
                    ManifestError::EmptyMatcher { rule_id: id, kind }
                        if id == rule_id && *kind == expected_kind
                ),
                "{rule_id}: {error:?}"
            );
        }
    }

    #[test]
    fn unknown_manifest_keys_are_rejected() {
        let error = Manifest::parse_str(
            r#"
            [[rules]]
            id = "typo"
            state = "working"
            priority = 1
            region = "whole_recent"
            containz = "ready"
            "#,
        )
        .expect_err("unknown rule key should be rejected");

        assert!(matches!(error, ManifestError::Toml(_)));
    }

    #[test]
    fn parses_plan_rule_shape_with_root_gates_matcher_arrays_and_visible_blocker() {
        let manifest = Manifest::parse_str(
            r#"
            [[rules]]
            id = "live_blocked_form"
            state = "blocked"
            priority = 980
            region = "after_last_horizontal_rule"
            visible_blocker = true
            contains = ["enter to select", "esc to cancel"]
            any = [
                { contains = ["arrow keys to navigate"] },
                { contains = ["↑/↓ to navigate"] },
            ]
            "#,
        )
        .expect("manifest should parse");

        let context = MatchContext::default().with_region_text(
            ManifestRegion::AfterLastHorizontalRule,
            "enter to select\nesc to cancel\n↑/↓ to navigate",
        );
        let missing_required_text = MatchContext::default().with_region_text(
            ManifestRegion::AfterLastHorizontalRule,
            "enter to select\n↑/↓ to navigate",
        );

        let matched = manifest.match_context(&context).expect("rule should match");
        assert_eq!(matched.rule_id, "live_blocked_form");
        assert!(matched.visible_blocker);
        assert_eq!(manifest.match_context(&missing_required_text), None);
    }

    #[test]
    fn parses_parameterized_bottom_regions() {
        let manifest = Manifest::parse_str(
            r#"
            [[rules]]
            id = "bottom-lines"
            state = "idle"
            priority = 1
            region = "bottom_lines(3)"
            contains = "tail"

            [[rules]]
            id = "bottom-non-empty"
            state = "blocked"
            priority = 2
            region = "bottom_non_empty_lines(2)"
            contains = "prompt"
            "#,
        )
        .expect("manifest should parse");

        let context = MatchContext::default()
            .with_region_text(ManifestRegion::BottomLines(3), "tail")
            .with_region_text(ManifestRegion::BottomNonEmptyLines(2), "prompt");

        assert_eq!(
            manifest
                .match_context(&context)
                .map(|matched| matched.region),
            Some(ManifestRegion::BottomNonEmptyLines(2))
        );
    }

    #[test]
    fn new_regions_share_the_global_matcher_complexity_budget() {
        let top_matchers = (0..512)
            .map(|_| r#"{ contains = "top" }"#)
            .collect::<Vec<_>>()
            .join(",");
        let prompt_matchers = (0..513)
            .map(|_| r#"{ contains = "prompt" }"#)
            .collect::<Vec<_>>()
            .join(",");
        let source = format!(
            r#"
            [[rules]]
            id = "top"
            state = "blocked"
            priority = 2
            region = "top_non_empty_lines(8)"
            [rules.gates]
            all = [{top_matchers}]

            [[rules]]
            id = "prompt-adjacent"
            state = "idle"
            priority = 1
            region = "last_non_empty_above_prompt_box"
            [rules.gates]
            all = [{prompt_matchers}]
            "#,
        );

        assert!(matches!(
            Manifest::parse_str(&source),
            Err(ManifestError::TooManyMatchers {
                count: 1025,
                max: 1024
            })
        ));
    }

    #[test]
    fn required_regions_returns_unique_rule_regions_in_rule_order() {
        let manifest = Manifest::parse_str(
            r#"
            [[rules]]
            id = "title"
            state = "idle"
            priority = 1
            region = "osc_title"
            contains = "ready"

            [[rules]]
            id = "bottom"
            state = "blocked"
            priority = 2
            region = "bottom_lines(11)"
            contains = "approval"

            [[rules]]
            id = "duplicate-title"
            state = "working"
            priority = 3
            region = "osc_title"
            contains = "working"
            "#,
        )
        .expect("manifest should parse");

        assert_eq!(
            manifest.required_regions(),
            vec![ManifestRegion::OscTitle, ManifestRegion::BottomLines(11)]
        );
    }

    #[test]
    fn complexity_caps_reject_over_budget_manifests() {
        let too_many_rules = format!(
            "{}\n",
            (0..129)
                .map(|index| format!(
                    r#"[[rules]]
id = "rule-{index}"
state = "idle"
priority = {index}
region = "whole_recent"
contains = "x"
"#
                ))
                .collect::<Vec<_>>()
                .join("\n")
        );

        assert!(matches!(
            Manifest::parse_str(&too_many_rules),
            Err(ManifestError::TooManyRules {
                count: 129,
                max: 128
            })
        ));

        let too_many_matchers = format!(
            r#"
            [[rules]]
            id = "many-matchers"
            state = "working"
            priority = 1
            region = "whole_recent"

            [rules.gates]
            all = [{}]
            "#,
            (0..1025)
                .map(|_| r#"{ contains = "x" }"#)
                .collect::<Vec<_>>()
                .join(",")
        );

        assert!(matches!(
            Manifest::parse_str(&too_many_matchers),
            Err(ManifestError::TooManyMatchers {
                count: 1025,
                max: 1024
            })
        ));

        let too_many_gates = format!(
            r#"
            [[rules]]
            id = "many-gates"
            state = "working"
            priority = 1
            region = "whole_recent"

            [rules.gates]
            all = [{}]
            "#,
            (0..513)
                .map(|_| r#"{ not = { contains = "x" } }"#)
                .collect::<Vec<_>>()
                .join(",")
        );

        assert!(matches!(
            Manifest::parse_str(&too_many_gates),
            Err(ManifestError::TooManyGates { max: 512, .. })
        ));

        let too_deep = r#"
            [[rules]]
            id = "too-deep"
            state = "working"
            priority = 1
            region = "whole_recent"

            [rules.gates]
            not = { not = { not = { not = { not = { not = { not = { not = { not = { contains = "x" } } } } } } } } }
            "#;

        assert!(matches!(
            Manifest::parse_str(too_deep),
            Err(ManifestError::MaxDepthExceeded { max: 8, .. })
        ));
    }

    #[test]
    fn source_and_matcher_string_caps_reject_over_budget_manifests() {
        let overlong_source = format!("{}\n", "#".repeat(MAX_SOURCE_BYTES + 1));

        assert!(matches!(
            Manifest::parse_str(&overlong_source),
            Err(ManifestError::SourceTooLarge {
                size,
                max: MAX_SOURCE_BYTES,
            }) if size == overlong_source.len()
        ));

        let overlong_contains = format!(
            r#"
            [[rules]]
            id = "long-contains"
            state = "working"
            priority = 1
            region = "whole_recent"
            contains = "{}"
            "#,
            "a".repeat(MAX_MATCHER_BYTES + 1)
        );

        assert!(matches!(
            Manifest::parse_str(&overlong_contains),
            Err(ManifestError::MatcherTooLong {
                rule_id,
                kind: MatcherKind::Contains,
                len,
                max: MAX_MATCHER_BYTES,
            }) if rule_id == "long-contains" && len == MAX_MATCHER_BYTES + 1
        ));

        let overlong_pattern = format!(
            r#"
            [[rules]]
            id = "long-regex"
            state = "working"
            priority = 1
            region = "whole_recent"
            regex = "{}"
            "#,
            "a".repeat(MAX_MATCHER_BYTES + 1)
        );

        assert!(matches!(
            Manifest::parse_str(&overlong_pattern),
            Err(ManifestError::MatcherTooLong {
                rule_id,
                kind: MatcherKind::Regex,
                len,
                max: MAX_MATCHER_BYTES,
            }) if rule_id == "long-regex" && len == MAX_MATCHER_BYTES + 1
        ));
    }

    #[test]
    fn invalid_state_returns_typed_manifest_error() {
        let error = Manifest::parse_str(
            r#"
            [[rules]]
            id = "bad-state"
            state = "waiting"
            priority = 1
            region = "whole_recent"
            contains = "ready"
            "#,
        )
        .expect_err("invalid state should be rejected");

        assert!(matches!(
            error,
            ManifestError::InvalidState { rule_id, state }
                if rule_id == "bad-state" && state == "waiting"
        ));
    }

    #[test]
    fn invalid_region_returns_typed_manifest_error() {
        let error = Manifest::parse_str(
            r#"
            [[rules]]
            id = "bad-region"
            state = "working"
            priority = 1
            region = "sidebar"
            contains = "ready"
            "#,
        )
        .expect_err("invalid region should be rejected");

        assert!(matches!(
            error,
            ManifestError::InvalidRegion { rule_id, region }
                if rule_id == "bad-region" && region == "sidebar"
        ));
    }

    #[test]
    fn invalid_regex_returns_typed_manifest_error() {
        let error = Manifest::parse_str(
            r#"
            [[rules]]
            id = "invalid-regex"
            state = "working"
            priority = 1
            region = "whole_recent"
            regex = "["
            "#,
        )
        .expect_err("invalid regex should be rejected");

        assert!(matches!(
            error,
            ManifestError::InvalidRegex { rule_id, .. } if rule_id == "invalid-regex"
        ));
    }
}
