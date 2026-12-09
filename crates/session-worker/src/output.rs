//! Maintains bounded output history and atomic subscriptions.

// Rust guideline compliant 2026-09-14

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use pohunek_worker_protocol::OutputSearchHit;
use tokio::sync::Notify;

use pohunek_terminal::{
    cursor_reply, CompletedQuery, ProbeGuard, ProbeSpan, Query, ScreenLink, TerminalSnapshot,
    TerminalTracker, ATTRIBUTES_REPLY, STATUS_REPLY,
};
use pohunek_worker_protocol::{
    ControlCode, ControlError, MAX_DATA_PAYLOAD_BYTES, OUTPUT_SEARCH_EXCERPT_BYTES,
    OUTPUT_SEARCH_PATTERN_BYTES, OUTPUT_SEARCH_REGEX_SIZE_LIMIT,
};

use crate::query::{AttachedStreams, QueryReplies};

/// Output-ring failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RingError {
    /// A memory budget is zero.
    #[error("{field} must be greater than zero")]
    InvalidLimit {
        /// Invalid field name.
        field: &'static str,
    },
    /// A search pattern does not compile within the size limit.
    #[error("search pattern failed to compile: {0}")]
    BadPattern(String),
    /// The runtime's byte offset would overflow.
    #[error("runtime output offset overflowed")]
    OffsetOverflow,
    /// A requested offset is beyond produced output.
    #[error("requested output offset {requested} is beyond next offset {next}")]
    OffsetAhead {
        /// Rejected offset.
        requested: u64,
        /// Current next offset.
        next: u64,
    },
    /// Bytes were submitted after the PTY output reached EOF.
    #[error("runtime output is already closed")]
    Closed,
}

/// Contiguous PTY output with its runtime offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputChunk {
    /// Offset of the first payload byte.
    pub offset: u64,
    /// Raw PTY bytes; clones share one allocation.
    pub bytes: Arc<[u8]>,
}

impl OutputChunk {
    fn end(&self) -> u64 {
        self.offset
            .saturating_add(u64::try_from(self.bytes.len()).unwrap_or(u64::MAX))
    }
}

/// Atomic output snapshot used to seed a subscription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputSnapshot {
    /// Requested retained bytes are replayable.
    Replay {
        /// Retained bytes beginning at the requested offset.
        chunk: OutputChunk,
        /// First live-output offset after the snapshot.
        watermark: u64,
    },
    /// Requested bytes were evicted and require a terminal repaint.
    Gap {
        /// Missing output interval.
        missing: Range<u64>,
        /// Complete terminal state at the recovery watermark.
        terminal: TerminalSnapshot,
    },
}

/// One bounded page of retained PTY output for a control-plane observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservationPage {
    /// First retained byte offset.
    pub history_start_offset: u64,
    /// Offset of the first returned byte.
    pub start_offset: u64,
    /// Offset immediately after returned bytes.
    pub next_offset: u64,
    /// Current output end for the runtime.
    pub runtime_end_offset: u64,
    /// Returned opaque PTY bytes.
    pub bytes: Vec<u8>,
    /// Missing prefix when an explicit cursor was evicted.
    pub gap: Option<Range<u64>>,
    /// More retained bytes are immediately available.
    pub has_more: bool,
    /// Whether the output source has reached EOF.
    pub exited: bool,
}

/// Outcome of one bounded retained-output search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RingSearch {
    /// Matches in offset order, at most the requested hit cap.
    pub hits: Vec<OutputSearchHit>,
    /// First retained byte offset the scan covered.
    pub history_start_offset: u64,
    /// Offset immediately after the scanned retained bytes.
    pub end_offset: u64,
    /// Whether every retained byte was scanned and every found match kept.
    pub complete: bool,
    /// Whether the deadline ended the scan before the retained end.
    pub deadline_hit: bool,
}

/// Bytes before the match kept in a search excerpt when the line is longer.
///
/// Keeps the match visible with a little left-hand context; the full line is
/// recoverable through `line_start`.
const SEARCH_EXCERPT_BEFORE_BYTES: usize = 64;

/// Builds one hit: absolute offsets of the match and its containing line, and
/// a bounded lossy UTF-8 excerpt of that line around the match.
///
/// The excerpt is at most [`OUTPUT_SEARCH_EXCERPT_BYTES`] bytes and both of its
/// edges lie on a UTF-8 character boundary of the retained bytes, so a window
/// that starts or ends beside a match in a multi-byte line never decodes a
/// partial codepoint into U+FFFD.
fn build_search_hit(bytes: &[u8], base: u64, match_start: u64) -> OutputSearchHit {
    let relative_start =
        usize::try_from(match_start - base).expect("match position within the snapshot buffer");
    let line_start = bytes[..relative_start]
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |position| position + 1);
    let line_end = bytes[relative_start..]
        .iter()
        .position(|byte| *byte == b'\n')
        .map_or(bytes.len(), |position| relative_start + position + 1);
    // Window starts at the line when it begins near the match, else shortly
    // before the match, and never exceeds the line or the excerpt cap.
    let mut excerpt_start =
        line_start.max(relative_start.saturating_sub(SEARCH_EXCERPT_BEFORE_BYTES));
    // Clip the window start forward to a character boundary: starting inside a
    // codepoint would decode its tail as U+FFFD and lose the first real
    // character of the excerpt. The match itself is never passed, because a
    // byte-regex match may begin inside an invalid sequence.
    while excerpt_start < relative_start
        && excerpt_start < bytes.len()
        && (bytes[excerpt_start] & 0xC0) == 0x80
    {
        excerpt_start += 1;
    }
    let mut excerpt_end = line_end
        .min(excerpt_start + OUTPUT_SEARCH_EXCERPT_BYTES)
        .max(excerpt_start);
    // Clip the window back to a UTF-8 character boundary, so the lossy decode
    // below never splits a multi-byte codepoint into a U+FFFD replacement. A
    // genuinely invalid byte inside the window still decodes lossily.
    while excerpt_end > excerpt_start
        && excerpt_end < bytes.len()
        && (bytes[excerpt_end] & 0xC0) == 0x80
    {
        excerpt_end -= 1;
    }
    let mut excerpt_bytes = &bytes[excerpt_start..excerpt_end];
    while let Some(last) = excerpt_bytes.last() {
        if *last == b'\n' || *last == b'\r' {
            excerpt_bytes = &excerpt_bytes[..excerpt_bytes.len() - 1];
        } else {
            break;
        }
    }
    let decoded = String::from_utf8_lossy(excerpt_bytes);
    // Lossy decoding replaces one invalid byte with a three-byte U+FFFD, so a
    // window of at most the cap can still decode past it; clip the decoded
    // text on a character boundary to keep the documented byte bound.
    let excerpt = if decoded.len() > OUTPUT_SEARCH_EXCERPT_BYTES {
        let mut end = OUTPUT_SEARCH_EXCERPT_BYTES;
        while !decoded.is_char_boundary(end) {
            end -= 1;
        }
        decoded[..end].to_owned()
    } else {
        decoded.into_owned()
    };
    OutputSearchHit {
        offset: match_start,
        line_start: base + line_start as u64,
        line_end: base + line_end as u64,
        excerpt,
    }
}

/// Event delivered to one bounded subscriber.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputEvent {
    /// Initial retained output.
    Replay(OutputChunk),
    /// New output after subscription.
    Output(OutputChunk),
    /// Explicit loss followed by a complete current terminal state.
    Gap {
        /// Missing output interval.
        missing: Range<u64>,
        /// Snapshot and live-output resume watermark.
        watermark: u64,
    },
    /// One bounded ANSI fragment of the terminal repaint following a gap.
    TerminalSnapshot(TerminalChunk),
    /// PTY output reached EOF.
    Exit {
        /// Final output offset.
        next_offset: u64,
    },
}

/// Immutable reason and offset recorded when PTY output closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputCompletion {
    /// The PTY reader observed natural EOF.
    Eof { next_offset: u64 },
    /// Lifecycle cleanup sealed output before the reader observed EOF.
    ForcedClosed { next_offset: u64 },
}

