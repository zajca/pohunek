//! Executes ordered PTY input with bounded exact control deduplication.

// Rust guideline compliant 2026-10-13

use std::collections::{HashMap, VecDeque};
use std::fmt::{Debug, Formatter};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::sync::{watch, Mutex as AsyncMutex};

/// Bits retained only for protocol-v2 unordered input compatibility.
///
/// New lease-scoped monotonic control input never consults this filter.
const LEGACY_EVICTED_FILTER_WORDS: usize = 256;

/// One ordered write-plan fragment.
#[derive(Clone, PartialEq, Eq)]
pub struct InputFragment {
    /// Raw PTY bytes.
    pub bytes: Vec<u8>,
    /// Delay owned by the worker after flushing this fragment.
    pub delay_after: Duration,
}

impl Debug for InputFragment {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InputFragment")
            .field(
                "bytes",
                &format_args!("[REDACTED; {} bytes]", self.bytes.len()),
            )
            .field("delay_after", &self.delay_after)
            .finish()
    }
}

/// Idempotent ordered input operation.
#[derive(Clone, PartialEq, Eq)]
pub struct InputPlan {
    /// Runtime-unique write identifier.
    pub write_id: String,
    /// Ordered fragments.
    pub fragments: Vec<InputFragment>,
}

impl Debug for InputPlan {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InputPlan")
            .field("write_id", &self.write_id)
            .field("fragment_count", &self.fragments.len())
            .field(
                "payload_bytes",
                &self
                    .fragments
                    .iter()
                    .map(|fragment| fragment.bytes.len())
                    .sum::<usize>(),
            )
            .finish()
    }
}

/// Outcome of one completed control write plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteReceipt {
    /// `CLOCK_MONOTONIC` nanoseconds read immediately before the write of the
    /// plan's last fragment. Absent for a plan without fragments.
    pub submit_mark_ns: Option<u64>,
}

/// Input-plan execution failure.
#[derive(Debug, thiserror::Error)]
pub enum InputError {
    /// Deduplication capacity is invalid.
    #[error("input deduplication capacity must be greater than zero")]
    InvalidCapacity,
    /// A write ID was reused with different content.
    #[error("write id `{write_id}` was reused with different content")]
    Conflict {
        /// Conflicting write ID.
        write_id: String,
    },
    /// A write at or below the lease watermark is no longer retained.
    #[error("write outcome is unknown for expired id `{write_id}`")]
    OutcomeUnknown {
        /// Ambiguous write ID.
        write_id: String,
    },
    /// The PTY writer failed.
    #[error("PTY input write failed: {0}")]
    Io(std::io::Error),
    /// The child accepted no input byte within the stall bound.
    ///
    /// `written` counts bytes accepted across the whole plan before the stall;
    /// the remaining fragments of the plan were not written.
    #[error(
        "PTY input made no progress for {} ms; {written} of {total} bytes reached the terminal",
        stall.as_millis()
    )]
    Stalled {
        /// Plan bytes accepted by the PTY before the stall.
        written: usize,
        /// Total bytes in the plan.
        total: usize,
        /// Stall bound that expired.
        stall: Duration,
    },
    /// A blocking writer task failed.
    #[error("PTY input writer task terminated unexpectedly")]
    WriterTask,
}

/// Byte sink for PTY input whose writes may be bounded by a stall.
pub trait InputWriter: Send {
    /// Writes a prefix of `buf` and returns how many bytes were accepted.
    ///
    /// `stall` bounds the time without an accepted byte. `None` waits for as
    /// long as the sink blocks.
    ///
    /// # Errors
    ///
    /// Returns [`std::io::ErrorKind::TimedOut`] when `stall` expires without
    /// progress, and the sink's own error otherwise.
    fn write_within(&mut self, buf: &[u8], stall: Option<Duration>) -> std::io::Result<usize>;

    /// Writes a prefix of `buf` without ever waiting for the sink.
    ///
    /// Runs on the async executor, so it must return immediately. A sink that
    /// cannot promise that keeps the default, which reports
    /// [`std::io::ErrorKind::WouldBlock`] and sends the caller to
    /// [`Self::write_within`] on a blocking thread.
    ///
    /// # Errors
    ///
    /// Returns [`std::io::ErrorKind::WouldBlock`] when the sink accepts no byte
    /// right now, and the sink's own error otherwise.
    fn try_write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::from(std::io::ErrorKind::WouldBlock))
    }

    /// Flushes buffered bytes to the sink.
    ///
    /// # Errors
    ///
    /// Returns the sink's I/O error.
    fn flush(&mut self) -> std::io::Result<()>;
}

/// Locks that order the writers of one PTY.
#[derive(Debug, Default)]
struct WriteLocks {
    /// Held while one fragment is written; released across a fragment's delay.
    execution: AsyncMutex<()>,
    /// Held across a control plan's fragment-to-fragment steps that carry no
    /// delay, and released while a fragment's delay runs, so control plans
    /// serialized as a whole never interleave while a delayed plan pauses.
    plans: AsyncMutex<()>,
    /// Held by a control plan between two fragments that follow each other
    /// without a delay, so a worker reply cannot land between a body
    /// fragment and the fragment that follows it immediately. Released
    /// across every `delay_after`, where replies must still land.
    reply_gate: AsyncMutex<()>,
}

