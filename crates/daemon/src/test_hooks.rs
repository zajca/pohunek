//! Test seams a `test-util` daemon build accepts and a release build never
//! reads.
//!
//! `crates/daemon/Cargo.toml` enables the `test-util` feature solely through
//! the crate's own dev-dependency, and the repository's test harness builds
//! the spawned `pohunekd` with it, so a release binary neither contains nor
//! reads any of these variables. Each switch fails closed on a malformed
//! value: a scenario must never silently run with the production behaviour.

// Rust guideline compliant 2026-12-12

#[cfg(feature = "test-util")]
use semver::Version;

#[cfg(feature = "test-util")]
use crate::DaemonError;

/// Env var selecting the test-host process view of a spawned test daemon.
/// The value is pinned by
/// `pohunek_test_support::spawned_daemon::TEST_HOST_VIEW_READABLE`.
#[cfg(feature = "test-util")]
const TEST_HOST_VIEW_ENV: &str = "POHUNEK_TEST_HOST_VIEW";
/// Value of [`TEST_HOST_VIEW_ENV`] that selects the test-host process view.
#[cfg(feature = "test-util")]
const TEST_HOST_VIEW_READABLE: &str = "readable";

/// Env var a `test-util` build reads for the core version its entry ranges
/// are matched against; a release build never contains or reads it. The
/// value must be a semantic version; the daemon validates it at startup.
/// The single definition lives in `protocol` as
/// [`ENV_TEST_CORE_VERSION`](protocol::ENV_TEST_CORE_VERSION), re-exported
/// here so the daemon's readers share one import path.
#[cfg(feature = "test-util")]
pub(crate) use protocol::ENV_TEST_CORE_VERSION as TEST_CORE_VERSION_VARIABLE;

/// Whether the test-host process view named by [`TEST_HOST_VIEW_ENV`] is requested.
///
/// # Errors
///
/// Returns [`DaemonError::InvalidEnv`] when the variable is set to a value other
/// than [`TEST_HOST_VIEW_READABLE`], so a scenario cannot silently run with the
/// production view and then flake on another test's process.
#[cfg(feature = "test-util")]
pub fn test_host_view_requested() -> Result<bool, DaemonError> {
    let Some(value) = std::env::var_os(TEST_HOST_VIEW_ENV) else {
        return Ok(false);
    };
    if value == TEST_HOST_VIEW_READABLE {
        return Ok(true);
    }
    Err(DaemonError::InvalidEnv {
        var: TEST_HOST_VIEW_ENV.to_owned(),
        value: value.to_string_lossy().into_owned(),
        expected: TEST_HOST_VIEW_READABLE,
    })
}

/// Validates the test core-version override when one is set.
///
/// # Errors
///
/// Returns [`DaemonError::InvalidEnv`] when the variable is set to a value
/// that is not a semantic version, so a scenario cannot silently run
/// against this build's real core version.
#[cfg(feature = "test-util")]
pub fn validate_test_core_version() -> Result<(), DaemonError> {
    let Ok(value) = std::env::var(TEST_CORE_VERSION_VARIABLE) else {
        return Ok(());
    };
    if Version::parse(&value).is_ok() {
        Ok(())
    } else {
        Err(DaemonError::InvalidEnv {
            var: TEST_CORE_VERSION_VARIABLE.to_owned(),
            value,
            expected: "a semantic version such as 0.44.3",
        })
    }
}
