//! The fixtures of the scenarios that run a session without a worker.
//!
//! The roots of a test registry and the supervision of its workers are the
//! same for every scenario; they live here so that `session` keeps its own
//! file below the size the ratchet allows.

// Rust guideline compliant 2026-12-25

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::runtime::SupervisionConfig;
use crate::session::SessionRegistryConfig;

/// Resolves the worker roots of a test registry.
///
/// Roots the config does not name are fresh directories; the third value owns
/// them and must live as long as the registry.
pub(crate) fn owned_test_worker_roots(
    config: &SessionRegistryConfig,
) -> (PathBuf, PathBuf, Vec<tempfile::TempDir>) {
    let mut owned = Vec::new();

    // State root (journals) has no path-length limit, so it can keep sharing
    // the metadata store's temp directory when the caller did not override
    // it explicitly.
    let state_base = config.store_path.as_ref().map_or_else(
        || {
            let dir = pohunek_test_support::tempdir_with_prefix("pohunek-daemon-worker-test-")
                .expect("create the worker state base");
            let path = dir.path().to_path_buf();
            owned.push(dir);
            path
        },
        |store| {
            store
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("worker-test")
        },
    );

    // The runtime root holds the worker's Unix domain socket
    // (`<runtime_root>/<session_id>/control.sock`), whose path is bound by
    // `sun_path` (108 bytes on Linux, 104 on Darwin). The metadata store's temp
    // directory embeds a test tag plus a 19-digit nanosecond timestamp and
    // routinely overflows that budget for longer tags, so -- unlike the
    // state root -- the default runtime root always uses a short, unique
    // path directly under the fixture temp root, independent of `store_path`.
    let runtime_root = config.worker_runtime_root.clone().unwrap_or_else(|| {
        let dir = pohunek_test_support::tempdir_with_prefix("pw-")
            .expect("create the worker runtime root");
        let path = dir.path().to_path_buf();
        owned.push(dir);
        path
    });
    let state_root = config
        .worker_state_root
        .clone()
        .unwrap_or_else(|| state_base.join("state"));
    (runtime_root, state_root, owned)
}

/// Supervision retry delay of the scenarios that wait for a background retry
/// pass. Other scenarios keep `SUPERVISION_RETRY_INITIAL`, so a retry cannot
/// run inside their explicit steps.
pub(crate) const TEST_SUPERVISION_RETRY_INITIAL: Duration = Duration::from_millis(25);

/// Supervision inputs for the in-process test launcher.
///
/// The in-process launcher serves the generation named by the service ID and
/// never runs the definition's executable, so the definition only has to
/// satisfy the job contract.
pub(crate) fn test_supervision(runtime_root: &Path, state_root: &Path) -> SupervisionConfig {
    /// Sweep grace of the unit-test fixtures.
    ///
    /// The sweep waits this long for a process it cannot attribute before it
    /// leaves a cleanup unconfirmed, and every refused sweep of a scripted host
    /// waits it out in real time. A few hundred milliseconds is far above the
    /// scripted hosts' response time and short enough to keep those scenarios
    /// quick; the production default is `DEV_SWEEP_GRACE`.
    const TEST_SWEEP_GRACE: Duration = Duration::from_millis(300);
    let mut supervision = crate::runtime::SubprocessWorkerEnvironment {
        runtime_home: runtime_root.to_path_buf(),
        state_home: state_root.to_path_buf(),
        data_home: state_root.to_path_buf(),
        config_home: state_root.to_path_buf(),
        cache_home: state_root.to_path_buf(),
        home: state_root.to_path_buf(),
        daemon_socket: runtime_root.join("test-daemon.sock"),
    }
    .supervision(PathBuf::from("/nonexistent/pohunek-sessiond"))
    .with_environment_source(crate::test_support::thread_environment_source());
    supervision.sweep_grace = TEST_SWEEP_GRACE;
    supervision
}
