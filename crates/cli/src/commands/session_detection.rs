//! `pohunek session detection`: the detector diagnostics of one session.

use protocol::{
    DetectionExplain, ExplainOutcome, ManifestOrigin, RuleFlags, RuleOutcome,
    SessionDetectionParams, SessionDetectionResult, SessionId, SuppressionReason,
};

use super::session::{activity_label, state_source_label, terminal_text};

/// How many leading hex characters of a manifest digest the explain block shows.
const DIGEST_PREVIEW_CHARS: usize = 12;
use crate::client::{Client, PinnedHost};
use crate::error::CliError;
use crate::paths::Paths;
use crate::target::Target;

pub(crate) async fn run_detection(
    host: &PinnedHost,
    paths: &Paths,
    target: &Target,
    json: bool,
) -> Result<(), CliError> {
    let client = Client::connect_pinned_read(host, paths).await?;
    let result = client
        .into_sdk()
        .session_detection(SessionDetectionParams::new(SessionId(
            target.session_id.clone(),
        )))
        .await?;
    if json {
        print!("{}", crate::commands::render_json(&result)?);
    } else {
        print!("{}", render_detection_human(&result));
    }
    Ok(())
}

fn render_detection_human(result: &SessionDetectionResult) -> String {
    let mut rendered = String::new();
    if let Some(status) = &result.status {
        rendered.push_str(&render_detection_status(status));
    }
    if let Some(explain) = &result.explain {
        rendered.push_str(&render_detection_explain(explain));
    }
    for preview in &result.previews {
        rendered.push_str("--- ");
        rendered.push_str(&preview.region);
        rendered.push_str(" ---\n");
        if preview.text.is_empty() {
            rendered.push_str("<empty>\n");
        } else {
            rendered.push_str(&preview.text);
            rendered.push('\n');
        }
    }
    rendered
}

/// The evidence header of `session detection`: the deciding source, the
/// program-status record, the release gate and the evidence age.
fn render_detection_status(status: &protocol::DetectionStatus) -> String {
    let source = status.state_source.map_or("none", state_source_label);
    let record = status
        .record_state
        .as_deref()
        .map_or_else(|| "absent".to_owned(), |state| format!("present ({state})"));
    let gate = &status.gate;
    let mut details = vec![gate.reason.as_str().to_owned()];
    if let Some(version) = &gate.runtime_version {
        details.push(format!("runtime {version}"));
    }
    if let Some(from) = &gate.authority_from {
        details.push(format!("authority_from {from}"));
    }
    let gate_line = format!(
        "{} ({})",
        if gate.open { "open" } else { "closed" },
        details.join(", ")
    );
    let probe = match (status.probe_answered, gate.declared && !gate.open) {
        (true, _) => "answered",
        (false, true) if gate.reason == protocol::AuthorityGateReason::VersionUnknown => {
            "not reported (release unknown), screen only"
        }
        (false, true) => "unanswered, screen only",
        (false, false) => "unanswered",
    };
    let age = status
        .last_evidence_age_ms
        .map_or_else(|| "none".to_owned(), |ms| format!("{ms} ms ago"));
    let fallback = status.fallback.as_ref().map_or_else(
        || "none".to_owned(),
        |fallback| {
            format!(
                "screen {} (rule {}; record {}, {} ms old)",
                activity_label(fallback.screen_state),
                terminal_text(&fallback.rule_id),
                fallback.record_state,
                fallback.record_age_ms
            )
        },
    );
    format!(
        "state_source: {source}\nprogram status: {record}\ngate: {gate_line}\nprobe: {probe}\nlast evidence: {age}\nfallback: {fallback}\n"
    )
}