impl OutputCompletion {
    /// Returns the immutable terminal output offset.
    pub(crate) const fn next_offset(self) -> u64 {
        match self {
            Self::Eof { next_offset } | Self::ForcedClosed { next_offset } => next_offset,
        }
    }
}

impl OutputEvent {
    fn payload_bytes(&self) -> usize {
        match self {
            Self::Replay(chunk) | Self::Output(chunk) => chunk.bytes.len(),
            Self::TerminalSnapshot(chunk) => chunk.bytes.len(),
            Self::Gap { .. } | Self::Exit { .. } => 0,
        }
    }

    fn next_offset(&self) -> u64 {
        match self {
            Self::Replay(chunk) | Self::Output(chunk) => chunk.end(),
            Self::Gap { watermark, .. } => *watermark,
            Self::TerminalSnapshot(chunk) => chunk.terminal.watermark,
            Self::Exit { next_offset } => *next_offset,
        }
    }
}

/// One bounded fragment of a complete terminal repaint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalChunk {
    terminal: Arc<TerminalSnapshot>,
    /// Zero-based byte offset in the complete ANSI repaint.
    pub offset: usize,
    /// Complete ANSI repaint length.
    pub total_bytes: usize,
    /// Exact ANSI bytes at `offset`.
    pub bytes: Vec<u8>,
}

impl TerminalChunk {
    /// Borrows the structured terminal state shared by all repaint fragments.
    #[must_use]
    pub fn terminal(&self) -> &TerminalSnapshot {
        &self.terminal
    }
}

/// Cloneable output actor shared by the PTY reader and server.
#[derive(Debug, Clone)]
pub struct OutputHub {
    inner: Arc<Mutex<HubState>>,
    subscriber_limit: usize,
    observation: Arc<Notify>,
}

impl OutputHub {
    /// Creates an empty output actor.
    ///
    /// # Errors
    ///
    /// Returns [`RingError::InvalidLimit`] when either memory budget is zero.
    pub fn new(
        history_limit: usize,
        subscriber_limit: usize,
        rows: u16,
        cols: u16,
    ) -> Result<Self, RingError> {
        if history_limit == 0 {
            return Err(RingError::InvalidLimit {
                field: "history_limit",
            });
        }
        if subscriber_limit == 0 {
            return Err(RingError::InvalidLimit {
                field: "subscriber_limit",
            });
        }
        let terminal = TerminalTracker::new(rows, cols);
        Ok(Self {
            inner: Arc::new(Mutex::new(HubState {
                ring: OutputRing::new(history_limit),
                terminal,
                terminal_snapshot: None,
                subscribers: Vec::new(),
                completion: None,
                probe: None,
                replies: None,
                resize_offset: None,
            })),
            subscriber_limit,
            observation: Arc::new(Notify::new()),
        })
    }

    /// Appends PTY bytes and advances every subscriber.
    ///
    /// # Errors
    ///
    /// Returns [`RingError::OffsetOverflow`] instead of wrapping offsets.
    pub fn push(&self, bytes: &[u8]) -> Result<(), RingError> {
        let mut guard = lock(&self.inner);
        if guard.completion.is_some() && !bytes.is_empty() {
            return Err(RingError::Closed);
        }
        let offset = guard.ring.push(bytes)?;
        if bytes.is_empty() {
            return Ok(());
        }
        guard.terminal_snapshot = None;
        let completed_queries = guard.terminal.feed_queries(bytes);
        let probes = guard.terminal.take_probes();
        // Probe replies and basic-query replies share one queue and are
        // queued in stream order: a program that asks a probe and a basic
        // query in one burst reads the answers in the order it asked, like
        // on a real terminal. The order is load-bearing — pi 1.4.0 never
        // announces its program status when the DA1 reply overtakes the
        // probe reply.
        let replies = guard.replies.clone();
        let mut probe = guard.probe.as_mut();
        if replies.is_some() || probe.is_some() {
            let mut queries = completed_queries.into_iter().peekable();
            let mut spans = probes.into_iter().peekable();
            while let Some(next) = merge_next(&mut spans, &mut queries) {
                match next {
                    NextReply::Probe(span) => {
                        if let Some(responder) = probe.as_mut() {
                            if responder.guard.admit(span) {
                                if let Some(replies) = &replies {
                                    replies.queue_probe();
                                }
                            }
                        }
                    }
                    NextReply::Query(query) => {
                        if let Some(replies) = &replies {
                            // A failed cursor read answers nothing: a wrong
                            // cursor is worse than no answer, and the program
                            // falls back on its timeout.
                            let reply = match query.query {
                                Query::Attributes => Some(ATTRIBUTES_REPLY.to_vec()),
                                Query::Status => Some(STATUS_REPLY.to_vec()),
                                Query::Cursor => query.cursor.map(cursor_reply),
                            };
                            if let Some(reply) = reply {
                                replies.queue_query(reply);
                            }
                        }
                    }
                }
            }
        }
        let state = &mut *guard;
        let next_offset = state.ring.next_offset;
        let terminal = &state.terminal;
        let subscribers = &mut state.subscribers;
        let mut built: Option<Arc<TerminalSnapshot>> = None;
        let mut shared: Option<OutputChunk> = None;
        let mut retained = Vec::with_capacity(subscribers.len());
        for weak in subscribers.drain(..) {
            if let Some(queue) = weak.upgrade() {
                let chunk = shared
                    .get_or_insert_with(|| OutputChunk {
                        offset,
                        bytes: Arc::from(bytes),
                    })
                    .clone();
                queue.push_output(chunk, || {
                    if let Some(snapshot) = &built {
                        return Arc::clone(snapshot);
                    }
                    // Only a good snapshot is cached (`built`); a degraded one
                    // is served for this gap but the next read retries the
                    // backend (issue #2593 finding 8).
                    match terminal.try_snapshot(next_offset) {
                        Ok(snapshot) => {
                            let snapshot = Arc::new(snapshot);
                            built = Some(Arc::clone(&snapshot));
                            snapshot
                        }
                        Err(error) => {
                            tracing::warn!(
                                error = %error,
                                "the terminal snapshot failed; serving a degraded snapshot"
                            );
                            Arc::new(terminal.degraded_snapshot(next_offset))
                        }
                    }
                });
                retained.push(Arc::downgrade(&queue));
            }
        }
        *subscribers = retained;
        if let Some(snapshot) = built {
            state.terminal_snapshot = Some(snapshot);
        }
        drop(guard);
        self.observation.notify_waiters();
        Ok(())
    }

    /// Starts queueing a reply for every answerable OSC 7501 probe.
    ///
    /// Call it before the first output is pushed, so no probe is missed. The
    /// probe replies join the shared reply queue of [`Self::answer_queries`]
    /// in stream order.
    ///
    /// `conditional` marks a responder that answers only some programs; the
    /// terminal's own reply is then not the worker's to drop.
    pub(crate) fn answer_probes(&self, attached: Arc<AttachedStreams>, conditional: bool) {
        let mut state = lock(&self.inner);
        state.ensure_replies(attached);
        state.probe = Some(ProbeResponder {
            guard: ProbeGuard::default(),
            conditional,
        });
    }

    /// Arms the basic-query responder, which answers every DA1, DSR 5 and CPR
    /// query of the PTY while `attached` counts no owner attach stream. The
    /// same queue also carries the probe replies armed by
    /// [`Self::answer_probes`].
    ///
    /// Call it before the first output is pushed, so no query is missed.
    pub(crate) fn answer_queries(&self, attached: Arc<AttachedStreams>) -> Arc<QueryReplies> {
        lock(&self.inner).ensure_replies(attached)
    }

    /// How many query replies were dropped while no writer could take them.
    #[cfg(feature = "test-util")]
    pub(crate) fn withheld_query_replies(&self) -> u64 {
        lock(&self.inner)
            .replies
            .as_ref()
            .map_or(0, |replies| replies.withheld_queries())
    }

