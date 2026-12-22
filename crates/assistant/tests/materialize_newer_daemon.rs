//! Assistant preparation against a remote daemon of the same protocol version
//! that sends a concept type or intent this build does not know.
//!
//! A scripted trusted-TCP host answers the real `pohunek-client` transport, so
//! each outcome is what `pohunek assistant` observes: an unknown concept type
//! reaches the typed bundle-mismatch refusal instead of a decode error, and an
//! unknown intent is dropped without failing the launch.

// Rust guideline compliant 2026-10-29

use std::net::{Ipv4Addr, SocketAddr};

use pohunek_assistant::launch::{prepare_with_options, Intent, LaunchParams, PreparedLaunch};
use pohunek_assistant::{AssistantError, ConnectionOptions, HostConfig};
use pohunek_client::protocol::{
    self, method, ErrorClass, HostCapabilities, ProtocolError, Request, Response,
};
use pohunek_client::OriginSource;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;

fn capabilities() -> Value {
    serde_json::to_value(HostCapabilities {
        daemon_version: "test".to_owned(),
        protocol_version: protocol::PROTOCOL_VERSION,
        supported_agents: vec!["codex".to_owned()],
        runtimes: vec![protocol::AgentRuntime {
            agent: "codex".to_owned(),
            agent_base: None,
            available: true,
            path: None,
            version: None,
            supported: None,
            version_untested: false,
            config_home_id: None,
            display_name: None,
            audience: None,
            options: Vec::new(),
        }],
        git_available: true,
        worktree_supported: true,
        terminal_read_supported: true,
        output_read_supported: true,
        session_wait_supported: true,
        session_search_supported: false,
        session_wait_turn_supported: true,
        session_new_cwd_supported: true,
        session_new_input_ack_supported: true,
        session_new_secret_env_supported: true,
        session_new_request_id_supported: true,
        session_new_context_pin_supported: true,
        session_new_fetch_ref_supported: true,
        session_attention_isolation_supported: true,
        session_list_tree_filters_supported: true,
        session_retention_selector_supported: true,
        session_remove_tree_supported: false,
        session_loss_groups_supported: false,
        session_adopt_supported: false,
        session_screen_links_supported: false,
        project_hooks_supported: false,
        subscribe_heartbeat: None,
        package_install_commands_supported: true,
        package_install_index_supported: false,
        package_bind_profile_expected_supported: true,
        package_install_index_context_supported: false,
        package_index_apply_supported: false,
        package_create_profile_supported: true,
        package_create_profile_options_supported: true,
        package_create_profile_program_supported: true,
        package_setup_supported: true,
        package_create_preset_supported: true,
        package_remove_profile_supported: true,
        integration_agent_skill_supported: true,
        session_new_branch_source_supported: true,
        session_new_agent_options_supported: true,
        host_hooks: None,
        runtime_api: None,
        runtime_features: Vec::new(),
        session_new_skip_repo_hooks_supported: false,
        session_claim_ownership_supported: false,
        attach_default_ownership: None,
        session_new_sandbox_supported: false,
    })
    .expect("serialize the capability snapshot")
}

/// The `assistant.materialize` result of a daemon whose bundle holds `concepts`
/// under `content_hash`.
fn materialize_result(content_hash: &str, concepts: &Value) -> Value {
    materialize_result_with_contract(content_hash, concepts, PROMPT_CONTRACT)
}

/// A valid prompt contract: one safety rule and one navigation step.
const PROMPT_CONTRACT: &str =
    "## Safety\n- Never run destructive commands.\n\n## Navigation\n- Read the index first.\n";

fn materialize_result_with_contract(
    content_hash: &str,
    concepts: &Value,
    prompt_contract: &str,
) -> Value {
    json!({
        "bundle_path": "/remote/bundle",
        "snapshot_path": "/remote/snapshot.json",
        "version": "1.0.0",
        "content_hash": content_hash,
        "concepts": concepts,
        "prompt_contract": prompt_contract,
    })
}

fn concept(kind: &str, id: &str, intents: &Value) -> Value {
    json!({
        "type": kind,
        "id": id,
        "title": id,
        "description": format!("{id} description"),
        "intents": intents,
    })
}

