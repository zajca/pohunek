//! Binary-level scenarios of the durations read from `attach.conf`.
//!
//! A duration larger than a [`std::time::Duration`] can hold is refused with
//! the same configuration diagnostic as every other unusable value, instead of
//! panicking in the parser. The neighbouring representable values still pass
//! configuration loading and reach the daemon connection.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::process::Output;

use pohunek_test_support::env::TestEnv;

/// Session the CLI attaches to; it never exists because configuration loading
/// decides the scenarios that assert on it.
const SESSION_ID: &str = "s-attach-conf-duration";

/// Mode of the configuration directory the client reads `attach.conf` from.
const CONFIG_DIR_MODE: u32 = 0o700;

/// Largest whole-seconds value `Duration::try_from_secs_f64` accepts.
const MAX_REPRESENTABLE_SECONDS: u64 = 18_446_744_073_709_549_568;

/// A value that fits in an `f64` but overflows `Duration`, the case from
/// zajca/pohunek#2655.
const OVERFLOWING_SECONDS: &str = "1e20";

/// A huge value that still fits, so the refusal above is about the type limit
/// rather than a new product limit on the reconnect durations.
const REPRESENTABLE_HUGE_SECONDS: &str = "1e19";

/// The duration keys the parser reads, with one value that must be refused and
/// one that must still load.
const DURATION_KEYS: [&str; 2] = [
    "attach_reconnect_seconds",
    "attach_reconnect_interval_seconds",
];

/// Runs `pohunek attach` in a hermetic home whose `attach.conf` holds `contents`.
fn attach_with_config(contents: &str) -> Output {
    let env = TestEnv::new().expect("create the hermetic test environment");
    let config_dir = env.config_home().join("pohunek");
    fs::create_dir_all(&config_dir).expect("create the config directory");
    fs::set_permissions(&config_dir, fs::Permissions::from_mode(CONFIG_DIR_MODE))
        .expect("make the config directory owner-private");
    fs::write(config_dir.join("attach.conf"), contents).expect("write attach.conf");

    env.command(pohunek_test_support::bin_exe("pohunek"))
        .args(["attach", SESSION_ID])
        .output()
        .expect("run pohunek attach")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn an_unrepresentable_duration_is_refused_without_panicking() {
    for key in DURATION_KEYS {
        let output = attach_with_config(&format!("{key}={OVERFLOWING_SECONDS}\n"));
        let stderr = stderr(&output);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{key}: a configuration failure exits 1: {stderr}"
        );
        assert!(
            !stderr.contains("panicked"),
            "{key}: the parser must refuse the value, not panic: {stderr}"
        );
        assert!(
            stderr.contains(key),
            "{key}: the diagnostic names the field: {stderr}"
        );
        assert!(
            stderr.contains(OVERFLOWING_SECONDS),
            "{key}: the diagnostic quotes the offending text: {stderr}"
        );
        assert!(
            stderr.contains("must be at most")
                && stderr.contains(&MAX_REPRESENTABLE_SECONDS.to_string()),
            "{key}: the diagnostic names the accepted ceiling: {stderr}"
        );
    }
}

#[test]
fn representable_huge_durations_still_load_and_reach_the_daemon_connection() {
    for key in DURATION_KEYS {
        let output = attach_with_config(&format!("{key}={REPRESENTABLE_HUGE_SECONDS}\n"));
        let stderr = stderr(&output);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{key}: a missing daemon exits 1: {stderr}"
        );
        assert!(
            stderr.contains("cannot reach the daemon"),
            "{key}: the value loads and the failure is the daemon connection: {stderr}"
        );
        assert!(
            !stderr.contains("at most") && !stderr.contains(key),
            "{key}: a representable value is not refused by configuration: {stderr}"
        );
    }
}
