//! How long the daemon waits for a worker's answer to each request.

// Rust guideline compliant 2026-12-22

use std::time::Duration;

use pohunek_worker_protocol::{RequestKind, SANDBOX_CONFIRM_DEADLINE};

/// How long the worker has to answer `kind`, where `answer` is the deadline of
/// a request that waits on nothing of its own.
///
/// A sandboxed `initialize` is answered after the supervisor confirmed or ran
/// out of time, and a refused one only after the worker stopped it, so the
/// daemon waits for both on top: it always outlasts the worker.
pub(super) fn answer_deadline(kind: &RequestKind, answer: Duration) -> Duration {
    match kind {
        RequestKind::Initialize { initialize, .. } if initialize.sandbox.is_some() => {
            let stop = initialize.stop_policy;
            answer
                .saturating_add(SANDBOX_CONFIRM_DEADLINE)
                .saturating_add(Duration::from_millis(stop.grace_ms()))
                .saturating_add(Duration::from_millis(stop.kill_reap_ms().unwrap_or(0)))
        }
        _ => answer,
    }
}

/// Whether the worker's answer to `kind` is bounded by the answer deadline.
///
/// An input write is delivered on the worker's own stall policy and a stop has
/// its own bound, so neither is cut short by the generic deadline.
pub(super) const fn answer_is_bounded(kind: &RequestKind) -> bool {
    !matches!(
        kind,
        RequestKind::WritePlan { .. } | RequestKind::Stop { .. }
    )
}
