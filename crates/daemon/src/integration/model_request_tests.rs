//! Tests of the Codex model-request hook registration.

// Rust guideline compliant 2026-12-05

use std::fs;

use serde_json::{json, Value};

use super::{POST_ACTION, POST_EVENT, PRE_ACTION, PRE_EVENT, PRE_TRUST_EVENT};
use crate::integration::tests::{explicit_status, read_json, scoped_dir};
use crate::integration::{
    codex_hook_trust_key, hook_command, install_codex, HOOK_TIMEOUT_SECS, SESSION_START_EVENT,
    STATE_HOOK_INSTALL_NAME,
};
use protocol::RuntimeRef;

/// The model-request hooks fire on every request, and Codex awaits a
/// synchronous `PreModelRequest` hook and holds tool dispatch for a
/// synchronous `PostModelRequest` one, so both are registered async and
/// trusted under the hash of an async handler. A synchronous registration is
/// not the managed one.
#[test]
fn codex_model_request_hooks_install_async_and_a_sync_registration_is_not_current() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let codex = scoped_dir("status-codex-async-model-request");
    install_codex(&codex).expect("install Codex fixture");
    let hooks_path = codex.join("hooks.json");
    let state_path = codex.join(STATE_HOOK_INSTALL_NAME);
    let hooks = read_json(&hooks_path);
    for (event, action) in [(PRE_EVENT, PRE_ACTION), (POST_EVENT, POST_ACTION)] {
        assert_eq!(
            hooks["hooks"][event][0]["hooks"][0],
            json!({
                "type": "command",
                "command": hook_command(&state_path, action),
                "timeout": HOOK_TIMEOUT_SECS,
                "async": true,
            }),
            "{event}"
        );
    }
    assert!(
        hooks["hooks"][SESSION_START_EVENT][0]["hooks"][0]
            .get("async")
            .is_none(),
        "the other managed hooks stay synchronous"
    );
    assert_eq!(
        explicit_status(&codex, RuntimeRef::codex()).state,
        protocol::IntegrationInstallState::Current
    );

    // The trust record holds the hash of an async handler, spelled out here as
    // the canonical identity Codex normalizes.
    let command = hook_command(&state_path, PRE_ACTION);
    let identity = format!(
        "{{\"event_name\":\"pre_model_request\",\"hooks\":[{{\"async\":true,\"command\":{},\"timeout\":{HOOK_TIMEOUT_SECS},\"type\":\"command\"}}]}}",
        Value::from(command.as_str()),
    );
    let expected = format!(
        "sha256:{:x}",
        <sha2::Sha256 as sha2::Digest>::digest(identity.as_bytes())
    );
    let trust_key = codex_hook_trust_key(&hooks_path, PRE_TRUST_EVENT, 0, 0);
    let config: toml::Value =
        toml::from_str(&fs::read_to_string(codex.join("config.toml")).expect("read config.toml"))
            .expect("parse config.toml");
    assert_eq!(
        config["hooks"]["state"][trust_key.as_str()]["trusted_hash"].as_str(),
        Some(expected.as_str())
    );

    let mut sync_hooks = hooks;
    sync_hooks["hooks"][PRE_EVENT][0]["hooks"][0]
        .as_object_mut()
        .expect("managed handler")
        .remove("async");
    fs::write(
        &hooks_path,
        serde_json::to_vec_pretty(&sync_hooks).expect("serialize sync fixture"),
    )
    .expect("write sync fixture");
    let report = explicit_status(&codex, RuntimeRef::codex());
    assert_eq!(report.state, protocol::IntegrationInstallState::Outdated);
    assert!(report
        .warnings
        .iter()
        .any(|warning| warning.contains("Codex PreModelRequest registration")));
}