    /// Whether [`Self::answer_probes`] armed a responder that answers every
    /// probe, so it is the only responder of the PTY.
    pub(crate) fn answers_probes(&self) -> bool {
        lock(&self.inner)
            .probe
            .as_ref()
            .is_some_and(|responder| !responder.conditional)
    }

    /// How many probe replies were dropped so far: the foreground filter
    /// refused them or the reply queue was full.
    pub(crate) fn withheld_probe_replies(&self) -> u64 {
        lock(&self.inner)
            .replies
            .as_ref()
            .map_or(0, |replies| replies.withheld_probes())
    }

    /// Atomically snapshots retained output and registers a live subscriber.
    ///
    /// # Errors
    ///
    /// Returns [`RingError::OffsetAhead`] when `after_offset` is in the future.
    pub fn subscribe(&self, after_offset: Option<u64>) -> Result<OutputSubscriber, RingError> {
        let mut state = lock(&self.inner);
        let seed = state.subscription_seed(after_offset)?;
        Ok(self.register_subscriber(&mut state, seed))
    }

    /// Atomically captures the current terminal repaint and registers a live
    /// subscriber at the snapshot watermark.
    #[must_use]
    pub fn subscribe_terminal_snapshot(&self) -> OutputSubscriber {
        let mut state = lock(&self.inner);
        let seed = QueueSeed::Snapshot {
            terminal: state.current_snapshot(),
        };
        self.register_subscriber(&mut state, seed)
    }

    fn register_subscriber(&self, state: &mut HubState, seed: QueueSeed) -> OutputSubscriber {
        let queue = Arc::new(SubscriberQueue::new(self.subscriber_limit, seed));
        if let Some(completion) = state.completion {
            queue.push_terminal(completion.next_offset());
        } else {
            state.subscribers.push(Arc::downgrade(&queue));
        }
        OutputSubscriber {
            hub: Arc::clone(&self.inner),
            queue,
        }
    }

    /// Captures output without registering a subscriber.
    ///
    /// # Errors
    ///
    /// Returns [`RingError::OffsetAhead`] when `after_offset` is in the future.
    pub fn snapshot(&self, after_offset: Option<u64>) -> Result<OutputSnapshot, RingError> {
        lock(&self.inner).snapshot(after_offset)
    }

    /// Returns one bounded page without registering an attach subscriber.
    ///
    /// # Errors
    ///
    /// Returns [`RingError::OffsetAhead`] for a cursor beyond produced output.
    pub fn observe(
        &self,
        after_offset: Option<u64>,
        max_bytes: usize,
    ) -> Result<ObservationPage, RingError> {
        lock(&self.inner).observe(after_offset, max_bytes)
    }

    /// Waits for output, exit, or cancellation without retaining the ring lock.
    ///
    /// The waiter registers before it rechecks `observed_end`, closing the
    /// snapshot-to-wait race when a PTY reader appends output concurrently.
    pub async fn wait_for_observation(
        &self,
        observed_end: u64,
        cancellation: &tokio_util::sync::CancellationToken,
    ) {
        let notified = self.observation.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        {
            let state = lock(&self.inner);
            if state.ring.next_offset != observed_end || state.completion.is_some() {
                return;
            }
        }
        tokio::select! {
            () = &mut notified => {}
            () = cancellation.cancelled() => {}
        }
    }

    /// Runs one bounded regex search over a snapshot of the retained ring.
    ///
    /// The snapshot copies the retained bytes under the ring lock (one
    /// transient allocation bounded by the ring's own history budget); the
    /// scan and excerpt building then run
    /// without the lock, so a concurrent PTY push is never blocked by the
    /// scan. The scan is one linear pass over the whole snapshot, so a match
    /// of any length the snapshot holds is reported whole. Matches are
    /// reported in offset order, capped at `max_hits`; the deadline, checked
    /// between matches, ends the scan with [`RingSearch::complete`] false —
    /// a stretch of the snapshot that produces no match cannot be
    /// interrupted, so the scan may run one pass past the deadline at most.
    /// Retained bytes are opaque PTY bytes, so the pattern is compiled as a
    /// byte regex and excerpts decode lossily.
    ///
    /// # Errors
    ///
    /// Returns [`RingError::BadPattern`] when `pattern` does not compile, and
    /// [`RingError::InvalidLimit`] for a zero hit cap.
    pub fn search(
        &self,
        pattern: &str,
        max_hits: usize,
        deadline: Instant,
    ) -> Result<RingSearch, RingError> {
        if pattern.len() > OUTPUT_SEARCH_PATTERN_BYTES {
            return Err(RingError::InvalidLimit { field: "pattern" });
        }
        if max_hits == 0 {
            return Err(RingError::InvalidLimit { field: "max_hits" });
        }
        let regex = regex::bytes::RegexBuilder::new(pattern)
            .size_limit(OUTPUT_SEARCH_REGEX_SIZE_LIMIT)
            .build()
            .map_err(|error| RingError::BadPattern(error.to_string()))?;
        // One memcpy at most as large as the ring's history budget. Held only
        // for the copy, never for the scan.
        let (start, end, bytes) = {
            let state = lock(&self.inner);
            (
                state.ring.start_offset,
                state.ring.next_offset,
                state.ring.bytes.iter().copied().collect::<Vec<u8>>(),
            )
        };
        let mut hits = Vec::new();
        let mut complete = true;
        let mut deadline_hit = false;
        if !bytes.is_empty() {
            // One linear pass over the whole snapshot: a match of any length
            // the snapshot holds is reported whole, never cut at a window
            // boundary. The deadline is checked between matches; a stretch
            // that produces no match runs to the snapshot's end in one pass.
            for matched in regex.find_iter(&bytes) {
                if Instant::now() >= deadline {
                    // The deadline ended the scan before the snapshot was
                    // fully covered; matches past this point are unknown.
                    complete = false;
                    deadline_hit = true;
                    break;
                }
                if matched.start() == matched.end() {
                    // A zero-length match carries no cursor to jump to.
                    continue;
                }
                let hit = build_search_hit(
                    &bytes,
                    start,
                    (matched.start() as u64).saturating_add(start),
                );
                hits.push(hit);
                if hits.len() >= max_hits {
                    complete = false;
                    break;
                }
            }
        }
        Ok(RingSearch {
            hits,
            history_start_offset: start,
            end_offset: end,
            complete,
            deadline_hit,
        })
    }

    /// Resizes the terminal model after a successful PTY resize.
    ///
    /// Records the ring offset the geometry change happened at: output below
    /// it was produced at the old size, so a resume whose replay range reaches
    /// below it cannot replay and must fall back to a snapshot.
    pub fn resize(&self, rows: u16, cols: u16) {
        let mut state = lock(&self.inner);
        state.terminal.resize(rows, cols);
        state.terminal_snapshot = None;
        state.resize_offset = Some(state.ring.next_offset);
    }

    /// The ring offset the most recent geometry change happened at, if any.
    ///
    /// Output below the returned offset was produced at the previous size.
    #[must_use]
    pub fn last_resize_offset(&self) -> Option<u64> {
        lock(&self.inner).resize_offset
    }

    /// Whether replaying the retained ring range `[after_offset, next)` would
    /// answer a terminal query or fire a side effect from stale bytes.
    ///
    /// The scan starts at the beginning of the escape sequence that contains
    /// `after_offset`: the client kept its terminal across the reconnect, so a
    /// query whose head it received before the disconnect completes from
    /// replayed tail bytes and answers a second time. When the retained bytes
    /// cannot prove the boundary clean of a sequence head the ring evicted,
    /// the replay falls back to a snapshot. The ring range is scanned in
    /// place, so the hub lock holds for the linear scan alone and never
    /// copies the range.
    ///
    /// A range that was already evicted reports `false`: the gap path seeds a
    /// snapshot regardless. An offset at or ahead of the ring end scans an
    /// empty range and reports `false`.
    #[must_use]
    pub fn replay_has_terminal_side_effects(&self, after_offset: u64) -> bool {
        let state = lock(&self.inner);
        let ring = &state.ring;
        let next = ring.next_offset;
        if after_offset < ring.start_offset || after_offset >= next {
            return false;
        }
        let boundary =
            usize::try_from(after_offset - ring.start_offset).unwrap_or(ring.bytes.len());
        // At most two contiguous slices of the deque: the scan below reads
        // them in place, so the lock holds for the linear scan alone.
        let (head, tail) = ring.bytes.as_slices();
        let retained = crate::side_effects::RingBytes::new(head, tail);
        let origin =
            crate::side_effects::replay_scan_origin(&retained, boundary, ring.start_offset == 0);
        let from = match origin {
            crate::side_effects::ReplayScanOrigin::From(from) => from,
            crate::side_effects::ReplayScanOrigin::Undecidable => return true,
        };
        crate::side_effects::contains_terminal_side_effects(&retained.tail_from(from))
    }

