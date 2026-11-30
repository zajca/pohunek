//! Answers the terminal queries of the PTY child while no owner stream is
//! attached: the basic queries DA1, DSR 5 and CPR (issue #2535) and the
//! OSC 7501 program-status probe.
//!
//! A program started in a detached session asks its terminal for the primary
//! device attributes, the operator status and the cursor position and waits
//! for the reply; without an owner stream nothing answers, so the program
//! waits out its own timeout. This module queues one reply per completed
//! query while the PTY has no owner stream, and a task writes the replies
//! through the [`WriteCoordinator`]: between input plans and attach frames,
//! never inside a fragment. While an owner stream is attached, that client's
//! terminal answers the basic queries itself and the documented pass-through
//! of the attach path applies, so the worker stops queueing those replies
//! immediately. A viewer-only session is answered here: a viewer has no
//! terminal that could own the reply it would have to write into the tty.
//!
//! Probe replies and basic-query replies share this one queue and this one
//! writer task, and are queued in stream order: a program that asks a probe
//! and a basic query in one burst reads the answers in the order it asked,
//! the way a real terminal answers. The order is load-bearing: pi 1.4.0
//! never announces its program status (`OSC 7501;state=idle`) when the DA1
//! reply reaches it before the probe reply.

// Rust guideline compliant 2026-11-29

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pohunek_terminal::PROBE_REPLY;
use tokio::sync::Notify;
use tracing::{event, Level};

use crate::input::{InputFragment, WriteCoordinator};
use crate::probe::ForegroundProbeFilter;

/// How many query replies may wait for the writer at once.
///
/// A program that produces more than this many unanswered queries has asked
/// in a loop it cannot read fast enough; the extra replies are worthless, so
/// they are dropped instead of growing the queue unbounded. The bound is per
/// PTY and counts only detached answering, which no attached client sees.
const MAX_PENDING_REPLIES: usize = 16;

/// The live attach streams of one PTY, by role.
///
/// `owners` counts the streams that own the session's input and geometry,
/// which is what the basic-query responder reads: with no owner stream live
/// the program has no terminal to answer it, because the daemon drops viewer
/// input. A promoted viewer joins the count and a demoted owner leaves it, so
/// the role follows the stream's own lifetime and updates.
#[cfg_attr(
    not(feature = "test-util"),
    allow(
        unreachable_pub,
        reason = "only the test-util re-export in lib.rs makes these public"
    )
)]
#[derive(Debug, Default)]
pub struct AttachedStreams {
    owners: AtomicUsize,
}

impl AttachedStreams {
    /// Whether any attach stream that owns the session is live.
    pub(crate) fn has_owner(&self) -> bool {
        self.owners.load(Ordering::Acquire) > 0
    }

    fn add_owner(&self) {
        self.owners.fetch_add(1, Ordering::Release);
    }

    fn remove_owner(&self) {
        self.owners.fetch_sub(1, Ordering::Release);
    }
}

/// Raises and lowers the owner count of one PTY.
///
/// The server holds one guard per attach stream, so the count is the number
/// of live streams whose current role owns the session: it is raised when
/// such a stream opens, follows a midstream role change, and is lowered when
/// the stream ends, however it ends. Tests of the worker hold one to act as
/// an owning attached client.
#[derive(Debug)]
#[cfg_attr(
    not(feature = "test-util"),
    allow(
        unreachable_pub,
        reason = "only the test-util re-export in lib.rs makes this public"
    )
)]
pub struct AttachStreamGuard {
    count: Arc<AttachedStreams>,
    owner: AtomicBool,
}

impl AttachStreamGuard {
    /// Raises the count for the lifetime of the guard.
    #[must_use]
    #[cfg_attr(
        not(feature = "test-util"),
        allow(
            unreachable_pub,
            reason = "only the test-util re-export in lib.rs makes this public"
        )
    )]
    pub fn raise(count: Arc<AttachedStreams>, owner: bool) -> Self {
        if owner {
            count.add_owner();
        }
        Self {
            count,
            owner: AtomicBool::new(owner),
        }
    }

    /// Records the role the daemon reports for this stream.
    ///
    /// A promoted viewer becomes the owner mid-stream: its own terminal
    /// answers the program from then on, so the worker stops. A demoted owner
    /// goes the other way, which is why the count follows the role and not
    /// only the stream's lifetime.
    pub(crate) fn set_owner(&self, owner: bool) {
        if self.owner.swap(owner, Ordering::AcqRel) == owner {
            return;
        }
        if owner {
            self.count.add_owner();
        } else {
            self.count.remove_owner();
        }
    }
}

