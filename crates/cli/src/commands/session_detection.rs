//! `pohunek session detection`: the detector diagnostics of one session.

use protocol::{SessionDetectionParams, SessionDetectionResult, SessionId};

use super::session::{activity_label, state_source_label, terminal_text};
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