    /// Marks output EOF and wakes every subscriber.
    pub fn mark_exit(&self) {
        self.close(OutputCloseReason::Eof);
    }

    /// Seals output at its current offset for lifecycle-forced cleanup.
    pub(crate) fn force_close(&self) -> OutputCompletion {
        self.close(OutputCloseReason::Forced)
    }

    /// Returns the immutable output completion once sealed.
    pub(crate) fn completion(&self) -> Option<OutputCompletion> {
        lock(&self.inner).completion
    }

    fn close(&self, reason: OutputCloseReason) -> OutputCompletion {
        let mut state = lock(&self.inner);
        if let Some(completion) = state.completion {
            return completion;
        }
        let next_offset = state.ring.next_offset;
        let completion = match reason {
            OutputCloseReason::Eof => OutputCompletion::Eof { next_offset },
            OutputCloseReason::Forced => OutputCompletion::ForcedClosed { next_offset },
        };
        state.completion = Some(completion);
        if let Some(replies) = &state.replies {
            replies.close();
        }
        for weak in state.subscribers.drain(..) {
            if let Some(queue) = weak.upgrade() {
                queue.push_terminal(next_offset);
            }
        }
        drop(state);
        self.observation.notify_waiters();
        completion
    }

    /// Returns the next output offset.
    #[must_use]
    pub fn next_offset(&self) -> u64 {
        lock(&self.inner).ring.next_offset
    }

    /// Returns the first retained output offset.
    #[must_use]
    pub fn history_start_offset(&self) -> u64 {
        lock(&self.inner).ring.start_offset
    }

    /// Returns a complete current terminal snapshot.
    #[must_use]
    pub fn terminal_snapshot(&self) -> TerminalSnapshot {
        let mut state = lock(&self.inner);
        (*state.current_snapshot()).clone()
    }

    /// Returns the current terminal snapshot with the links on its screen,
    /// none with a URL longer than `max_url_bytes`.
    ///
    /// The links are computed on demand rather than with every snapshot, which
    /// the output path rebuilds after each feed. Both come from one lock hold,
    /// so they describe the same terminal state.
    ///
    /// # Errors
    ///
    /// Returns a non-retryable `RuntimeFault` when the links cannot be read: a
    /// failed hyperlink record persists until the next resize or buffer switch,
    /// and the snapshot is not served without links, so the caller can tell.
    pub fn terminal_snapshot_with_links(
        &self,
        max_url_bytes: usize,
    ) -> Result<(TerminalSnapshot, Vec<ScreenLink>), ControlError> {
        let mut state = lock(&self.inner);
        let snapshot = (*state.current_snapshot()).clone();
        let links = state
            .terminal
            .links(max_url_bytes)
            .map_err(|error| ControlError {
                code: ControlCode::RuntimeFault,
                message: error.to_string(),
                retryable: false,
            })?;
        Ok((snapshot, links))
    }
}

#[derive(Debug)]
struct HubState {
    ring: OutputRing,
    terminal: TerminalTracker,
    /// Terminal state at `ring.next_offset`, or `None` after a feed or resize.
    ///
    /// A feed mutates the parser, so a snapshot stays valid only for the ring
    /// end it was built at; `None` means the next consumer must materialize it
    /// under this lock, which is the same lock that fed the parser.
    terminal_snapshot: Option<Arc<TerminalSnapshot>>,
    subscribers: Vec<Weak<SubscriberQueue>>,
    completion: Option<OutputCompletion>,
    probe: Option<ProbeResponder>,
    /// The shared reply queue of the PTY: basic-query replies while no client
    /// is attached, and probe replies, both in stream order.
    replies: Option<Arc<QueryReplies>>,
    /// Ring offset the last `resize` happened at; output below it is old
    /// geometry. `None` until the first resize.
    resize_offset: Option<u64>,
}

/// Decides which OSC 7501 probes found in the output are answered; the
/// replies themselves join the shared reply queue of the hub.
#[derive(Debug)]
struct ProbeResponder {
    guard: ProbeGuard,
    /// Whether the replies are written only for listed foreground programs.
    conditional: bool,
}

/// The next reply of a feed, probe or basic query, whichever completed first.
#[derive(Debug)]
enum NextReply {
    Probe(ProbeSpan),
    Query(CompletedQuery),
}

/// Picks the reply that completed first in the stream, advancing the list
/// it came from. Both lists arrive sorted by their end offset.
fn merge_next(
    spans: &mut std::iter::Peekable<std::vec::IntoIter<ProbeSpan>>,
    queries: &mut std::iter::Peekable<std::vec::IntoIter<CompletedQuery>>,
) -> Option<NextReply> {
    match (spans.peek(), queries.peek()) {
        (Some(span), Some(query)) => {
            if span.end <= query.end {
                spans.next().map(NextReply::Probe)
            } else {
                queries.next().map(NextReply::Query)
            }
        }
        (Some(_), None) => spans.next().map(NextReply::Probe),
        (None, Some(_)) => queries.next().map(NextReply::Query),
        (None, None) => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputCloseReason {
    Eof,
    Forced,
}

impl HubState {
    /// Returns the shared reply queue, creating it on first arming.
    ///
    /// The basic-query responder and the probe responder arm the same queue,
    /// so both kinds of reply are written by one task in stream order.
    fn ensure_replies(&mut self, attached: Arc<AttachedStreams>) -> Arc<QueryReplies> {
        if let Some(replies) = &self.replies {
            return Arc::clone(replies);
        }
        let replies = QueryReplies::new(attached);
        self.replies = Some(Arc::clone(&replies));
        replies
    }

    /// Returns the terminal state at the current ring end.
    ///
    /// Builds and caches the snapshot when a feed or resize invalidated it. A
    /// failed backend read is served as a degraded snapshot that is NOT
    /// cached, so the next read retries the backend (issue #2593 finding 8).
    fn current_snapshot(&mut self) -> Arc<TerminalSnapshot> {
        if let Some(snapshot) = &self.terminal_snapshot {
            return Arc::clone(snapshot);
        }
        match self.terminal.try_snapshot(self.ring.next_offset) {
            Ok(snapshot) => {
                let snapshot = Arc::new(snapshot);
                self.terminal_snapshot = Some(Arc::clone(&snapshot));
                snapshot
            }
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "the terminal snapshot failed; serving a degraded snapshot"
                );
                Arc::new(self.terminal.degraded_snapshot(self.ring.next_offset))
            }
        }
    }

    fn observe(
        &self,
        after_offset: Option<u64>,
        max_bytes: usize,
    ) -> Result<ObservationPage, RingError> {
        if max_bytes == 0 {
            return Err(RingError::InvalidLimit { field: "max_bytes" });
        }
        let requested = self.validate_offset(after_offset)?;
        let history_start_offset = self.ring.start_offset;
        let runtime_end_offset = self.ring.next_offset;
        let (start_offset, gap) = match after_offset {
            Some(_) if requested < history_start_offset => {
                (history_start_offset, Some(requested..history_start_offset))
            }
            Some(_) => (requested, None),
            None => {
                let bounded = u64::try_from(max_bytes).unwrap_or(u64::MAX);
                (
                    runtime_end_offset
                        .saturating_sub(bounded)
                        .max(history_start_offset),
                    None,
                )
            }
        };
        let bytes = self.ring.bytes_from_limited(start_offset, max_bytes);
        let next_offset =
            start_offset.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        Ok(ObservationPage {
            history_start_offset,
            start_offset,
            next_offset,
            runtime_end_offset,
            bytes,
            gap,
            has_more: next_offset < runtime_end_offset,
            exited: self.completion.is_some(),
        })
    }
    fn subscription_seed(&mut self, after_offset: Option<u64>) -> Result<QueueSeed, RingError> {
        let requested = self.validate_offset(after_offset)?;
        if requested < self.ring.start_offset {
            return Ok(QueueSeed::Gap {
                missing: requested..self.ring.next_offset,
                terminal: self.current_snapshot(),
            });
        }
        Ok(QueueSeed::Replay(requested..self.ring.next_offset))
    }

    fn snapshot(&mut self, after_offset: Option<u64>) -> Result<OutputSnapshot, RingError> {
        // A fresh consumer starts at generation offset zero. If early bytes
        // were evicted, replaying only the retained suffix could begin inside
        // an escape sequence and cannot reconstruct the screen; emit the same
        // explicit gap plus complete terminal snapshot used by reconnects.
        let requested = self.validate_offset(after_offset)?;
        if requested < self.ring.start_offset {
            return Ok(OutputSnapshot::Gap {
                missing: requested..self.ring.next_offset,
                terminal: (*self.current_snapshot()).clone(),
            });
        }
        Ok(OutputSnapshot::Replay {
            chunk: OutputChunk {
                offset: requested,
                bytes: self.ring.bytes_shared_from(requested),
            },
            watermark: self.ring.next_offset,
        })
    }

    fn validate_offset(&self, after_offset: Option<u64>) -> Result<u64, RingError> {
        let requested = after_offset.unwrap_or(0);
        if requested > self.ring.next_offset {
            return Err(RingError::OffsetAhead {
                requested,
                next: self.ring.next_offset,
            });
        }
        Ok(requested)
    }
}

