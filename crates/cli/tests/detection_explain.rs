//! `pohunek session detection` against a scripted daemon that answers with an
//! `explain` object. The human output names the manifest, the outcome, the
//! winner, any suppression or pending candidate and every rule; `--json`
//! passes the object through unchanged; a result without `explain` (an older
//! daemon) renders exactly the evidence header and the region previews.
//!
//! The fixtures are `serde_json::Value`s, so the scenarios build against a tree
//! without the explain types and fail on its output rather than on a compile.

#![cfg(unix)]

use protocol::Request;
use serde_json::{json, Value};

use crate::newer_daemon::run_against_scripted_daemon;

/// The session the daemon lists for the target `s-1`.
fn session() -> Value {
    json!({
        "id": "s-1",
        "agent": "shell",
        "agent_base": "shell",
        "cwd": "/workspace/project",
        "pid": 4242,
        "cols": 120,
        "rows": 40,
        "state": "running",
        "state_source": "process",
        "created_at": "2026-06-17T10:00:00Z",
        "updated_at": "2026-06-17T10:01:00Z",
    })
}

/// Answers `session.list` with [`session`] and `session.detection` with `detection`.
fn detection_daemon(
    detection: Value,
) -> impl Fn(&Request) -> Option<Result<Value, String>> + Send + Sync + 'static {
    move |request| match request.method() {
        protocol::method::SESSION_LIST => Some(Ok(json!([session()]))),
        protocol::method::SESSION_DETECTION => Some(Ok(detection.clone())),
        _ => None,
    }
}

/// The evidence header and one region preview, shared by the scenarios.
fn evidence_and_previews() -> Value {
    json!({
        "session_id": "s-1",
        "supported_regions": [],
        "previews": [{
            "kind": "top_non_empty_lines",
            "region": "top_non_empty_lines(8)",
            "text": "trust this repository",
        }],
        "status": {
            "state_source": "screen",
            "probe_answered": true,
            "record_present": false,
            "gate": {"declared": true, "open": true, "reason": "at_or_above"},
            "last_evidence_age_ms": 400,
        },
    })
}

/// A result whose `explain` names a matched winner, a pending candidate and
/// three rule outcomes. The winner's rule id carries an escape sequence that
/// the human output must neutralize.
fn explained_detection() -> Value {
    let mut detection = evidence_and_previews();
    detection["explain"] = json!({
        "activity": "blocked",
        "manifest": {
            "origin": "package",
            "digest": "sha256:0123456789abcdef0123456789abcdef",
            "rule_count": 2,
        },
        "outcome": "rule_matched",
        "winner": {
            "rule_id": "trust\u{1b}[31mprompt",
            "priority": 10,
            "region": "osc_title",
            "state": "blocked",
            "flags": {
                "visible_blocker": true,
                "overrides_program_status": false,
                "below_authority": false,
                "skip_state_update": false,
            },
        },
        "pending": {
            "activity": "idle",
            "source": "screen",
            "confirmations": 1,
            "required_confirmations": 2,
            "first_seen_age_ms": 1200,
            "startup_grace_remaining_ms": 0,
        },
        "rules": [
            {
                "rule_id": "trust\u{1b}[31mprompt",
                "priority": 10,
                "region": "osc_title",
                "outcome": "won",
            },
            {
                "rule_id": "screen_idle",
                "priority": 5,
                "region": "prompt_box_body",
                "outcome": "outranked",
            },
            {
                "rule_id": "gone",
                "priority": 1,
                "region": "program_status",
                "outcome": "region_absent",
            },
        ],
    });
    detection
}

#[test]
fn the_explain_block_names_the_manifest_outcome_winner_pending_and_rules() {
    let output = run_against_scripted_daemon(
        &["session", "detection", "s-1"],
        detection_daemon(explained_detection()),
    );

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    for line in [
        "explain: rule_matched",
        "  manifest: package digest 0123456789ab, 2 rules",
        "  activity: blocked",
        "  winner: trust\\u{1b}[31mprompt (priority 10, region osc_title, state blocked, flags visible_blocker)",
        "  pending: idle from screen, confirmations 1/2, first seen 1200 ms ago",
        "  rule: trust\\u{1b}[31mprompt (priority 10, region osc_title): won",
        "  rule: screen_idle (priority 5, region prompt_box_body): outranked",
        "  rule: gone (priority 1, region program_status): region_absent",
    ] {
        assert!(text.contains(line), "{line:?} missing from:\n{text}");
    }
    assert!(
        !text.contains('\u{1b}'),
        "a control character from a rule id reached the output: {text:?}"
    );
    let evidence = text.find("last evidence: ").expect("evidence header");
    let explain = text.find("explain: ").expect("explain block");
    let preview = text
        .find("--- top_non_empty_lines(8) ---")
        .expect("region preview");
    assert!(
        evidence < explain && explain < preview,
        "the explain block sits between the evidence header and the previews:\n{text}"
    );
}

#[test]
fn json_passes_the_explain_object_through_unchanged() {
    let detection = explained_detection();
    let output = run_against_scripted_daemon(
        &["session", "detection", "s-1", "--json"],
        detection_daemon(detection.clone()),
    );

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let document: Value = serde_json::from_slice(&output.stdout).expect("one JSON document");
    assert_eq!(
        document["ok"]["explain"], detection["explain"],
        "{document}"
    );
}

#[test]
fn a_suppressed_explain_names_the_suppression_and_no_winner() {
    let mut detection = evidence_and_previews();
    detection["explain"] = json!({
        "manifest": {"origin": "builtin", "digest": "sha256:abc", "rule_count": 1},
        "outcome": "rule_suppressed",
        "suppression": {"reason": "skip_state_update", "rule_id": "quiet_rule"},
        "rules": [{
            "rule_id": "quiet_rule",
            "priority": 3,
            "region": "osc_title",
            "outcome": "outranked",
        }],
    });
    let output = run_against_scripted_daemon(
        &["session", "detection", "s-1"],
        detection_daemon(detection),
    );

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    for line in [
        "explain: rule_suppressed",
        "  manifest: builtin digest abc, 1 rules",
        "  suppression: skip_state_update (rule quiet_rule)",
        "  rule: quiet_rule (priority 3, region osc_title): outranked",
    ] {
        assert!(text.contains(line), "{line:?} missing from:\n{text}");
    }
    assert!(!text.contains("  winner:"), "{text}");
    assert!(!text.contains("  pending:"), "{text}");
}

#[test]
fn a_result_without_explain_renders_exactly_the_evidence_and_previews() {
    let output = run_against_scripted_daemon(
        &["session", "detection", "s-1"],
        detection_daemon(evidence_and_previews()),
    );

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "state_source: screen\nprogram status: absent\ngate: open (at_or_above)\nprobe: answered\nlast evidence: 400 ms ago\nfallback: none\n--- top_non_empty_lines(8) ---\ntrust this repository\n",
    );
}
