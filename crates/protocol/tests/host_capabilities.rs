//! Wire shape of `host.inspect` capabilities.
//!
//! A capability flag is the daemon's promise that a method or an option
//! exists. The shape is asserted here, apart from the other control-protocol
//! round-trips, because it holds one case per flag.

// Rust guideline compliant 2026-12-14

use protocol::{
    AgentRuntime, AttachOwnership, HostCapabilities, PackageTrust, RuntimeRef, PROTOCOL_VERSION,
};
use serde_json::json;

/// Round-trips `value` through the newline-delimited wire form.
fn line_roundtrip<T>(value: &T) -> T
where
    T: serde::Serialize + serde::de::DeserializeOwned,
{
    let line = serde_json::to_string(value).expect("serialize");
    assert!(
        !line.contains('\n'),
        "wire form must be a single line (newline-delimited framing): {line}"
    );
    serde_json::from_str(&line).expect("deserialize")
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one test asserts the wire shape of every host capability flag"
)]
fn host_capabilities_json_shape_roundtrips() {
    let caps = HostCapabilities {
        daemon_version: "0.1.0".to_owned(),
        protocol_version: PROTOCOL_VERSION,
        supported_agents: ["shell", "codex", "claude", "hermes"]
            .map(str::to_owned)
            .to_vec(),
        runtimes: vec![
            AgentRuntime {
                agent: "shell".to_owned(),
                agent_base: Some(RuntimeRef::shell()),
                available: true,
                path: None,
                version: None,
                supported: None,
                version_untested: false,
                config_home_id: None,
                display_name: None,
                audience: None,
                options: Vec::new(),
            },
            AgentRuntime {
                agent: "codex".to_owned(),
                agent_base: Some(RuntimeRef::codex()),
                available: true,
                path: Some("/usr/local/bin/codex".to_owned()),
                version: None,
                supported: None,
                version_untested: false,
                config_home_id: None,
                display_name: None,
                audience: None,
                options: Vec::new(),
            },
            AgentRuntime {
                agent: "claude".to_owned(),
                agent_base: Some(RuntimeRef::claude()),
                available: false,
                path: None,
                version: None,
                supported: None,
                version_untested: false,
                config_home_id: None,
                display_name: None,
                audience: None,
                options: Vec::new(),
            },
            AgentRuntime {
                agent: "hermes".to_owned(),
                agent_base: Some(RuntimeRef::hermes()),
                available: true,
                path: Some("/usr/local/bin/hermes".to_owned()),
                version: Some("0.20.0".to_owned()),
                supported: Some(true),
                version_untested: false,
                config_home_id: None,
                display_name: None,
                audience: None,
                options: Vec::new(),
            },
        ],
        git_available: true,
        worktree_supported: true,
        terminal_read_supported: true,
        output_read_supported: true,
        session_wait_supported: true,
        session_search_supported: true,
        session_wait_turn_supported: true,
        session_new_cwd_supported: true,
        session_new_input_ack_supported: true,
        session_new_secret_env_supported: true,
        session_new_request_id_supported: true,
        session_new_context_pin_supported: true,
        session_new_fetch_ref_supported: true,
        session_new_agent_options_supported: true,
        session_attention_isolation_supported: true,
        session_list_tree_filters_supported: true,
        session_retention_selector_supported: true,
        session_remove_tree_supported: false,
        session_loss_groups_supported: false,
        session_adopt_supported: false,
        session_screen_links_supported: false,
        project_hooks_supported: false,
        subscribe_heartbeat: None,
        session_new_branch_source_supported: true,
        package_install_commands_supported: true,
        package_install_index_supported: false,
        package_bind_profile_expected_supported: true,
        package_install_index_context_supported: false,
        package_create_profile_supported: true,
        package_create_profile_options_supported: true,
        package_create_preset_supported: true,
        package_remove_profile_supported: true,
        integration_agent_skill_supported: true,
        package_index_apply_supported: true,
        package_setup_supported: true,
        package_create_profile_program_supported: true,
        host_hooks: None,
        runtime_api: Some(1),
        runtime_features: vec!["launch-env-v1".to_owned()],
        session_new_skip_repo_hooks_supported: false,
        session_claim_ownership_supported: true,
        attach_default_ownership: Some(AttachOwnership::Take),
        session_new_sandbox_supported: false,
    };

    let value = serde_json::to_value(&caps).expect("serialize host capabilities");
    assert_eq!(
        value,
        json!({
            "daemon_version": "0.1.0",
            "protocol_version": PROTOCOL_VERSION,
            "supported_agents": ["shell", "codex", "claude", "hermes"],
            "runtimes": [
                { "agent": "shell", "agent_base": "shell", "available": true },
                { "agent": "codex", "agent_base": "codex", "available": true, "path": "/usr/local/bin/codex" },
                { "agent": "claude", "agent_base": "claude", "available": false },
                {
                    "agent": "hermes",
                    "agent_base": "hermes",
                    "available": true,
                    "path": "/usr/local/bin/hermes",
                    "version": "0.20.0",
                    "supported": true
                }
            ],
            "git_available": true,
            "worktree_supported": true,
            "terminal_read_supported": true,
            "output_read_supported": true,
            "session_wait_supported": true,
            "session_search_supported": true,
            "session_wait_turn_supported": true,
            "session_new_cwd_supported": true,
            "session_new_branch_source_supported": true,
            "session_new_input_ack_supported": true,
            "session_new_secret_env_supported": true,
            "session_new_request_id_supported": true,
            "session_new_context_pin_supported": true,
            "session_new_fetch_ref_supported": true,
            "session_new_agent_options_supported": true,
            "session_attention_isolation_supported": true,
            "session_list_tree_filters_supported": true,
            "session_retention_selector_supported": true,
            "package_install_commands_supported": true,
            "package_bind_profile_expected_supported": true,
            "package_create_profile_supported": true,
            "package_create_profile_options_supported": true,
            "package_create_preset_supported": true,
            "package_remove_profile_supported": true,
            "integration_agent_skill_supported": true,
            "package_index_apply_supported": true,
            "package_setup_supported": true,
            "package_create_profile_program_supported": true,
            "session_claim_ownership_supported": true,
            "attach_default_ownership": "take",
            "runtime_api": 1,
            "runtime_features": ["launch-env-v1"]
        })
    );

    assert_eq!(line_roundtrip(&caps), caps);
}

