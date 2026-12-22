//! The installed `service.toml` of a hermetic daemon test host.
//!
//! A judgement that predicts a launch reads the allowlist of this file, so a
//! test that needs one writes it through the same writer the installer uses.

#![allow(
    dead_code,
    reason = "each test binary uses a different subset of these helpers"
)]

// Rust guideline compliant 2026-10-14

use std::path::Path;
use std::time::Duration;

use pohunek_platform::shell_env::SearchPath;
use pohunek_service_config::{
    ConfigSpec, Deadlines, ServiceConfig, DEFAULT_EVENT_RETENTION, DEFAULT_HOOK_STDERR_TAIL_BYTES,
    DEFAULT_INPUT_TIMING, DEFAULT_WAIT_TIMING,
};

/// Open-file limit the test service file records.
const OPEN_FILES: u64 = 8_192;

/// Writes a valid service file at `path` whose environment allowlist is
/// `allowlist`, installed under `prefix` with the given state and runtime roots.
pub(crate) fn write_service_file(
    path: &Path,
    prefix: &Path,
    state_root: &Path,
    runtime_root: &Path,
    session_tmp_root: &Path,
    allowlist: &[String],
) {
    write_service_file_at(
        path,
        prefix,
        state_root,
        runtime_root,
        session_tmp_root,
        allowlist,
        "0.34.2",
    );
}

/// [`write_service_file`] for an installation whose active version is
/// `active_version`.
pub(crate) fn write_service_file_at(
    path: &Path,
    prefix: &Path,
    state_root: &Path,
    runtime_root: &Path,
    session_tmp_root: &Path,
    allowlist: &[String],
    active_version: &str,
) {
    let config = ServiceConfig::new(ConfigSpec {
        prefix: prefix.to_path_buf(),
        active_version: active_version.to_owned(),
        uid: nix::unistd::Uid::effective().as_raw(),
        state_root: state_root.to_path_buf(),
        runtime_root: runtime_root.to_path_buf(),
        session_tmp_root: session_tmp_root.to_path_buf(),
        deadlines: Deadlines {
            worker_connect: Duration::from_secs(20),
            worker_initialize: Duration::from_secs(45),
            launchctl_command: Duration::from_secs(10),
            worker_exit_timeout: Duration::from_secs(3),
            daemon_exit_timeout: Duration::from_secs(10),
            daemon_restart_throttle: Duration::from_secs(1),
            registry_shutdown: Duration::from_secs(2),
            create_drain: Duration::from_secs(1),
            driver_shutdown: Duration::from_secs(1),
            event_log_flush: Duration::from_secs(1),
            worker_send: pohunek_service_config::DEFAULT_WORKER_SEND,
            worker_answer: pohunek_service_config::DEFAULT_WORKER_ANSWER,
        },
        environment_allowlist: allowlist.to_vec(),
        search_path: SearchPath::default(),
        sweep_grace: Duration::from_secs(1),
        input_timing: DEFAULT_INPUT_TIMING,
        wait_timing: DEFAULT_WAIT_TIMING,
        hook_stderr_tail_bytes: DEFAULT_HOOK_STDERR_TAIL_BYTES,
        hook_required: Vec::new(),
        trusted_repositories: Vec::new(),
        event_retention: DEFAULT_EVENT_RETENTION,
        inventory_probe: pohunek_service_config::DEFAULT_INVENTORY_PROBE,
        worker_journal_max_age: pohunek_service_config::DEFAULT_WORKER_JOURNAL_MAX_AGE,
        notifications: pohunek_service_config::DEFAULT_NOTIFICATION_SETTINGS,
        subscriptions: pohunek_service_config::DEFAULT_SUBSCRIPTION_SETTINGS,
        memory_bounds: pohunek_service_config::MemoryBounds::default(),
        memory_watch: pohunek_service_config::DEFAULT_MEMORY_WATCH,
        loss_group_window: pohunek_service_config::DEFAULT_LOSS_GROUP_WINDOW,
        attach_ownership: pohunek_service_config::DEFAULT_ATTACH_OWNERSHIP,
        recovery_note: pohunek_service_config::DEFAULT_RECOVERY_NOTE,
        move_limits: pohunek_service_config::DEFAULT_MOVE_LIMITS,
        open_files: OPEN_FILES,
    })
    .expect("valid service configuration");
    config.write(path).expect("write the service file");
}
