//! Private client for one durable session worker.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use pohunek_worker_protocol::{
    read_frame, write_frame, ActiveIdentityOutcome, AttachStart, Capability, ControlCode,
    ControlMessage, ControlReader, ControlRequest, ControlResponse, ControlWriter, DaemonId,
    DataFrame, Dimensions, ExitStatus, ForwardedActiveRelease, ForwardedActiveReport, FrameHeader,
    FrameKind, Initialize, InputFragment, InputPlan, InspectSnapshot, LeaseId, OutputGap,
    OutputSearchHit, RequestId, RequestKind, ResizeRequest, ResponseKind, RuntimeScope, SessionId,
    StopRequest, StreamId, StreamMode, TransactionId, Version, WorkerId, WorkerInstanceId, WriteId,
    ATTACH_RESUME_VERSION, ATTACH_SNAPSHOT_VERSION, SUPPORTED_RANGE,
};
use tokio::sync::{mpsc, Mutex, OwnedMutexGuard};
use tokio::task::JoinSet;

use super::answer_deadline::{answer_deadline, answer_is_bounded};
use super::transport::{
    ConnectionCloser, WorkerDialer, WorkerReadHalf, WorkerStream, WorkerWriteHalf,
};

// Rust guideline compliant 2026-10-13

/// Prefix for daemon-generated, producer-scoped control input identifiers.
const INPUT_WRITE_ID_PREFIX: &str = "input";
/// Prefix for the resize source identifier of a controller lease.
const RESIZE_SOURCE_ID_PREFIX: &str = "daemon-resize";
/// Maximum wait for the worker's attach readiness frame.
///
/// The frame follows a redeemed one-use token and requires no user input, so a
/// healthy local worker should respond promptly. Bounding it prevents an
/// unresponsive worker from indefinitely retaining the dimension-order gate.
const ATTACH_READY_TIMEOUT: Duration = Duration::from_secs(5);

/// Control messages the reader task holds for the exchange that waits for them.
///
/// Exchanges are serialized, so at most one response is unread at any time
/// (an abandoned one, or the one being awaited). A second queued message is a
/// peer that answers without being asked.
const RESPONSE_QUEUE: usize = 1;

/// Controller connections acquired by this process, counted in the order their
/// leases were granted.
static CONNECTIONS: AtomicU64 = AtomicU64::new(0);

/// The number of a connection whose lease was just granted. It is taken only
/// then, so a later connection always has the higher number.
fn next_connection() -> u64 {
    CONNECTIONS.fetch_add(1, Ordering::AcqRel) + 1
}

/// Where a request stands in the order a worker handles them.
///
/// A worker handles the requests of one control connection strictly in the
/// order they were written, and it grants its controller lease to the next
/// connection only after the previous connection ended. So of two stamps taken
/// by this process for the same worker instance, the higher one was written
/// after the lower one was handled or abandoned. `connection` comes first so
/// the derived order is that of a lease, then of a request within it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExchangeOrder {
    connection: u64,
    exchange: u64,
}

/// The stamp of a request, set once its frame was completely written.
pub type SentAt = OnceLock<ExchangeOrder>;

/// Errors raised while controlling a durable worker.
#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    /// The worker socket could not be reached.
    #[error("worker socket operation failed at {path}: {source}")]
    Socket {
        /// Worker socket path.
        path: PathBuf,
        /// Underlying I/O failure.
        #[source]
        source: std::io::Error,
    },
    /// A private control frame was malformed or unavailable.
    #[error("worker control protocol failed: {0}")]
    Protocol(String),
    /// The worker rejected an operation.
    #[error("worker rejected operation with {code:?}: {message}")]
    Rejected {
        /// Stable rejection code.
        code: ControlCode,
        /// Sanitized explanation.
        message: String,
        /// Whether the same request may succeed later.
        retryable: bool,
    },
    /// A response did not match the current request.
    #[error("worker response did not match the outstanding request")]
    ResponseMismatch,
    /// A caller was cancelled while its request was being written, so the
    /// shared control stream may hold a partial frame. The connection cannot
    /// carry further exchanges and the worker must be reconnected.
    #[error(
        "worker control stream was interrupted mid-request and cannot carry further exchanges"
    )]
    TornStream,
    /// A request was completely sent and its answer could not be read, so the
    /// worker may have executed it.
    #[error("worker answer to a sent request was lost: {0}")]
    AnswerLost(Box<WorkerError>),
    /// The worker did not answer a stop within the daemon's bound, so it is
    /// frozen rather than slow.
    #[error("worker did not answer the stop within {bound:?} {stage}")]
    StopUnanswered {
        /// Bound the daemon waited.
        bound: Duration,
        /// Which wait elapsed.
        stage: &'static str,
    },
    /// A phase of one control exchange outlasted its deadline, so the daemon
    /// closed the connection: the worker sees the end of it, releases the
    /// lease, and the session's watcher reconnects.
    #[error("worker control exchange {request} did not finish its {phase} phase within {bound:?}; the connection was closed")]
    ExchangeTimedOut {
        /// Wire name of the request that did not finish.
        request: &'static str,
        /// Phase that outlasted its deadline.
        phase: ExchangePhase,
        /// Deadline of that phase.
        bound: Duration,
    },
    /// The worker runtime has not been initialized.
    #[error("worker has no live runtime generation")]
    NotInitialized,
    /// The worker cannot provide an atomic attach snapshot.
    #[error("worker protocol {selected_version} does not support atomic attach snapshots")]
    AttachSnapshotUnsupported {
        /// Protocol version selected for this daemon-worker connection.
        selected_version: Version,
    },
    /// The worker did not confirm the atomic attach start in time.
    #[error("worker attach readiness confirmation timed out after {timeout:?}")]
    AttachReadyTimeout {
        /// Maximum time allowed for the readiness frame.
        timeout: Duration,
    },
    /// The worker cannot launch a sandboxed session, and was sent nothing.
    #[error("worker protocol {selected_version} cannot launch a sandboxed session")]
    SandboxUnsupported {
        /// Version the connection selected.
        selected_version: Version,
    },
    /// The negotiated worker protocol cannot serve terminal observation.
    #[error("worker protocol {selected_version} does not support control-plane observation")]
    ObservationUnsupported {
        /// Protocol version selected for this daemon-worker connection.
        selected_version: Version,
    },
    /// The worker does not serve retained-output search.
    #[error("worker protocol {selected_version} does not support output search")]
    SearchUnsupported {
        /// Protocol version selected for this daemon-worker connection.
        selected_version: Version,
    },
}

/// The transport phase of a control exchange a deadline bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExchangePhase {
    /// Writing the request to the worker.
    Send,
    /// Waiting for the worker's answer to a request it received.
    Answer,
}

impl std::fmt::Display for ExchangePhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Send => "send",
            Self::Answer => "answer",
        })
    }
}

/// Deadlines of the transport phases of one control exchange.
///
/// An input write and a stop are not bounded by `answer`: the worker delivers
/// an input on its own stall policy, and a stop has its own bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExchangeDeadlines {
    /// Time to write one request completely.
    pub send: Duration,
    /// Time for the worker to answer a request that is not an input or a stop.
    pub answer: Duration,
}

impl Default for ExchangeDeadlines {
    fn default() -> Self {
        Self {
            send: pohunek_service_config::DEFAULT_WORKER_SEND,
            answer: pohunek_service_config::DEFAULT_WORKER_ANSWER,
        }
    }
}

/// Runtime-bound output page returned by a private worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedOutput {
    /// Runtime that produced the output.
    pub worker_instance_id: WorkerInstanceId,
    /// First currently retained byte offset.
    pub history_start_offset: u64,
    /// Offset of the first returned byte.
    pub start_offset: u64,
    /// Offset immediately after returned bytes.
    pub next_offset: u64,
    /// Current output end in this runtime.
    pub runtime_end_offset: u64,
    /// Opaque PTY bytes. Callers must not log these bytes.
    pub data: pohunek_worker_protocol::SecretBytes,
    /// Missing output range, when the requested cursor was evicted.
    pub gap: Option<OutputGap>,
    /// More retained bytes are immediately available.
    pub has_more: bool,
    /// Waiting reached the requested deadline.
    pub timed_out: bool,
}

/// Cloneable controller for one worker lease.
#[derive(Debug, Clone)]
pub struct Worker {
    inner: Arc<Mutex<Inner>>,
    socket_path: PathBuf,
    dialer: WorkerDialer,
    counters: Arc<Counters>,
    dimension_order: Arc<Mutex<()>>,
    /// Handle that [`Self::sever_connection`] shuts down without taking the
    /// connection.
    #[cfg(test)]
    severable: ConnectionCloser,
}

/// Counters shared by every clone of a [`Worker`].
#[derive(Debug)]
struct Counters {
    request_sequence: AtomicU64,
    /// Input writes holding the control connection. An input exchange lasts as
    /// long as the worker needs to deliver the plan and is bounded by the
    /// worker's own stall policy, so a stop queued behind one keeps waiting;
    /// any other holder is bounded by the stop's exchange wait.
    input_holds: Arc<AtomicUsize>,
    /// Deadlines every exchange of this worker reads when it starts; shared
    /// with the connection.
    deadlines: Arc<StdMutex<ExchangeDeadlines>>,
}

/// How long a stop waits at each stage of reaching a worker.
#[derive(Debug, Clone, Copy)]
pub struct StopWaits {
    /// Wait for an earlier exchange on the control connection.
    pub exchange: Duration,
    /// Wait behind an input write that holds the control connection.
    pub input: Duration,
    /// Wait for the worker's answer once the request is sent.
    pub answer: Duration,
}

/// What the worker acknowledged for one committed input plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WriteCompletion {
    /// Bytes the worker wrote and flushed.
    pub(crate) bytes_written: u64,
    /// The worker's `CLOCK_MONOTONIC` reading just before the plan's last
    /// fragment was written; absent from a worker that predates it.
    pub(crate) submit_mark_ns: Option<u64>,
}

/// Prepared exclusive input write that has not started transport delivery.
#[derive(Debug)]
pub(crate) struct WriteReservation {
    inner: OwnedMutexGuard<Inner>,
    request: Option<ControlRequest>,
}