/// Cloneable ordered input coordinator.
#[derive(Clone)]
pub struct WriteCoordinator {
    writer: Arc<Mutex<Box<dyn InputWriter>>>,
    locks: Arc<WriteLocks>,
    state: Arc<Mutex<DedupState>>,
    /// Stall bound for control plans, reported in [`InputError::Stalled`].
    ///
    /// It bounds the wait for the execution lock and every PTY write of a
    /// control plan. Attach streams never use it.
    stall: Option<Duration>,
}

impl Debug for WriteCoordinator {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let state = lock(&self.state);
        f.debug_struct("WriteCoordinator")
            .field("retained_entries", &state.entries.len())
            .field("namespace_id", &state.namespace_id)
            .field("high_watermark", &state.high_watermark)
            .field("capacity", &state.capacity)
            .finish_non_exhaustive()
    }
}

impl WriteCoordinator {
    /// Creates a coordinator around a real writer.
    ///
    /// `stall` is the control-plan bound. Attach streams are unbounded whatever
    /// its value.
    ///
    /// # Errors
    ///
    /// Returns [`InputError::InvalidCapacity`] when `capacity` is zero.
    pub fn new(
        writer: impl InputWriter + 'static,
        capacity: usize,
        stall: Option<Duration>,
    ) -> Result<Self, InputError> {
        if capacity == 0 {
            return Err(InputError::InvalidCapacity);
        }
        Ok(Self {
            writer: Arc::new(Mutex::new(Box::new(writer))),
            locks: Arc::new(WriteLocks::default()),
            stall,
            state: Arc::new(Mutex::new(DedupState {
                entries: HashMap::new(),
                completed: VecDeque::new(),
                namespace_id: None,
                mode: None,
                high_watermark: 0,
                legacy_evicted: EvictedFilter::new(),
                capacity,
            })),
        })
    }

    /// Executes or joins an idempotent control write plan.
    ///
    /// Completion is published only after all fragments are flushed. Control
    /// plans are serialized as a whole, so their fragments never interleave
    /// with another control plan, and a worker reply never lands between two
    /// fragments that follow each other without a delay. Attach writes and
    /// worker replies may land while a fragment's delay runs, but never
    /// inside a fragment. The
    /// lease sequence must increase in request order. A changed lease starts a
    /// fresh namespace because the previous lease is rejected before input
    /// handling.
    ///
    /// The plan is bounded by the coordinator's stall: waiting for the
    /// plan lock, the execution lock held by an attach write and every PTY write count as no
    /// progress. A control caller must never wedge its connection behind a
    /// human's input, so a plan that cannot take a lock within the stall fails
    /// with [`InputError::Stalled`] and stops after the fragments already
    /// written.
    ///
    /// # Errors
    ///
    /// Returns [`InputError`] for conflicting, ambiguous, or failed writes.
    pub async fn execute_control(
        &self,
        namespace_id: &str,
        sequence: u64,
        plan: InputPlan,
    ) -> Result<WriteReceipt, InputError> {
        let fingerprint = fingerprint(&plan);
        let action = {
            let mut state = lock(&self.state);
            state.select_namespace(namespace_id, DedupMode::Monotonic);
            match state.entries.get(&plan.write_id) {
                Some(entry) if entry.fingerprint != fingerprint => {
                    return Err(InputError::Conflict {
                        write_id: plan.write_id,
                    });
                }
                Some(entry) => Action::Join(entry.result.clone()),
                None if sequence <= state.high_watermark => {
                    return Err(InputError::OutcomeUnknown {
                        write_id: plan.write_id,
                    });
                }
                None => {
                    state.high_watermark = sequence;
                    let (result_tx, result_rx) = watch::channel(None);
                    state.entries.insert(
                        plan.write_id.clone(),
                        DedupEntry {
                            fingerprint,
                            result: result_rx,
                        },
                    );
                    Action::Execute(result_tx)
                }
            }
        };

        match action {
            Action::Join(receiver) => wait_result(receiver).await,
            Action::Execute(sender) => {
                let result = self.execute_plan(&plan.fragments).await;
                let stored = result.as_ref().copied().map_err(StoredError::from_input);
                self.complete(&plan.write_id);
                let _ = sender.send(Some(stored));
                result
            }
        }
    }

    /// Executes a protocol-v2 input plan with its original bounded semantics.
    ///
    /// Version-two daemons allocated IDs before entering the per-worker request
    /// mutex, so two fresh IDs could arrive out of order. This compatibility
    /// path therefore cannot use a high watermark. New daemon clients never use
    /// it.
    ///
    /// # Errors
    ///
    /// Returns [`InputError`] for conflicting, ambiguous, or failed writes.
    pub async fn execute_legacy(
        &self,
        namespace_id: &str,
        plan: InputPlan,
    ) -> Result<WriteReceipt, InputError> {
        let fingerprint = fingerprint(&plan);
        let action = {
            let mut state = lock(&self.state);
            state.select_namespace(namespace_id, DedupMode::Legacy);
            match state.entries.get(&plan.write_id) {
                Some(entry) if entry.fingerprint != fingerprint => {
                    return Err(InputError::Conflict {
                        write_id: plan.write_id,
                    });
                }
                Some(entry) => Action::Join(entry.result.clone()),
                None if state.legacy_evicted.might_contain(&plan.write_id) => {
                    return Err(InputError::OutcomeUnknown {
                        write_id: plan.write_id,
                    });
                }
                None => {
                    let (result_tx, result_rx) = watch::channel(None);
                    state.entries.insert(
                        plan.write_id.clone(),
                        DedupEntry {
                            fingerprint,
                            result: result_rx,
                        },
                    );
                    Action::Execute(result_tx)
                }
            }
        };

        match action {
            Action::Join(receiver) => wait_result(receiver).await,
            Action::Execute(sender) => {
                let result = self.execute_plan(&plan.fragments).await;
                let stored = result.as_ref().copied().map_err(StoredError::from_input);
                self.complete(&plan.write_id);
                let _ = sender.send(Some(stored));
                result
            }
        }
    }

