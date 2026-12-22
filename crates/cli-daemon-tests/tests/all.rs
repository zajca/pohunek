//! The daemon-coupled integration tests of `pohunek-cli` in one test binary,
//! one module per file. One binary links the dependency graph once instead of
//! once per file. These suites drive a real in-process daemon, so they live
//! in their own crate (issue #2762) instead of `pohunek-cli`'s own test
//! binary, which must not link `pohunek-daemon`.
//! `release_consumer.rs` stays a test target of its own: the release evidence
//! workflow builds and runs that binary on its own. `session_owner_death.rs`
//! stays one too: its scenarios re-run that binary as a child that is killed,
//! so that child must stay small.

#![expect(
    clippy::duplicate_mod,
    reason = "each test module declares the support modules it uses with its own cfg and \
              lint attributes, so a test file compiles the same code here as on its own"
)]

#[path = "attach_program_status.rs"]
mod attach_program_status;
#[path = "attach_resume_report.rs"]
mod attach_resume_report;
#[path = "attach_synchronized_repaint.rs"]
mod attach_synchronized_repaint;
#[path = "claude_package.rs"]
mod claude_package;
#[path = "codex_package.rs"]
mod codex_package;
#[path = "codex_version_probe.rs"]
mod codex_version_probe;
#[path = "doctor_recovery_note.rs"]
mod doctor_recovery_note;
#[path = "doctor_worker_compat.rs"]
mod doctor_worker_compat;
#[path = "hermes_package.rs"]
mod hermes_package;
#[path = "host_command.rs"]
mod host_command;
#[path = "notifications_list_paging.rs"]
mod notifications_list_paging;
#[path = "notifications_watch.rs"]
mod notifications_watch;
#[path = "pi_frame_properties.rs"]
mod pi_frame_properties;
#[path = "pi_package.rs"]
mod pi_package;
#[path = "plugin_daemon.rs"]
mod plugin_daemon;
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
#[path = "repo_hook_permission.rs"]
mod repo_hook_permission;
#[path = "repo_hook_question.rs"]
mod repo_hook_question;
#[path = "retention_selector.rs"]
mod retention_selector;
#[path = "service_preflight.rs"]
mod service_preflight;
#[path = "session_background.rs"]
mod session_background;
#[path = "session_background_work.rs"]
mod session_background_work;
#[path = "session_list_paging.rs"]
mod session_list_paging;
#[path = "session_metadata_filters.rs"]
mod session_metadata_filters;
#[path = "session_new_agent_options.rs"]
mod session_new_agent_options;
#[path = "session_new_no_repo_hooks.rs"]
mod session_new_no_repo_hooks;
#[path = "session_rights.rs"]
mod session_rights;
#[path = "session_spawned_by.rs"]
mod session_spawned_by;
#[path = "session_tree.rs"]
mod session_tree;
#[path = "session_wait_turn.rs"]
mod session_wait_turn;
#[path = "setup_host.rs"]
mod setup_host;
#[path = "setup_host_native.rs"]
mod setup_host_native;