impl Drop for WriteReservation {
    fn drop(&mut self) {
        self.inner.input_holds.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug)]
struct Inner {
    responses: Responses,
    writer: ControlWriter<WorkerWriteHalf>,
    /// Handle shut down when an exchange outlasts its deadline.
    closer: ConnectionCloser,
    deadlines: Arc<StdMutex<ExchangeDeadlines>>,
    selected_version: Version,
    session_id: SessionId,
    worker_id: WorkerId,
    worker_instance_id: Option<WorkerInstanceId>,
    lease_id: LeaseId,
    capabilities: Vec<Capability>,
    next_write_sequence: u64,
    /// Position of this connection's lease among the leases this process
    /// acquired.
    connection: u64,
    /// Requests completely written on this connection so far.
    exchanges: u64,
    /// Byte-stream state between exchanges; see [`StreamState`].
    stream_state: StreamState,
    /// The deadline that closed this connection, once one did.
    expired: Option<Expiry>,
    /// Shared send-phase marker the send guard flips when a future is
    /// dropped mid-write; see [`SEND_IN_FLIGHT`].
    send_state: Arc<AtomicU8>,
    /// Input writes holding the control connection; shared with [`Worker`].
    input_holds: Arc<AtomicUsize>,
}

impl Inner {
    /// The deadlines in force when an exchange starts.
    fn current_deadlines(&self) -> ExchangeDeadlines {
        *self
            .deadlines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Gives up on the connection after `phase` of `request` outlasted `bound`.
    ///
    /// Shutting the socket down, not only dropping the future, is what lets the
    /// worker see the end of the connection and release its lease: the
    /// reader task keeps the read half open otherwise. The cause is kept, so
    /// every later exchange on the connection reports the expiry instead of a
    /// bare torn stream.
    fn expire(
        &mut self,
        request: &'static str,
        phase: ExchangePhase,
        bound: Duration,
    ) -> WorkerError {
        self.stream_state = StreamState::Torn;
        self.expired = Some(Expiry {
            request,
            phase,
            bound,
        });
        tracing::warn!(
            session_id = %self.session_id,
            request,
            phase = %phase,
            bound_ms = u64::try_from(bound.as_millis()).unwrap_or(u64::MAX),
            "worker control exchange did not finish; closing the control connection"
        );
        self.closer.shut_down();
        WorkerError::ExchangeTimedOut {
            request,
            phase,
            bound,
        }
    }
}

/// The exchange phase whose deadline closed a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Expiry {
    request: &'static str,
    phase: ExchangePhase,
    bound: Duration,
}

impl Expiry {
    const fn error(self) -> WorkerError {
        WorkerError::ExchangeTimedOut {
            request: self.request,
            phase: self.phase,
            bound: self.bound,
        }
    }
}

/// Longest an exchange waits for the answer to an abandoned input write or
/// stop, which has no deadline of its own: the longest bound any worker
/// operation carries.
const ABANDONED_ANSWER_LIMIT: Duration = pohunek_service_config::MAX_DEADLINE;

/// Messages of the worker control connection other than events, read by a
/// task that never waits for the exchange.
///
/// The worker writes events whenever it likes and stops reading requests while
/// one blocks, so the read half is drained at all times instead of only inside
/// an exchange.
#[derive(Debug)]
struct Responses {
    messages: mpsc::Receiver<ControlMessage>,
    /// Why the reader task ended, set before the channel closes.
    end: Arc<OnceLock<String>>,
    /// Holds the reader task; dropping the set aborts it.
    _reader: JoinSet<()>,
}

impl Responses {
    /// Starts draining `reader`.
    fn spawn(reader: ControlReader<WorkerReadHalf>, closer: ConnectionCloser) -> Self {
        let (sender, messages) = mpsc::channel(RESPONSE_QUEUE);
        let end = Arc::new(OnceLock::new());
        let mut tasks = JoinSet::new();
        tasks.spawn(drain_control_reads(
            reader,
            sender,
            Arc::clone(&end),
            closer,
        ));
        Self {
            messages,
            end,
            _reader: tasks,
        }
    }

    /// The next response or request-shaped message the worker sent.
    async fn next(&mut self) -> Result<ControlMessage, WorkerError> {
        self.messages.recv().await.ok_or_else(|| {
            WorkerError::Protocol(
                self.end
                    .get()
                    .cloned()
                    .unwrap_or_else(|| "worker control connection closed".to_owned()),
            )
        })
    }
}

/// Reads the control connection until it ends, discarding events.
///
/// The task never awaits the channel: a second unread message means the worker
/// answers without being asked, which tears the connection down instead of
/// blocking the reads.
async fn drain_control_reads(
    mut reader: ControlReader<WorkerReadHalf>,
    sender: mpsc::Sender<ControlMessage>,
    end: Arc<OnceLock<String>>,
    closer: ConnectionCloser,
) {
    let reason = loop {
        match reader.read::<ControlMessage>().await {
            Ok(Some(ControlMessage::Event(_))) => {}
            Ok(Some(message)) => {
                if sender.try_send(message).is_err() {
                    closer.shut_down();
                    break "worker sent a control message nobody was waiting for".to_owned();
                }
            }
            Ok(None) => break "worker control connection closed".to_owned(),
            Err(error) => break error.to_string(),
        }
    };
    let _ = end.set(reason);
}

/// Byte-stream state of the shared control connection between exchanges.
#[derive(Debug, Clone, PartialEq, Eq)]
enum StreamState {
    /// Aligned at a message boundary; ready for the next request.
    Ready,
    /// The request was fully written but its response was not read, so the
    /// next exchange must drain that response first. The marker is cleared
    /// only after the drain actually succeeded, so a caller cancelled again
    /// during the drain leaves it marked.
    Unread(Abandoned),
    /// A cancelled or failed send may have torn the request stream; no
    /// further exchange can be trusted on this connection.
    Torn,
}

/// The request of a caller that was dropped before reading its response.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Abandoned {
    request_id: RequestId,
    /// How long the worker has to answer; an input write has no such bound.
    bound: Option<Duration>,
}

/// The shared control connection is not being written to.
const SEND_IDLE: u8 = 0;
/// A request frame is being written. A future dropped while this is set may
/// have left a partial frame in the stream.
const SEND_IN_FLIGHT: u8 = 1;
/// A future was dropped during an in-flight send; the next exchange must
/// mark the connection torn instead of trusting the stream.
const SEND_INTERRUPTED: u8 = 2;

/// Marks the connection torn when its future is dropped during a send.
///
/// `write_all` is not cancel-safe: a future dropped mid-frame may have
/// written only part of the request. The guard observes exactly that case —
/// it is dropped with the future while [`SEND_IN_FLIGHT`] is still set — and
/// flags the interruption on the shared atomic, where the next exchange
/// turns it into a permanent [`StreamState::Torn`]. A completed send clears
/// the flag before the guard is dropped, so only interrupted sends mark.
struct SendGuard {
    state: Arc<AtomicU8>,
}

impl SendGuard {
    /// Arms the guard for one request write.
    fn arm(state: Arc<AtomicU8>) -> Self {
        state.store(SEND_IN_FLIGHT, Ordering::Release);
        Self { state }
    }
}

impl Drop for SendGuard {
    fn drop(&mut self) {
        if self.state.load(Ordering::Acquire) == SEND_IN_FLIGHT {
            self.state.store(SEND_INTERRUPTED, Ordering::Release);
        }
    }
}

/// One authenticated framed worker data stream.
#[derive(Debug)]
pub struct DataStream {
    /// Connected worker stream after the open frame.
    pub stream: WorkerStream,
    /// Negotiated private protocol version.
    pub version: Version,
    /// Stream identity.
    pub stream_id: StreamId,
    /// Runtime generation.
    pub worker_instance_id: WorkerInstanceId,
    /// Serialized dimension update held until the registry records it.
    pub dimension_update: Option<DimensionUpdate>,
    /// The attach role this stream put on the wire, if any.
    ///
    /// `Some` exactly when the open frame carried `AttachStart.owner`: the
    /// worker counts the stream according to it until an ownership frame says
    /// otherwise. `None` means the worker negotiated no role and counts every
    /// attach stream as an owner, so the bridge must not send role frames.
    pub owner_sent: Option<bool>,
}

/// Holds the worker's dimension-order gate until control-plane metadata commits.
#[derive(Debug)]
pub struct DimensionUpdate {
    dimensions: Dimensions,
    _order: OwnedMutexGuard<()>,
}

impl DimensionUpdate {
    /// Returns the authoritative PTY dimensions for this ordered update.
    #[must_use]
    pub const fn dimensions(&self) -> Dimensions {
        self.dimensions
    }
}

impl Worker {
    /// Returns the fixed owner-private control socket.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Returns how many input writes currently hold the control connection.
    #[must_use]
    pub fn input_writes_in_flight(&self) -> usize {
        self.counters.input_holds.load(Ordering::Acquire)
    }

    /// Connects, negotiates, and acquires the sole controller lease.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] when the socket, peer protocol, identity, or
    /// controller lease is unavailable.
    pub async fn connect(
        socket_path: impl AsRef<Path>,
        expected_session_id: &str,
        daemon_instance_id: &str,
    ) -> Result<Self, WorkerError> {
        Self::connect_via(
            WorkerDialer::Unix,
            socket_path,
            expected_session_id,
            daemon_instance_id,
        )
        .await
    }

    /// Connects through `dialer`, negotiates, and acquires the controller lease.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] when the transport, peer protocol, identity, or
    /// controller lease is unavailable.
    pub async fn connect_via(
        dialer: WorkerDialer,
        socket_path: impl AsRef<Path>,
        expected_session_id: &str,
        daemon_instance_id: &str,
    ) -> Result<Self, WorkerError> {
        let worker = Self::connect_discovered_via(dialer, socket_path, daemon_instance_id).await?;
        if worker.session_id().await.as_str() != expected_session_id {
            return Err(WorkerError::ResponseMismatch);
        }
        Ok(worker)
    }

