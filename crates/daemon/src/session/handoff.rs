//! The worker controller handoff a stopping daemon performs for its successor.
//!
//! A live worker serves one controller lease at a time. The lease ends with the
//! control connection that acquired it, and a stopping daemon keeps its control
//! connections while it drains, so waiting for the connections to close would
//! make the next daemon retry `ControllerBusy` for its whole
//! `worker_connect_deadline`. [`DaemonShutdown::run`] therefore asks every live
//! worker to release the lease once the registry's background tasks stopped
//! (#2675).
//!
//! [`DaemonShutdown::run`]: crate::shutdown::DaemonShutdown::run

// Rust guideline compliant 2026-12-13

use tracing::{debug, info, warn};

use super::{RuntimeHandle, SessionRegistry};

impl SessionRegistry {
    /// Releases the controller lease of every live worker this registry holds,
    /// bounded by [`SessionRegistryConfig::shutdown_timeout`], and returns how
    /// many workers acknowledged the release.
    ///
    /// A worker gives up its lease when the control connection ends, and a
    /// stopping daemon cannot rely on that alone: a runtime watcher that
    /// outlives its registry keeps the connection open, and the worker's peer
    /// recheck sees a live peer, so the lease never expires by itself. An
    /// explicit release is the handoff signal the next daemon needs: without it
    /// that daemon retries `ControllerBusy` for its whole
    /// `worker_connect_deadline` before it settles on the stored record, while
    /// the sessions it is told to adopt stay `reconnecting`.
    ///
    /// [`DaemonShutdown::run`] calls this after [`Self::shutdown`] returned,
    /// which is what keeps a stopped runtime watcher from reconnecting and
    /// taking the lease back. The worker closes the control connection when it
    /// answers the release, so the handles this registry holds are unusable
    /// afterwards: only a daemon that hands its workers to a successor calls
    /// this, and it does so once nothing else uses them.
    ///
    /// A worker that is gone, slow, or refuses its release is logged and left
    /// to the next daemon's startup reconciliation, which adopts it by the
    /// stored record. The lease is worker state, not a session record, so the
    /// registry writes nothing to the store here.
    ///
    /// [`DaemonShutdown::run`]: crate::shutdown::DaemonShutdown::run
    /// [`SessionRegistryConfig::shutdown_timeout`]: crate::session::SessionRegistryConfig::shutdown_timeout
    pub async fn hand_off_worker_controllers(&self) -> usize {
        let timeout = self.inner.config.shutdown_timeout;
        let deadline = tokio::time::Instant::now() + timeout;
        let workers = self
            .inner
            .sessions
            .read()
            .await
            .iter()
            .filter_map(|(id, entry)| match &entry.runtime {
                RuntimeHandle::Worker(worker) => Some((id.clone(), worker.clone())),
                RuntimeHandle::Unavailable(_) => None,
            })
            .collect::<Vec<_>>();
        let mut released = 0;
        for (id, worker) in workers {
            match tokio::time::timeout_at(deadline, worker.release_controller()).await {
                Ok(Ok(())) => {
                    released += 1;
                    debug!(
                        session_id = %id.0,
                        "worker controller lease released for the next daemon"
                    );
                }
                Ok(Err(error)) => warn!(
                    session_id = %id.0,
                    error = %error,
                    "worker kept its controller lease; the next daemon adopts it by reconciliation"
                ),
                Err(_) => {
                    warn!(
                        session_id = %id.0,
                        timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                        "worker did not answer the controller release in time; the next daemon adopts it by reconciliation"
                    );
                    break;
                }
            }
        }
        info!(
            released,
            "handed worker controller leases to the next daemon"
        );
        released
    }
}
