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
    /// Releases the controller lease of every live worker this registry holds
    /// before `deadline`, and returns how many workers acknowledged the
    /// release.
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
    /// taking the lease back. `deadline` is the bound the registry phase itself
    /// ran under, so the two phases stay inside one `shutdown_timeout` budget:
    /// a handoff that started a fresh budget could overrun the envelope the exit
    /// timeout reserves for the whole shutdown. A registry phase that used the
    /// budget up skips the handoff and says so. The worker closes the control
    /// connection when it answers the release, so the handles this registry
    /// holds are unusable afterwards: only a daemon that hands its workers to a
    /// successor calls this, and it does so once nothing else uses them.
    ///
    /// A worker that is gone, slow, or refuses its release is logged and left
    /// to the next daemon's startup reconciliation, which adopts it by the
    /// stored record. The lease is worker state, not a session record, so the
    /// registry writes nothing to the store here.
    ///
    /// [`DaemonShutdown::run`]: crate::shutdown::DaemonShutdown::run
    pub async fn hand_off_worker_controllers(&self, deadline: tokio::time::Instant) -> usize {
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
        if workers.is_empty() {
            debug!("no live worker holds a controller lease to hand over");
            return 0;
        }
        if tokio::time::Instant::now() >= deadline {
            warn!(
                workers = workers.len(),
                "skipping the worker controller handoff: the registry phase used the whole shutdown budget, so the next daemon adopts these workers by reconciliation"
            );
            return 0;
        }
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
                        "worker did not answer the controller release before the shutdown deadline; the next daemon adopts it by reconciliation"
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