/// Receives bounded output events.
#[derive(Debug)]
pub struct OutputSubscriber {
    hub: Arc<Mutex<HubState>>,
    queue: Arc<SubscriberQueue>,
}

impl OutputSubscriber {
    /// Waits for the next output event.
    pub async fn recv(&mut self) -> Option<OutputEvent> {
        loop {
            let notified = self.queue.notify.notified();
            {
                let mut hub = lock(&self.hub);
                let mut state = lock(&self.queue.state);
                if let Some(event) = state.next_event(&mut hub, self.queue.event_limit) {
                    return Some(event);
                }
                if state.closed {
                    return None;
                }
            }
            notified.await;
        }
    }
}

#[derive(Debug)]
struct SubscriberQueue {
    limit: usize,
    event_limit: usize,
    state: Mutex<SubscriberState>,
    notify: Notify,
}

impl SubscriberQueue {
    fn new(limit: usize, seed: QueueSeed) -> Self {
        let expected_offset = match &seed {
            QueueSeed::Replay(range) => range.start,
            QueueSeed::Gap { missing, .. } => missing.start,
            QueueSeed::Snapshot { terminal } => terminal.watermark,
        };
        let event_limit = MAX_DATA_PAYLOAD_BYTES.min(limit);
        let (replay, snapshot) = match seed {
            QueueSeed::Replay(range) => (Some(ReplayCursor::new(range)), None),
            QueueSeed::Gap { missing, terminal } => {
                (None, Some(SnapshotCursor::new(missing, terminal)))
            }
            QueueSeed::Snapshot { terminal } => (None, Some(SnapshotCursor::without_gap(terminal))),
        };
        Self {
            limit,
            event_limit,
            state: Mutex::new(SubscriberState {
                replay,
                snapshot,
                events: VecDeque::new(),
                queued_bytes: 0,
                expected_offset,
                closed: false,
            }),
            notify: Notify::new(),
        }
    }

    fn push_output(&self, chunk: OutputChunk, snapshot: impl FnOnce() -> Arc<TerminalSnapshot>) {
        let mut state = lock(&self.state);
        let required = chunk.bytes.len();
        if state.queued_bytes.saturating_add(required) > self.limit {
            let terminal = snapshot();
            let missing = state.expected_offset..terminal.watermark;
            state.replay = None;
            state.snapshot = Some(SnapshotCursor::new(missing, terminal));
            state.events.clear();
            state.queued_bytes = 0;
        } else {
            state.queued_bytes += required;
            state.events.push_back(OutputEvent::Output(chunk));
        }
        drop(state);
        self.notify.notify_one();
    }

    fn push_terminal(&self, next_offset: u64) {
        let mut state = lock(&self.state);
        state.events.push_back(OutputEvent::Exit { next_offset });
        state.closed = true;
        drop(state);
        self.notify.notify_one();
    }
}

#[derive(Debug)]
enum QueueSeed {
    Replay(Range<u64>),
    Gap {
        missing: Range<u64>,
        terminal: Arc<TerminalSnapshot>,
    },
    Snapshot {
        terminal: Arc<TerminalSnapshot>,
    },
}

#[derive(Debug)]
struct ReplayCursor {
    next: u64,
    end: u64,
    empty_pending: bool,
}

impl ReplayCursor {
    fn new(range: Range<u64>) -> Self {
        Self {
            next: range.start,
            end: range.end,
            empty_pending: range.is_empty(),
        }
    }
}

#[derive(Debug)]
struct SnapshotCursor {
    missing: Range<u64>,
    terminal: Arc<TerminalSnapshot>,
    gap_pending: bool,
    next: usize,
}

impl SnapshotCursor {
    fn new(missing: Range<u64>, terminal: Arc<TerminalSnapshot>) -> Self {
        Self {
            missing,
            terminal,
            gap_pending: true,
            next: 0,
        }
    }

    fn without_gap(terminal: Arc<TerminalSnapshot>) -> Self {
        let watermark = terminal.watermark;
        Self {
            missing: watermark..watermark,
            terminal,
            gap_pending: false,
            next: 0,
        }
    }
}

#[derive(Debug)]
struct SubscriberState {
    replay: Option<ReplayCursor>,
    snapshot: Option<SnapshotCursor>,
    events: VecDeque<OutputEvent>,
    queued_bytes: usize,
    expected_offset: u64,
    closed: bool,
}

impl SubscriberState {
    fn next_event(&mut self, hub: &mut HubState, event_limit: usize) -> Option<OutputEvent> {
        if let Some(replay) = &mut self.replay {
            if replay.empty_pending {
                replay.empty_pending = false;
                let offset = replay.next;
                self.replay = None;
                return Some(OutputEvent::Replay(OutputChunk {
                    offset,
                    bytes: Arc::from([]),
                }));
            }
            if let Some(chunk) = hub.ring.chunk(replay.next, replay.end, event_limit) {
                replay.next = chunk.end();
                self.expected_offset = replay.next;
                if replay.next == replay.end {
                    self.replay = None;
                }
                return Some(OutputEvent::Replay(chunk));
            }

            let missing = self.expected_offset..hub.ring.next_offset;
            self.replay = None;
            self.snapshot = Some(SnapshotCursor::new(missing, hub.current_snapshot()));
            self.events.clear();
            self.queued_bytes = 0;
        }

        if let Some(snapshot) = &mut self.snapshot {
            if snapshot.gap_pending {
                snapshot.gap_pending = false;
                self.expected_offset = snapshot.terminal.watermark;
                return Some(OutputEvent::Gap {
                    missing: snapshot.missing.clone(),
                    watermark: snapshot.terminal.watermark,
                });
            }
            if snapshot.next < snapshot.terminal.ansi.len() {
                let end = snapshot
                    .next
                    .saturating_add(event_limit)
                    .min(snapshot.terminal.ansi.len());
                let event = OutputEvent::TerminalSnapshot(TerminalChunk {
                    terminal: Arc::clone(&snapshot.terminal),
                    offset: snapshot.next,
                    total_bytes: snapshot.terminal.ansi.len(),
                    bytes: snapshot.terminal.ansi[snapshot.next..end].to_vec(),
                });
                snapshot.next = end;
                if snapshot.next == snapshot.terminal.ansi.len() {
                    self.snapshot = None;
                }
                return Some(event);
            }
            self.snapshot = None;
        }

        let event = self.events.pop_front()?;
        self.queued_bytes = self.queued_bytes.saturating_sub(event.payload_bytes());
        self.expected_offset = event.next_offset();
        Some(event)
    }
}

