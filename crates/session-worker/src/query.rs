//! Answers the basic terminal queries of the PTY child while no client is
//! attached (issue #2535).
//!
//! A program started in a detached session asks its terminal for the primary
//! device attributes, the operator status and the cursor position and waits
//! for the reply; without an attached client nothing answers, so the program
//! waits out its own timeout. This module queues one reply per completed
//! query while the PTY has no attached client, and a task writes the replies
//! through the [`WriteCoordinator`] the same way the OSC 7501 probe replies
//! are written: between input plans and attach frames, never inside a
//! fragment. Once a client is attached, its terminal answers the queries
//! itself and the documented pass-through of the attach path applies, so the
//! worker stops queueing replies immediately.

// Rust guideline compliant 2026-11-29

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;
use tracing::{event, Level};

use crate::input::{InputFragment, WriteCoordinator};

/// How many query replies may wait for the writer at once.
///
/// A program that produces more than this many unanswered queries has asked
/// in a loop it cannot read fast enough; the extra replies are worthless, so
/// they are dropped instead of growing the queue unbounded. The bound is per
/// PTY and counts only detached answering, which no attached client sees.
const MAX_PENDING_REPLIES: usize = 16;

/// The live attach streams of one PTY.
///
/// Zero means no client is attached and the worker answers the basic
/// queries; a value above zero means a client's terminal is on the stream.
/// The counter is shared between the query responder and the server, which
/// raises it for the lifetime of each attach stream.
pub type AttachedStreams = Arc<AtomicUsize>;

/// Raises and lowers the live-attach count of one PTY.
///
/// The server holds one guard per attach stream, so the count reaches zero
/// again exactly when the last attach stream ends, however it ends. Tests of
/// the worker hold one to act as an attached client.
#[derive(Debug)]
pub struct AttachStreamGuard(AttachedStreams);

impl AttachStreamGuard {
    /// Raises the count for the lifetime of the guard.
    #[must_use]
    pub fn raise(count: AttachedStreams) -> Self {
        count.fetch_add(1, Ordering::Release);
        Self(count)
    }
}

impl Drop for AttachStreamGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

/// The queue of pending query replies of one PTY.
#[derive(Debug)]
pub(crate) struct QueryReplies {
    /// The live attach streams; zero means the worker may answer.
    attached: AttachedStreams,
    /// Replies waiting for the writer, in query order.
    pending: Mutex<VecDeque<Vec<u8>>>,
    /// Replies dropped because the queue was full.
    withheld: AtomicU64,
    closed: AtomicBool,
    wake: Notify,
}

impl QueryReplies {
    /// Creates the responder of one PTY.
    pub(crate) fn new(attached: AttachedStreams) -> Arc<Self> {
        Arc::new(Self {
            attached,
            pending: Mutex::new(VecDeque::new()),
            withheld: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            wake: Notify::new(),
        })
    }

    /// Queues one reply, unless a client is attached or the queue is full.
    pub(crate) fn queue(&self, reply: Vec<u8>) {
        if self.attached.load(Ordering::Acquire) > 0 {
            return;
        }
        eprintln!(
            "DBGQ queue attached={}",
            self.attached.load(Ordering::Acquire)
        );
        if self.attached.load(Ordering::Acquire) > 0 {
            return;
        }
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending.len() >= MAX_PENDING_REPLIES {
            drop(pending);
            self.withheld.fetch_add(1, Ordering::Release);
            event!(
                name: "worker.query.reply.withheld",
                Level::DEBUG,
                "terminal query reply withheld: too many unanswered queries",
            );
            return;
        }
        pending.push_back(reply);
        drop(pending);
        self.wake.notify_one();
    }

    /// How many replies were dropped because the queue was full.
    pub(crate) fn withheld(&self) -> u64 {
        self.withheld.load(Ordering::Acquire)
    }

    /// Ends the queue; a waiting task observes it and stops.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.wake.notify_one();
    }

    /// Waits until a reply is pending, or returns `false` once the queue is
    /// closed.
    async fn wait(&self) -> bool {
        loop {
            if self.closed.load(Ordering::Acquire) {
                return false;
            }
            if !self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
            {
                return true;
            }
            self.wake.notified().await;
        }
    }

    /// Drains the pending replies in order.
    fn take_pending(&self) -> Vec<Vec<u8>> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect()
    }
}

/// Writes one reply per queued query until the queue closes.
///
/// A reply the PTY does not accept within the control stall bound is dropped:
/// the program then reads no answer for that query, as before this worker
/// answered at all.
pub(crate) async fn answer_queries(replies: Arc<QueryReplies>, input: WriteCoordinator) {
    while replies.wait().await {
        for reply in replies.take_pending() {
            let fragment = InputFragment {
                bytes: reply,
                delay_after: std::time::Duration::ZERO,
            };
            if let Err(error) = input.execute_reply(fragment, || {}).await {
                event!(
                    name: "worker.query.reply.dropped",
                    Level::DEBUG,
                    error.message = %error,
                    "terminal query reply dropped: {{error.message}}",
                );
            }
        }
    }
}
