//! The diagnostic view of one detector: why it holds its current activity.
//!
//! The view evaluates the manifest over the same inputs the detector's `tick`
//! uses, so it reads what the next evaluation reads. It reports rule ids,
//! regions, numbers and enums only; terminal text stays in the region
//! previews.

// Rust guideline compliant 2026-12-10

use std::time::{Duration, Instant};

use protocol::{
    DetectionExplain, ExplainOutcome, ExplainPending, ExplainRule, ExplainRuleResult,
    ExplainSuppression, ManifestIdentity, SuppressionReason,
};

use super::arbitration::{overlay_program_status, ContextFreshness};
use super::machine::PendingSnapshot;
use super::manifest::{ExplainedMatch, Manifest};
use super::osc::evaluated_title;
use super::screen_context::match_context_for;
use super::Detector;

/// Longest rule id `session.detection` echoes, in bytes.
///
/// Rule ids are manifest text, bounded only by the manifest source cap, so a
/// manifest with huge ids could push the response over the control-line cap
/// and lose the diagnostic when it is needed. A longer id is cut at a
/// character boundary.
pub const MAX_EXPLAIN_RULE_ID_BYTES: usize = 256;

impl Detector {
    /// Why the detector holds its current activity, as of `now`.
    #[must_use]
    pub fn explain(&self, now: Instant) -> DetectionExplain {
        let activity = self.state.published_activity();
        let pending = self.state.pending_snapshot(now).map(pending_to_wire);
        let Some(manifest) = self.manifest.as_deref() else {
            return DetectionExplain {
                activity,
                manifest: None,
                outcome: ExplainOutcome::NoManifest,
                winner: None,
                suppression: None,
                pending,
                rules: Vec::new(),
            };
        };

        let held = self.effective_record().is_some();
        let authority_open = self.authority_gate().open && held;
        let visible = self.cache.holder();
        let context = match_context_for(
            manifest,
            visible.of(&self.screen),
            evaluated_title(self.latest_title.as_deref(), self.launch_name.as_deref()),
            self.latest_progress.as_deref(),
            ContextFreshness::all(),
        )
        .with_program_status_held(held)
        .with_authority_open(authority_open);
        let ExplainedMatch { winner, rules } = manifest.explain_match(&context);

        let screen_hit =
            self.manifest_evidence(&visible, ContextFreshness::all(), held, authority_open);
        let suppression = winner.as_ref().and_then(|(matched, _flags)| {
            let hit = screen_hit?;
            let reason = if hit.skip {
                if held {
                    SuppressionReason::ProgramStatusRecord
                } else {
                    SuppressionReason::SkipStateUpdate
                }
            } else if held {
                // A screen winner the record outranks yields its state.
                let decided = overlay_program_status(
                    self.effective_record(),
                    self.program_status_at_ms,
                    Some(hit),
                )?;
                if decided.evidence.activity == hit.evidence.activity
                    && decided.evidence.source == hit.evidence.source
                {
                    return None;
                }
                SuppressionReason::ProgramStatusRecord
            } else {
                return None;
            };
            Some(ExplainSuppression {
                reason,
                rule_id: Some(bounded_id(&matched.rule_id)),
            })
        });

        let outcome = match (&winner, &suppression) {
            (Some(_), Some(_)) => ExplainOutcome::RuleSuppressed,
            (Some(_), None) => ExplainOutcome::RuleMatched,
            (None, _) if manifest.disables_detection() => ExplainOutcome::DetectionDisabled,
            (None, _) => ExplainOutcome::NoRuleMatched,
        };
        DetectionExplain {
            activity,
            manifest: Some(identity_of(manifest)),
            outcome,
            winner: winner.map(|(matched, flags)| ExplainRule {
                rule_id: bounded_id(&matched.rule_id),
                priority: matched.priority,
                region: matched.region.to_string(),
                state: matched.activity,
                flags,
            }),
            suppression,
            pending,
            rules: rules
                .into_iter()
                .map(|rule| ExplainRuleResult {
                    rule_id: bounded_id(&rule.rule_id),
                    priority: rule.priority,
                    region: rule.region.to_string(),
                    outcome: rule.outcome,
                })
                .collect(),
        }
    }
}

fn identity_of(manifest: &Manifest) -> ManifestIdentity {
    ManifestIdentity {
        origin: manifest.origin(),
        digest: manifest.source_digest(),
        rule_count: u32::try_from(manifest.rule_count()).unwrap_or(u32::MAX),
    }
}

fn pending_to_wire(pending: PendingSnapshot) -> ExplainPending {
    let millis = |duration: Duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
    ExplainPending {
        activity: pending.evidence.activity,
        source: pending.evidence.source,
        confirmations: u32::try_from(pending.confirmations).unwrap_or(u32::MAX),
        required_confirmations: u32::try_from(pending.required_confirmations).unwrap_or(u32::MAX),
        first_seen_age_ms: millis(pending.first_seen_age),
        startup_grace_remaining_ms: millis(pending.startup_grace_remaining),
    }
}

/// `id` cut to [`MAX_EXPLAIN_RULE_ID_BYTES`] at a character boundary.
fn bounded_id(id: &str) -> String {
    super::truncated(id, MAX_EXPLAIN_RULE_ID_BYTES).to_owned()
}