    /// Connects to an owner-private endpoint and authenticates its claimed identity.
    ///
    /// This is restricted to startup discovery because the directory name is
    /// intentionally not trusted as the worker's logical session identity.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] when negotiation or controller acquisition fails.
    pub async fn connect_discovered(
        socket_path: impl AsRef<Path>,
        daemon_instance_id: &str,
    ) -> Result<Self, WorkerError> {
        Self::connect_discovered_via(WorkerDialer::Unix, socket_path, daemon_instance_id).await
    }

    /// Connects to an owner-private endpoint through `dialer` and authenticates its identity.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] when negotiation or controller acquisition fails.
    pub async fn connect_discovered_via(
        dialer: WorkerDialer,
        socket_path: impl AsRef<Path>,
        daemon_instance_id: &str,
    ) -> Result<Self, WorkerError> {
        Self::connect_discovered_with_range(
            dialer,
            socket_path,
            daemon_instance_id,
            SUPPORTED_RANGE.minimum(),
            SUPPORTED_RANGE.maximum(),
            None,
        )
        .await
    }

    /// Connects like [`Self::connect`] with the send and receive buffers of the
    /// control socket set to `bytes`.
    ///
    /// The kernel default buffer size differs by platform, so a scenario that
    /// needs the same buffering everywhere sets it. The size the kernel
    /// granted is readable through [`Self::socket_buffer_bytes`].
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] when the buffers cannot be set or the
    /// connection cannot be established.
    pub async fn connect_with_socket_buffers(
        socket_path: impl AsRef<Path>,
        expected_session_id: &str,
        daemon_instance_id: &str,
        bytes: usize,
    ) -> Result<Self, WorkerError> {
        let worker = Self::connect_discovered_with_range(
            WorkerDialer::Unix,
            socket_path,
            daemon_instance_id,
            SUPPORTED_RANGE.minimum(),
            SUPPORTED_RANGE.maximum(),
            Some(bytes),
        )
        .await?;
        if worker.session_id().await.as_str() != expected_session_id {
            return Err(WorkerError::ResponseMismatch);
        }
        Ok(worker)
    }

    /// The send and receive buffer sizes the transport granted the control connection.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError::Socket`] when the sizes cannot be read.
    pub async fn socket_buffer_bytes(&self) -> Result<(usize, usize), WorkerError> {
        let inner = self.inner.lock().await;
        inner.closer.buffer_bytes(&self.socket_path)
    }

    /// Connects with an explicit compatibility range for upgrade/rollback tests.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] when the peer cannot negotiate the requested
    /// release range or its authenticated session identity differs.
    pub async fn connect_with_range(
        socket_path: impl AsRef<Path>,
        expected_session_id: &str,
        daemon_instance_id: &str,
        minimum_version: Version,
        maximum_version: Version,
    ) -> Result<Self, WorkerError> {
        let worker = Self::connect_discovered_with_range(
            WorkerDialer::Unix,
            socket_path,
            daemon_instance_id,
            minimum_version,
            maximum_version,
            None,
        )
        .await?;
        if worker.session_id().await.as_str() != expected_session_id {
            return Err(WorkerError::ResponseMismatch);
        }
        Ok(worker)
    }

    async fn connect_discovered_with_range(
        dialer: WorkerDialer,
        socket_path: impl AsRef<Path>,
        daemon_instance_id: &str,
        minimum_version: Version,
        maximum_version: Version,
        socket_buffers: Option<usize>,
    ) -> Result<Self, WorkerError> {
        let socket_path = socket_path.as_ref().to_path_buf();
        let (stream, closer) = dialer.dial(&socket_path, socket_buffers).await?;
        let (read_half, write_half) = stream.into_split();
        let mut reader = ControlReader::new(read_half);
        let mut writer = ControlWriter::new(write_half);
        let daemon_id = DaemonId::new(daemon_instance_id)
            .map_err(|error| WorkerError::Protocol(error.to_string()))?;
        let request_id = RequestId::new("connect-negotiate")
            .map_err(|error| WorkerError::Protocol(error.to_string()))?;
        let response = exchange(
            &mut reader,
            &mut writer,
            ControlRequest {
                request_id,
                kind: RequestKind::Negotiate {
                    daemon_instance_id: daemon_id.clone(),
                    minimum_version,
                    maximum_version,
                },
            },
        )
        .await?;
        let (selected_version, session_id, worker_id, worker_instance_id, challenge, capabilities) =
            match response.kind {
                ResponseKind::Negotiated {
                    selected_version,
                    session_id,
                    worker_id,
                    worker_instance_id,
                    challenge,
                    capabilities,
                    ..
                } => (
                    selected_version,
                    session_id,
                    worker_id,
                    worker_instance_id,
                    challenge,
                    capabilities,
                ),
                other => return response_error(other),
            };
        let request_id = RequestId::new("connect-acquire")
            .map_err(|error| WorkerError::Protocol(error.to_string()))?;
        let requested_capabilities = requested_capabilities(selected_version, &capabilities);
        let response = exchange(
            &mut reader,
            &mut writer,
            ControlRequest {
                request_id,
                kind: RequestKind::AcquireController {
                    daemon_instance_id: daemon_id.clone(),
                    challenge,
                    requested_capabilities,
                },
            },
        )
        .await?;
        let (lease_id, capabilities) = match response.kind {
            ResponseKind::ControllerAcquired {
                lease_id,
                capabilities,
            } => (lease_id, capabilities),
            other => return response_error(other),
        };

        let input_holds = Arc::new(AtomicUsize::new(0));
        let deadlines = Arc::new(StdMutex::new(ExchangeDeadlines::default()));
        Ok(Self {
            inner: Arc::new(Mutex::new(Inner {
                responses: Responses::spawn(reader, closer.clone()),
                writer,
                closer: closer.clone(),
                deadlines: Arc::clone(&deadlines),
                selected_version,
                session_id,
                worker_id,
                worker_instance_id,
                lease_id,
                capabilities,
                next_write_sequence: 1,
                connection: next_connection(),
                exchanges: 0,
                stream_state: StreamState::Ready,
                expired: None,
                send_state: Arc::new(AtomicU8::new(SEND_IDLE)),
                input_holds: Arc::clone(&input_holds),
            })),
            socket_path,
            dialer,
            counters: Arc::new(Counters {
                request_sequence: AtomicU64::new(1),
                input_holds,
                deadlines,
            }),
            dimension_order: Arc::new(Mutex::new(())),
            #[cfg(test)]
            severable: closer,
        })
    }

    /// Closes the connection to the worker while the worker keeps running, as
    /// a daemon-side network failure does: the worker reads the end of its
    /// connection after every request already written, and every exchange of
    /// this connection fails. It does not wait for an exchange in flight.
    #[cfg(test)]
    pub(crate) fn sever_connection(&self) {
        self.severable.shut_down();
    }

    /// Whether `other` is a handle to the same control connection.
    #[must_use]
    pub(crate) fn is_same_connection(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Returns the exchange ordering stamp for this connection.
    #[cfg(test)]
    pub(super) async fn current_order(&self) -> ExchangeOrder {
        let inner = self.inner.lock().await;
        ExchangeOrder {
            connection: inner.connection,
            exchange: inner.exchanges,
        }
    }

    /// Sets the deadlines every later exchange of this worker uses.
    pub fn set_exchange_deadlines(&self, deadlines: ExchangeDeadlines) {
        *self
            .counters
            .deadlines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = deadlines;
    }

    /// Whether an exchange holds the control connection right now.
    pub(crate) fn connection_is_held(&self) -> bool {
        self.inner.try_lock().is_err()
    }

    /// Returns the authenticated logical session identity.
    pub async fn session_id(&self) -> SessionId {
        self.inner.lock().await.session_id.clone()
    }

    /// Returns the stable worker identity.
    pub async fn worker_id(&self) -> WorkerId {
        self.inner.lock().await.worker_id.clone()
    }

    /// Returns the private protocol version negotiated for this connection.
    pub async fn selected_version(&self) -> Version {
        self.inner.lock().await.selected_version
    }

    /// Returns the current runtime identity.
    pub async fn worker_instance_id(&self) -> Option<WorkerInstanceId> {
        self.inner.lock().await.worker_instance_id.clone()
    }

    /// Returns the worker's authoritative runtime snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] for connection or worker rejection.
    pub async fn inspect(&self) -> Result<InspectSnapshot, WorkerError> {
        let mut inner = self.inner.lock().await;
        let lease_id = inner.lease_id.clone();
        let response = request_locked(
            &mut inner,
            self.next_request_id("inspect")?,
            RequestKind::Inspect { lease_id },
        )
        .await?;
        match response {
            ResponseKind::Inspected { snapshot } => {
                inner
                    .worker_instance_id
                    .clone_from(&snapshot.worker_instance_id);
                Ok(*snapshot)
            }
            other => response_error(other),
        }
    }

    /// [`Self::inspect`] that also returns where its request stands in the
    /// order the worker handles them: the snapshot reflects every request that
    /// was written with a lower [`ExchangeOrder`].
    ///
    /// # Errors
    ///
    /// Fails as [`Self::inspect`] does.
    pub async fn inspect_ordered(&self) -> Result<(InspectSnapshot, ExchangeOrder), WorkerError> {
        let mut inner = self.inner.lock().await;
        let lease_id = inner.lease_id.clone();
        let sent = SentAt::new();
        let response = exchange_tracked(
            &mut inner,
            ControlRequest {
                request_id: self.next_request_id("inspect")?,
                kind: RequestKind::Inspect { lease_id },
            },
            || {},
            &sent,
        )
        .await?;
        match response {
            ResponseKind::Inspected { snapshot } => {
                inner
                    .worker_instance_id
                    .clone_from(&snapshot.worker_instance_id);
                let order = *sent
                    .get()
                    .expect("a request whose response was read was completely written");
                Ok((*snapshot, order))
            }
            other => response_error(other),
        }
    }

    /// Initializes an uninitialized worker exactly once.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] for connection, identity, spawn, or journal
    /// failure.
    pub async fn initialize(
        &self,
        initialize: Initialize,
    ) -> Result<WorkerInstanceId, WorkerError> {
        let mut inner = self.inner.lock().await;
        // An older worker ignores the field and would run the program on the
        // host, so it is not sent the request at all.
        if initialize.sandbox.is_some() && !inner.capabilities.contains(&Capability::Sandbox) {
            return Err(WorkerError::SandboxUnsupported {
                selected_version: inner.selected_version,
            });
        }
        let lease_id = inner.lease_id.clone();
        let response = request_locked(
            &mut inner,
            self.next_request_id("initialize")?,
            RequestKind::Initialize {
                lease_id,
                initialize: Box::new(initialize),
            },
        )
        .await?;
        match response {
            ResponseKind::Initialized {
                worker_instance_id, ..
            } => {
                inner.worker_instance_id = Some(worker_instance_id.clone());
                Ok(worker_instance_id)
            }
            other => response_error(other),
        }
    }

    /// Returns the current rendered terminal without creating an attach stream.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError::ObservationUnsupported`] for a previous worker
    /// and [`WorkerError`] when runtime identity or transport validation fails.
    pub async fn terminal_snapshot(
        &self,
    ) -> Result<pohunek_worker_protocol::TerminalSnapshot, WorkerError> {
        self.terminal_snapshot_request(None).await
    }

    /// Returns the current rendered terminal with the links on its screen,
    /// none with a URL longer than `max_link_url_bytes`.
    ///
    /// # Errors
    ///
    /// Same as [`Self::terminal_snapshot`]. A worker that predates links
    /// answers without any.
    pub async fn terminal_snapshot_with_links(
        &self,
        max_link_url_bytes: u32,
    ) -> Result<pohunek_worker_protocol::TerminalSnapshot, WorkerError> {
        self.terminal_snapshot_request(Some(max_link_url_bytes))
            .await
    }

    async fn terminal_snapshot_request(
        &self,
        link_url_bytes: Option<u32>,
    ) -> Result<pohunek_worker_protocol::TerminalSnapshot, WorkerError> {
        let mut inner = self.inner.lock().await;
        ensure_observation(&inner)?;
        let scope = scope(&inner)?;
        let response = request_locked(
            &mut inner,
            self.next_request_id("terminal-snapshot")?,
            RequestKind::TerminalSnapshot {
                scope,
                link_url_bytes,
            },
        )
        .await?;
        match response {
            ResponseKind::TerminalSnapshot {
                worker_instance_id,
                snapshot,
            } if inner.worker_instance_id.as_ref() == Some(&worker_instance_id) => Ok(*snapshot),
            ResponseKind::TerminalSnapshot { .. } => Err(WorkerError::ResponseMismatch),
            other => response_error(other),
        }
    }

    /// Returns one runtime-bound page of retained output.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError::ObservationUnsupported`] for a previous worker
    /// and [`WorkerError`] when the worker rejects the cursor or byte bound.
    pub async fn read_output(
        &self,
        after_offset: Option<u64>,
        max_bytes: u32,
        wait: Duration,
    ) -> Result<ObservedOutput, WorkerError> {
        // Token issuance uses the shared controller connection. Shield this
        // short exchange from caller cancellation so a late response is always
        // consumed and cannot desynchronize the next control request. The
        // potentially long wait runs only on the dedicated data socket below.
        let worker = self.clone();
        let open =
            tokio::spawn(
                async move { worker.open_observation(after_offset, max_bytes, wait).await },
            )
            .await
            .map_err(|error| {
                WorkerError::Protocol(format!("observation opener task failed: {error}"))
            })??;
        read_observation_stream(&self.dialer, &self.socket_path, open).await
    }

    async fn open_observation(
        &self,
        after_offset: Option<u64>,
        max_bytes: u32,
        wait: Duration,
    ) -> Result<ObservationOpen, WorkerError> {
        let mut inner = self.inner.lock().await;
        ensure_observation(&inner)?;
        let scope = scope(&inner)?;
        let wait_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
        let stream_id = self.next_stream_id("observation")?;
        let response = request_locked(
            &mut inner,
            self.next_request_id("read-output")?,
            RequestKind::ReadOutput {
                scope: scope.clone(),
                stream_id: stream_id.clone(),
                after_offset,
                max_bytes,
                wait_ms,
            },
        )
        .await?;
        match response {
            ResponseKind::OutputReadOpened { token, .. } => Ok(ObservationOpen {
                token,
                version: inner.selected_version,
                stream_id,
                worker_instance_id: scope.worker_instance_id,
                after_offset,
                max_bytes,
            }),
            other => response_error(other),
        }
    }

    /// Runs one bounded retained-output search on the worker.
    ///
    /// The control connection only opens the search's data stream with a
    /// short exchange; the scan itself runs on that dedicated stream, exactly
    /// like [`Worker::read_output`], so input, resize, observation opens and
    /// event forwarding never wait behind a search.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError::SearchUnsupported`] for a previous worker and
    /// [`WorkerError`] when the worker rejects the pattern, caps or deadline.
    pub async fn search_output(
        &self,
        pattern: &str,
        max_hits: u32,
        deadline_ms: u64,
    ) -> Result<SearchedOutput, WorkerError> {
        // The open is a short exchange on the shared control connection; a
        // caller dropped mid-exchange leaves its response marked for the next
        // exchange to drain, so the connection never desynchronizes. The
        // potentially long scan runs only on the dedicated data socket below.
        let open = self.open_search(pattern, max_hits, deadline_ms).await?;
        read_search_stream(&self.dialer, &self.socket_path, open).await
    }

    /// Opens one search data stream on the shared control connection.
    async fn open_search(
        &self,
        pattern: &str,
        max_hits: u32,
        deadline_ms: u64,
    ) -> Result<SearchOpen, WorkerError> {
        let mut inner = self.inner.lock().await;
        ensure_search(&inner)?;
        let scope = scope(&inner)?;
        let stream_id = self.next_stream_id("search")?;
        let response = request_locked(
            &mut inner,
            self.next_request_id("search-output")?,
            RequestKind::SearchOutput {
                scope: scope.clone(),
                stream_id: stream_id.clone(),
                pattern: pattern.to_owned(),
                max_hits,
                deadline_ms,
            },
        )
        .await?;
        match response {
            ResponseKind::SearchOpened { token, .. }
                if inner
                    .worker_instance_id
                    .as_ref()
                    .is_some_and(|id| scope.worker_instance_id == *id) =>
            {
                Ok(SearchOpen {
                    token,
                    version: inner.selected_version,
                    stream_id,
                    worker_instance_id: scope.worker_instance_id,
                })
            }
            ResponseKind::SearchOpened { .. } => Err(WorkerError::ResponseMismatch),
            other => response_error(other),
        }
    }

    /// Executes one lease-scoped deduplicated input plan.
    ///
    /// The sequence is allocated while the control mutex is held, so one daemon
    /// lease reaches the worker monotonically. Reconnecting acquires a new lease
    /// and therefore starts a new sequence namespace. This client intentionally
    /// does not retry an ambiguous exchange: it has no private reconnect path,
    /// and the public input request has no stable idempotency key. A future
    /// retry implementation must retain and resend the same generated plan
    /// rather than invoke this method again.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] for unavailable runtime or worker rejection.
    pub async fn write(&self, fragments: Vec<InputFragment>) -> Result<u64, WorkerError> {
        self.reserve_write(fragments)
            .await?
            .commit(|| {})
            .await
            .map(|completion| completion.bytes_written)
    }

    /// Reserves the worker control connection and prepares one input plan.
    ///
    /// The returned reservation owns the exclusive control mutex. Dropping it
    /// before [`WriteReservation::commit`] writes no control bytes.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] for unavailable runtime or invalid plan framing.
    pub(crate) async fn reserve_write(
        &self,
        fragments: Vec<InputFragment>,
    ) -> Result<WriteReservation, WorkerError> {
        let mut inner = Arc::clone(&self.inner).lock_owned().await;
        let request = self.prepare_plan(&mut inner, fragments)?;
        // Counted only once the reservation exists, so every failed
        // preparation above leaves the count untouched.
        inner.input_holds.fetch_add(1, Ordering::AcqRel);
        Ok(WriteReservation {
            inner,
            request: Some(request),
        })
    }

    /// Prepares one input plan on the locked control connection.
    fn prepare_plan(
        &self,
        inner: &mut Inner,
        fragments: Vec<InputFragment>,
    ) -> Result<ControlRequest, WorkerError> {
        // A torn stream cannot carry the prepared plan; fail before the
        // caller starts waiting for its acknowledgement.
        reconcile_interrupted_send(inner);
        if inner.stream_state == StreamState::Torn {
            return Err(WorkerError::TornStream);
        }
        let scope = scope(inner)?;
        let sequence = inner.next_write_sequence;
        inner.next_write_sequence = sequence.checked_add(1).ok_or_else(|| {
            WorkerError::Protocol("worker input sequence was exhausted".to_owned())
        })?;
        let write_id = input_write_id(&inner.lease_id, sequence)?;
        let plan = InputPlan::new(write_id, fragments)
            .map_err(|error| WorkerError::Protocol(error.to_string()))?;
        let request_id = self.next_request_id("write")?;
        Ok(ControlRequest {
            request_id,
            kind: RequestKind::WritePlan { scope, plan },
        })
    }

    /// Applies a PTY resize ordered by `sequence` within the current controller
    /// lease.
    ///
    /// The worker compares sequences per source id for its whole life, so the
    /// source id names the lease the request travels on: a daemon that adopts
    /// the worker later numbers its resizes from the start under a new lease.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] for unavailable runtime or worker rejection.
    pub async fn resize(
        &self,
        sequence: u64,
        dimensions: Dimensions,
    ) -> Result<DimensionUpdate, WorkerError> {
        let order = Arc::clone(&self.dimension_order).lock_owned().await;
        let mut inner = self.inner.lock().await;
        let scope = scope(&inner)?;
        let source_id = resize_source_id(&inner.lease_id)?;
        let response = request_locked(
            &mut inner,
            self.next_request_id("resize")?,
            RequestKind::Resize {
                scope,
                resize: ResizeRequest {
                    source_id,
                    sequence,
                    dimensions,
                },
            },
        )
        .await?;
        match response {
            ResponseKind::Resized { dimensions, .. } => Ok(DimensionUpdate {
                dimensions,
                _order: order,
            }),
            other => response_error(other),
        }
    }

    /// Stops the retained PTY process group idempotently.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] for unavailable runtime or worker rejection.
    pub async fn stop(
        &self,
        transaction_id: TransactionId,
    ) -> Result<Option<ExitStatus>, WorkerError> {
        let mut inner = self.inner.lock().await;
        let scope = scope(&inner)?;
        let response = request_locked(
            &mut inner,
            self.next_request_id("stop")?,
            RequestKind::Stop {
                scope,
                stop: StopRequest { transaction_id },
            },
        )
        .await?;
        match response {
            ResponseKind::Stopped { exit } => Ok(exit),
            other => response_error(other),
        }
    }

    /// Acknowledges the committed terminal outcome so the worker exits.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] for an unavailable runtime, a lost controller
    /// lease, or a worker that is not terminal.
    pub async fn acknowledge_terminal(&self) -> Result<(), WorkerError> {
        let mut inner = self.inner.lock().await;
        let scope = scope(&inner)?;
        let response = request_locked(
            &mut inner,
            self.next_request_id("acknowledge-terminal")?,
            RequestKind::AcknowledgeTerminal { scope },
        )
        .await?;
        match response {
            ResponseKind::TerminalAcknowledged => Ok(()),
            other => response_error(other),
        }
    }

    /// Stops like [`Self::stop`], giving up on a worker that does not answer.
    ///
    /// An earlier exchange on the control connection gets `waits.exchange` to
    /// finish, so a legitimately long one is not mistaken for a frozen worker;
    /// an exchange the worker does not answer ends at its own deadline, and
    /// the stop that then finds the connection torn is refused as torn.
    /// An input write holding the connection is delivered on the worker's own
    /// stall policy and gets `waits.input` instead. Once this caller holds
    /// the connection, the worker gets `waits.answer` to answer. The abandoned
    /// exchange is drained by the next caller.
    ///
    /// A worker that refuses the stop with
    /// [`pohunek_worker_protocol::TERMINAL_COMMIT_PENDING`] has already stopped
    /// the process group, so the same stop is sent once more on the connection
    /// this caller still holds: it only waits for the commit, gets another
    /// `waits.answer`, and never waits for the connection again.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError::StopUnanswered`] when a wait elapses, and
    /// otherwise the errors of [`Self::stop`].
    pub async fn stop_within(
        &self,
        transaction_id: TransactionId,
        waits: StopWaits,
    ) -> Result<Option<ExitStatus>, WorkerError> {
        let bound = waits.answer;
        let started = tokio::time::Instant::now();
        let mut inner = loop {
            match tokio::time::timeout(waits.exchange, self.inner.lock()).await {
                Ok(inner) => break inner,
                Err(_elapsed) if self.counters.input_holds.load(Ordering::Acquire) > 0 => {
                    if started.elapsed() >= waits.input {
                        return Err(WorkerError::StopUnanswered {
                            bound: waits.input,
                            stage: "because an input write kept the control connection busy",
                        });
                    }
                }
                Err(_elapsed) => {
                    return Err(WorkerError::StopUnanswered {
                        bound: waits.exchange,
                        stage: "because an earlier exchange kept the control connection busy",
                    });
                }
            }
        };
        let scope = scope(&inner)?;
        // A connection an earlier exchange tore down says nothing about this
        // stop: it is refused as torn so the watcher reconnects, and nothing
        // is escalated.
        if matches!(inner.stream_state, StreamState::Torn) {
            return Err(WorkerError::TornStream);
        }
        // An abandoned input write is delivered on the worker's stall policy
        // and the worker reads the stop only after it, so it gets the input
        // wait, not the stop's own bound.
        match drain_marked(&mut inner, waits.input).await {
            Ok(()) => {}
            Err(WorkerError::ExchangeTimedOut {
                phase: ExchangePhase::Answer,
                request: "abandoned_response",
                bound,
            }) => {
                return Err(WorkerError::StopUnanswered {
                    bound,
                    stage: "because an abandoned request kept the control connection busy",
                });
            }
            Err(error) => return Err(error),
        }
        let response = self
            .stop_locked(&mut inner, &scope, &transaction_id, bound)
            .await?;
        let response = match response {
            ResponseKind::Error { error } if is_terminal_commit_pending(&error) => {
                tracing::info!(
                    session_id = scope.session_id.as_str(),
                    "worker stopped the runtime before its terminal commit; waiting for the commit"
                );
                self.stop_locked(&mut inner, &scope, &transaction_id, bound)
                    .await?
            }
            other => other,
        };
        match response {
            ResponseKind::Stopped { exit } => Ok(exit),
            other => response_error(other),
        }
    }

    /// Sends one stop on the connection `inner` holds and waits `bound` for
    /// the worker's answer.
    async fn stop_locked(
        &self,
        inner: &mut Inner,
        scope: &RuntimeScope,
        transaction_id: &TransactionId,
        bound: Duration,
    ) -> Result<ResponseKind, WorkerError> {
        let exchange = request_locked(
            inner,
            self.next_request_id("stop")?,
            RequestKind::Stop {
                scope: scope.clone(),
                stop: StopRequest {
                    transaction_id: transaction_id.clone(),
                },
            },
        );
        match tokio::time::timeout(bound, exchange).await {
            Ok(response) => response,
            Err(_elapsed) => {
                // The abandoned exchange would leave the next caller waiting
                // for an answer that may never come; closing the connection
                // lets the worker release its lease and the watcher reconnect.
                inner.expire("stop", ExchangePhase::Answer, bound);
                Err(WorkerError::StopUnanswered {
                    bound,
                    stage: "after the request was sent",
                })
            }
        }
    }

    /// Forwards a public agent report into the worker as the active identity.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] for an unavailable runtime, a journal fault or
    /// a transport failure. A worker refusal is an
    /// [`ActiveIdentityOutcome::Rejected`], not an error.
    pub async fn record_active_identity(
        &self,
        report: ForwardedActiveReport,
    ) -> Result<ActiveIdentityOutcome, WorkerError> {
        self.record_active_identity_tracked(report, &SentAt::new())
            .await
    }

    /// [`Self::record_active_identity`] that sets `sent` to the request's
    /// [`ExchangeOrder`] once it was completely written, so a caller that gives
    /// up waiting knows whether the worker may have seen it, and where.
    ///
    /// # Errors
    ///
    /// Fails as [`Self::record_active_identity`] does.
    pub async fn record_active_identity_tracked(
        &self,
        report: ForwardedActiveReport,
        sent: &SentAt,
    ) -> Result<ActiveIdentityOutcome, WorkerError> {
        let mut inner = self.inner.lock().await;
        let scope = scope(&inner)?;
        let response = request_forwarded(
            &mut inner,
            self.next_request_id("record-active-identity")?,
            RequestKind::RecordActiveIdentity { scope, report },
            sent,
        )
        .await?;
        match response {
            ResponseKind::ActiveIdentityRecorded { outcome } => Ok(outcome),
            other => forwarded_response_error(other),
        }
    }

    /// Forwards a public agent release into the worker.
    ///
    /// # Errors
    ///
    /// Fails as [`Self::record_active_identity`] does.
    pub async fn release_active_identity(
        &self,
        release: ForwardedActiveRelease,
    ) -> Result<ActiveIdentityOutcome, WorkerError> {
        self.release_active_identity_tracked(release, &SentAt::new())
            .await
    }

    /// [`Self::release_active_identity`] that sets `sent` to the request's
    /// [`ExchangeOrder`] once it was completely written, so a caller that gives
    /// up waiting knows whether the worker may have seen it, and where.
    ///
    /// # Errors
    ///
    /// Fails as [`Self::release_active_identity`] does.
    pub async fn release_active_identity_tracked(
        &self,
        release: ForwardedActiveRelease,
        sent: &SentAt,
    ) -> Result<ActiveIdentityOutcome, WorkerError> {
        let mut inner = self.inner.lock().await;
        let scope = scope(&inner)?;
        let response = request_forwarded(
            &mut inner,
            self.next_request_id("release-active-identity")?,
            RequestKind::ReleaseActiveIdentity { scope, release },
            sent,
        )
        .await?;
        match response {
            ResponseKind::ActiveIdentityRecorded { outcome } => Ok(outcome),
            other => forwarded_response_error(other),
        }
    }

    /// Opens an authenticated framed output/input stream.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] for unavailable runtime, token, or socket
    /// failure.
    pub async fn open_data(
        &self,
        stream_id: StreamId,
        mode: StreamMode,
        after_offset: Option<u64>,
    ) -> Result<DataStream, WorkerError> {
        self.open_data_with_attach(stream_id, mode, after_offset, None)
            .await
    }

    /// Opens a fresh public attachment with the best negotiated replay mode.
    ///
    /// Version-three workers preserve their established atomic terminal
    /// snapshot behavior. Version-four adds observation without changing the
    /// attach data stream:
    /// replacing a daemon must never make an otherwise live PTY unreachable.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError::AttachSnapshotUnsupported`] when a version-three
    /// worker did not grant its required snapshot capability, or another
    /// [`WorkerError`] when the worker rejects the stream or its socket fails.
    pub async fn open_attach(
        &self,
        stream_id: StreamId,
        attach: AttachStart,
    ) -> Result<DataStream, WorkerError> {
        self.open_attach_with_resume(stream_id, attach, None).await
    }

    /// Opens an attach stream that replays from `resume_after` when the worker
    /// negotiated the resume capability, and snapshots otherwise.
    ///
    /// A worker below [`ATTACH_RESUME_VERSION`] or without
    /// [`Capability::AttachResume`] silently drops the resume point: the daemon
    /// falls back to the atomic snapshot attach, so a reattaching client that
    /// offered a stale replay coordinate still ends in the correct state.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError::AttachSnapshotUnsupported`] when a version-three
    /// worker did not grant its required snapshot capability, or another
    /// [`WorkerError`] when the worker rejects the stream or its socket fails.
    pub async fn open_attach_with_resume(
        &self,
        stream_id: StreamId,
        attach: AttachStart,
        resume_after: Option<u64>,
    ) -> Result<DataStream, WorkerError> {
        let attach = self.attach_start(attach).await?;
        // Both the resume offset and the ownership role arrive with
        // [`ATTACH_RESUME_VERSION`]: an older worker gets the snapshot attach
        // it always served and counts every stream as an owner, which is what
        // its query responder did before the role existed.
        let resume_supported = attach.is_some() && self.supports_attach_resume().await;
        let attach = attach.map(|mut start| {
            if !resume_supported {
                start.owner = None;
            }
            start
        });
        let resume_after = if resume_supported { resume_after } else { None };
        self.open_data_with_attach(stream_id, StreamMode::Attach, resume_after, attach)
            .await
    }

    /// Whether this connection negotiated offset-based attach resume.
    ///
    /// A framed attach is echoed and bridged only when this holds, so a token
    /// minted against a pre-v9 worker never silently goes raw.
    pub async fn supports_attach_resume(&self) -> bool {
        let inner = self.inner.lock().await;
        inner.selected_version >= ATTACH_RESUME_VERSION
            && inner.capabilities.contains(&Capability::AttachResume)
    }

    async fn attach_start(&self, attach: AttachStart) -> Result<Option<AttachStart>, WorkerError> {
        let inner = self.inner.lock().await;
        select_attach_start(inner.selected_version, &inner.capabilities, attach)
    }

    async fn open_data_with_attach(
        &self,
        stream_id: StreamId,
        mode: StreamMode,
        after_offset: Option<u64>,
        attach: Option<AttachStart>,
    ) -> Result<DataStream, WorkerError> {
        let dimension_order = if attach.is_some() {
            Some(Arc::clone(&self.dimension_order).lock_owned().await)
        } else {
            None
        };
        let mut inner = self.inner.lock().await;
        let scope = scope(&inner)?;
        let response = request_locked(
            &mut inner,
            self.next_request_id("open-data")?,
            RequestKind::OpenDataStream {
                scope: scope.clone(),
                stream_id: stream_id.clone(),
                mode,
                after_offset,
                attach: attach.clone(),
            },
        )
        .await?;
        let token = match response {
            ResponseKind::DataStreamOpened { token, .. } => token,
            other => return response_error(other),
        };
        let version = inner.selected_version;
        drop(inner);

        let (mut stream, _closer) = self.dialer.dial(&self.socket_path, None).await?;
        let expects_attach_ready = attach.is_some();
        // The role the open frame carries is the role the worker holds until
        // an ownership frame changes it.
        let owner_sent = attach.as_ref().and_then(|start| start.owner);
        let open = DataFrame::new(
            FrameHeader {
                version,
                stream_id: stream_id.clone(),
                worker_instance_id: scope.worker_instance_id.clone(),
                kind: FrameKind::Open {
                    token,
                    mode,
                    after_offset,
                    attach,
                },
            },
            Vec::new(),
        )
        .map_err(|error| WorkerError::Protocol(error.to_string()))?;
        write_frame(&mut stream, &open)
            .await
            .map_err(|error| WorkerError::Protocol(error.to_string()))?;
        let dimension_update = if expects_attach_ready {
            Some(
                read_ordered_attach_ready(
                    &mut stream,
                    &stream_id,
                    &scope.worker_instance_id,
                    dimension_order.ok_or_else(|| {
                        WorkerError::Protocol(
                            "snapshot attach lost its dimension ordering guard".to_owned(),
                        )
                    })?,
                )
                .await?,
            )
        } else {
            None
        };
        Ok(DataStream {
            stream,
            version,
            stream_id,
            worker_instance_id: scope.worker_instance_id,
            dimension_update,
            owner_sent,
        })
    }

    /// Releases the exclusive controller lease before handing the worker to
    /// another daemon instance.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] when the worker rejects the current lease or the
    /// release response cannot be delivered.
    pub async fn release_controller(&self) -> Result<(), WorkerError> {
        let mut inner = self.inner.lock().await;
        let lease_id = inner.lease_id.clone();
        let response = request_locked(
            &mut inner,
            self.next_request_id("release-controller")?,
            RequestKind::ReleaseController { lease_id },
        )
        .await?;
        match response {
            ResponseKind::ControllerReleased => Ok(()),
            other => response_error(other),
        }
    }

    fn next_request_id(&self, operation: &str) -> Result<RequestId, WorkerError> {
        let sequence = self
            .counters
            .request_sequence
            .fetch_add(1, Ordering::Relaxed);
        RequestId::new(format!("{operation}-{sequence}"))
            .map_err(|error| WorkerError::Protocol(error.to_string()))
    }

    fn next_stream_id(&self, operation: &str) -> Result<StreamId, WorkerError> {
        let sequence = self
            .counters
            .request_sequence
            .fetch_add(1, Ordering::Relaxed);
        StreamId::new(format!("{operation}-{sequence}"))
            .map_err(|error| WorkerError::Protocol(error.to_string()))
    }
}

