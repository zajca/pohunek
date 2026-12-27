//! Retirement and sweeps of ended worker jobs, and the bound startup puts on them.
//!
//! The daemon reports readiness after startup reconciliation. One worker
//! process that cannot be reaped (uninterruptible sleep) holds a retirement for
//! the supervisor's whole settle bound: 65 s for a 30 s stop timeout, longer
//! than the daemon unit's start timeout. Marked processes that survive
//! `SIGKILL` hold a sweep for two graces (10 s at the default 5 s grace), so
//! several of them together pass the start timeout as well. A startup pass
//! therefore shares one budget across its sweeps and retirements and stops
//! waiting when it is spent.
//!
//! Spending the budget never cancels a retirement: a backend holds state across
//! its steps (the launchd backend captures the job's process group before it
//! boots the job out), so a later attempt could not finish an abandoned one. The
//! attempt runs in a tracked task under a per-job lock, the next attempt for the
//! same job waits for it, and shutdown waits for it up to its own deadline.
//!
//! Spending the budget during a sweep drops the sweep future at its next await
//! point: the process-table scan runs read-only and sends no signal, and the
//! wait loops hold no state across awaits. The session stays pending without
//! retiring its job or publishing it as ended, and the background supervision
//! retry sweeps it again without a budget.

use std::cell::Cell;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use pohunek_platform::supervisor::{Error as SupervisorError, ServiceId};
use pohunek_service_config::DAEMON_START_TIMEOUT;
use tokio::time::Instant;

use super::lifecycle::{Lifecycle, DEV_SWEEP_GRACE};

// Rust guideline compliant 2026-06-26

/// Time startup reconciliation may spend waiting for lost-runtime sweeps and
/// worker job retirements, shared by every session and stale job of the pass.
///
/// A healthy sweep or retirement takes milliseconds, so 15 s covers many of
/// them. One the budget does not cover is deferred: the session stays pending
/// without publishing it as ended, and the background supervision retry, which
/// has no budget, finishes it.
const STARTUP_RETIRE_BUDGET: Duration = Duration::from_secs(15);

// The budget and one sweep grace take at most half of the start timeout; the
// other half is left to the rest of startup.
const _: () = assert!(
    STARTUP_RETIRE_BUDGET.as_secs() + DEV_SWEEP_GRACE.as_secs()
        <= DAEMON_START_TIMEOUT.as_secs() / 2
);

tokio::task_local! {
    /// What is left of [`STARTUP_RETIRE_BUDGET`] in the startup pass of the
    /// current task; unset outside a startup pass.
    static STARTUP_RETIRE_REMAINING: Cell<Duration>;
}

/// Runs `operation`, a startup pass, with one sweep and retirement budget.
///
/// Only time waited inside a sweep or retirement spends the budget. It belongs
/// to the current task: work in a task that `operation` spawns is not bounded.
pub(crate) async fn with_startup_retire_budget<F: Future>(operation: F) -> F::Output {
    STARTUP_RETIRE_REMAINING
        .scope(Cell::new(STARTUP_RETIRE_BUDGET), operation)
        .await
}

/// Awaits `wait` within what is left of the startup retirement budget.
///
/// Returns `None` when the budget ran out: `wait` is then dropped, or, with
/// nothing left, never polled. Outside a startup pass it is awaited without a
/// bound of its own.
pub(crate) async fn within_startup_retire_budget<F: Future>(wait: F) -> Option<F::Output> {
    let Ok(remaining) = STARTUP_RETIRE_REMAINING.try_with(Cell::get) else {
        return Some(wait.await);
    };
    if remaining.is_zero() {
        return None;
    }
    let started = Instant::now();
    let output = tokio::time::timeout(remaining, wait).await.ok();
    STARTUP_RETIRE_REMAINING.with(|left| left.set(remaining.saturating_sub(started.elapsed())));
    output
}

/// The error of a retirement the startup budget did not cover, the same as the
/// one of a retirement that outlived the supervisor's settle bound.
pub(super) fn retirement_timed_out() -> SupervisorError {
    SupervisorError::Timeout {
        operation: "retire",
    }
}

impl Lifecycle<'_> {
    /// Retires the job `id`, after any attempt for it still in flight.
    ///
    /// During startup reconciliation the caller waits within the shared budget,
    /// while the retirement it started runs on in its own task. With the budget
    /// spent no retirement is started. Outside a startup pass the retirement
    /// runs in the caller's task.
    ///
    /// # Errors
    ///
    /// Returns the supervisor error, [`SupervisorError::NotFound`] included,
    /// and [`SupervisorError::Timeout`] when the budget ran out first.
    ///
    /// # Panics
    ///
    /// Resumes a panic of the supervisor's retirement.
    pub(crate) async fn retire_job(&self, id: &ServiceId) -> Result<(), SupervisorError> {
        let locks = Arc::clone(self.tasks.retirement_locks());
        let Ok(remaining) = STARTUP_RETIRE_REMAINING.try_with(Cell::get) else {
            let _exclusive = locks.acquire(&id.to_string()).await;
            return self.supervisor.retire(id).await;
        };
        if remaining.is_zero() {
            return Err(retirement_timed_out());
        }
        let supervisor = Arc::clone(self.supervisor);
        let job = id.clone();
        let attempt = self.tasks.spawn_retirement(async move {
            let _exclusive = locks.acquire(&job.to_string()).await;
            supervisor.retire(&job).await
        });
        match within_startup_retire_budget(attempt).await {
            Some(Ok(retired)) => retired,
            Some(Err(failed)) if failed.is_panic() => {
                std::panic::resume_unwind(failed.into_panic())
            }
            // A task refused by a started shutdown, or the budget giving up.
            Some(Err(_)) | None => Err(retirement_timed_out()),
        }
    }
}
