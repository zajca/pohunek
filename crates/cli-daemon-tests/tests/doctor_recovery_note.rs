//! `pohunek doctor` coverage of the per-profile `[recovery_note]` template.
//!
//! A profile template overrides the host one for its sessions, so an unknown
//! variable there costs every resumed session of that profile its note; the
//! check has to name it the way it names a host template.

// Rust guideline compliant 2026-12-11

#![cfg(unix)]

use serde_json::Value;

#[path = "../../daemon/tests/support/official_runtimes.rs"]
mod official_runtimes;
#[path = "support/plugin_harness.rs"]
mod plugin_harness;

use plugin_harness::Harness;

/// A shell profile carrying `note` as its `[recovery_note]` table.
fn note_profile(note: &str) -> String {
    format!("base = \"shell\"\nargs = [\"-c\", \"exec sleep 30\"]\n[recovery_note]\n{note}\n")
}

/// The doctor check named `name`.
fn check<'a>(document: &'a Value, name: &str) -> &'a Value {
    document["ok"]["checks"]
        .as_array()
        .expect("doctor checks")
        .iter()
        .find(|check| check["name"] == name)
        .unwrap_or_else(|| panic!("doctor contains {name}: {document}"))
}

/// A profile template that names a variable no value provides is reported, and
/// the report names the profile it came from without echoing a rendered note.
#[tokio::test]
async fn doctor_reports_an_unknown_recovery_note_variable_of_a_profile() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let harness = Harness::start().await;
    harness.profile(
        "bad-note",
        &note_profile("template = \"lost at ${not_a_variable}\""),
    );

    let json = harness.run(&["doctor", "--json"]).await;
    let document: Value = serde_json::from_slice(&json.stdout).expect("doctor JSON");
    let reported = check(&document, "recovery_note_template");
    assert_eq!(reported["status"], "warn", "{document}");
    let detail = reported["detail"].as_str().unwrap_or_default();
    assert!(
        detail.contains("the profile bad-note"),
        "the report names the profile: {detail}",
    );
    assert!(
        detail.contains("${not_a_variable}"),
        "the report names the unknown variable: {detail}",
    );
    assert!(
        !detail.contains("lost at"),
        "the report never echoes the rendered note: {detail}",
    );

    // The same profile with a known variable turns the check green, so the
    // warning belongs to the template and not to the profile's existence.
    harness.profile(
        "bad-note",
        &note_profile("template = \"lost at ${loss_detected_at}\""),
    );
    let json = harness.run(&["doctor", "--json"]).await;
    let document: Value = serde_json::from_slice(&json.stdout).expect("doctor JSON");
    let reported = check(&document, "recovery_note_template");
    assert_eq!(reported["status"], "ok", "{document}");
    harness.stop().await;
}