impl WriteReservation {
    /// Starts the prepared write and consumes its worker acknowledgement.
    ///
    /// `send_started` runs immediately before the first control writer await.
    /// Callers may cancel safely until that callback; after it, they must keep
    /// this future alive until the acknowledgement is consumed. A drop that
    /// violates this still cannot misframe the connection: an interrupted send
    /// tears it and an abandoned acknowledgement is drained by the next
    /// exchange (see [`exchange_locked`]), but the write outcome is unknown.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError::TornStream`] when an earlier exchange left the
    /// connection unusable, and another [`WorkerError`] when the send, the
    /// acknowledgement read, or the worker rejects the plan.
    pub(crate) async fn commit<F>(mut self, send_started: F) -> Result<WriteCompletion, WorkerError>
    where
        F: FnOnce(),
    {
        let request = self.request.take().expect("a reservation commits once");
        let response = exchange_locked(&mut self.inner, request, send_started).await?;
        match response {
            ResponseKind::WriteCompleted { acknowledgement } => Ok(WriteCompletion {
                bytes_written: acknowledgement.bytes_written,
                submit_mark_ns: acknowledgement.submit_mark_ns,
            }),
            other => response_error(other),
        }
    }
}

#[derive(Debug)]
struct ObservationOpen {
    token: pohunek_worker_protocol::DataToken,
    version: Version,
    stream_id: StreamId,
    worker_instance_id: WorkerInstanceId,
    after_offset: Option<u64>,
    max_bytes: u32,
}