impl Drop for AttachStreamGuard {
    fn drop(&mut self) {
        if self.owner.load(Ordering::Acquire) {
            self.count.remove_owner();
        }
    }
}

/// One queued reply of one PTY.
#[derive(Debug)]
pub(crate) enum PendingReply {
    /// An OSC 7501 probe reply; the foreground filter decides at write time.
    Probe,
    /// A basic-query reply (DA1, DSR 5 or CPR), bytes ready to write.
    Query(Vec<u8>),
}

/// The queue of pending query replies of one PTY.
///
/// Probe replies and basic-query replies share the queue so the single
/// writer task writes them in the stream order they were queued in.
#[derive(Debug)]
pub(crate) struct QueryReplies {
    /// The live attach streams; zero means the worker may answer the basic
    /// queries. Probe replies are not gated on it: a session whose own
    /// runtime answers the probe does so while detached and attached alike.
    attached: Arc<AttachedStreams>,
    /// Replies waiting for the writer, in stream order.
    pending: Mutex<VecDeque<PendingReply>>,
    /// Basic-query replies dropped because the queue was full.
    withheld_queries: AtomicU64,
    /// Probe replies dropped: the foreground filter refused them or the
    /// queue was full.
    withheld_probes: AtomicU64,
    closed: AtomicBool,
    wake: Notify,
}

impl QueryReplies {
    /// Creates the responder of one PTY.
    pub(crate) fn new(attached: Arc<AttachedStreams>) -> Arc<Self> {
        Arc::new(Self {
            attached,
            pending: Mutex::new(VecDeque::new()),
            withheld_queries: AtomicU64::new(0),
            withheld_probes: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            wake: Notify::new(),
        })
    }

    /// Queues a probe reply. Every admitted probe takes one queue slot and
    /// keeps its place in the stream order; the writer task does not
    /// coalesce them.
    pub(crate) fn queue_probe(&self) {
        self.push(PendingReply::Probe);
    }

    /// Queues one basic-query reply, unless an owner is attached or the
    /// queue is full.
    pub(crate) fn queue_query(&self, reply: Vec<u8>) {
        if self.attached.has_owner() {
            return;
        }
        self.push(PendingReply::Query(reply));
    }

    fn push(&self, reply: PendingReply) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending.len() >= MAX_PENDING_REPLIES {
            drop(pending);
            match reply {
                PendingReply::Query(_) => {
                    self.withheld_queries.fetch_add(1, Ordering::Release);
                    event!(
                        name: "worker.query.reply.withheld",
                        Level::DEBUG,
                        "terminal query reply withheld: too many unanswered queries",
                    );
                }
                PendingReply::Probe => {
                    self.withheld_probes.fetch_add(1, Ordering::Release);
                }
            }
            return;
        }
        pending.push_back(reply);
        drop(pending);
        self.wake.notify_one();
    }

    /// Counts one probe reply the foreground filter refused, after its
    /// decision is final.
    pub(crate) fn note_probe_withheld(&self) {
        self.withheld_probes.fetch_add(1, Ordering::Release);
    }

    /// How many basic-query replies were dropped because the queue was full.
    #[cfg(feature = "test-util")]
    pub(crate) fn withheld_queries(&self) -> u64 {
        self.withheld_queries.load(Ordering::Acquire)
    }

    /// How many probe replies were dropped so far: the foreground filter
    /// refused them or the queue was full.
    pub(crate) fn withheld_probes(&self) -> u64 {
        self.withheld_probes.load(Ordering::Acquire)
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
    fn take_pending(&self) -> Vec<PendingReply> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect()
    }
}

/// Writes the queued replies in stream order until the queue closes.
///
/// A reply the PTY does not accept within the control stall bound is dropped:
/// the program then reads no answer for that query, as before this worker
/// answered at all.
pub(crate) async fn answer_replies(
    replies: Arc<QueryReplies>,
    input: WriteCoordinator,
    filter: Option<Arc<ForegroundProbeFilter>>,
) {
    while replies.wait().await {
        for reply in replies.take_pending() {
            let bytes = match reply {
                PendingReply::Query(bytes) => bytes,
                PendingReply::Probe => {
                    if let Some(filter) = &filter {
                        let checked = Arc::clone(filter);
                        let allowed = tokio::task::spawn_blocking(move || checked.allows())
                            .await
                            .unwrap_or(false);
                        if !allowed {
                            replies.note_probe_withheld();
                            event!(
                                name: "worker.probe.reply.withheld",
                                Level::DEBUG,
                                "program status probe not answered: the foreground program is not listed",
                            );
                            continue;
                        }
                    }
                    PROBE_REPLY.to_vec()
                }
            };
            let fragment = InputFragment {
                bytes,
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
