//! The `explain` section of a `session.detection` result.
//!
//! The section is additive on protocol 5: a result from an older daemon has
//! none, a newer daemon's unknown enum values decode through the tolerant
//! entry point, and the keys it adds to a result are the wire contract below.
//! Every assertion reads JSON, so the scenario states the contract rather than
//! the Rust types.

// Rust guideline compliant 2026-12-10

use protocol::{tolerant, SessionDetectionResult};
use serde_json::{json, Value};

const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn explained_result() -> Value {
    json!({
        "session_id": "s-42",
        "supported_regions": ["osc_title"],
        "previews": [],
        "explain": {
            "activity": "idle",
            "manifest": {"origin": "profile_override", "digest": DIGEST, "rule_count": 2},
            "outcome": "rule_suppressed",
            "winner": {
                "rule_id": "viewer",
                "priority": 990,
                "region": "bottom_lines(11)",
                "state": "working",
                "flags": {
                    "visible_blocker": false,
                    "overrides_program_status": false,
                    "below_authority": false,
                    "skip_state_update": true
                }
            },
            "suppression": {"reason": "skip_state_update", "rule_id": "viewer"},
            "pending": {
                "activity": "blocked",
                "source": "screen",
                "confirmations": 2,
                "required_confirmations": 3,
                "first_seen_age_ms": 250,
                "startup_grace_remaining_ms": 0
            },
            "rules": [
                {"rule_id": "viewer", "priority": 990, "region": "bottom_lines(11)", "outcome": "won"},
                {"rule_id": "prompt", "priority": 300, "region": "whole_recent", "outcome": "outranked"}
            ]
        }
    })
}

/// The exact wire shape: every key and enum spelling round-trips.
#[test]
fn exact_wire_shape_round_trips() {
    let wire = explained_result();
    let result: SessionDetectionResult =
        serde_json::from_value(wire.clone()).expect("an explained result decodes");
    assert_eq!(
        serde_json::to_value(&result).expect("the result serializes"),
        wire
    );
}

/// A result from a daemon that predates the section decodes without it and
/// writes none back.
#[test]
fn an_older_result_decodes_without_explain() {
    let older = json!({"session_id": "s-42", "supported_regions": [], "previews": []});
    let result: SessionDetectionResult =
        serde_json::from_value(older.clone()).expect("an older result decodes");
    let written = serde_json::to_value(&result).expect("the result serializes");
    assert_eq!(written, older);
    assert!(written.get("explain").is_none());
}

/// The values a newer daemon adds decode through the tolerant entry point and
/// are written back as `unknown`; a plain decode refuses them.
#[test]
fn unknown_enum_values_decode_tolerantly() {
    let mut wire = explained_result();
    wire["explain"]["outcome"] = json!("a_future_outcome");
    wire["explain"]["manifest"]["origin"] = json!("a_future_origin");
    wire["explain"]["rules"][0]["outcome"] = json!("a_future_rule_outcome");
    wire["explain"]["suppression"]["reason"] = json!("a_future_reason");

    let result: SessionDetectionResult =
        tolerant::from_value(wire.clone()).expect("a newer result decodes tolerantly");
    let written = serde_json::to_value(&result).expect("the result serializes");
    assert_eq!(written["explain"]["outcome"], "unknown");
    assert_eq!(written["explain"]["manifest"]["origin"], "unknown");
    assert_eq!(written["explain"]["rules"][0]["outcome"], "unknown");
    assert_eq!(written["explain"]["suppression"]["reason"], "unknown");

    serde_json::from_value::<SessionDetectionResult>(wire)
        .expect_err("a plain decode refuses an unknown enum value");
}