async fn read_observation_stream(
    dialer: &WorkerDialer,
    socket_path: &Path,
    open: ObservationOpen,
) -> Result<ObservedOutput, WorkerError> {
    let mut stream = connect_observation_stream(dialer, socket_path, &open).await?;
    collect_observation_frames(
        &mut stream,
        open.version,
        open.stream_id,
        open.worker_instance_id,
        open.max_bytes,
    )
    .await
}

/// Connects the dedicated observation socket and sends its open frame.
async fn connect_observation_stream(
    dialer: &WorkerDialer,
    socket_path: &Path,
    open: &ObservationOpen,
) -> Result<WorkerStream, WorkerError> {
    let (mut stream, _closer) = dialer.dial(socket_path, None).await?;
    let open_frame = DataFrame::new(
        FrameHeader {
            version: open.version,
            stream_id: open.stream_id.clone(),
            worker_instance_id: open.worker_instance_id.clone(),
            kind: FrameKind::Open {
                token: open.token.clone(),
                mode: StreamMode::Observation,
                after_offset: open.after_offset,
                attach: None,
            },
        },
        Vec::new(),
    )
    .map_err(|error| WorkerError::Protocol(error.to_string()))?;
    write_frame(&mut stream, &open_frame)
        .await
        .map_err(|error| WorkerError::Protocol(error.to_string()))?;
    Ok(stream)
}

