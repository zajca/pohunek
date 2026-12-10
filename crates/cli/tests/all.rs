//! The integration tests of `pohunek-cli` in one test binary, one module per
//! file. One binary links the dependency graph once instead of once per file.
//! `release_consumer.rs` and `release_upgrade.rs` stay test targets of their
//! own: the release evidence workflow and `scripts/upgrade-test` build and run
//! those binaries on their own. `session_owner_death.rs` stays one too: its
//! scenarios re-run this binary as a child that is killed, so that child must
//! stay small.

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
#[path = "attach_program_status.rs"]
mod attach_program_status;
#[path = "attach_program_status_fixture.rs"]
mod attach_program_status_fixture;
#[path = "attach_reconnect_loop.rs"]
mod attach_reconnect_loop;
#[path = "attach_resume_report.rs"]
mod attach_resume_report;
#[path = "attach_stream_input.rs"]
mod attach_stream_input;
#[path = "attach_synchronized_repaint.rs"]
mod attach_synchronized_repaint;
#[path = "claude_package.rs"]
mod claude_package;
#[path = "codex_package.rs"]
mod codex_package;
#[path = "codex_subagent_sequences.rs"]
mod codex_subagent_sequences;
#[path = "codex_version_probe.rs"]
mod codex_version_probe;
#[path = "completion_dynamic.rs"]
mod completion_dynamic;
#[path = "daemon_packaging.rs"]
mod daemon_packaging;
#[path = "daemon_start_service.rs"]
mod daemon_start_service;
#[path = "detection_explain.rs"]
mod detection_explain;
#[path = "doctor_worker_compat.rs"]
mod doctor_worker_compat;
#[path = "executable_trust_darwin.rs"]
mod executable_trust_darwin;
#[path = "hermes_integration.rs"]
mod hermes_integration;
#[path = "hermes_package.rs"]
mod hermes_package;
#[path = "hermes_plugin_argv.rs"]
mod hermes_plugin_argv;
#[path = "hermes_plugin_suites.rs"]
mod hermes_plugin_suites;
#[path = "host_command.rs"]
mod host_command;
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
#[path = "notifications_list_paging.rs"]
mod notifications_list_paging;
#[path = "notifications_watch.rs"]
mod notifications_watch;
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
#[path = "pi_frame_properties.rs"]
mod pi_frame_properties;
#[path = "pi_package.rs"]
mod pi_package;
#[path = "plugin_catalog_install.rs"]
mod plugin_catalog_install;
#[path = "plugin_cli.rs"]
mod plugin_cli;
#[path = "plugin_compat.rs"]
mod plugin_compat;
#[path = "plugin_daemon.rs"]
mod plugin_daemon;
#[path = "plugin_index_install.rs"]
mod plugin_index_install;
#[path = "plugin_profile_create.rs"]
mod plugin_profile_create;
#[path = "plugin_profile_create_presets.rs"]
mod plugin_profile_create_presets;
#[path = "plugin_profile_fold.rs"]
mod plugin_profile_fold;
#[path = "plugin_profile_list_audience.rs"]
mod plugin_profile_list_audience;
#[path = "plugin_profile_rm.rs"]
mod plugin_profile_rm;
#[path = "plugin_run.rs"]
mod plugin_run;
#[path = "project_actions_bounds.rs"]
mod project_actions_bounds;
#[path = "project_list_paging.rs"]
mod project_list_paging;
#[path = "prompt_link.rs"]
mod prompt_link;
#[path = "prompt_render.rs"]
mod prompt_render;
#[path = "retention_selector.rs"]
mod retention_selector;
#[path = "service_config_migration.rs"]
mod service_config_migration;
#[path = "service_launchd.rs"]
mod service_launchd;
#[path = "service_lock.rs"]
mod service_lock;
#[path = "service_lock_terminal.rs"]
mod service_lock_terminal;
#[path = "service_preflight.rs"]
mod service_preflight;
#[path = "service_systemd.rs"]
mod service_systemd;
#[path = "service_upgrade.rs"]
mod service_upgrade;
#[path = "service_workflow_leftovers.rs"]
mod service_workflow_leftovers;
#[path = "session_background.rs"]
mod session_background;
#[path = "session_background_work.rs"]
mod session_background_work;
#[path = "session_blocked_kind.rs"]
mod session_blocked_kind;
#[path = "session_condition.rs"]
mod session_condition;
#[path = "session_lifecycle_notice.rs"]
mod session_lifecycle_notice;
#[path = "session_list_all_hosts.rs"]
mod session_list_all_hosts;
#[path = "session_list_paging.rs"]
mod session_list_paging;
#[path = "session_metadata_filters.rs"]
mod session_metadata_filters;
#[path = "session_new_agent_options.rs"]
mod session_new_agent_options;
#[path = "session_new_attention_isolation.rs"]
mod session_new_attention_isolation;
#[path = "session_new_cwd.rs"]
mod session_new_cwd;
#[path = "session_new_fetch_ref.rs"]
mod session_new_fetch_ref;
#[path = "session_new_input_ack.rs"]
mod session_new_input_ack;
#[path = "session_new_no_repo_hooks.rs"]
mod session_new_no_repo_hooks;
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
#[path = "session_rights.rs"]
mod session_rights;
#[path = "session_search_json.rs"]
mod session_search_json;
#[path = "session_spawned_by.rs"]
mod session_spawned_by;
#[path = "session_tree.rs"]
mod session_tree;
#[path = "session_wait_turn.rs"]
mod session_wait_turn;
#[path = "setup_deadline_policy.rs"]
mod setup_deadline_policy;
#[path = "setup_host.rs"]
mod setup_host;
#[path = "setup_host_native.rs"]
mod setup_host_native;
#[path = "ssh_transport.rs"]
mod ssh_transport;
#[path = "standalone_discovery.rs"]
mod standalone_discovery;
#[path = "sync_commands_no_runtime.rs"]
mod sync_commands_no_runtime;
