//! The fixture the `service.toml` test files share: the golden schema example,
//! a `0700` config directory, and a key replacement.

// Rust guideline compliant 2026-12-14

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use pohunek_service_config::{ConfigError, ServiceConfig};
use tempfile::TempDir;

/// The schema example from the crate contract.
pub(crate) const GOLDEN: &str = r#"schema_version = 8
prefix = "/home/u/.local"
active_version = "0.31.6"

[namespace]
uid = 1000
state_root = "/home/u/.local/state/pohunek"
runtime_root = "/run/user/1000/pohunek"
session_tmp_root = "/home/u/.cache/pohunek/session-tmp"

[deadlines]
worker_connect_ms = 10000
worker_initialize_ms = 45000
launchctl_command_ms = 10000
worker_exit_timeout_ms = 30000
daemon_exit_timeout_ms = 30000
daemon_restart_throttle_ms = 5000

[environment]
search_path = ["/opt/homebrew/bin", "/Users/u/.local/bin", "/usr/bin"]
allowlist = ["PATH","HOME","USER","LOGNAME","SHELL","LANG","LC_*","TMPDIR",
  "SSH_AUTH_SOCK","DISPLAY","WAYLAND_DISPLAY","DBUS_SESSION_BUS_ADDRESS","XDG_*"]

[sweep]
grace_ms = 5000

[input]
initial_startup_grace_ms = 5000
submit_delay_ms = 150
write_stall_timeout_ms = 3000

[waits]
turn_default_ms = 300000
turn_max_ms = 1800000

[hooks]
stderr_tail_bytes = 4096

[events]
max_file_bytes = 33554432
max_files = 8
max_age_days = 14

[limits]
open_files = 8192
"#;

/// Frozen schema-7 shape as the previous writer emitted it, independent of
/// the current writer.
pub(crate) const SCHEMA_SEVEN_GOLDEN: &str = r#"schema_version = 7
prefix = "/home/u/.local"
active_version = "0.31.6"

[namespace]
uid = 1000
state_root = "/home/u/.local/state/pohunek"
runtime_root = "/run/user/1000/pohunek"

[deadlines]
worker_connect_ms = 10000
worker_initialize_ms = 45000
launchctl_command_ms = 10000
worker_exit_timeout_ms = 30000
daemon_exit_timeout_ms = 30000
daemon_restart_throttle_ms = 5000

[environment]
search_path = ["/opt/homebrew/bin", "/Users/u/.local/bin", "/usr/bin"]
allowlist = ["PATH","HOME","USER","LOGNAME","SHELL","LANG","LC_*","TMPDIR",
  "SSH_AUTH_SOCK","DISPLAY","WAYLAND_DISPLAY","DBUS_SESSION_BUS_ADDRESS","XDG_*"]

[sweep]
grace_ms = 5000

[input]
initial_startup_grace_ms = 5000
submit_delay_ms = 150
write_stall_timeout_ms = 3000

[waits]
turn_default_ms = 300000
turn_max_ms = 1800000

[hooks]
stderr_tail_bytes = 4096

[events]
max_file_bytes = 33554432
max_files = 8
max_age_days = 14

[limits]
open_files = 8192
"#;

/// A `0700` config directory inside a canonical temporary root.
pub(crate) struct Fixture {
    _temp: TempDir,
    pub(crate) root: PathBuf,
    pub(crate) config_dir: PathBuf,
}

impl Fixture {
    pub(crate) fn new() -> Self {
        let temp = pohunek_test_support::tempdir().expect("create temp dir");
        let root = fs::canonicalize(temp.path()).expect("canonicalize temp dir");
        let config_dir = root.join("config");
        fs::create_dir(&config_dir).expect("create config dir");
        fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o700))
            .expect("chmod config dir");
        Self {
            _temp: temp,
            root,
            config_dir,
        }
    }

    pub(crate) fn path(&self) -> PathBuf {
        self.config_dir.join("service.toml")
    }

    /// Writes `text` as the config file with `mode` and returns its path.
    pub(crate) fn write(&self, text: &str, mode: u32) -> PathBuf {
        let path = self.path();
        // A previous case may have left a read-only file behind.
        if path.exists() {
            fs::remove_file(&path).expect("remove previous config");
        }
        fs::write(&path, text).expect("write config");
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("chmod config");
        path
    }

    pub(crate) fn load(&self, text: &str) -> Result<ServiceConfig, ConfigError> {
        ServiceConfig::load(&self.write(text, 0o600))
    }

    /// Creates a directory below the fixture root and returns its canonical path.
    pub(crate) fn dir(&self, name: &str) -> PathBuf {
        let path = self.root.join(name);
        fs::create_dir_all(&path).expect("create dir");
        fs::canonicalize(path).expect("canonicalize dir")
    }
}

pub(crate) fn replace(text: &str, from: &str, to: &str) -> String {
    assert!(text.contains(from), "fixture lacks {from:?}");
    text.replacen(from, to, 1)
}