async fn collect_observation_frames<S>(
    stream: &mut S,
    version: Version,
    stream_id: StreamId,
    worker_instance_id: WorkerInstanceId,
    requested_max_bytes: u32,
) -> Result<ObservedOutput, WorkerError>
where
    S: tokio::io::AsyncRead + Unpin + Send,
{
    let start = read_matching_frame(stream, version, &stream_id, &worker_instance_id).await?;
    let (
        history_start_offset,
        start_offset,
        next_offset,
        runtime_end_offset,
        gap,
        has_more,
        timed_out,
    ) = match start.header().kind.clone() {
        FrameKind::ObservationStart {
            history_start_offset,
            start_offset,
            next_offset,
            runtime_end_offset,
            gap,
            has_more,
            timed_out,
        } => (
            history_start_offset,
            start_offset,
            next_offset,
            runtime_end_offset,
            gap,
            has_more,
            timed_out,
        ),
        FrameKind::Error { error } => {
            return Err(WorkerError::Rejected {
                code: error.code,
                message: error.message,
                retryable: error.retryable,
            });
        }
        _ => return Err(WorkerError::ResponseMismatch),
    };
    let declared_span = next_offset
        .checked_sub(start_offset)
        .ok_or(WorkerError::ResponseMismatch)?;
    if declared_span > u64::from(requested_max_bytes) {
        return Err(WorkerError::ResponseMismatch);
    }
    let requested_max_bytes = usize::try_from(requested_max_bytes)
        .map_err(|error| WorkerError::Protocol(error.to_string()))?;
    let expected_bytes =
        usize::try_from(declared_span).map_err(|error| WorkerError::Protocol(error.to_string()))?;
    let mut data = Vec::with_capacity(expected_bytes);
    let mut expected_offset = start_offset;
    loop {
        let frame = read_matching_frame(stream, version, &stream_id, &worker_instance_id).await?;
        match frame.header().kind.clone() {
            FrameKind::Replay { offset } if offset == expected_offset => {
                let accumulated = data
                    .len()
                    .checked_add(frame.payload().len())
                    .ok_or(WorkerError::ResponseMismatch)?;
                if accumulated > expected_bytes || accumulated > requested_max_bytes {
                    return Err(WorkerError::ResponseMismatch);
                }
                expected_offset = expected_offset
                    .checked_add(u64::try_from(frame.payload().len()).unwrap_or(u64::MAX))
                    .ok_or_else(|| {
                        WorkerError::Protocol("observation offset overflowed".to_owned())
                    })?;
                data.extend_from_slice(frame.payload());
            }
            FrameKind::Close {
                reason: pohunek_worker_protocol::CloseReason::ObservationComplete,
            } if expected_offset == next_offset && data.len() == expected_bytes => break,
            FrameKind::Error { error } => {
                return Err(WorkerError::Rejected {
                    code: error.code,
                    message: error.message,
                    retryable: error.retryable,
                });
            }
            _ => return Err(WorkerError::ResponseMismatch),
        }
    }
    Ok(ObservedOutput {
        worker_instance_id,
        history_start_offset,
        start_offset,
        next_offset,
        runtime_end_offset,
        data: pohunek_worker_protocol::SecretBytes::new(data),
        gap,
        has_more,
        timed_out,
    })
}

