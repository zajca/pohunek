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

use std::future::Future;

use tracing::{debug, info, warn};

use super::{RuntimeHandle, SessionRegistry};
use crate::runtime::WorkerError;
use protocol::SessionId;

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
        let requests = self
            .inner
            .sessions
            .read()
            .await
            .iter()
            .filter_map(|(id, entry)| match &entry.runtime {
                RuntimeHandle::Worker(worker) => {
                    let worker = worker.clone();
                    Some((id.clone(), async move { worker.release_controller().await }))
                }
                RuntimeHandle::Unavailable(_) => None,
            })
            .collect::<Vec<_>>();
        release_worker_controllers(requests, deadline).await
    }
}

/// Asks every worker for its controller lease at the same time and waits for
/// the answers until `deadline`, returning how many workers acknowledged the
/// release.
///
/// The releases run together on purpose. They are independent round trips to
/// different workers, so waiting for them one after another would let a worker
/// that never answers spend the shared bound alone and starve the healthy
/// workers queued behind it; those would keep their leases until the process
/// dropped them, and the next daemon would retry `ControllerBusy` for exactly
/// the workers the handoff exists to free. Even without a wedged worker the
/// round trips would sum against one budget instead of overlapping in it. Every
/// worker is asked, every answer is counted, and every worker that refuses or
/// does not answer before the deadline is named in its own warning (#2675).
async fn release_worker_controllers<F>(
    requests: Vec<(SessionId, F)>,
    deadline: tokio::time::Instant,
) -> usize
where
    F: Future<Output = Result<(), WorkerError>>,
{
    if requests.is_empty() {
        debug!("no live worker holds a controller lease to hand over");
        return 0;
    }
    if tokio::time::Instant::now() >= deadline {
        warn!(
            workers = requests.len(),
            "skipping the worker controller handoff: the registry phase used the whole shutdown budget, so the next daemon adopts these workers by reconciliation"
        );
        return 0;
    }
    let answers = futures::future::join_all(requests.into_iter().map(|(id, request)| async move {
        (id, tokio::time::timeout_at(deadline, request).await)
    }))
    .await;
    let mut released = 0;
    for (id, answer) in answers {
        match answer {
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
            Err(_) => warn!(
                session_id = %id.0,
                "worker did not answer the controller release before the shutdown deadline; the next daemon adopts it by reconciliation"
            ),
        }
    }
    info!(
        released,
        "handed worker controller leases to the next daemon"
    );
    released
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Duration;

    use tokio::time::Instant;

    use super::*;

    /// How a worker stand-in answers the handoff.
    #[derive(Clone, Copy, Debug)]
    enum Reply {
        /// Acknowledges the release at once.
        Released,
        /// Never answers.
        Wedged,
        /// Refuses the release at once.
        Refused,
    }

    /// What the workers of one test reported.
    #[derive(Debug, Default)]
    struct Ledger {
        asked: AtomicUsize,
        released_at: Mutex<Option<Instant>>,
    }

    /// A worker stand-in: records that it was asked and, if it answers, when.
    async fn respond(reply: Reply, ledger: Arc<Ledger>) -> Result<(), WorkerError> {
        ledger.asked.fetch_add(1, Ordering::SeqCst);
        match reply {
            Reply::Released => {
                *ledger
                    .released_at
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
                Ok(())
            }
            Reply::Refused => Err(WorkerError::Protocol("the lease is not mine".to_owned())),
            Reply::Wedged => futures::future::pending().await,
        }
    }

    /// The requests of one test, in the order the handoff sees them.
    fn requests(
        ledger: &Arc<Ledger>,
        replies: impl IntoIterator<Item = (&'static str, Reply)>,
    ) -> Vec<(SessionId, impl Future<Output = Result<(), WorkerError>>)> {
        replies
            .into_iter()
            .map(|(name, reply)| {
                let ledger = Arc::clone(ledger);
                (SessionId(name.to_owned()), async move {
                    respond(reply, ledger).await
                })
            })
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_wedged_worker_does_not_starve_the_healthy_ones() {
        let ledger = Arc::new(Ledger::default());
        let deadline = Instant::now() + Duration::from_secs(5);
        let released = release_worker_controllers(
            requests(
                &ledger,
                [
                    ("wedged", Reply::Wedged),
                    ("refused", Reply::Refused),
                    ("healthy", Reply::Released),
                ],
            ),
            deadline,
        )
        .await;

        assert_eq!(released, 1, "only the acknowledging worker counts");
        assert_eq!(
            ledger.asked.load(Ordering::SeqCst),
            3,
            "every worker is asked, including the ones behind the wedged worker"
        );
        let released_at = ledger
            .released_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .expect("the healthy worker answered");
        assert!(
            released_at < deadline,
            "the healthy worker is released before the wedged worker reaches the deadline"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_exhausted_deadline_skips_the_handoff() {
        let ledger = Arc::new(Ledger::default());
        let released = release_worker_controllers(
            requests(&ledger, [("healthy", Reply::Released)]),
            Instant::now(),
        )
        .await;

        assert_eq!(released, 0);
        assert_eq!(
            ledger.asked.load(Ordering::SeqCst),
            0,
            "a spent budget asks no worker"
        );
    }
}
