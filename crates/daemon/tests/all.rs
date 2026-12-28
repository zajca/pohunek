//! The integration tests of `pohunek-daemon` in one test binary, one module per
//! file. One binary links the dependency graph once instead of once per file,
//! and every test keeps the module path of the file it lives in, so a review
//! finds a test where it always lived.

#![expect(
    clippy::duplicate_mod,
    reason = "each test module declares the support modules it uses with its own cfg and \
              lint attributes, so a test file compiles the same code here as on its own"
)]

// The fixture processes of these tests re-run this binary and select the
// holding test by the crate-root name `hold_image::hold`
// (`pohunek_test_support::hold::ARGUMENTS`), so the image is declared once here
// and not in the module that starts the holder.
pohunek_test_support::hold_image!();

#[path = "assistant_package.rs"]
mod assistant_package;
#[path = "attach_resume_after_restart.rs"]
mod attach_resume_after_restart;
#[path = "catalog_anchor_ancestor.rs"]
mod catalog_anchor_ancestor;
#[path = "codex_program_status_session.rs"]
mod codex_program_status_session;
#[path = "composer_absent.rs"]
mod composer_absent;
#[path = "control_connection_deadlock.rs"]
mod control_connection_deadlock;
#[path = "detection_explain_session.rs"]
mod detection_explain_session;
#[path = "ensure_runtimes.rs"]
mod ensure_runtimes;
#[path = "forced_close_stop.rs"]
mod forced_close_stop;
#[path = "forwarded_identity.rs"]
mod forwarded_identity;
#[path = "frozen_worker_stop.rs"]
mod frozen_worker_stop;
#[path = "health_socket.rs"]
mod health_socket;
#[path = "hook_permission_transport.rs"]
mod hook_permission_transport;
#[path = "hook_takeover.rs"]
mod hook_takeover;
#[path = "host_discover_bounds.rs"]
mod host_discover_bounds;
#[path = "host_lock_readiness.rs"]
mod host_lock_readiness;
#[path = "host_persistence.rs"]
mod host_persistence;
#[path = "host_resolve.rs"]
mod host_resolve;
#[path = "host_state_bootstrap.rs"]
mod host_state_bootstrap;
#[path = "instance_lock.rs"]
mod instance_lock;
#[path = "malloc_arena_bound.rs"]
mod malloc_arena_bound;
#[path = "manager_path.rs"]
mod manager_path;
#[path = "manifest_diagnostics.rs"]
mod manifest_diagnostics;
#[path = "manifest_skip_state.rs"]
mod manifest_skip_state;
#[path = "memory_pressure.rs"]
mod memory_pressure;
#[path = "move_content.rs"]
mod move_content;
#[path = "notification_store_format3.rs"]
mod notification_store_format3;
#[path = "notifications_unavailable.rs"]
mod notifications_unavailable;
#[path = "osc_notice_attention.rs"]
mod osc_notice_attention;
#[path = "osc_progress_detector.rs"]
mod osc_progress_detector;
#[path = "package_commands.rs"]
mod package_commands;
#[path = "package_methods.rs"]
mod package_methods;
#[path = "package_setup.rs"]
mod package_setup;
#[path = "pi_program_status.rs"]
mod pi_program_status;
#[path = "privacy_sentinel.rs"]
mod privacy_sentinel;
#[path = "procwatch.rs"]
mod procwatch;
#[path = "program_status_detector.rs"]
mod program_status_detector;
#[path = "program_status_gate.rs"]
mod program_status_gate;
#[path = "program_status_screen_retirement.rs"]
mod program_status_screen_retirement;
#[path = "program_status_session.rs"]
mod program_status_session;
#[path = "protocol_window.rs"]
mod protocol_window;
#[path = "remote_echo_latency.rs"]
mod remote_echo_latency;
#[path = "remote_tcp.rs"]
mod remote_tcp;
#[path = "resize_after_restart.rs"]
mod resize_after_restart;
#[path = "runtime_drop_wedged_blocking.rs"]
mod runtime_drop_wedged_blocking;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "sandbox_judged.rs"]
mod sandbox_judged;
#[path = "sandbox_policy.rs"]
mod sandbox_policy;
#[path = "sandbox_refusal.rs"]
mod sandbox_refusal;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "sandbox_restart.rs"]
mod sandbox_restart;
#[path = "sandbox_seed.rs"]
mod sandbox_seed;
#[path = "sandbox_setup.rs"]
mod sandbox_setup;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "sandbox_take.rs"]
mod sandbox_take;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "sandbox_tool_scenarios.rs"]
mod sandbox_tool_scenarios;
#[path = "sandbox_tools.rs"]
mod sandbox_tools;
#[path = "sandbox_worker.rs"]
mod sandbox_worker;
#[path = "service_config_start.rs"]
mod service_config_start;
#[path = "session_owner_death.rs"]
mod session_owner_death;
#[path = "session_policy_file.rs"]
mod session_policy_file;
#[path = "session_remove_split_runtime_identity.rs"]
mod session_remove_split_runtime_identity;
#[path = "session_screen_links.rs"]
mod session_screen_links;
#[path = "session_screen_links_budget.rs"]
mod session_screen_links_budget;
#[path = "session_search_stream.rs"]
mod session_search_stream;
#[path = "spawned_daemon_isolation.rs"]
mod spawned_daemon_isolation;
#[path = "state_authority.rs"]
mod state_authority;
#[path = "stop_grace.rs"]
mod stop_grace;
#[path = "store_memo.rs"]
mod store_memo;
#[path = "store_memo_cost.rs"]
mod store_memo_cost;
#[path = "store_rejected_lines.rs"]
mod store_rejected_lines;
#[path = "store_schema_10.rs"]
mod store_schema_10;
#[path = "store_schema_11.rs"]
mod store_schema_11;
#[path = "store_schema_12.rs"]
mod store_schema_12;
#[path = "store_schema_13.rs"]
mod store_schema_13;
#[path = "store_schema_14.rs"]
mod store_schema_14;
#[path = "store_schema_15.rs"]
mod store_schema_15;
#[path = "store_schema_16.rs"]
mod store_schema_16;
#[path = "store_schema_18.rs"]
mod store_schema_18;
#[path = "store_schema_19.rs"]
mod store_schema_19;
#[path = "store_schema_20.rs"]
mod store_schema_20;
#[path = "store_schema_21.rs"]
mod store_schema_21;
#[path = "store_schema_22.rs"]
mod store_schema_22;
#[path = "store_schema_23.rs"]
mod store_schema_23;
#[path = "store_schema_24.rs"]
mod store_schema_24;
#[path = "store_schema_25.rs"]
mod store_schema_25;
#[path = "store_schema_26.rs"]
mod store_schema_26;
#[path = "store_schema_5.rs"]
mod store_schema_5;
#[path = "store_schema_6.rs"]
mod store_schema_6;
#[path = "store_schema_7.rs"]
mod store_schema_7;
#[path = "store_schema_8.rs"]
mod store_schema_8;
#[path = "store_schema_9.rs"]
mod store_schema_9;
#[path = "store_schema_startup.rs"]
mod store_schema_startup;
#[path = "store_unknown_activity.rs"]
mod store_unknown_activity;
#[path = "store_unknown_enum_values.rs"]
mod store_unknown_enum_values;
#[path = "store_unknown_runtime_state.rs"]
mod store_unknown_runtime_state;
#[path = "store_unknown_warning_kind.rs"]
mod store_unknown_warning_kind;
#[path = "supervised_lifecycle.rs"]
mod supervised_lifecycle;
#[path = "systemd_durable_worker.rs"]
mod systemd_durable_worker;
#[path = "trace_replay.rs"]
mod trace_replay;
#[path = "upgrade_preflight.rs"]
mod upgrade_preflight;
#[path = "version.rs"]
mod version;
#[path = "waits_at_shutdown.rs"]
mod waits_at_shutdown;
#[path = "worker_environment.rs"]
mod worker_environment;
#[path = "worker_single_thread.rs"]
mod worker_single_thread;
#[path = "worktree_in_use.rs"]
mod worktree_in_use;