    /// Executes input ordered by one attach stream.
    ///
    /// The attach stream is a human's terminal. Its writes and its wait for
    /// the execution lock are unbounded, so a paste into a busy foreground
    /// program is delivered when the program reads it, as in a real terminal,
    /// and does not end the stream. Control plans are bounded instead, so a
    /// stalled attach write only delays them up to the stall bound.
    ///
    /// The stream server validates strictly increasing stream-scoped sequence
    /// identifiers before calling this method. Framed stream delivery is
    /// ordered and never replayed by the daemon, so lifetime deduplication would
    /// add ambiguity without adding retry safety.
    ///
    /// The write runs in a task of its own, so dropping the returned future
    /// leaves it running: the task holds the execution lock until the PTY
    /// accepted every byte, and a control plan waiting behind it keeps its
    /// stall bound.
    ///
    /// # Errors
    ///
    /// Returns [`InputError`] when the PTY writer fails.
    pub async fn execute_stream(&self, fragments: Vec<InputFragment>) -> Result<(), InputError> {
        let coordinator = self.clone();
        tokio::spawn(async move { coordinator.execute_once(&fragments, None).await })
            .await
            .map_err(|_join_error| InputError::WriterTask)?
            .map(|_receipt| ())
    }

    /// Writes one worker-originated reply between plans and attach frames.
    ///
    /// The reply is no client input: it carries no write identifier, takes no
    /// part in deduplication, and is bounded by the control stall like a
    /// control plan, so a stalled PTY never holds the task for longer.
    /// The reply takes the reply gate like a one-fragment control plan, so
    /// it never lands between two fragments that follow each other without
    /// a delay: a program gated on a body fragment would otherwise read the
    /// reply where the plan's next fragment (the submit Enter) belongs and
    /// swallow its first byte as that fragment (#2881). During a fragment's
    /// delay the gate is free, so a probe reply still lands there. The gate
    /// is also free between plans, so a reply may land between a body plan
    /// and the Enter plan that a delayed-submit runtime's daemon writes
    /// after its submit delay, which is the same kind of pause.
    /// `on_locked` runs once the execution lock is held, before the write.
    ///
    /// # Errors
    ///
    /// Returns [`InputError`] when the lock wait stalls or the PTY writer fails.
    pub(crate) async fn execute_reply(
        &self,
        reply: InputFragment,
        on_locked: impl FnOnce(),
    ) -> Result<(), InputError> {
        let _gate = lock_within(&self.locks.reply_gate, self.stall, 0, reply.bytes.len()).await?;
        self.execute_locked(&[reply], self.stall, on_locked, false)
            .await
            .map(|_receipt| ())
    }

    /// Runs a control plan as one unit against other control plans: no
    /// other control plan runs between its fragments. Against worker
    /// replies only the fragment boundaries without a delay are closed (see
    /// [`Self::execute_locked`]); attach writes may land at fragment
    /// boundaries.
    async fn execute_plan(&self, fragments: &[InputFragment]) -> Result<WriteReceipt, InputError> {
        let total = fragments.iter().map(|fragment| fragment.bytes.len()).sum();
        let _plan = lock_within(&self.locks.plans, self.stall, 0, total).await?;
        self.execute_once(fragments, self.stall).await
    }

    /// Writes the fragments in order, holding the execution lock for each
    /// write and releasing it across the fragment's delay.
    ///
    /// `stall` bounds every lock wait and every write. `None` leaves both
    /// unbounded.
    async fn execute_once(
        &self,
        fragments: &[InputFragment],
        stall: Option<Duration>,
    ) -> Result<WriteReceipt, InputError> {
        self.execute_locked(fragments, stall, || {}, true).await
    }