#[derive(Debug)]
struct OutputRing {
    bytes: VecDeque<u8>,
    limit: usize,
    start_offset: u64,
    next_offset: u64,
}

impl OutputRing {
    fn new(limit: usize) -> Self {
        Self {
            bytes: VecDeque::new(),
            limit,
            start_offset: 0,
            next_offset: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) -> Result<u64, RingError> {
        let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let next = self
            .next_offset
            .checked_add(len)
            .ok_or(RingError::OffsetOverflow)?;
        let offset = self.next_offset;
        self.bytes.extend(bytes.iter().copied());
        self.next_offset = next;
        // Evict the overflow in one bulk move: a byte-at-a-time `pop_front`
        // loop costs one bounds check and one offset bump per evicted byte, so
        // a 256 KiB read into the default ring spent 258 µs of the 325 µs push
        // in it (issue #2751).
        let excess = self.bytes.len().saturating_sub(self.limit);
        if excess > 0 {
            self.bytes.drain(..excess);
            let evicted = u64::try_from(excess).unwrap_or(u64::MAX);
            self.start_offset = self
                .start_offset
                .checked_add(evicted)
                .ok_or(RingError::OffsetOverflow)?;
        }
        Ok(offset)
    }

    fn bytes_from_limited(&self, offset: u64, limit: usize) -> Vec<u8> {
        let relative =
            usize::try_from(offset.saturating_sub(self.start_offset)).unwrap_or(self.bytes.len());
        self.bytes
            .iter()
            .skip(relative)
            .take(limit)
            .copied()
            .collect()
    }

    /// Builds one `Arc` allocation directly from the ring slice.
    ///
    /// `VecDeque::range` plus `copied` is `TrustedLen`, so the `Arc`
    /// `FromIterator` specialization allocates once instead of collecting a
    /// `Vec` first.
    fn bytes_shared_from(&self, offset: u64) -> Arc<[u8]> {
        let relative =
            usize::try_from(offset.saturating_sub(self.start_offset)).unwrap_or(self.bytes.len());
        self.bytes.range(relative..).copied().collect()
    }

    fn chunk(&self, offset: u64, end: u64, limit: usize) -> Option<OutputChunk> {
        if offset < self.start_offset || offset >= end || end > self.next_offset {
            return None;
        }
        let relative = usize::try_from(offset.checked_sub(self.start_offset)?).ok()?;
        let remaining = usize::try_from(end.checked_sub(offset)?).ok()?;
        let len = remaining.min(limit);
        let bytes: Arc<[u8]> = self
            .bytes
            .range(relative..relative + len)
            .copied()
            .collect();
        Some(OutputChunk { offset, bytes })
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::{OutputCompletion, OutputEvent, OutputHub, OutputSnapshot, RingError};
    use pohunek_terminal::TerminalSnapshot;
    use pohunek_worker_protocol::{MAX_DATA_PAYLOAD_BYTES, OUTPUT_SEARCH_EXCERPT_BYTES};
    use std::sync::Arc;

    #[tokio::test]
    async fn one_push_shares_a_single_buffer_between_live_subscribers() {
        let hub = OutputHub::new(64, 64, 2, 10).expect("hub");
        let mut first = hub.subscribe(None).expect("first subscribe");
        let mut second = hub.subscribe(None).expect("second subscribe");
        hub.push(b"shared").expect("push");

        // Each seed replays the empty range first; the push then arrives as
        // a live `Output` event carrying the single shared chunk.
        let (Some(OutputEvent::Replay(_)), Some(OutputEvent::Replay(_))) =
            (first.recv().await, second.recv().await)
        else {
            panic!("both live subscribers must replay the empty seed range");
        };
        let (Some(OutputEvent::Output(first_chunk)), Some(OutputEvent::Output(second_chunk))) =
            (first.recv().await, second.recv().await)
        else {
            panic!("both live subscribers must receive the single push");
        };
        assert_eq!(first_chunk.offset, 0);
        assert_eq!(&*first_chunk.bytes, b"shared");
        assert!(Arc::ptr_eq(&first_chunk.bytes, &second_chunk.bytes));
    }

    #[test]
    fn offsets_advance_and_eviction_reports_gap() {
        let hub = OutputHub::new(4, 64, 2, 10).expect("hub");
        hub.push(b"abc").expect("push");
        hub.push(b"def").expect("push");

        assert_eq!(hub.next_offset(), 6);
        assert!(matches!(
            hub.snapshot(Some(0)).expect("snapshot"),
            OutputSnapshot::Gap { missing, .. } if missing == (0..6)
        ));
        assert!(matches!(
            hub.snapshot(Some(2)).expect("snapshot"),
            OutputSnapshot::Replay { chunk, watermark: 6 }
                if chunk.offset == 2 && &*chunk.bytes == b"cdef"
        ));
    }

    #[test]
    fn search_excerpt_starts_on_a_character_boundary_within_its_byte_cap() {
        // A needle between two runs of 100 box-drawing characters (U+2500,
        // three bytes each). The 64-byte left margin lands inside a codepoint,
        // so the window start moves forward to the next character boundary:
        // the excerpt keeps the needle, stays valid UTF-8 and stays inside the
        // excerpt cap.
        let mut bytes = "\u{2500}".repeat(100).into_bytes();
        bytes.extend_from_slice(b"needle");
        bytes.extend_from_slice("\u{2500}".repeat(100).as_bytes());
        bytes.push(b'\n');
        let hub = OutputHub::new(4096, 64, 2, 10).expect("hub");
        hub.push(&bytes).expect("push");

        let searched = hub
            .search(
                "needle",
                4,
                std::time::Instant::now() + std::time::Duration::from_secs(60),
            )
            .expect("search");
        assert_eq!(searched.hits.len(), 1);
        let excerpt = &searched.hits[0].excerpt;
        assert!(excerpt.contains("needle"), "{excerpt:?}");
        assert!(
            excerpt.len() <= OUTPUT_SEARCH_EXCERPT_BYTES,
            "the excerpt stays inside its byte cap: {} bytes",
            excerpt.len()
        );
        assert!(
            !excerpt.contains('\u{FFFD}'),
            "both edges sit on a character boundary: {excerpt:?}"
        );
        assert_eq!(
            excerpt.chars().next(),
            Some('\u{2500}'),
            "the excerpt starts on the first complete character of its window"
        );
    }

    #[test]
    fn observation_returns_newest_tail_exact_pages_and_retention_gaps() {
        let hub = OutputHub::new(6, 64, 2, 10).expect("hub");
        hub.push(b"abcdefgh").expect("push");

        let tail = hub.observe(None, 3).expect("newest tail");
        assert_eq!(tail.history_start_offset, 2);
        assert_eq!(tail.start_offset, 5);
        assert_eq!(tail.next_offset, 8);
        assert_eq!(tail.bytes, b"fgh");
        assert!(!tail.has_more);

        let page = hub.observe(Some(3), 2).expect("exact page");
        assert_eq!(page.start_offset, 3);
        assert_eq!(page.next_offset, 5);
        assert_eq!(page.bytes, b"de");
        assert!(page.has_more);
        assert_eq!(page.gap, None);

        let gap = hub.observe(Some(0), 2).expect("retention gap");
        assert_eq!(gap.gap, Some(0..2));
        assert_eq!(gap.start_offset, 2);
        assert_eq!(gap.bytes, b"cd");
        assert!(gap.has_more);
    }

    #[test]
    fn empty_and_exited_observations_report_runtime_state() {
        let hub = OutputHub::new(64, 64, 2, 10).expect("hub");
        let live = hub.observe(Some(0), 64).expect("empty live page");
        assert!(live.bytes.is_empty());
        assert!(!live.exited);

        hub.mark_exit();
        let exited = hub.observe(Some(0), 64).expect("empty exited page");
        assert!(exited.bytes.is_empty());
        assert!(exited.exited);
    }

    #[tokio::test]
    async fn eof_is_idempotent_and_rejects_late_output() {
        let hub = OutputHub::new(64, 64, 2, 10).expect("hub");
        hub.push(b"complete").expect("push before EOF");
        let mut subscriber = hub.subscribe(Some(0)).expect("subscribe");
        hub.mark_exit();
        hub.mark_exit();

        assert_eq!(hub.push(b"late"), Err(RingError::Closed));
        assert_eq!(hub.next_offset(), 8);
        assert!(matches!(
            subscriber.recv().await,
            Some(OutputEvent::Replay(chunk)) if &*chunk.bytes == b"complete"
        ));
        assert_eq!(
            subscriber.recv().await,
            Some(OutputEvent::Exit { next_offset: 8 })
        );
        assert_eq!(subscriber.recv().await, None);
    }

    #[test]
    fn first_output_completion_is_immutable() {
        let naturally_closed = OutputHub::new(64, 64, 2, 10).expect("natural hub");
        naturally_closed.push(b"natural").expect("natural output");
        naturally_closed.mark_exit();
        assert_eq!(
            naturally_closed.force_close(),
            OutputCompletion::Eof { next_offset: 7 }
        );

        let forced_closed = OutputHub::new(64, 64, 2, 10).expect("forced hub");
        forced_closed.push(b"forced").expect("forced output");
        assert_eq!(
            forced_closed.force_close(),
            OutputCompletion::ForcedClosed { next_offset: 6 }
        );
        forced_closed.mark_exit();
        assert_eq!(
            forced_closed.completion(),
            Some(OutputCompletion::ForcedClosed { next_offset: 6 })
        );
        assert_eq!(forced_closed.push(b"late"), Err(RingError::Closed));
        assert_eq!(forced_closed.next_offset(), 6);
    }

    #[test]
    fn observed_terminal_preserves_main_and_alternate_unicode_state() {
        let hub = OutputHub::new(4_096, 4_096, 4, 20).expect("hub");
        hub.push(b"main ").expect("main text");
        hub.push("界".as_bytes()).expect("wide unicode");
        hub.push(&[0xff]).expect("invalid utf-8");
        hub.push(b"\x1b]0;worker-title\x07\x1b]9;building\x07")
            .expect("terminal metadata");
        hub.push(b"\x1b[2;3H\x1b[?25l").expect("cursor state");
        let main = hub.terminal_snapshot();
        assert!(!main.alternate_screen);
        assert_eq!(main.title.as_deref(), Some("worker-title"));
        assert_eq!(main.progress.as_deref(), Some("building"));
        assert_eq!((main.cursor_row, main.cursor_col), (1, 2));
        assert!(!main.cursor_visible);
        assert!(main.visible_text.contains("界"));
        assert!(main.visible_text.is_char_boundary(main.visible_text.len()));

        hub.push(b"\x1b[?1049halternate")
            .expect("enter alternate screen");
        let alternate = hub.terminal_snapshot();
        assert!(alternate.alternate_screen);
        assert!(alternate.visible_text.contains("alternate"));

        hub.push(b"\x1b[?1049l").expect("leave alternate screen");
        let restored = hub.terminal_snapshot();
        assert!(!restored.alternate_screen);
        assert!(restored.visible_text.contains("main"));
    }

    #[test]
    fn observation_reads_the_full_retention_capacity_without_eviction() {
        let retention = 4_096;
        let bytes = (0..retention)
            .map(|index| u8::try_from(index % 251).expect("value fits u8"))
            .collect::<Vec<_>>();
        let hub = OutputHub::new(retention, retention, 2, 20).expect("hub");
        hub.push(&bytes).expect("fill retention");

        let page = hub.observe(Some(0), retention).expect("full page");
        assert_eq!(page.history_start_offset, 0);
        assert_eq!(page.start_offset, 0);
        assert_eq!(page.next_offset, retention as u64);
        assert_eq!(page.bytes, bytes);
        assert!(!page.has_more);
    }

    #[tokio::test]
    async fn observation_wait_wakes_for_output_exit_and_cancellation() {
        let hub = OutputHub::new(64, 64, 2, 10).expect("hub");
        let cancellation = tokio_util::sync::CancellationToken::new();
        let output_wait = {
            let hub = hub.clone();
            let cancellation = cancellation.clone();
            tokio::spawn(async move { hub.wait_for_observation(0, &cancellation).await })
        };
        tokio::task::yield_now().await;
        hub.push(b"output").expect("push");
        output_wait.await.expect("waiter task");

        let exit_wait = {
            let hub = hub.clone();
            let cancellation = cancellation.clone();
            tokio::spawn(async move { hub.wait_for_observation(6, &cancellation).await })
        };
        tokio::task::yield_now().await;
        hub.mark_exit();
        exit_wait.await.expect("exit waiter task");

        let cancellable_hub = OutputHub::new(64, 64, 2, 10).expect("cancellable hub");
        let cancelled_wait = {
            let hub = cancellable_hub.clone();
            let cancellation = cancellation.clone();
            tokio::spawn(async move { hub.wait_for_observation(0, &cancellation).await })
        };
        tokio::task::yield_now().await;
        cancellation.cancel();
        cancelled_wait.await.expect("cancelled waiter task");
    }

    #[tokio::test]
    async fn subscribe_has_no_gap_between_replay_and_live_output() {
        let hub = OutputHub::new(64, 64, 2, 10).expect("hub");
        hub.push(b"before").expect("push");
        let mut subscriber = hub.subscribe(None).expect("subscribe");
        hub.push(b"after").expect("push");

        assert!(matches!(
            subscriber.recv().await,
            Some(OutputEvent::Replay(chunk)) if &*chunk.bytes == b"before"
        ));
        assert!(matches!(
            subscriber.recv().await,
            Some(OutputEvent::Output(chunk))
                if chunk.offset == 6 && &*chunk.bytes == b"after"
        ));
    }

    #[tokio::test]
    async fn terminal_snapshot_subscription_skips_history_and_continues_at_watermark() {
        let hub = OutputHub::new(1024, 4096, 24, 80).expect("hub");
        hub.push(b"\x1b[2J\x1b[Hfirst-size")
            .expect("initial output");
        hub.resize(40, 120);
        hub.push(b"\x1b[2J\x1b[Hsecond-size")
            .expect("resized output");
        hub.resize(12, 60);
        hub.push(b"\x1b[2J\x1b[Hfinal-size").expect("final output");
        let watermark = hub.next_offset();

        let mut subscriber = hub.subscribe_terminal_snapshot();
        hub.push(b"-live").expect("live output");

        let Some(OutputEvent::TerminalSnapshot(snapshot)) = subscriber.recv().await else {
            panic!("fresh attach must begin with a terminal snapshot");
        };
        assert_eq!(snapshot.terminal().watermark, watermark);
        assert_eq!(snapshot.terminal().rows, 12);
        assert_eq!(snapshot.terminal().cols, 60);
        assert!(snapshot.terminal().visible_text.contains("final-size"));
        assert!(!snapshot.terminal().visible_text.contains("first-size"));
        // The repaint may span several snapshot chunks (its length is
        // screen-model specific, issue #2538); the live output follows it.
        loop {
            match subscriber.recv().await {
                Some(OutputEvent::Output(chunk)) => {
                    assert_eq!(chunk.offset, watermark);
                    assert_eq!(&*chunk.bytes, b"-live");
                    break;
                }
                Some(OutputEvent::TerminalSnapshot(_)) => {}
                other => panic!("expected repaint chunks then the live output, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn daemon_outage_replays_exact_counter_range_from_last_offset() {
        let hub = OutputHub::new(256, 256, 4, 40).expect("hub");
        let before = b"counter:0001\n";
        let during = b"counter:0002\ncounter:0003\n";
        hub.push(before).expect("push pre-outage counter");
        let last_daemon_offset = hub.next_offset();
        hub.push(during).expect("push outage counters");

        let mut replacement = hub
            .subscribe(Some(last_daemon_offset))
            .expect("replacement daemon subscribes");

        assert!(matches!(
            replacement.recv().await,
            Some(OutputEvent::Replay(chunk))
                if chunk.offset == last_daemon_offset && &*chunk.bytes == during
        ));
    }

    #[tokio::test]
    async fn forced_ring_overrun_delivers_gap_and_complete_terminal_repaint() {
        let hub = OutputHub::new(8, 128, 3, 40).expect("hub");
        hub.push(b"\x1b[2J\x1b[Hcounter:0042")
            .expect("push terminal state");
        hub.push(b"-after-outage").expect("force ring eviction");

        let OutputSnapshot::Gap { missing, terminal } =
            hub.snapshot(Some(0)).expect("gap snapshot")
        else {
            panic!("evicted offset must produce a gap");
        };
        assert_eq!(missing, 0..hub.next_offset());
        assert_eq!(terminal.watermark, hub.next_offset());
        assert!(terminal.visible_text.contains("counter:0042-after-outage"));
        // Both screen models emit the same prologue: the synchronized-output
        // bracket, then the clear (issue #2538 M13).
        assert!(terminal.ansi.starts_with(b"\x1b[?2026h\x1b[2J\x1b[H"));

        let expected_ansi = terminal.ansi;
        let mut subscriber = hub.subscribe(Some(0)).expect("gap subscribe");
        assert!(matches!(
            subscriber.recv().await,
            Some(OutputEvent::Gap { missing, watermark })
                if missing == (0..hub.next_offset()) && watermark == hub.next_offset()
        ));
        let mut repaint = Vec::with_capacity(expected_ansi.len());
        while repaint.len() < expected_ansi.len() {
            let Some(OutputEvent::TerminalSnapshot(chunk)) = subscriber.recv().await else {
                panic!("gap must be followed by the complete terminal repaint");
            };
            assert_eq!(chunk.offset, repaint.len());
            assert_eq!(chunk.total_bytes, expected_ansi.len());
            repaint.extend_from_slice(&chunk.bytes);
        }
        assert_eq!(repaint, expected_ansi);
    }

    #[tokio::test]
    async fn slow_subscriber_gets_explicit_gap_and_terminal_snapshot() {
        let hub = OutputHub::new(128, 8, 2, 20).expect("hub");
        let mut subscriber = hub.subscribe(Some(0)).expect("subscribe");
        hub.push(b"123456").expect("push");
        hub.push(b"abcdef").expect("push");

        assert!(matches!(
            subscriber.recv().await,
            Some(OutputEvent::Gap { missing, watermark })
                if missing.start == 0
                    && missing.end == 12
                    && watermark == 12
        ));
        assert!(matches!(
            subscriber.recv().await,
            Some(OutputEvent::TerminalSnapshot(chunk))
                if chunk.terminal().watermark == 12 && chunk.bytes.len() <= 8
        ));
    }

    #[tokio::test]
    async fn exit_is_delivered_after_queued_output() {
        let hub = OutputHub::new(64, 64, 2, 10).expect("hub");
        let mut subscriber = hub.subscribe(None).expect("subscribe");
        hub.push(b"x").expect("push");
        hub.mark_exit();

        let _initial = subscriber.recv().await;
        let _output = subscriber.recv().await;
        assert_eq!(
            subscriber.recv().await,
            Some(OutputEvent::Exit { next_offset: 1 })
        );
        assert_eq!(subscriber.recv().await, None);
    }

    #[tokio::test]
    async fn fresh_subscriber_replays_more_than_one_wire_frame_exactly_once() {
        let retained_bytes = MAX_DATA_PAYLOAD_BYTES + 257;
        let payload = (0..retained_bytes)
            .map(|index| u8::try_from(index % 251).expect("value fits u8"))
            .collect::<Vec<_>>();
        let subscriber_limit = 64;
        let hub = OutputHub::new(retained_bytes + 1, subscriber_limit, 2, 10).expect("hub");
        hub.push(&payload).expect("retain output");
        let mut subscriber = hub.subscribe(None).expect("fresh subscribe");
        let mut replay = Vec::with_capacity(payload.len());
        let mut expected_offset = 0_u64;

        while replay.len() < payload.len() {
            assert!(super::lock(&subscriber.queue.state).queued_bytes <= subscriber_limit);
            let Some(OutputEvent::Replay(chunk)) = subscriber.recv().await else {
                panic!("fresh subscriber must receive only replay chunks");
            };
            assert_eq!(chunk.offset, expected_offset);
            assert!(chunk.bytes.len() <= subscriber_limit);
            expected_offset += u64::try_from(chunk.bytes.len()).expect("chunk length fits u64");
            replay.extend_from_slice(&chunk.bytes);
        }

        assert_eq!(replay, payload);
        assert_eq!(
            expected_offset,
            u64::try_from(retained_bytes).expect("test length fits u64")
        );
    }

    #[tokio::test]
    async fn replay_cursor_eviction_switches_to_current_gap_snapshot() {
        let hub = OutputHub::new(8, 64, 2, 10).expect("hub");
        hub.push(b"abcdefgh").expect("initial history");
        let mut subscriber = hub.subscribe(None).expect("lazy replay subscribe");
        hub.push(b"ijklmnop").expect("evict pending replay");

        assert!(matches!(
            subscriber.recv().await,
            Some(OutputEvent::Gap { missing, watermark })
                if missing == (0..16) && watermark == 16
        ));
        assert!(matches!(
            subscriber.recv().await,
            Some(OutputEvent::TerminalSnapshot(chunk))
                if chunk.terminal().watermark == 16
                    && chunk.total_bytes == chunk.terminal().ansi.len()
        ));
        assert!(super::lock(&subscriber.queue.state).queued_bytes <= 64);
    }

    #[tokio::test]
    async fn oversized_gap_repaint_is_delivered_as_bounded_events_before_exit() {
        let subscriber_limit = 32;
        let ansi = (0..MAX_DATA_PAYLOAD_BYTES + 257)
            .map(|index| u8::try_from(index % 251).expect("value fits u8"))
            .collect::<Vec<_>>();
        let terminal = TerminalSnapshot {
            watermark: 42,
            rows: 2,
            cols: 10,
            cursor_row: 0,
            cursor_col: 0,
            cursor_visible: true,
            alternate_screen: false,
            model: pohunek_terminal::ScreenModelId::Vt100,
            format_version: pohunek_terminal::CURRENT_FORMAT_VERSION,
            title: None,
            progress: None,
            visible_text: "bounded repaint".to_owned(),
            ansi: ansi.clone(),
        };
        let hub = OutputHub::new(1, subscriber_limit, 2, 10).expect("hub");
        let queue = std::sync::Arc::new(super::SubscriberQueue::new(
            subscriber_limit,
            super::QueueSeed::Gap {
                missing: 0..42,
                terminal: std::sync::Arc::new(terminal),
            },
        ));
        queue.push_terminal(42);
        let mut subscriber = super::OutputSubscriber {
            hub: std::sync::Arc::clone(&hub.inner),
            queue,
        };

        assert_eq!(
            subscriber.recv().await,
            Some(OutputEvent::Gap {
                missing: 0..42,
                watermark: 42,
            })
        );
        let mut repaint = Vec::with_capacity(ansi.len());
        while repaint.len() < ansi.len() {
            assert!(super::lock(&subscriber.queue.state).queued_bytes <= subscriber_limit);
            let Some(OutputEvent::TerminalSnapshot(chunk)) = subscriber.recv().await else {
                panic!("snapshot must remain open until every repaint chunk is delivered");
            };
            assert_eq!(chunk.offset, repaint.len());
            assert_eq!(chunk.total_bytes, ansi.len());
            assert!(chunk.bytes.len() <= subscriber_limit);
            repaint.extend_from_slice(&chunk.bytes);
        }

        assert_eq!(repaint, ansi);
        assert_eq!(
            subscriber.recv().await,
            Some(OutputEvent::Exit { next_offset: 42 })
        );
        assert_eq!(subscriber.recv().await, None);
    }
}
