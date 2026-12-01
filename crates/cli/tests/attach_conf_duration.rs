//! Binary-level scenarios of the durations read from `attach.conf`.
//!
//! A duration above the accepted product ceiling is refused with the same
//! configuration diagnostic as every other unusable value, instead of panicking
//! later: a value that does not fit a [`std::time::Duration`] used to abort the
//! parser, and a value that does fit one used to abort the attach at its first
//! unexpected stream close, where the reconnect budget adds the window to an
//! `Instant` (zajca/pohunek#2659). The ceiling and the value below it still load
//! and reach the daemon connection.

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

/// Largest whole-seconds value `attach.conf` accepts.
///
/// `2^53 - 1`, the largest whole second an `f64` holds exactly and 1024 times
/// below the `i64` second count an `Instant` can still hold, so every accepted
/// window stays safe to add to it.
const MAX_ACCEPTED_SECONDS: u64 = 9_007_199_254_740_991;

/// The next whole second, refused at the exact textual boundary.
const ABOVE_CEILING_SECONDS: &str = "9007199254740992";

/// A value above the `Instant` second bound that an earlier revision of the
/// parser accepted and then aborted the attach with on its first reconnect.
const RECONNECT_OVERFLOW_SECONDS: &str = "1e19";

/// A value above `Duration` itself, the case from zajca/pohunek#2655.
const DURATION_OVERFLOW_SECONDS: &str = "1e20";

/// A value written past the `f64` range, which parses to infinity, the case
/// from zajca/pohunek#2655 next to `1e20`.
const INFINITE_OVERFLOW_SECONDS: &str = "1e400";

/// The infinite value itself, which must reach the ceiling diagnostic rather
/// than the "greater than zero" one.
const INFINITE_TEXT_SECONDS: &str = "inf";

/// The duration keys the parser reads.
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
fn a_duration_above_the_product_ceiling_is_refused_without_panicking() {
    for key in DURATION_KEYS {
        for offending in [
            DURATION_OVERFLOW_SECONDS,
            RECONNECT_OVERFLOW_SECONDS,
            ABOVE_CEILING_SECONDS,
            INFINITE_OVERFLOW_SECONDS,
            INFINITE_TEXT_SECONDS,
        ] {
            let output = attach_with_config(&format!("{key}={offending}\n"));
            let stderr = stderr(&output);
            assert_eq!(
                output.status.code(),
                Some(1),
                "{key}={offending}: a configuration failure exits 1: {stderr}"
            );
            assert!(
                !stderr.contains("panicked"),
                "{key}={offending}: the parser must refuse the value, not panic: {stderr}"
            );
            assert!(
                stderr.contains(key),
                "{key}={offending}: the diagnostic names the field: {stderr}"
            );
            assert!(
                stderr.contains(offending),
                "{key}={offending}: the diagnostic quotes the offending text: {stderr}"
            );
            assert!(
                stderr.contains("must be at most")
                    && stderr.contains(&MAX_ACCEPTED_SECONDS.to_string()),
                "{key}={offending}: the diagnostic names the accepted ceiling: {stderr}"
            );
        }
    }
}

#[test]
fn the_product_ceiling_and_the_second_below_it_still_load() {
    for key in DURATION_KEYS {
        for accepted in [
            MAX_ACCEPTED_SECONDS.to_string(),
            (MAX_ACCEPTED_SECONDS - 1).to_string(),
        ] {
            let output = attach_with_config(&format!("{key}={accepted}\n"));
            let stderr = stderr(&output);
            assert_eq!(
                output.status.code(),
                Some(1),
                "{key}={accepted}: a missing daemon exits 1: {stderr}"
            );
            assert!(
                stderr.contains("cannot reach the daemon"),
                "{key}={accepted}: the value loads and the failure is the daemon connection: \
                 {stderr}"
            );
            assert!(
                !stderr.contains("at most") && !stderr.contains(key),
                "{key}={accepted}: an accepted value is not refused by configuration: {stderr}"
            );
        }
    }
}
