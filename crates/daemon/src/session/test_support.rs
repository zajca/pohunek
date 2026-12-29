//! The fixtures of the scenarios that run a session without a worker.
//!
//! The roots of a test registry and the supervision of its workers are the
//! same for every scenario; they live here so that `session` keeps its own
//! file below the size the ratchet allows.

// Rust guideline compliant 2026-12-25

#[cfg(test)]
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::time::Duration;

#[cfg(test)]
use crate::runtime::SupervisionConfig;
#[cfg(test)]
use crate::session::SessionRegistryConfig;

/// Test-only hold on the start of the initial-input readiness deadline
/// (M-TEST-UTIL). Take-once: only the first create with a pending initial
/// input parks and waits for [`Self::release`]; later creates skip the
/// hold, so a second session in an armed registry can never wedge on it.
/// The test waits for the readiness verdict while no deadline runs, then
/// releases the hold so the parked deadline decides. Equality is by shared
/// gate: two holds are equal while they park the same create.
#[cfg(feature = "test-util")]
#[derive(Debug, Clone)]
pub struct ReadinessDeadlineHold {
    pub(super) gate: std::sync::Arc<tokio::sync::Notify>,
    taken: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(feature = "test-util")]
impl ReadinessDeadlineHold {
    /// Arms the hold: only the first create with a pending initial input
    /// parks, until [`Self::release`] is called.
    #[must_use]
    pub fn armed() -> Self {
        Self {
            gate: std::sync::Arc::new(tokio::sync::Notify::new()),
            taken: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// Marks the hold taken; only the first create wins the park.
    pub(super) fn take(&self) -> bool {
        !self.taken.swap(true, std::sync::atomic::Ordering::AcqRel)
    }

    /// Releases the parked create, so its readiness deadline starts.
    pub fn release(&self) {
        self.gate.notify_one();
    }
}

#[cfg(feature = "test-util")]
impl PartialEq for ReadinessDeadlineHold {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.gate, &other.gate)
    }
}

#[cfg(feature = "test-util")]
impl Eq for ReadinessDeadlineHold {}

#[cfg(test)]
impl crate::session::SessionRegistry {
    /// Returns the number of unacknowledged and accepted forwarded identity
    /// operations currently tracked for `id`.
    pub(crate) async fn tracked_operations_for_test(
        &self,
        id: &crate::session::SessionId,
    ) -> usize {
        let sessions = self.inner.sessions.read().await;
        let Some(entry) = sessions.get(id) else {
            return 0;
        };
        usize::from(entry.pending_activity.is_some())
            + usize::from(entry.pending_release.is_some())
            + entry.displaced_pending.len()
    }
}

/// Resolves the worker roots of a test registry.
///
/// Roots the config does not name are fresh directories; the third value owns
/// them and must live as long as the registry.
#[cfg(test)]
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
#[cfg(test)]
pub(crate) const TEST_SUPERVISION_RETRY_INITIAL: Duration = Duration::from_millis(25);

/// Supervision inputs for the in-process test launcher.
///
/// The in-process launcher serves the generation named by the service ID and
/// never runs the definition's executable, so the definition only has to
/// satisfy the job contract.
#[cfg(test)]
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
