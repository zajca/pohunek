//! The integration tests of `pohunek-cli` in one test binary, one module per
//! file. One binary links the dependency graph once instead of once per file.
//! Suites that need the daemon library live in `pohunek-cli-daemon-tests`
//! (issue #2762), so this binary links no daemon code.
//! `release_upgrade.rs` stays a test target of its own: the release evidence
//! workflow and `scripts/upgrade-test` build and run that binary on its own.

#![expect(
    clippy::duplicate_mod,
    reason = "each test module declares the support modules it uses with its own cfg and \
              lint attributes, so a test file compiles the same code here as on its own"
)]

#[path = "agent_skill.rs"]
mod agent_skill;
#[path = "assistant.rs"]
mod assistant;
#[path = "assistant_package_upgrade.rs"]
mod assistant_package_upgrade;
#[path = "assistant_setup_install.rs"]
mod assistant_setup_install;
#[path = "attach_conf_duration.rs"]
mod attach_conf_duration;
#[path = "attach_ended_refused.rs"]
mod attach_ended_refused;
#[path = "attach_liveness.rs"]
mod attach_liveness;
#[path = "attach_menu_keys.rs"]
mod attach_menu_keys;
#[path = "attach_program_status_fixture.rs"]
mod attach_program_status_fixture;
#[path = "attach_reconnect_loop.rs"]
mod attach_reconnect_loop;
#[path = "attach_stream_input.rs"]
mod attach_stream_input;
#[path = "codex_subagent_sequences.rs"]
mod codex_subagent_sequences;
#[path = "completion_dynamic.rs"]
mod completion_dynamic;
#[path = "daemon_packaging.rs"]
mod daemon_packaging;
#[path = "daemon_start_service.rs"]
mod daemon_start_service;
#[path = "detection_explain.rs"]
mod detection_explain;
#[path = "executable_trust_darwin.rs"]
mod executable_trust_darwin;
#[path = "hermes_integration.rs"]
mod hermes_integration;
#[path = "hermes_plugin_argv.rs"]
mod hermes_plugin_argv;
#[path = "hermes_plugin_suites.rs"]
mod hermes_plugin_suites;
#[path = "host_fanout_local_record.rs"]
mod host_fanout_local_record;
#[path = "host_pin_assistant.rs"]
mod host_pin_assistant;
#[path = "host_pin_attach.rs"]
mod host_pin_attach;
#[path = "host_pin_session.rs"]
mod host_pin_session;
#[path = "integration_hooks.rs"]
mod integration_hooks;
#[path = "json_usage_errors.rs"]
mod json_usage_errors;
#[path = "netbird_static_peers.rs"]
mod netbird_static_peers;
#[path = "newer_daemon.rs"]
mod newer_daemon;
#[path = "notification_lifecycle_cut.rs"]
mod notification_lifecycle_cut;
#[path = "overlay_coexistence.rs"]
mod overlay_coexistence;
#[path = "overlay_coexistence_daemon.rs"]
mod overlay_coexistence_daemon;
#[path = "overlay_config.rs"]
mod overlay_config;
#[path = "overlay_diagnostics.rs"]
mod overlay_diagnostics;
#[path = "overlay_service_daemon_port.rs"]
mod overlay_service_daemon_port;
#[path = "overlay_tailscale.rs"]
mod overlay_tailscale;
#[path = "overlay_tailscale_daemon.rs"]
mod overlay_tailscale_daemon;
#[path = "plugin_catalog_install.rs"]
mod plugin_catalog_install;
#[path = "plugin_cli.rs"]
mod plugin_cli;
#[path = "plugin_compat.rs"]
mod plugin_compat;
#[path = "plugin_index_doctor_revoked.rs"]
mod plugin_index_doctor_revoked;
#[path = "plugin_index_install.rs"]
mod plugin_index_install;
#[path = "plugin_index_n2_install.rs"]
mod plugin_index_n2_install;
#[path = "prompt_link.rs"]
mod prompt_link;
#[path = "prompt_render.rs"]
mod prompt_render;
#[path = "sandbox_setup.rs"]
mod sandbox_setup;
#[path = "sandbox_take.rs"]
mod sandbox_take;
#[path = "service_config_migration.rs"]
mod service_config_migration;
#[path = "service_launchd.rs"]
mod service_launchd;
#[path = "service_lock.rs"]
mod service_lock;
#[path = "service_lock_terminal.rs"]
mod service_lock_terminal;
#[path = "service_stage_helpers.rs"]
mod service_stage_helpers;
#[path = "service_systemd.rs"]
mod service_systemd;
#[path = "service_upgrade.rs"]
mod service_upgrade;
#[path = "service_workflow_leftovers.rs"]
mod service_workflow_leftovers;
#[path = "session_blocked_kind.rs"]
mod session_blocked_kind;
#[path = "session_condition.rs"]
mod session_condition;
#[path = "session_lifecycle_notice.rs"]
mod session_lifecycle_notice;
#[path = "session_list_all_hosts.rs"]
mod session_list_all_hosts;
#[path = "session_move.rs"]
mod session_move;
#[path = "session_move_printed.rs"]
mod session_move_printed;
#[path = "session_new_attention_isolation.rs"]
mod session_new_attention_isolation;
#[path = "session_new_cwd.rs"]
mod session_new_cwd;
#[path = "session_new_fetch_ref.rs"]
mod session_new_fetch_ref;
#[path = "session_new_hook_question.rs"]
mod session_new_hook_question;
#[path = "session_new_input_ack.rs"]
mod session_new_input_ack;
#[path = "session_new_no_repo_hooks_gate.rs"]
mod session_new_no_repo_hooks_gate;
#[path = "session_new_outcome.rs"]
mod session_new_outcome;
#[path = "session_new_request_id.rs"]
mod session_new_request_id;
#[path = "session_process_api.rs"]
mod session_process_api;
#[path = "session_recover.rs"]
mod session_recover;
#[path = "session_search_json.rs"]
mod session_search_json;
#[path = "setup_deadline_policy.rs"]
mod setup_deadline_policy;
#[path = "ssh_transport.rs"]
mod ssh_transport;
#[path = "standalone_discovery.rs"]
mod standalone_discovery;
#[path = "sync_commands_no_runtime.rs"]
mod sync_commands_no_runtime;