#[test]
fn the_index_install_flag_is_on_the_wire_only_when_true() {
    let mut caps: HostCapabilities = serde_json::from_value(json!({
        "daemon_version": "0.1.0",
        "protocol_version": PROTOCOL_VERSION,
        "supported_agents": [],
        "runtimes": [],
        "git_available": false,
        "worktree_supported": false,
        "terminal_read_supported": false,
        "output_read_supported": false,
        "session_wait_supported": false
    }))
    .expect("a host that predates the flag decodes");
    assert!(!caps.package_install_index_supported);
    let value = serde_json::to_value(&caps).expect("serialize host capabilities");
    assert!(value.get("package_install_index_supported").is_none());

    caps.package_install_index_supported = true;
    let value = serde_json::to_value(&caps).expect("serialize host capabilities");
    assert_eq!(value["package_install_index_supported"], json!(true));
    assert_eq!(line_roundtrip(&caps), caps);
}

/// The context-index flag is additive: a host that predates it decodes as
/// `false`, `false` is omitted on the wire, and `true` is serialized.
#[test]
fn the_context_index_flag_is_additive() {
    let mut caps: HostCapabilities = serde_json::from_value(json!({
        "daemon_version": "0.1.0",
        "protocol_version": PROTOCOL_VERSION,
        "supported_agents": [],
        "runtimes": [],
        "git_available": false,
        "worktree_supported": false,
        "terminal_read_supported": false,
        "output_read_supported": false,
        "session_wait_supported": false,
        "package_install_index_supported": true
    }))
    .expect("a host that predates the context flag decodes");
    assert!(caps.package_install_index_supported);
    assert!(!caps.package_install_index_context_supported);
    let value = serde_json::to_value(&caps).expect("serialize host capabilities");
    assert!(value
        .get("package_install_index_context_supported")
        .is_none());

    caps.package_install_index_context_supported = true;
    let value = serde_json::to_value(&caps).expect("serialize host capabilities");
    assert_eq!(
        value["package_install_index_context_supported"],
        json!(true)
    );
    assert_eq!(line_roundtrip(&caps), caps);
}

#[test]
fn the_index_trust_kind_is_tagged_and_strict() {
    let trust = PackageTrust::Index {
        index_path: "/var/index.json".to_owned(),
    };
    let value = serde_json::to_value(&trust).expect("serialize the trust");
    assert_eq!(
        value,
        json!({ "kind": "index", "index_path": "/var/index.json" })
    );
    assert_eq!(line_roundtrip(&trust), trust);
    serde_json::from_value::<PackageTrust>(
        json!({ "kind": "index", "index_path": "/i", "extra": 1 }),
    )
    .expect_err("an unknown field is refused");
}
