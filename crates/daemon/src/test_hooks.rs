//! Test seams a `test-util` daemon build accepts and a release build never
//! reads.
//!
//! `crates/daemon/Cargo.toml` enables the `test-util` feature solely through
//! the crate's own dev-dependency, and the repository's test harness builds
//! the spawned `pohunekd` with it, so a release binary neither contains nor
//! reads any of these variables. Each switch fails closed on a malformed
//! value: a scenario must never silently run with the production behaviour.

// Rust guideline compliant 2026-12-12

use protocol::PackageErrorKind;
use semver::Version;
use tracing::warn;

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
#[cfg(feature = "test-util")]
pub(crate) const TEST_CORE_VERSION_ENV: &str = "POHUNEK_TEST_CORE_VERSION";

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
    let Ok(value) = std::env::var(TEST_CORE_VERSION_ENV) else {
        return Ok(());
    };
    if Version::parse(&value).is_ok() {
        Ok(())
    } else {
        Err(DaemonError::InvalidEnv {
            var: TEST_CORE_VERSION_ENV.to_owned(),
            value,
            expected: "a semantic version such as 0.44.3",
        })
    }
}

/// The core version this daemon matches catalog and index entry ranges
/// against: the `test-util` override when one is set, else this build's
/// release triple.
///
/// # Errors
///
/// Returns [`PackageErrorKind::RegistryFailed`] when the version is not
/// valid semver, which a build defect (or a malformed test override the
/// startup validation should have refused) would cause.
pub(crate) fn core_version() -> Result<Version, PackageErrorKind> {
    #[cfg(feature = "test-util")]
    if let Ok(override_version) = std::env::var(TEST_CORE_VERSION_ENV) {
        return Version::parse(&override_version).map_err(|error| {
            warn!(%error, "the test core version override is not valid semver");
            PackageErrorKind::RegistryFailed
        });
    }
    Version::parse(env!("CARGO_PKG_VERSION")).map_err(|error| {
        warn!(%error, "the daemon version is not valid semver");
        PackageErrorKind::RegistryFailed
    })
}