    /// [`Self::execute_once`] that calls `on_locked` after the first
    /// fragment's execution lock is taken.
    ///
    /// When `close_reply_gap` is set, the reply gate is held from before
    /// the first fragment until after the last one whenever the fragments
    /// follow each other without a delay, so no worker reply lands between
    /// a body fragment and the fragment that follows it immediately. A
    /// fragment's `delay_after` releases the gate for the length of the
    /// delay, where a reply must still land, and the next fragment retakes
    /// it. A single-fragment write closes nothing.
    async fn execute_locked(
        &self,
        fragments: &[InputFragment],
        stall: Option<Duration>,
        on_locked: impl FnOnce(),
        close_reply_gap: bool,
    ) -> Result<WriteReceipt, InputError> {
        let total = fragments.iter().map(|fragment| fragment.bytes.len()).sum();
        let mut on_locked = Some(on_locked);
        let mut written = 0;
        let mut submit_mark_ns = None;
        let mut reply_gate = None;
        if close_reply_gap && fragments.len() > 1 {
            reply_gate = Some(lock_within(&self.locks.reply_gate, stall, written, total).await?);
        }
        for (index, fragment) in fragments.iter().enumerate() {
            let execution = lock_within(&self.locks.execution, stall, written, total).await?;
            if let Some(on_locked) = on_locked.take() {
                on_locked();
            }
            let is_last = index + 1 == fragments.len();
            let (fast_accepted, fast_mark, fast_result) =
                self.write_without_waiting(&fragment.bytes, is_last);
            let (accepted, mark, result) = if let Some(result) = fast_result {
                (fast_accepted, fast_mark, result)
            } else {
                let bytes = fragment.bytes.clone();
                let writer = Arc::clone(&self.writer);
                let (accepted, mark, result) = tokio::task::spawn_blocking(move || {
                    let mut writer = lock(&writer);
                    // Read with the writer held so no other writer's bytes land
                    // between the reading and this fragment's write.
                    let mark = is_last.then(crate::background::monotonic_nanos);
                    let (accepted, result) =
                        write_counted(&mut **writer, &bytes[fast_accepted..], stall);
                    (accepted, mark, result.and_then(|()| writer.flush()))
                })
                .await
                .map_err(|_join_error| InputError::WriterTask)?;
                (fast_accepted + accepted, mark, result)
            };
            submit_mark_ns = mark.or(submit_mark_ns);
            written += accepted;
            match result {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
                    let Some(stall) = stall else {
                        return Err(InputError::Io(error));
                    };
                    return Err(InputError::Stalled {
                        written,
                        total,
                        stall,
                    });
                }
                Err(error) => return Err(InputError::Io(error)),
            }
            // Other writers may take the PTY while the delay runs.
            drop(execution);
            if !fragment.delay_after.is_zero() {
                // The delay is the plan's pause: a worker reply must land
                // there, so the reply gate is free for the length of the
                // delay and retaken before the next fragment.
                let gate = reply_gate.take();
                drop(gate);
                tokio::time::sleep(fragment.delay_after).await;
                if close_reply_gap && index + 1 < fragments.len() {
                    reply_gate =
                        Some(lock_within(&self.locks.reply_gate, stall, written, total).await?);
                }
            }
        }
        Ok(WriteReceipt { submit_mark_ns })
    }

    /// Writes as much of `bytes` as the sink takes without waiting.
    ///
    /// The caller holds the execution lock, so no other writer interleaves.
    /// Returns the accepted count, the submit mark, and the final result when
    /// the fragment is done. `None` means the sink refused a byte or is busy,
    /// and the rest belongs on a blocking thread.
    fn write_without_waiting(
        &self,
        bytes: &[u8],
        is_last: bool,
    ) -> (usize, Option<u64>, Option<std::io::Result<()>>) {
        let Ok(mut writer) = self.writer.try_lock() else {
            return (0, None, None);
        };
        // Taken with the writer held, before the first byte lands.
        let mark = is_last.then(crate::background::monotonic_nanos);
        let mut accepted = 0;
        while accepted < bytes.len() {
            match writer.try_write(&bytes[accepted..]) {
                Ok(0) => {
                    let error = std::io::Error::from(std::io::ErrorKind::WriteZero);
                    return (accepted, mark, Some(Err(error)));
                }
                Ok(count) => accepted += count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    return (accepted, None, None);
                }
                Err(error) => return (accepted, mark, Some(Err(error))),
            }
        }
        (accepted, mark, Some(writer.flush()))
    }

    fn complete(&self, write_id: &str) {
        let mut state = lock(&self.state);
        state.completed.push_back(write_id.to_owned());
        while state.completed.len() > state.capacity {
            let Some(evicted_id) = state.completed.pop_front() else {
                break;
            };
            state.entries.remove(&evicted_id);
            if state.mode == Some(DedupMode::Legacy) {
                state.legacy_evicted.insert(&evicted_id);
            }
        }
    }
}

/// Takes `mutex`, failing with [`InputError::Stalled`] when `stall` expires
/// first. `written` and `total` report the plan's progress at that point.
async fn lock_within(
    mutex: &AsyncMutex<()>,
    stall: Option<Duration>,
    written: usize,
    total: usize,
) -> Result<tokio::sync::MutexGuard<'_, ()>, InputError> {
    match stall {
        Some(stall) => tokio::time::timeout(stall, mutex.lock())
            .await
            .map_err(|_elapsed| InputError::Stalled {
                written,
                total,
                stall,
            }),
        None => Ok(mutex.lock().await),
    }
}

/// Writes all of `bytes` and reports how many were accepted before any failure.
///
/// The count stays exact on failure, which lets a stalled plan report progress.
fn write_counted(
    writer: &mut dyn InputWriter,
    bytes: &[u8],
    stall: Option<Duration>,
) -> (usize, std::io::Result<()>) {
    let mut accepted = 0;
    while accepted < bytes.len() {
        match writer.write_within(&bytes[accepted..], stall) {
            Ok(0) => {
                return (
                    accepted,
                    Err(std::io::Error::from(std::io::ErrorKind::WriteZero)),
                );
            }
            Ok(count) => accepted += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return (accepted, Err(error)),
        }
    }
    (accepted, Ok(()))
}

#[derive(Debug)]
enum Action {
    Join(watch::Receiver<Option<Result<WriteReceipt, StoredError>>>),
    Execute(watch::Sender<Option<Result<WriteReceipt, StoredError>>>),
}