#[derive(Debug)]
struct SearchOpen {
    token: pohunek_worker_protocol::DataToken,
    version: Version,
    stream_id: StreamId,
    worker_instance_id: WorkerInstanceId,
}

/// Reads one search data stream to its close and assembles the scan.
async fn read_search_stream(
    dialer: &WorkerDialer,
    socket_path: &Path,
    open: SearchOpen,
) -> Result<SearchedOutput, WorkerError> {
    let mut stream = connect_search_stream(dialer, socket_path, &open).await?;
    collect_search_frames(&mut stream, open).await
}

/// Connects the dedicated search socket and sends its open frame.
async fn connect_search_stream(
    dialer: &WorkerDialer,
    socket_path: &Path,
    open: &SearchOpen,
) -> Result<WorkerStream, WorkerError> {
    let (mut stream, _closer) = dialer.dial(socket_path, None).await?;
    let open_frame = DataFrame::new(
        FrameHeader {
            version: open.version,
            stream_id: open.stream_id.clone(),
            worker_instance_id: open.worker_instance_id.clone(),
            kind: FrameKind::Open {
                token: open.token.clone(),
                mode: StreamMode::Search,
                after_offset: None,
                attach: None,
            },
        },
        Vec::new(),
    )
    .map_err(|error| WorkerError::Protocol(error.to_string()))?;
    write_frame(&mut stream, &open_frame)
        .await
        .map_err(|error| WorkerError::Protocol(error.to_string()))?;
    Ok(stream)
}

/// Collects the hit frames of one search stream until its closing summary.
async fn collect_search_frames<S>(
    stream: &mut S,
    open: SearchOpen,
) -> Result<SearchedOutput, WorkerError>
where
    S: tokio::io::AsyncRead + Unpin + Send,
{
    let mut hits: Vec<OutputSearchHit> = Vec::new();
    let mut summary = None;
    loop {
        let frame = read_matching_frame(
            stream,
            open.version,
            &open.stream_id,
            &open.worker_instance_id,
        )
        .await?;
        match frame.header().kind.clone() {
            FrameKind::SearchHit { hit } => hits.push(hit),
            FrameKind::SearchResult {
                history_start_offset,
                end_offset,
                complete,
                deadline_hit,
            } => {
                if summary.is_some() {
                    return Err(WorkerError::ResponseMismatch);
                }
                summary = Some((history_start_offset, end_offset, complete, deadline_hit));
            }
            FrameKind::Close {
                reason: pohunek_worker_protocol::CloseReason::SearchComplete,
            } => {
                let Some((history_start_offset, end_offset, complete, deadline_hit)) = summary
                else {
                    return Err(WorkerError::ResponseMismatch);
                };
                return Ok(SearchedOutput {
                    hits,
                    history_start_offset,
                    end_offset,
                    complete,
                    deadline_hit,
                });
            }
            FrameKind::Error { error } => {
                return Err(WorkerError::Rejected {
                    code: error.code,
                    message: error.message,
                    retryable: error.retryable,
                });
            }
            _ => return Err(WorkerError::ResponseMismatch),
        }
    }
}

async fn read_matching_frame<S>(
    stream: &mut S,
    version: Version,
    stream_id: &StreamId,
    worker_instance_id: &WorkerInstanceId,
) -> Result<DataFrame, WorkerError>
where
    S: tokio::io::AsyncRead + Unpin + Send,
{
    let frame = read_frame(stream)
        .await
        .map_err(|error| WorkerError::Protocol(error.to_string()))?
        .ok_or_else(|| WorkerError::Protocol("observation stream closed early".to_owned()))?;
    if frame.header().version != version
        || frame.header().stream_id != *stream_id
        || frame.header().worker_instance_id != *worker_instance_id
    {
        return Err(WorkerError::ResponseMismatch);
    }
    Ok(frame)
}

fn requested_capabilities(selected_version: Version, advertised: &[Capability]) -> Vec<Capability> {
    [
        Capability::AtomicReplay,
        Capability::TerminalSnapshot,
        Capability::DeduplicatedInput,
        Capability::IdentityHook,
        Capability::AttachSnapshot,
        Capability::ControlPlaneObservation,
        Capability::SubagentObservation,
        Capability::AttachResume,
        Capability::OutputSearch,
        Capability::Sandbox,
    ]
    .into_iter()
    .filter(|capability| {
        (*capability != Capability::AttachSnapshot || selected_version >= ATTACH_SNAPSHOT_VERSION)
            && (*capability != Capability::ControlPlaneObservation
                || selected_version >= pohunek_worker_protocol::CONTROL_PLANE_OBSERVATION_VERSION)
            && (*capability != Capability::SubagentObservation
                || selected_version >= pohunek_worker_protocol::SUBAGENT_OBSERVATION_VERSION)
            && (*capability != Capability::AttachResume
                || selected_version >= ATTACH_RESUME_VERSION)
            && (*capability != Capability::Sandbox
                || selected_version >= pohunek_worker_protocol::SANDBOX_VERSION)
            && (*capability != Capability::OutputSearch
                || selected_version >= pohunek_worker_protocol::OUTPUT_SEARCH_VERSION)
            && advertised.contains(capability)
    })
    .collect()
}

fn ensure_observation(inner: &Inner) -> Result<(), WorkerError> {
    if inner
        .capabilities
        .contains(&Capability::ControlPlaneObservation)
    {
        Ok(())
    } else {
        Err(WorkerError::ObservationUnsupported {
            selected_version: inner.selected_version,
        })
    }
}

fn ensure_search(inner: &Inner) -> Result<(), WorkerError> {
    if inner.capabilities.contains(&Capability::OutputSearch) {
        Ok(())
    } else {
        Err(WorkerError::SearchUnsupported {
            selected_version: inner.selected_version,
        })
    }
}

/// The outcome of one worker-side retained-output search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchedOutput {
    /// Matches in offset order, at most the requested per-session cap.
    pub hits: Vec<OutputSearchHit>,
    /// First retained byte offset the scan covered.
    pub history_start_offset: u64,
    /// Offset immediately after the scanned retained bytes.
    pub end_offset: u64,
    /// Whether the worker scanned every retained byte and kept every match.
    pub complete: bool,
    /// Whether the scan stopped at its deadline.
    pub deadline_hit: bool,
}

fn supports_attach_snapshot(selected_version: Version, granted: &[Capability]) -> bool {
    selected_version >= ATTACH_SNAPSHOT_VERSION && granted.contains(&Capability::AttachSnapshot)
}

fn select_attach_start(
    selected_version: Version,
    granted: &[Capability],
    attach: AttachStart,
) -> Result<Option<AttachStart>, WorkerError> {
    if selected_version < ATTACH_SNAPSHOT_VERSION {
        return Ok(None);
    }
    if supports_attach_snapshot(selected_version, granted) {
        Ok(Some(attach))
    } else {
        Err(WorkerError::AttachSnapshotUnsupported { selected_version })
    }
}

fn scope(inner: &Inner) -> Result<RuntimeScope, WorkerError> {
    let worker_instance_id = inner
        .worker_instance_id
        .clone()
        .ok_or(WorkerError::NotInitialized)?;
    Ok(RuntimeScope {
        lease_id: inner.lease_id.clone(),
        session_id: inner.session_id.clone(),
        worker_id: inner.worker_id.clone(),
        worker_instance_id,
    })
}

async fn read_attach_ready<S>(
    stream: &mut S,
    stream_id: &StreamId,
    worker_instance_id: &WorkerInstanceId,
) -> Result<Dimensions, WorkerError>
where
    S: tokio::io::AsyncRead + Unpin + Send,
{
    read_attach_ready_with_timeout(stream, stream_id, worker_instance_id, ATTACH_READY_TIMEOUT)
        .await
}

async fn read_attach_ready_with_timeout<S>(
    stream: &mut S,
    stream_id: &StreamId,
    worker_instance_id: &WorkerInstanceId,
    timeout: Duration,
) -> Result<Dimensions, WorkerError>
where
    S: tokio::io::AsyncRead + Unpin + Send,
{
    let frame = tokio::time::timeout(timeout, read_frame(stream))
        .await
        .map_err(|_elapsed| WorkerError::AttachReadyTimeout { timeout })?
        .map_err(|error| WorkerError::Protocol(error.to_string()))?
        .ok_or_else(|| {
            WorkerError::Protocol("worker attach closed before readiness confirmation".to_owned())
        })?;
    let (header, payload) = frame.into_parts();
    if header.stream_id != *stream_id
        || header.worker_instance_id != *worker_instance_id
        || !payload.is_empty()
    {
        return Err(WorkerError::Protocol(
            "worker attach readiness frame did not match its stream".to_owned(),
        ));
    }
    match header.kind {
        FrameKind::AttachReady { dimensions } => Ok(dimensions),
        FrameKind::Error { error } => Err(WorkerError::Rejected {
            code: error.code,
            message: error.message,
            retryable: error.retryable,
        }),
        _ => Err(WorkerError::Protocol(
            "worker attach did not begin with readiness confirmation".to_owned(),
        )),
    }
}

async fn read_ordered_attach_ready<S>(
    stream: &mut S,
    stream_id: &StreamId,
    worker_instance_id: &WorkerInstanceId,
    order: OwnedMutexGuard<()>,
) -> Result<DimensionUpdate, WorkerError>
where
    S: tokio::io::AsyncRead + Unpin + Send,
{
    let dimensions = read_attach_ready(stream, stream_id, worker_instance_id).await?;
    Ok(DimensionUpdate {
        dimensions,
        _order: order,
    })
}