/// Accepts connections until aborted and serves each one.
async fn serve(listener: TcpListener, materialize: Value) {
    loop {
        let (stream, _) = listener.accept().await.expect("accept the client");
        tokio::spawn(serve_connection(stream, materialize.clone()));
    }
}

/// Serves one connection: health and capability probes, and `materialize`.
async fn serve_connection(stream: tokio::net::TcpStream, materialize: Value) {
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.expect("read a request") == 0 {
            return;
        }
        let request: Request = serde_json::from_str(line.trim_end()).expect("parse a request");
        let response = match request.method() {
            method::DAEMON_HEALTH => Response::ok(
                protocol::PROTOCOL_VERSION,
                request.id(),
                json!({
                    "status": "ok",
                    "daemon_version": "test",
                    "protocol_version": protocol::PROTOCOL_VERSION.get(),
                }),
            ),
            method::HOST_INSPECT => {
                Response::ok(protocol::PROTOCOL_VERSION, request.id(), capabilities())
            }
            method::ASSISTANT_MATERIALIZE => Response::ok(
                protocol::PROTOCOL_VERSION,
                request.id(),
                materialize.clone(),
            ),
            other => Response::err(
                protocol::PROTOCOL_VERSION,
                request.id(),
                ProtocolError::new(
                    ErrorClass::Daemon,
                    "method_not_found",
                    format!("the fixture does not serve {other}"),
                    None,
                ),
            ),
        }
        .expect("valid fixture response");
        let line = serde_json::to_string(&response).expect("serialize the response");
        reader
            .get_mut()
            .write_all(format!("{line}\n").as_bytes())
            .await
            .expect("write the response");
    }
}

async fn prepare_against(materialize: Value) -> Result<PreparedLaunch, AssistantError> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind the fixture host");
    let address: SocketAddr = listener.local_addr().expect("fixture address");
    let server = tokio::spawn(serve(listener, materialize));

    let result = prepare_with_options(
        &HostConfig::tcp("newer-host", address),
        LaunchParams {
            intent: Intent::Help,
            request: None,
            agent: Some("codex".to_owned()),
            project: Some("demo".to_owned()),
            repo: None,
            branch: None,
            base_branch: None,
            branch_source: None,
            on_diverged: None,
            cols: 80,
            rows: 24,
            no_snapshot: true,
            auto_started_daemon: false,
            request_id: None,
            workdir: None,
        },
        ConnectionOptions {
            origin_source: OriginSource::Omitted,
            ..ConnectionOptions::default()
        },
    )
    .await;
    server.abort();
    result
}

#[tokio::test]
async fn a_concept_type_from_a_newer_daemon_does_not_fail_the_launch() {
    let prepared = prepare_against(materialize_result(
        "sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        &json!([concept(
            "a_type_from_a_newer_daemon",
            "newer",
            &json!(["help"])
        )]),
    ))
    .await
    .expect("the launch prepares past an unknown concept type");

    assert!(prepared.prompt.contains("- newer —"), "{}", prepared.prompt);
}

#[tokio::test]
async fn a_daemon_that_sends_no_prompt_contract_is_named_outdated() {
    let result = prepare_against(materialize_result_with_contract(
        "sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        &json!([]),
        "",
    ))
    .await;

    let Err(AssistantError::Protocol(error)) = result else {
        panic!("expected the typed outdated-daemon refusal, got {result:?}");
    };
    assert_eq!(error.code, "assistant_daemon_outdated", "{error:?}");
}

#[tokio::test]
async fn a_concept_intent_from_a_newer_daemon_is_dropped_without_failing_the_launch() {
    let prepared = prepare_against(materialize_result(
        "sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        &json!([
            concept(
                "guide",
                "kept",
                &json!(["help", "an_intent_from_a_newer_daemon"])
            ),
            concept(
                "guide",
                "dropped",
                &json!(["an_intent_from_a_newer_daemon"])
            ),
        ]),
    ))
    .await
    .expect("the launch prepares past an unknown intent");

    assert!(
        prepared.prompt.contains("- kept —"),
        "a concept that keeps the requested intent is listed: {}",
        prepared.prompt
    );
    assert!(
        !prepared.prompt.contains("- dropped —"),
        "a concept left with no known intent is not listed for it: {}",
        prepared.prompt
    );
}