#[derive(Debug)]
struct DedupState {
    entries: HashMap<String, DedupEntry>,
    completed: VecDeque<String>,
    namespace_id: Option<String>,
    mode: Option<DedupMode>,
    high_watermark: u64,
    legacy_evicted: EvictedFilter,
    capacity: usize,
}

impl DedupState {
    fn select_namespace(&mut self, namespace_id: &str, mode: DedupMode) {
        if self.namespace_id.as_deref() == Some(namespace_id) && self.mode == Some(mode) {
            return;
        }
        self.entries.clear();
        self.completed.clear();
        self.namespace_id = Some(namespace_id.to_owned());
        self.mode = Some(mode);
        self.high_watermark = 0;
        self.legacy_evicted.clear();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DedupMode {
    Monotonic,
    Legacy,
}

#[derive(Debug)]
struct DedupEntry {
    fingerprint: [u8; 32],
    result: watch::Receiver<Option<Result<WriteReceipt, StoredError>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StoredError {
    Io(String),
    WriterTask,
    Stalled {
        written: usize,
        total: usize,
        stall: Duration,
    },
}

impl StoredError {
    fn from_input(error: &InputError) -> Self {
        match error {
            InputError::Io(source) => Self::Io(source.to_string()),
            InputError::WriterTask => Self::WriterTask,
            InputError::Stalled {
                written,
                total,
                stall,
            } => Self::Stalled {
                written: *written,
                total: *total,
                stall: *stall,
            },
            InputError::InvalidCapacity
            | InputError::Conflict { .. }
            | InputError::OutcomeUnknown { .. } => Self::Io(error.to_string()),
        }
    }

    fn into_input(self) -> InputError {
        match self {
            Self::Io(message) => InputError::Io(std::io::Error::other(message)),
            Self::WriterTask => InputError::WriterTask,
            Self::Stalled {
                written,
                total,
                stall,
            } => InputError::Stalled {
                written,
                total,
                stall,
            },
        }
    }
}

async fn wait_result(
    mut receiver: watch::Receiver<Option<Result<WriteReceipt, StoredError>>>,
) -> Result<WriteReceipt, InputError> {
    loop {
        if let Some(result) = receiver.borrow().clone() {
            return result.map_err(StoredError::into_input);
        }
        receiver
            .changed()
            .await
            .map_err(|_channel_closed| InputError::WriterTask)?;
    }
}

fn fingerprint(plan: &InputPlan) -> [u8; 32] {
    let mut digest = Sha256::new();
    for fragment in &plan.fragments {
        digest.update(
            u64::try_from(fragment.bytes.len())
                .unwrap_or(u64::MAX)
                .to_be_bytes(),
        );
        digest.update(&fragment.bytes);
        digest.update(fragment.delay_after.as_nanos().to_be_bytes());
    }
    digest.finalize().into()
}

#[derive(Clone, PartialEq, Eq)]
struct EvictedFilter {
    words: [u64; LEGACY_EVICTED_FILTER_WORDS],
}

impl Debug for EvictedFilter {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvictedFilter").finish_non_exhaustive()
    }
}

impl EvictedFilter {
    fn new() -> Self {
        Self {
            words: [0; LEGACY_EVICTED_FILTER_WORDS],
        }
    }

    fn clear(&mut self) {
        self.words.fill(0);
    }

    fn insert(&mut self, write_id: &str) {
        for index in filter_indices(write_id) {
            self.words[index / 64] |= 1_u64 << (index % 64);
        }
    }

    fn might_contain(&self, write_id: &str) -> bool {
        filter_indices(write_id)
            .into_iter()
            .all(|index| self.words[index / 64] & (1_u64 << (index % 64)) != 0)
    }
}

fn filter_indices(write_id: &str) -> [usize; 3] {
    let digest: [u8; 32] = Sha256::digest(write_id.as_bytes()).into();
    let bit_count = LEGACY_EVICTED_FILTER_WORDS * 64;
    [0, 8, 16].map(|offset| {
        let value = u64::from_be_bytes(
            digest[offset..offset + 8]
                .try_into()
                .expect("fixed SHA-256 slice has eight bytes"),
        );
        usize::try_from(value % u64::try_from(bit_count).expect("filter size fits u64"))
            .expect("modulo filter size fits usize")
    })
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::{InputError, InputFragment, InputPlan, InputWriter, WriteCoordinator};
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::Duration;
    use tokio::sync::Notify;

    /// Adapts a plain writer whose writes never stall, such as a file.
    struct Unbounded<W>(W);

    impl<W: Write + Send> InputWriter for Unbounded<W> {
        fn write_within(&mut self, buf: &[u8], _stall: Option<Duration>) -> std::io::Result<usize> {
            self.0.write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.0.flush()
        }
    }

    /// Records every write and parks the writes whose bytes are listed in
    /// `parked` until the scenario releases one token per gated write.
    struct Gated {
        log: Arc<Mutex<Vec<u8>>>,
        parked: Vec<&'static [u8]>,
        entered: Arc<Notify>,
        release: mpsc::Receiver<()>,
    }

    impl InputWriter for Gated {
        fn write_within(&mut self, buf: &[u8], _stall: Option<Duration>) -> std::io::Result<usize> {
            if self.parked.contains(&buf) {
                self.entered.notify_one();
                self.release
                    .recv()
                    .expect("the scenario releases the write");
            }
            self.log.lock().expect("write log").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct Rig {
        coordinator: WriteCoordinator,
        log: Arc<Mutex<Vec<u8>>>,
        entered: Arc<Notify>,
        release: mpsc::Sender<()>,
    }

    fn gated_coordinator(parked: Vec<&'static [u8]>, stall: Option<Duration>) -> Rig {
        let log = Arc::new(Mutex::new(Vec::new()));
        let entered = Arc::new(Notify::new());
        let (release, receiver) = mpsc::channel();
        let writer = Gated {
            log: Arc::clone(&log),
            parked,
            entered: Arc::clone(&entered),
            release: receiver,
        };
        let coordinator = WriteCoordinator::new(writer, 8, stall).expect("coordinator");
        Rig {
            coordinator,
            log,
            entered,
            release,
        }
    }

    fn two_fragment_plan(write_id: &str, first: &[u8], second: &[u8]) -> InputPlan {
        InputPlan {
            write_id: write_id.to_owned(),
            fragments: vec![
                InputFragment {
                    bytes: first.to_vec(),
                    delay_after: Duration::ZERO,
                },
                InputFragment {
                    bytes: second.to_vec(),
                    delay_after: Duration::ZERO,
                },
            ],
        }
    }

    #[tokio::test]
    async fn control_plans_never_interleave_with_each_other() {
        let Rig {
            coordinator,
            log,
            entered,
            release,
        } = gated_coordinator(vec![b"a0"], None);
        let first = tokio::spawn({
            let coordinator = coordinator.clone();
            async move {
                coordinator
                    .execute_control(PRODUCER, 1, two_fragment_plan("plan-a", b"a0", b"a1"))
                    .await
            }
        });
        // The first plan is parked inside its first fragment; the second plan
        // queues behind it.
        entered.notified().await;
        let second = tokio::spawn({
            let coordinator = coordinator.clone();
            async move {
                coordinator
                    .execute_control(PRODUCER, 2, plan("plan-b", b"b0"))
                    .await
            }
        });
        tokio::task::yield_now().await;
        release.send(()).expect("release the first fragment");

        first.await.expect("first joins").expect("first plan");
        second.await.expect("second joins").expect("second plan");
        assert_eq!(&*log.lock().expect("write log"), b"a0a1b0");
    }

    /// A worker query reply never lands between two fragments that follow
    /// each other without a delay (#2881): the plan parks inside its first
    /// fragment while the reply queues; releasing the first fragment lets
    /// the plan write its second fragment first, and only then may the
    /// reply bytes reach the PTY.
    #[tokio::test]
    async fn a_reply_never_lands_between_a_plans_fragments() {
        let Rig {
            coordinator,
            log,
            entered,
            release,
        } = gated_coordinator(vec![b"a0"], None);
        let plan = tokio::spawn({
            let coordinator = coordinator.clone();
            async move {
                coordinator
                    .execute_control(PRODUCER, 1, two_fragment_plan("plan-a", b"a0", b"a1"))
                    .await
            }
        });
        // The plan is parked inside its first fragment; the reply queues
        // behind the plan lock and cannot take the execution lock at the
        // fragment boundary.
        entered.notified().await;
        let reply = tokio::spawn({
            let coordinator = coordinator.clone();
            async move {
                coordinator
                    .execute_reply(
                        InputFragment {
                            bytes: b"REPLY".to_vec(),
                            delay_after: Duration::ZERO,
                        },
                        || {},
                    )
                    .await
            }
        });
        tokio::task::yield_now().await;
        release.send(()).expect("release the first fragment");

        plan.await.expect("plan joins").expect("plan");
        reply.await.expect("reply joins").expect("reply");
        assert_eq!(&*log.lock().expect("write log"), b"a0a1REPLY");
    }

    /// During a fragment's delay the plan pauses and the reply gate is free,
    /// so a worker reply lands there, before the plan's next fragment: a
    /// probe-waiting program must not wait out a paced plan's delay for its
    /// answer. The delay runs on a paused clock the scenario elapses once
    /// the reply has landed between the fragments.
    #[tokio::test(start_paused = true)]
    async fn a_reply_lands_during_a_plans_delay() {
        let Rig {
            coordinator,
            log,
            entered,
            release,
        } = gated_coordinator(vec![b"a0"], None);
        let paced = InputPlan {
            write_id: "plan-a".to_owned(),
            fragments: vec![
                InputFragment {
                    bytes: b"a0".to_vec(),
                    delay_after: Duration::from_secs(3600),
                },
                InputFragment {
                    bytes: b"a1".to_vec(),
                    delay_after: Duration::ZERO,
                },
            ],
        };
        let plan = tokio::spawn({
            let coordinator = coordinator.clone();
            async move { coordinator.execute_control(PRODUCER, 1, paced).await }
        });
        // The plan is parked inside its first fragment.
        entered.notified().await;
        let reply = tokio::spawn({
            let coordinator = coordinator.clone();
            async move {
                coordinator
                    .execute_reply(
                        InputFragment {
                            bytes: b"REPLY".to_vec(),
                            delay_after: Duration::ZERO,
                        },
                        || {},
                    )
                    .await
            }
        });
        tokio::task::yield_now().await;
        release.send(()).expect("release the first fragment");
        // Let the plan enter its delay and the reply land between the
        // fragments, then elapse the delay by hand: a running blocking
        // write stops the paused clock from advancing by itself.
        tokio::time::advance(Duration::ZERO).await;
        reply.await.expect("reply joins").expect("reply");
        assert_eq!(&*log.lock().expect("write log"), b"a0REPLY");
        tokio::time::advance(Duration::from_secs(3600)).await;
        plan.await.expect("plan joins").expect("plan");
        assert_eq!(&*log.lock().expect("write log"), b"a0REPLYa1");
    }

    #[tokio::test(start_paused = true)]
    async fn a_plan_that_cannot_retake_the_pty_stops_after_its_written_fragments() {
        const STALL: Duration = Duration::from_millis(50);

        let Rig {
            coordinator,
            log,
            entered,
            release,
        } = gated_coordinator(vec![b"body", b"held"], Some(STALL));
        let control = tokio::spawn({
            let coordinator = coordinator.clone();
            async move {
                coordinator
                    .execute_control(PRODUCER, 1, two_fragment_plan("plan-a", b"body", b"enter"))
                    .await
            }
        });
        entered.notified().await;
        // The attach write queues for the PTY while the plan writes its body,
        // takes it at the fragment boundary and parks there.
        let attach = tokio::spawn({
            let coordinator = coordinator.clone();
            async move {
                coordinator
                    .execute_stream(vec![InputFragment {
                        bytes: b"held".to_vec(),
                        delay_after: Duration::ZERO,
                    }])
                    .await
            }
        });
        tokio::task::yield_now().await;
        release.send(()).expect("release the body");
        // The attach write holds the PTY once it is parked; the plan's retake
        // then waits on the stall, which the test elapses by hand because a
        // running blocking write stops the clock from advancing by itself.
        entered.notified().await;
        tokio::time::advance(STALL).await;

        let error = control
            .await
            .expect("control joins")
            .expect_err("the plan cannot retake the PTY");
        assert!(
            matches!(
                error,
                InputError::Stalled {
                    written: 4,
                    total: 9,
                    ..
                }
            ),
            "{error:?}"
        );
        release.send(()).expect("release the attach write");
        attach.await.expect("attach joins").expect("attach write");
        assert_eq!(&*log.lock().expect("write log"), b"bodyheld");
    }

    const PRODUCER: &str = "daemon-a";

    /// Creates an empty output file in a private fixture directory.
    ///
    /// The returned guard removes the directory when it drops, also when a test
    /// fails.
    fn output_file(tag: &str) -> (tempfile::TempDir, PathBuf, fs::File) {
        let guard = pohunek_test_support::tempdir().expect("create fixture directory");
        let path = guard.path().join(tag);
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .expect("create output file");
        (guard, path, file)
    }

    fn plan(write_id: &str, bytes: &[u8]) -> InputPlan {
        InputPlan {
            write_id: write_id.to_owned(),
            fragments: vec![InputFragment {
                bytes: bytes.to_vec(),
                delay_after: Duration::ZERO,
            }],
        }
    }

    /// Takes `budget` bytes through the non-waiting path, then refuses it, so
    /// the rest of a fragment must continue on the blocking path in order.
    struct Quota {
        log: Arc<Mutex<Vec<u8>>>,
        budget: usize,
        blocking_calls: Arc<Mutex<usize>>,
    }

    impl InputWriter for Quota {
        fn write_within(&mut self, buf: &[u8], _stall: Option<Duration>) -> std::io::Result<usize> {
            *self.blocking_calls.lock().expect("call count") += 1;
            self.log.lock().expect("write log").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn try_write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.budget == 0 {
                return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock));
            }
            let count = buf.len().min(self.budget);
            self.budget -= count;
            self.log
                .lock()
                .expect("write log")
                .extend_from_slice(&buf[..count]);
            Ok(count)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_refused_fast_write_continues_on_the_blocking_path_without_loss() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let blocking_calls = Arc::new(Mutex::new(0));
        let writer = Quota {
            log: Arc::clone(&log),
            budget: 2,
            blocking_calls: Arc::clone(&blocking_calls),
        };
        let coordinator = WriteCoordinator::new(writer, 8, None).expect("coordinator");

        coordinator
            .execute_stream(vec![InputFragment {
                bytes: b"abcde".to_vec(),
                delay_after: Duration::ZERO,
            }])
            .await
            .expect("stream write");

        assert_eq!(*log.lock().expect("write log"), b"abcde".to_vec());
        assert_eq!(*blocking_calls.lock().expect("call count"), 1);
    }

    #[tokio::test]
    async fn a_fragment_the_fast_path_takes_whole_never_blocks() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let blocking_calls = Arc::new(Mutex::new(0));
        let writer = Quota {
            log: Arc::clone(&log),
            budget: 16,
            blocking_calls: Arc::clone(&blocking_calls),
        };
        let coordinator = WriteCoordinator::new(writer, 8, None).expect("coordinator");

        coordinator
            .execute_stream(vec![InputFragment {
                bytes: b"abcde".to_vec(),
                delay_after: Duration::ZERO,
            }])
            .await
            .expect("stream write");

        assert_eq!(*log.lock().expect("write log"), b"abcde".to_vec());
        assert_eq!(*blocking_calls.lock().expect("call count"), 0);
    }

    #[tokio::test]
    async fn ordered_fragments_are_written_once() {
        let (_guard, path, writer) = output_file("ordered");
        let coordinator = WriteCoordinator::new(Unbounded(writer), 8, None).expect("coordinator");
        let operation = InputPlan {
            write_id: "write-1".to_owned(),
            fragments: vec![
                InputFragment {
                    bytes: b"first".to_vec(),
                    delay_after: Duration::from_millis(1),
                },
                InputFragment {
                    bytes: b"-second".to_vec(),
                    delay_after: Duration::ZERO,
                },
            ],
        };

        coordinator
            .execute_control(PRODUCER, 1, operation.clone())
            .await
            .expect("first");
        coordinator
            .execute_control(PRODUCER, 1, operation)
            .await
            .expect("duplicate");

        assert_eq!(fs::read(&path).expect("read"), b"first-second");
    }

    #[tokio::test]
    async fn concurrent_duplicate_joins_same_result() {
        let (_guard, path, writer) = output_file("concurrent");
        let coordinator = WriteCoordinator::new(Unbounded(writer), 8, None).expect("coordinator");
        let operation = InputPlan {
            write_id: "write-1".to_owned(),
            fragments: vec![InputFragment {
                bytes: b"once".to_vec(),
                delay_after: Duration::from_millis(10),
            }],
        };

        let (first, second) = tokio::join!(
            coordinator.execute_control(PRODUCER, 1, operation.clone()),
            coordinator.execute_control(PRODUCER, 1, operation)
        );
        first.expect("first");
        second.expect("second");

        assert_eq!(fs::read(&path).expect("read"), b"once");
    }

    #[tokio::test]
    async fn conflicting_duplicate_is_rejected_without_writing() {
        let (_guard, path, writer) = output_file("conflict");
        let coordinator = WriteCoordinator::new(Unbounded(writer), 8, None).expect("coordinator");
        coordinator
            .execute_control(PRODUCER, 1, plan("write-1", b"a"))
            .await
            .expect("first");

        assert!(matches!(
            coordinator
                .execute_control(PRODUCER, 1, plan("write-1", b"b"))
                .await,
            Err(InputError::Conflict { .. })
        ));
        assert_eq!(fs::read(&path).expect("read"), b"a");
    }

    #[tokio::test]
    async fn evicted_write_returns_unknown_instead_of_replaying() {
        let (_guard, path, writer) = output_file("evicted");
        let coordinator = WriteCoordinator::new(Unbounded(writer), 1, None).expect("coordinator");
        coordinator
            .execute_control(PRODUCER, 1, plan("write-1", b"a"))
            .await
            .expect("first");
        coordinator
            .execute_control(PRODUCER, 2, plan("write-2", b"b"))
            .await
            .expect("second");

        assert!(matches!(
            coordinator
                .execute_control(PRODUCER, 1, plan("write-1", b"a"))
                .await,
            Err(InputError::OutcomeUnknown { .. })
        ));
        assert_eq!(fs::read(&path).expect("read"), b"ab");
    }

    #[tokio::test]
    async fn same_daemon_new_lease_restarts_sequence_in_fresh_namespace() {
        let (_guard, path, writer) = output_file("lease-rotation");
        let coordinator = WriteCoordinator::new(Unbounded(writer), 1, None).expect("coordinator");
        coordinator
            .execute_control("lease-a", 1, plan("input-lease-a-1", b"a"))
            .await
            .expect("first lease");
        coordinator
            .execute_control("lease-b", 1, plan("input-lease-b-1", b"b"))
            .await
            .expect("same daemon replacement lease");

        assert_eq!(fs::read(&path).expect("read"), b"ab");
    }

    #[tokio::test]
    async fn legacy_fresh_ids_may_arrive_out_of_order() {
        let (_guard, path, writer) = output_file("legacy-out-of-order");
        let coordinator = WriteCoordinator::new(Unbounded(writer), 8, None).expect("coordinator");
        coordinator
            .execute_legacy(PRODUCER, plan("input-2", b"two"))
            .await
            .expect("higher legacy id");
        coordinator
            .execute_legacy(PRODUCER, plan("input-1", b"one"))
            .await
            .expect("lower fresh legacy id");

        assert_eq!(fs::read(&path).expect("read"), b"twoone");
    }

    #[tokio::test]
    async fn ordered_attach_input_exceeds_control_dedup_capacity() {
        const ATTACH_INPUTS: usize = 8_192;

        let (_guard, path, writer) = output_file("attach-volume");
        let coordinator = WriteCoordinator::new(Unbounded(writer), 1, None).expect("coordinator");
        for row in 0..ATTACH_INPUTS {
            let report = format!("\x1b[<35;1;{}M", row % 80 + 1);
            coordinator
                .execute_stream(vec![InputFragment {
                    bytes: report.into_bytes(),
                    delay_after: Duration::ZERO,
                }])
                .await
                .expect("ordered attach input");
        }

        assert!(
            fs::metadata(&path).expect("metadata").len()
                > u64::try_from(ATTACH_INPUTS).expect("input count fits u64")
        );
    }

    #[test]
    fn debug_redacts_input_bytes() {
        let secret = b"seeded-secret-input";
        let rendered = format!("{:?}", plan("write-1", secret));

        assert!(rendered.contains("payload_bytes"));
        assert!(!rendered.contains("seeded-secret-input"));
    }
}