/// The `explain:` block of `session detection`: the manifest that applies,
/// the outcome with its winning rule, any suppression or pending candidate,
/// and one line per rule. Rule ids and regions come from the manifest, so
/// they are escaped by `terminal_text` like every other manifest string.
fn render_detection_explain(explain: &DetectionExplain) -> String {
    let mut lines = vec![format!(
        "explain: {}",
        explain_outcome_label(explain.outcome)
    )];
    let manifest = explain.manifest.as_ref().map_or_else(
        || "none".to_owned(),
        |manifest| {
            format!(
                "{} digest {}, {} rules",
                manifest_origin_label(manifest.origin),
                short_digest(&manifest.digest),
                manifest.rule_count
            )
        },
    );
    lines.push(format!("  manifest: {manifest}"));
    if let Some(activity) = explain.activity {
        lines.push(format!("  activity: {}", activity_label(activity)));
    }
    if let Some(winner) = &explain.winner {
        lines.push(format!(
            "  winner: {} (priority {}, region {}, state {}, flags {})",
            terminal_text(&winner.rule_id),
            winner.priority,
            terminal_text(&winner.region),
            activity_label(winner.state),
            flags_label(winner.flags)
        ));
    }
    if let Some(suppression) = &explain.suppression {
        let rule = suppression
            .rule_id
            .as_deref()
            .map_or_else(String::new, |rule| {
                format!(" (rule {})", terminal_text(rule))
            });
        lines.push(format!(
            "  suppression: {}{rule}",
            suppression_label(suppression.reason)
        ));
    }
    if let Some(pending) = &explain.pending {
        lines.push(format!(
            "  pending: {} from {}, confirmations {}/{}, first seen {} ms ago",
            activity_label(pending.activity),
            state_source_label(pending.source),
            pending.confirmations,
            pending.required_confirmations,
            pending.first_seen_age_ms
        ));
    }
    for rule in &explain.rules {
        lines.push(format!(
            "  rule: {} (priority {}, region {}): {}",
            terminal_text(&rule.rule_id),
            rule.priority,
            terminal_text(&rule.region),
            rule_outcome_label(rule.outcome)
        ));
    }
    let mut rendered = lines.join("\n");
    rendered.push('\n');
    rendered
}

fn short_digest(digest: &str) -> String {
    let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
    terminal_text(&hex.chars().take(DIGEST_PREVIEW_CHARS).collect::<String>())
}

const fn explain_outcome_label(outcome: ExplainOutcome) -> &'static str {
    match outcome {
        ExplainOutcome::RuleMatched => "rule_matched",
        ExplainOutcome::RuleSuppressed => "rule_suppressed",
        ExplainOutcome::NoRuleMatched => "no_rule_matched",
        ExplainOutcome::NoManifest => "no_manifest",
        ExplainOutcome::DetectionDisabled => "detection_disabled",
        ExplainOutcome::Unknown => "unknown",
    }
}

const fn manifest_origin_label(origin: ManifestOrigin) -> &'static str {
    match origin {
        ManifestOrigin::Package => "package",
        ManifestOrigin::ProfileOverride => "profile_override",
        ManifestOrigin::Builtin => "builtin",
        ManifestOrigin::Unknown => "unknown",
    }
}

const fn rule_outcome_label(outcome: RuleOutcome) -> &'static str {
    match outcome {
        RuleOutcome::Won => "won",
        RuleOutcome::Outranked => "outranked",
        RuleOutcome::NoMatch => "no_match",
        RuleOutcome::RegionAbsent => "region_absent",
        RuleOutcome::ComposerFactUnknown => "composer_fact_unknown",
        RuleOutcome::NeedsHeldRecord => "needs_held_record",
        RuleOutcome::AuthorityOpen => "authority_open",
        RuleOutcome::Unknown => "unknown",
    }
}

const fn suppression_label(reason: SuppressionReason) -> &'static str {
    match reason {
        SuppressionReason::SkipStateUpdate => "skip_state_update",
        SuppressionReason::ProgramStatusRecord => "program_status_record",
        SuppressionReason::Unknown => "unknown",
    }
}

/// The set manifest flags of a rule, comma-separated, or `none`.
fn flags_label(flags: RuleFlags) -> String {
    let set = [
        (flags.visible_blocker, "visible_blocker"),
        (flags.overrides_program_status, "overrides_program_status"),
        (flags.below_authority, "below_authority"),
        (flags.skip_state_update, "skip_state_update"),
    ]
    .into_iter()
    .filter_map(|(set, name)| set.then_some(name))
    .collect::<Vec<_>>();
    if set.is_empty() {
        "none".to_owned()
    } else {
        set.join(",")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_detection_previews_with_empty_regions_visible() {
        // Decoded from its wire form, so the scenario names only the fields it
        // renders.
        let result: SessionDetectionResult = serde_json::from_value(serde_json::json!({
            "session_id": "s-42",
            "supported_regions": [],
            "previews": [
                {
                    "kind": "top_non_empty_lines",
                    "region": "top_non_empty_lines(8)",
                    "text": "trust this repository"
                },
                {
                    "kind": "last_non_empty_above_prompt_box",
                    "region": "last_non_empty_above_prompt_box",
                    "text": ""
                }
            ]
        }))
        .expect("a detection result decodes");

        assert_eq!(
            render_detection_human(&result),
            "--- top_non_empty_lines(8) ---\ntrust this repository\n--- last_non_empty_above_prompt_box ---\n<empty>\n"
        );
    }
}