fn input_write_id(lease_id: &LeaseId, sequence: u64) -> Result<WriteId, WorkerError> {
    WriteId::new(format!("{INPUT_WRITE_ID_PREFIX}-{lease_id}-{sequence}"))
        .map_err(|error| WorkerError::Protocol(error.to_string()))
}

fn resize_source_id(lease_id: &LeaseId) -> Result<StreamId, WorkerError> {
    StreamId::new(format!("{RESIZE_SOURCE_ID_PREFIX}-{lease_id}"))
        .map_err(|error| WorkerError::Protocol(error.to_string()))
}

/// Sends one request on the shared control connection and reads its response,
/// for a request the worker may act on even when its answer never arrives.
///
/// `sent` is set once the request was completely written, also when the caller
/// is dropped afterwards, and a failure after that point is reported as
/// [`WorkerError::AnswerLost`]. See [`exchange_locked`] for how dropped callers
/// are handled.
async fn request_forwarded(
    inner: &mut Inner,
    request_id: RequestId,
    kind: RequestKind,
    sent: &SentAt,
) -> Result<ResponseKind, WorkerError> {
    exchange_tracked(inner, ControlRequest { request_id, kind }, || {}, sent)
        .await
        .map_err(|error| {
            if sent.get().is_some() {
                WorkerError::AnswerLost(Box::new(error))
            } else {
                error
            }
        })
}

/// Sends one request on the shared control connection and reads its response.
///
/// See [`exchange_locked`] for how dropped callers are handled.
async fn request_locked(
    inner: &mut Inner,
    request_id: RequestId,
    kind: RequestKind,
) -> Result<ResponseKind, WorkerError> {
    exchange_locked(inner, ControlRequest { request_id, kind }, || {}).await
}

/// Runs one framed exchange on the shared control connection.
///
/// Every post-handshake request, including input writes, goes through here so
/// they share one framing discipline. Callers may be dropped at any await
/// point (for example a watcher racing a cancellation token):
///
/// - a drop during the write may leave a partial frame, which draining cannot
///   recover, so [`SendGuard`] flags it and the next exchange fails closed with
///   [`WorkerError::TornStream`]; a failed write is flagged the same way;
/// - a drop after the frame is complete leaves its response marked as
///   [`StreamState::Unread`], and the next exchange drains it before sending.
///   The control reader is cancel-safe, so a drop mid-line keeps the partial
///   line and the drain resumes it;
/// - a failed response read leaves the framing unproven and marks the
///   connection [`StreamState::Torn`].
///
/// `send_started` runs after any stale response was drained and immediately
/// before the first write await.
async fn exchange_locked<F>(
    inner: &mut Inner,
    request: ControlRequest,
    send_started: F,
) -> Result<ResponseKind, WorkerError>
where
    F: FnOnce(),
{
    exchange_tracked(inner, request, send_started, &SentAt::new()).await
}

/// [`exchange_locked`] that reports through `completed` whether the request was
/// completely written, and at which [`ExchangeOrder`], so a caller can tell a
/// failure that precedes the worker seeing it from one that follows.
async fn exchange_tracked<F>(
    inner: &mut Inner,
    request: ControlRequest,
    send_started: F,
    completed: &SentAt,
) -> Result<ResponseKind, WorkerError>
where
    F: FnOnce(),
{
    drain_marked(inner, ABANDONED_ANSWER_LIMIT).await?;
    let expected = request.request_id.clone();
    let label = request.kind.label();
    let deadlines = inner.current_deadlines();
    let answer_bound =
        answer_is_bounded(&request.kind).then(|| answer_deadline(&request.kind, deadlines.answer));
    let guard = SendGuard::arm(Arc::clone(&inner.send_state));
    send_started();
    match tokio::time::timeout(deadlines.send, send_request(&mut inner.writer, request)).await {
        Ok(sent) => sent?,
        Err(_elapsed) => return Err(inner.expire(label, ExchangePhase::Send, deadlines.send)),
    }
    inner.exchanges += 1;
    let _ = completed.set(ExchangeOrder {
        connection: inner.connection,
        exchange: inner.exchanges,
    });
    // No await separates the completed send from the marker, so a dropped
    // caller can only abandon the response, never tear the stream.
    inner.stream_state = StreamState::Unread(Abandoned {
        request_id: expected.clone(),
        bound: answer_bound,
    });
    inner.send_state.store(SEND_IDLE, Ordering::Release);
    drop(guard);
    let response = read_bounded_response(inner, &expected, answer_bound, label).await;
    inner.stream_state = match response {
        Ok(_) => StreamState::Ready,
        Err(_) => StreamState::Torn,
    };
    response.map(|response| response.kind)
}

/// Reads the response to `expected`, closing the connection when `bound`
/// elapses first; `None` waits for the worker's own policy.
async fn read_bounded_response(
    inner: &mut Inner,
    expected: &RequestId,
    bound: Option<Duration>,
    label: &'static str,
) -> Result<ControlResponse, WorkerError> {
    let Some(bound) = bound else {
        return read_response(&mut inner.responses, expected).await;
    };
    match tokio::time::timeout(bound, read_response(&mut inner.responses, expected)).await {
        Ok(response) => response,
        Err(_elapsed) => Err(inner.expire(label, ExchangePhase::Answer, bound)),
    }
}

/// Drains the marked response of a dropped caller, if one is pending.
///
/// The marker is cleared only after the stale response was fully read, so a
/// caller cancelled again during the drain leaves it marked for the next
/// exchange. A torn stream refuses every exchange instead, naming the deadline
/// that closed it when there was one. The answer to an abandoned input write
/// or stop waits at most `unbounded_limit`.
async fn drain_marked(inner: &mut Inner, unbounded_limit: Duration) -> Result<(), WorkerError> {
    reconcile_interrupted_send(inner);
    match inner.stream_state.clone() {
        StreamState::Torn => Err(inner.expired.map_or(WorkerError::TornStream, Expiry::error)),
        StreamState::Ready => Ok(()),
        StreamState::Unread(abandoned) => {
            let bound = abandoned.bound.unwrap_or(unbounded_limit);
            if let Err(error) = read_bounded_response(
                inner,
                &abandoned.request_id,
                Some(bound),
                "abandoned_response",
            )
            .await
            {
                // A failed read leaves the framing unproven.
                inner.stream_state = StreamState::Torn;
                return Err(error);
            }
            inner.stream_state = StreamState::Ready;
            Ok(())
        }
    }
}

/// Turns a send dropped mid-write into a permanent [`StreamState::Torn`].
///
/// Runs before anything reads or writes the stream: the bytes left behind
/// may be a partial frame, so neither a drain nor a new request may run over
/// them.
fn reconcile_interrupted_send(inner: &mut Inner) {
    if inner.send_state.load(Ordering::Acquire) == SEND_INTERRUPTED {
        inner.stream_state = StreamState::Torn;
        inner.send_state.store(SEND_IDLE, Ordering::Release);
    }
}

/// Runs one handshake exchange on a connection no other caller can reach yet.
///
/// A failure or drop here discards the whole connection, so it needs none of
/// the stream-state tracking of [`exchange_locked`].
async fn exchange(
    reader: &mut ControlReader<WorkerReadHalf>,
    writer: &mut ControlWriter<WorkerWriteHalf>,
    request: ControlRequest,
) -> Result<ControlResponse, WorkerError> {
    let expected = request.request_id.clone();
    send_request(writer, request).await?;
    read_handshake_response(reader, &expected).await
}

async fn send_request(
    writer: &mut ControlWriter<WorkerWriteHalf>,
    request: ControlRequest,
) -> Result<(), WorkerError> {
    writer
        .write(&ControlMessage::Request(request))
        .await
        .map_err(|error| WorkerError::Protocol(error.to_string()))?;
    writer
        .flush()
        .await
        .map_err(|error| WorkerError::Protocol(error.to_string()))
}

async fn read_response(
    responses: &mut Responses,
    expected: &RequestId,
) -> Result<ControlResponse, WorkerError> {
    loop {
        match responses.next().await? {
            ControlMessage::Response(response) if &response.request_id == expected => {
                return Ok(response);
            }
            ControlMessage::Event(_) => {}
            ControlMessage::Response(_) | ControlMessage::Request(_) => {
                return Err(WorkerError::ResponseMismatch);
            }
        }
    }
}

/// Reads the response to `expected` directly from a connection no reader task
/// owns yet.
async fn read_handshake_response(
    reader: &mut ControlReader<WorkerReadHalf>,
    expected: &RequestId,
) -> Result<ControlResponse, WorkerError> {
    loop {
        let message = reader
            .read::<ControlMessage>()
            .await
            .map_err(|error| WorkerError::Protocol(error.to_string()))?
            .ok_or_else(|| WorkerError::Protocol("worker control connection closed".to_owned()))?;
        match message {
            ControlMessage::Response(response) if &response.request_id == expected => {
                return Ok(response);
            }
            ControlMessage::Event(_) => {}
            ControlMessage::Response(_) | ControlMessage::Request(_) => {
                return Err(WorkerError::ResponseMismatch);
            }
        }
    }
}

/// [`response_error`] for a request the worker may have executed: an answer of
/// an unexpected kind is a lost answer, a rejection the worker states is not.
fn forwarded_response_error<T>(response: ResponseKind) -> Result<T, WorkerError> {
    match response_error(response) {
        Err(error @ WorkerError::ResponseMismatch) => Err(WorkerError::AnswerLost(Box::new(error))),
        other => other,
    }
}

/// Whether `error` is the worker's refusal of a stop whose process group is
/// stopped but whose terminal journal commit is still pending.
fn is_terminal_commit_pending(error: &pohunek_worker_protocol::ControlError) -> bool {
    error.code == ControlCode::RuntimeFault
        && error.retryable
        && error.message == pohunek_worker_protocol::TERMINAL_COMMIT_PENDING
}

fn response_error<T>(response: ResponseKind) -> Result<T, WorkerError> {
    match response {
        ResponseKind::Error { error } => Err(WorkerError::Rejected {
            code: error.code,
            message: error.message,
            retryable: error.retryable,
        }),
        _ => Err(WorkerError::ResponseMismatch),
    }
}

#[cfg(test)]
mod tests;
