//! Deterministic in-memory duplex transport for worker protocol tests.
//!
//! Provides a seeded, single-runtime simulator with bounded directional buffers,
//! chunked delivery, frame-boundary detection, mid-frame cuts, directional
//! partitions, and a normalized frame-level trace for double-run determinism
//! checks. Enabled only behind the `sim` feature flag.

// Rust guideline compliant 2026-06-26

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Waker};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::Notify;
use tokio::task::AbortHandle;

use crate::control::{ControlMessage, ResponseKind};

/// Default per-direction buffered byte capacity before backpressure applies.
///
/// Matches a conservative Unix stream buffer so ordinary handshake and control
/// frames fit without forcing callers to configure capacity explicitly.
pub const DEFAULT_LINK_CAPACITY: usize = 64 * 1024;

/// Default maximum chunk size used when seeded chunking runs without an
/// explicit `Fault::Chunking`.
///
/// Sixty-four bytes splits typical control lines across multiple reads while
/// keeping handshake and trace volume small.
pub const DEFAULT_SEEDED_CHUNK_MAX_BYTES: usize = 64;

/// Default fixed seeds used when neither `PHSIM_SEED`, `SEED`, nor
/// `PHSIM_SEEDS` is supplied.
pub const DEFAULT_SEEDS: [u64; 2] = [0x5eed_2640_0001_u64, 0x5eed_2640_0002_u64];

/// First mixing constant of `SplitMix64`.
const SPLITMIX_MUL_A: u64 = 0xbf58_476d_1ce4_e5b9;
/// Second mixing constant of `SplitMix64`.
const SPLITMIX_MUL_B: u64 = 0x94d0_49bb_1331_11eb;
/// Golden-ratio increment of `SplitMix64`.
const SPLITMIX_INC: u64 = 0x9e37_79b9_7f4a_7c15;

/// Direction of one byte pipe inside a [`SimLink`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Direction {
    /// Bytes flowing from the daemon client to the worker server.
    ClientToServer,
    /// Bytes flowing from the worker server to the daemon client.
    ServerToClient,
}

impl Direction {
    const fn tag(self) -> u64 {
        match self {
            Self::ClientToServer => 0,
            Self::ServerToClient => 1,
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::ClientToServer => 0,
            Self::ServerToClient => 1,
        }
    }

    /// Returns the opposite direction on the same link.
    #[must_use]
    pub const fn opposite(self) -> Self {
        match self {
            Self::ClientToServer => Self::ServerToClient,
            Self::ServerToClient => Self::ClientToServer,
        }
    }
}

/// Where inside a frame a cut or pause takes effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CutOffset {
    /// Deliver exactly this many bytes of the frame (clamped to `1..frame_len`).
    Bytes(usize),
    /// Deliver half of the frame (`(frame_len / 2).max(1)` bytes).
    MidFrame,
}

/// How a simulated cut terminates a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CutMode {
    /// Clean EOF after the delivered prefix.
    Eof,
    /// Abrupt `ConnectionReset` after the delivered prefix.
    Reset,
}

/// One deterministic network or peer fault.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fault {
    /// Deliver bytes in chunks of `1..=max_bytes` bytes.
    Chunking {
        /// Maximum bytes transferred in one driver step.
        max_bytes: usize,
    },
    /// Bound the sender-side buffer capacity before `Poll::Pending`.
    Capacity {
        /// Target link, or `None` for all links.
        link: Option<u64>,
        /// Target direction, or `None` for both directions.
        dir: Option<Direction>,
        /// Maximum buffered bytes awaiting delivery.
        bytes: usize,
    },
    /// Freeze delivery on a direction from `from_frame` until `until_frame` or release.
    Partition {
        /// Target link, or `None` for all links.
        link: Option<u64>,
        /// Frozen direction.
        dir: Direction,
        /// Inclusive zero-based frame index where freezing begins.
        from_frame: u64,
        /// Exclusive frame index where freezing ends, or `None` until released.
        until_frame: Option<u64>,
    },
    /// Pause delivery mid-frame so a test can drop a caller deterministically.
    Pause {
        /// Target link.
        link: u64,
        /// Direction to pause.
        dir: Direction,
        /// Zero-based frame index to pause inside.
        frame_index: u64,
        /// Byte offset inside the frame where delivery pauses.
        offset: CutOffset,
    },
    /// Terminate a link after delivering part of one frame.
    Cut {
        /// Target link.
        link: u64,
        /// Direction whose frame is cut.
        dir: Direction,
        /// Zero-based frame index to cut.
        frame_index: u64,
        /// Byte offset inside the frame where the cut fires.
        offset: CutOffset,
        /// Whether the cut surfaces as EOF or `ConnectionReset`.
        mode: CutMode,
    },
    /// Simulate peer exit by deregistering the endpoint and cutting open links.
    PeerExit,
}

/// Ordered set of faults applied by a [`SimNetwork`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultPlan {
    /// Faults active for this simulation run.
    pub faults: Vec<Fault>,
}

impl FaultPlan {
    /// Creates an empty fault plan.
    #[must_use]
    pub const fn new() -> Self {
        Self { faults: Vec::new() }
    }

    /// Appends one fault and returns the updated plan.
    #[must_use]
    pub fn with_fault(mut self, fault: Fault) -> Self {
        self.faults.push(fault);
        self
    }

    /// Encodes the plan as pretty JSON for failure diagnostics.
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_owned())
    }
}

/// Action recorded in a normalized [`FrameTrace`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceAction {
    /// A chunk of bytes moved from `tx_buf` to `rx_buf`.
    Deliver {
        /// Number of bytes moved in this step.
        bytes: usize,
    },
    /// The final byte of one wire frame reached `rx_buf`.
    FrameComplete,
    /// A pause gate stopped delivery mid-frame.
    Paused,
    /// A fault cut the link.
    Cut {
        /// Termination mode applied by the cut.
        mode: CutMode,
    },
    /// The link was closed out of band.
    Closed,
}

/// One normalized event in a simulation trace (free of PIDs, ULIDs, and clocks).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceEntry {
    /// Monotonic link identifier assigned at dial time.
    pub link_id: u64,
    /// Direction of the affected pipe.
    pub dir: Direction,
    /// Zero-based frame index in this direction.
    pub frame_index: u64,
    /// Normalized protocol label for the frame.
    pub frame_label: &'static str,
    /// Event that occurred at this step.
    pub action: TraceAction,
}

/// Sequence of normalized trace events captured by a [`SimNetwork`].
pub type FrameTrace = Vec<TraceEntry>;

/// Parses simulation seeds from optional environment-variable values.
///
/// Pass values read while holding the test process environment lock so callers
/// stay hermetic. Invalid values panic with a clear diagnostic.
#[must_use]
pub fn parse_seeds(
    phsim_seed: Option<&str>,
    seed_alias: Option<&str>,
    phsim_seeds: Option<&str>,
) -> Vec<u64> {
    if let Some(raw) = phsim_seed.or(seed_alias) {
        return vec![parse_u64_seed(raw)];
    }
    if let Some(raw_count) = phsim_seeds {
        let count: usize = raw_count
            .trim()
            .parse()
            .unwrap_or_else(|err| panic!("invalid PHSIM_SEEDS value {raw_count:?}: {err}"));
        assert!(count > 0, "PHSIM_SEEDS must be positive, got {count}");
        return (0..count)
            .map(|index| splitmix64(DEFAULT_SEEDS[0].wrapping_add(index as u64)))
            .collect();
    }
    DEFAULT_SEEDS.to_vec()
}

fn parse_u64_seed(raw: &str) -> u64 {
    let trimmed = raw.trim();
    let parsed = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .map_or_else(
            || trimmed.parse::<u64>(),
            |hex| u64::from_str_radix(hex, 16),
        );
    parsed.unwrap_or_else(|err| panic!("invalid simulation seed {raw:?}: {err}"))
}

/// Pure `SplitMix64` mixing function.
#[must_use]
pub const fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(SPLITMIX_INC);
    x = (x ^ (x >> 30)).wrapping_mul(SPLITMIX_MUL_A);
    x = (x ^ (x >> 27)).wrapping_mul(SPLITMIX_MUL_B);
    x ^ (x >> 31)
}

/// Computes a deterministic hash independent of frame byte lengths.
///
/// Variable-length wire fields (PIDs, timestamps, start identities) therefore
/// cannot shift scheduling or chunking decisions for later frames or links.
#[must_use]
pub const fn step_hash(
    seed: u64,
    link_id: u64,
    dir: Direction,
    frame_index: u64,
    chunk_index: u64,
) -> u64 {
    let h = splitmix64(seed);
    let h = splitmix64(h ^ link_id.wrapping_mul(0x9e37));
    let h = splitmix64(h ^ dir.tag());
    let h = splitmix64(h ^ frame_index.wrapping_mul(0x517c_c1b7));
    splitmix64(h ^ chunk_index)
}

/// Callback invoked when a client dials a registered simulated endpoint.
pub type EndpointHandler = Arc<dyn Fn(SimStream) + Send + Sync>;

/// Seeded in-memory network connecting simulated daemon and worker streams.
#[derive(Clone)]
pub struct SimNetwork {
    state: Arc<NetworkState>,
    _driver: Arc<DriverGuard>,
}

impl std::fmt::Debug for SimNetwork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = lock(&self.state.inner);
        f.debug_struct("SimNetwork")
            .field("seed", &format_args!("0x{:x}", inner.seed))
            .field("next_link_id", &inner.next_link_id)
            .field("endpoints", &inner.endpoints.len())
            .field("links", &inner.links.len())
            .finish_non_exhaustive()
    }
}

struct DriverGuard {
    abort: AbortHandle,
}

impl Drop for DriverGuard {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

struct NetworkState {
    inner: Mutex<NetworkInner>,
    wake_driver: Notify,
    wake_observer: Notify,
}

struct NetworkInner {
    seed: u64,
    plan: FaultPlan,
    next_link_id: u64,
    endpoints: BTreeMap<PathBuf, EndpointHandler>,
    links: Vec<(PathBuf, Arc<LinkState>)>,
    trace: FrameTrace,
    released_pauses: Vec<(u64, Direction, u64)>,
    released_partitions: Vec<(Option<u64>, Direction)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkProtocol {
    Undecided,
    Control,
    Data,
}

struct LinkState {
    link_id: u64,
    network: Weak<NetworkState>,
    inner: Mutex<LinkInner>,
}

struct LinkInner {
    protocol: LinkProtocol,
    pipes: [PipeState; 2],
    closed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RxEnd {
    Open,
    Eof,
    Reset,
}

/// Incremental length-prefix state for one in-flight `LinkProtocol::Data` frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DataFrameFraming {
    /// Reading the leading 4-byte big-endian header length.
    HeaderLen { bytes: [u8; 4], len: usize },
    /// Reading the 4-byte big-endian payload length at `payload_len_offset`.
    PayloadLen {
        payload_len_offset: usize,
        bytes: [u8; 4],
        len: usize,
    },
    /// Full frame length (`4 + header_len + 4 + payload_len`) is latched.
    KnownTotal { total_len: usize },
    /// Length arithmetic overflowed `usize`; treat remaining bytes as incomplete.
    Overflow,
}

impl Default for DataFrameFraming {
    fn default() -> Self {
        Self::HeaderLen {
            bytes: [0; 4],
            len: 0,
        }
    }
}

impl DataFrameFraming {
    fn observe_byte(&mut self, offset: usize, byte: u8) {
        match self {
            Self::HeaderLen { bytes, len } if offset == *len && *len < 4 => {
                bytes[*len] = byte;
                *len += 1;
                if *len == 4 {
                    let Some(hlen) = usize::try_from(u32::from_be_bytes(*bytes)).ok() else {
                        *self = Self::Overflow;
                        return;
                    };
                    let Some(payload_len_offset) = 4_usize.checked_add(hlen) else {
                        *self = Self::Overflow;
                        return;
                    };
                    *self = Self::PayloadLen {
                        payload_len_offset,
                        bytes: [0; 4],
                        len: 0,
                    };
                }
            }
            Self::PayloadLen {
                payload_len_offset,
                bytes,
                len,
            } if payload_len_offset.checked_add(*len) == Some(offset) && *len < 4 => {
                bytes[*len] = byte;
                *len += 1;
                if *len == 4 {
                    let Some(plen) = usize::try_from(u32::from_be_bytes(*bytes)).ok() else {
                        *self = Self::Overflow;
                        return;
                    };
                    let Some(total_len) = payload_len_offset
                        .checked_add(4)
                        .and_then(|n| n.checked_add(plen))
                    else {
                        *self = Self::Overflow;
                        return;
                    };
                    *self = Self::KnownTotal { total_len };
                }
            }
            _ => {}
        }
    }

    fn peek_total_len(self, delivered: usize, tx_buf: &VecDeque<u8>) -> Option<usize> {
        let mut state = self;
        loop {
            match state {
                Self::HeaderLen { len, .. } => {
                    let idx = len.checked_sub(delivered)?;
                    let byte = *tx_buf.get(idx)?;
                    state.observe_byte(len, byte);
                }
                Self::PayloadLen {
                    payload_len_offset,
                    len,
                    ..
                } => {
                    let need_off = payload_len_offset.checked_add(len)?;
                    let idx = need_off.checked_sub(delivered)?;
                    let byte = *tx_buf.get(idx)?;
                    state.observe_byte(need_off, byte);
                }
                Self::KnownTotal { total_len } => return Some(total_len),
                Self::Overflow => return None,
            }
        }
    }
}

struct PipeState {
    capacity: usize,
    tx_buf: VecDeque<u8>,
    rx_buf: VecDeque<u8>,
    frame_index: u64,
    chunk_index: u64,
    /// Bytes of the current frame already moved from `tx_buf` to `rx_buf`.
    frame_bytes_delivered: usize,
    /// Bytes of the current frame buffered for normalized control labeling.
    frame_bytes_accum: Vec<u8>,
    /// Latched length-prefix state for the current `LinkProtocol::Data` frame.
    data_framing: DataFrameFraming,
    /// Frame index currently stopped by a `Pause` fault, if any.
    paused_frame: Option<u64>,
    /// True once the writer end was closed cleanly (`poll_shutdown` or drop).
    tx_eof: bool,
    /// Termination state visible to the reader once `rx_buf` drains.
    rx_end: RxEnd,
    /// Error returned to future writes on this pipe after a cut or close.
    write_error: Option<io::ErrorKind>,
    writer_waker: Option<Waker>,
    reader_waker: Option<Waker>,
}

impl PipeState {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            tx_buf: VecDeque::new(),
            rx_buf: VecDeque::new(),
            frame_index: 0,
            chunk_index: 0,
            frame_bytes_delivered: 0,
            frame_bytes_accum: Vec::new(),
            data_framing: DataFrameFraming::default(),
            paused_frame: None,
            tx_eof: false,
            rx_end: RxEnd::Open,
            write_error: None,
            writer_waker: None,
            reader_waker: None,
        }
    }

    fn wake_reader(&mut self) {
        if let Some(waker) = self.reader_waker.take() {
            waker.wake();
        }
    }
}

/// Out-of-band closer mirroring `shutdown(Shutdown::Both)` on a Unix socket.
#[derive(Clone)]
pub struct SimCloser {
    link: Arc<LinkState>,
}

impl std::fmt::Debug for SimCloser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimCloser")
            .field("link_id", &self.link.link_id)
            .finish()
    }
}

impl SimCloser {
    /// Returns the link identifier for assertions and diagnostics.
    #[must_use]
    pub fn link_id(&self) -> u64 {
        self.link.link_id
    }

    /// Shuts both directions of the simulated link down immediately.
    pub fn shut_down(&self) {
        let mut to_wake = Vec::new();
        {
            let mut inner = lock(&self.link.inner);
            if inner.closed {
                return;
            }
            inner.closed = true;
            for pipe in &mut inner.pipes {
                pipe.rx_end = RxEnd::Eof;
                pipe.write_error.get_or_insert(io::ErrorKind::BrokenPipe);
                if let Some(w) = pipe.reader_waker.take() {
                    to_wake.push(w);
                }
                if let Some(w) = pipe.writer_waker.take() {
                    to_wake.push(w);
                }
            }
        }
        if let Some(net) = self.link.network.upgrade() {
            lock(&net.inner).trace.push(TraceEntry {
                link_id: self.link.link_id,
                dir: Direction::ClientToServer,
                frame_index: 0,
                frame_label: "link",
                action: TraceAction::Closed,
            });
            net.wake_observer.notify_waiters();
            net.wake_driver.notify_one();
        }
        for waker in to_wake {
            waker.wake();
        }
    }

    /// Returns `(tx_capacity, rx_capacity)` matching `socket_buffer_bytes`.
    #[must_use]
    pub fn buffer_bytes(&self) -> (usize, usize) {
        let inner = lock(&self.link.inner);
        (
            inner.pipes[Direction::ClientToServer.index()].capacity,
            inner.pipes[Direction::ServerToClient.index()].capacity,
        )
    }
}

/// One endpoint of a bidirectional simulated stream.
pub struct SimStream {
    reader: SimReadHalf,
    writer: SimWriteHalf,
}

impl std::fmt::Debug for SimStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimStream")
            .field("link_id", &self.reader.link.link_id)
            .field("read_dir", &self.reader.dir)
            .finish_non_exhaustive()
    }
}

impl SimStream {
    /// Returns the monotonic link identifier.
    #[must_use]
    pub fn link_id(&self) -> u64 {
        self.reader.link.link_id
    }

    /// Splits the stream into independent read and write halves.
    #[must_use]
    pub fn into_split(self) -> (SimReadHalf, SimWriteHalf) {
        (self.reader, self.writer)
    }
}

/// Read half of a [`SimStream`].
pub struct SimReadHalf {
    link: Arc<LinkState>,
    dir: Direction,
}

impl std::fmt::Debug for SimReadHalf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimReadHalf")
            .field("link_id", &self.link.link_id)
            .field("dir", &self.dir)
            .finish()
    }
}

/// Write half of a [`SimStream`].
pub struct SimWriteHalf {
    link: Arc<LinkState>,
    dir: Direction,
}

impl std::fmt::Debug for SimWriteHalf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimWriteHalf")
            .field("link_id", &self.link.link_id)
            .field("dir", &self.dir)
            .finish()
    }
}

impl Drop for SimReadHalf {
    fn drop(&mut self) {
        let writer_waker = {
            let mut inner = lock(&self.link.inner);
            let pipe = &mut inner.pipes[self.dir.index()];
            pipe.write_error.get_or_insert(io::ErrorKind::BrokenPipe);
            pipe.writer_waker.take()
        };
        if let Some(waker) = writer_waker {
            waker.wake();
        }
        if let Some(net) = self.link.network.upgrade() {
            net.wake_driver.notify_one();
        }
    }
}

impl Drop for SimWriteHalf {
    fn drop(&mut self) {
        let mut inner = lock(&self.link.inner);
        let pipe = &mut inner.pipes[self.dir.index()];
        pipe.tx_eof = true;
        drop(inner);
        if let Some(net) = self.link.network.upgrade() {
            net.wake_driver.notify_one();
        }
    }
}

impl AsyncRead for SimReadHalf {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let mut inner = lock(&self.link.inner);
        let pipe = &mut inner.pipes[self.dir.index()];
        if !pipe.rx_buf.is_empty() {
            let take = buf.remaining().min(pipe.rx_buf.len());
            for _ in 0..take {
                if let Some(byte) = pipe.rx_buf.pop_front() {
                    buf.put_slice(&[byte]);
                }
            }
            let drained = pipe.rx_buf.is_empty();
            drop(inner);
            if drained {
                if let Some(net) = self.link.network.upgrade() {
                    net.wake_observer.notify_waiters();
                }
            }
            return Poll::Ready(Ok(()));
        }
        match pipe.rx_end {
            RxEnd::Reset => {
                return Poll::Ready(Err(io::Error::from(io::ErrorKind::ConnectionReset)));
            }
            RxEnd::Eof => return Poll::Ready(Ok(())),
            RxEnd::Open => {}
        }
        pipe.reader_waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl AsyncWrite for SimWriteHalf {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut inner = lock(&self.link.inner);
        let pipe = &mut inner.pipes[self.dir.index()];
        if let Some(kind) = pipe.write_error {
            return Poll::Ready(Err(io::Error::from(kind)));
        }
        if pipe.tx_eof {
            return Poll::Ready(Err(io::Error::from(io::ErrorKind::BrokenPipe)));
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let free = pipe.capacity.saturating_sub(pipe.tx_buf.len());
        if free == 0 {
            pipe.writer_waker = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let take = buf.len().min(free);
        let has_newline = buf[..take].contains(&b'\n');
        pipe.tx_buf.extend(&buf[..take]);
        drop(inner);
        if let Some(net) = self.link.network.upgrade() {
            net.wake_driver.notify_one();
            if has_newline {
                net.wake_observer.notify_waiters();
            }
        }
        Poll::Ready(Ok(take))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut inner = lock(&self.link.inner);
        let pipe = &mut inner.pipes[self.dir.index()];
        pipe.tx_eof = true;
        drop(inner);
        if let Some(net) = self.link.network.upgrade() {
            net.wake_driver.notify_one();
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncRead for SimStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.reader).poll_read(cx, buf)
    }
}

impl AsyncWrite for SimStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.writer).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.writer).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.writer).poll_shutdown(cx)
    }
}

impl SimNetwork {
    /// Creates a new simulated network and spawns its background driver task.
    ///
    /// Must be called inside a Tokio runtime (typically `current_thread` with
    /// `start_paused = true`).
    #[must_use]
    pub fn new(seed: u64, plan: FaultPlan) -> Self {
        let state = Arc::new(NetworkState {
            inner: Mutex::new(NetworkInner {
                seed,
                plan,
                next_link_id: 0,
                endpoints: BTreeMap::new(),
                links: Vec::new(),
                trace: Vec::new(),
                released_pauses: Vec::new(),
                released_partitions: Vec::new(),
            }),
            wake_driver: Notify::new(),
            wake_observer: Notify::new(),
        });
        let weak = Arc::downgrade(&state);
        let handle = tokio::spawn(drive(weak));
        Self {
            state,
            _driver: Arc::new(DriverGuard {
                abort: handle.abort_handle(),
            }),
        }
    }

    /// Returns whether two handles refer to the same network instance.
    #[must_use]
    pub fn ptr_eq(a: &Self, b: &Self) -> bool {
        Arc::ptr_eq(&a.state, &b.state)
    }

    /// Returns the seed driving this network.
    #[must_use]
    pub fn seed(&self) -> u64 {
        lock(&self.state.inner).seed
    }

    /// Returns a clone of the fault plan for diagnostics.
    #[must_use]
    pub fn plan(&self) -> FaultPlan {
        lock(&self.state.inner).plan.clone()
    }

    /// Returns a snapshot of the normalized frame trace collected so far.
    #[must_use]
    pub fn trace(&self) -> FrameTrace {
        lock(&self.state.inner).trace.clone()
    }

    /// Registers a handler invoked when a client dials `socket_path`.
    pub fn register_endpoint(&self, socket_path: impl Into<PathBuf>, handler: EndpointHandler) {
        lock(&self.state.inner)
            .endpoints
            .insert(socket_path.into(), handler);
    }

    /// Deregisters an endpoint and cuts all currently open links to it.
    pub fn unregister_endpoint(&self, socket_path: &Path) {
        let links_to_close: Vec<Arc<LinkState>> = {
            let mut inner = lock(&self.state.inner);
            inner.endpoints.remove(socket_path);
            inner
                .links
                .iter()
                .filter(|(path, _)| path == socket_path)
                .map(|(_, link)| Arc::clone(link))
                .collect()
        };
        for link in links_to_close {
            SimCloser { link }.shut_down();
        }
    }

    /// Appends a fault to the active plan and wakes the driver.
    pub fn add_fault(&self, fault: Fault) {
        lock(&self.state.inner).plan.faults.push(fault);
        self.state.wake_driver.notify_one();
        self.state.wake_observer.notify_waiters();
    }

    /// Cuts a single simulated link immediately with `mode` and wakes waiters.
    pub fn cut_link(&self, link_id: u64, mode: CutMode) {
        let maybe_link = {
            let inner = lock(&self.state.inner);
            inner
                .links
                .iter()
                .find(|(_, l)| l.link_id == link_id)
                .map(|(_, l)| Arc::clone(l))
        };
        let Some(link) = maybe_link else {
            return;
        };
        let (wakers, frame_index) = {
            let mut inner = lock(&link.inner);
            if inner.closed {
                return;
            }
            let mut wakers = Vec::new();
            apply_link_cut(&mut inner, mode, &mut wakers);
            let frame_index = inner.pipes[Direction::ServerToClient.index()].frame_index;
            (wakers, frame_index)
        };
        for waker in wakers {
            waker.wake();
        }
        lock(&self.state.inner).trace.push(TraceEntry {
            link_id,
            dir: Direction::ServerToClient,
            frame_index,
            frame_label: "cut",
            action: TraceAction::Cut { mode },
        });
        self.state.wake_observer.notify_waiters();
    }

    /// Returns the most recently opened link id for `socket_path`, if any.
    #[must_use]
    pub fn last_link_id(&self, socket_path: &Path) -> Option<u64> {
        lock(&self.state.inner)
            .links
            .iter()
            .rev()
            .find(|(path, _)| path == socket_path)
            .map(|(_, link)| link.link_id)
    }

    /// Returns the most recently opened control-protocol link id for `socket_path`, if any.
    #[must_use]
    pub fn last_control_link_id(&self, socket_path: &Path) -> Option<u64> {
        let candidates: Vec<Arc<LinkState>> = lock(&self.state.inner)
            .links
            .iter()
            .rev()
            .filter(|(path, _)| path == socket_path)
            .map(|(_, link)| Arc::clone(link))
            .collect();
        for link in candidates {
            if lock(&link.inner).protocol == LinkProtocol::Control {
                return Some(link.link_id);
            }
        }
        None
    }

    /// Returns the number of trace entries recorded so far.
    #[must_use]
    pub fn trace_len(&self) -> usize {
        lock(&self.state.inner).trace.len()
    }

    /// Returns the current zero-based frame index for `dir` on `link_id`.
    #[must_use]
    pub fn next_frame_index(&self, link_id: u64, dir: Direction) -> Option<u64> {
        let link = {
            let inner = lock(&self.state.inner);
            inner
                .links
                .iter()
                .find(|(_, l)| l.link_id == link_id)
                .map(|(_, l)| Arc::clone(l))
        }?;
        let idx = lock(&link.inner).pipes[dir.index()].frame_index;
        Some(idx)
    }

    /// Waits until a `TraceAction::FrameComplete` entry matching `(link_id, dir, frame_label)`
    /// appears in the trace at or after `start_index`, returning `(matched_link_id, frame_index)`.
    pub async fn wait_frame_complete_since(
        &self,
        start_index: usize,
        link_id: Option<u64>,
        dir: Direction,
        frame_label: &str,
    ) -> (u64, u64) {
        let mut cursor = start_index;
        loop {
            let notified = self.state.wake_observer.notified();
            {
                let inner = lock(&self.state.inner);
                if cursor < inner.trace.len() {
                    for entry in &inner.trace[cursor..] {
                        if entry.action == TraceAction::FrameComplete
                            && entry.dir == dir
                            && entry.frame_label == frame_label
                            && link_id.is_none_or(|id| id == entry.link_id)
                        {
                            return (entry.link_id, entry.frame_index);
                        }
                    }
                    cursor = inner.trace.len();
                }
            }
            notified.await;
        }
    }

    /// Waits until a `TraceAction::FrameComplete` entry matching `(link_id, dir, frame_label)`
    /// appears in the trace, returning `(matched_link_id, frame_index)`.
    pub async fn wait_frame_complete(
        &self,
        link_id: Option<u64>,
        dir: Direction,
        frame_label: &str,
    ) -> (u64, u64) {
        self.wait_frame_complete_since(0, link_id, dir, frame_label)
            .await
    }

    /// Waits until a complete newline-terminated control line sits queued in
    /// `tx_buf` for `link_id` / `dir` (typically while held by a partition).
    pub async fn wait_control_line_queued(&self, link_id: u64, dir: Direction) {
        loop {
            let notified = self.state.wake_observer.notified();
            let queued = {
                let maybe_link = {
                    let inner = lock(&self.state.inner);
                    inner
                        .links
                        .iter()
                        .find(|(_, l)| l.link_id == link_id)
                        .map(|(_, l)| Arc::clone(l))
                };
                maybe_link.is_some_and(|link| {
                    let inner = lock(&link.inner);
                    inner.pipes[dir.index()].tx_buf.contains(&b'\n')
                })
            };
            if queued {
                return;
            }
            notified.await;
        }
    }

    /// Opens a bidirectional simulated link to a registered endpoint.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::ConnectionRefused`] when no endpoint is
    /// registered at `socket_path`.
    pub fn dial(
        &self,
        socket_path: &Path,
        socket_buffers: Option<usize>,
    ) -> io::Result<(SimStream, SimCloser)> {
        let (handler, link_id, c2s_cap, s2c_cap) = {
            let mut inner = lock(&self.state.inner);
            let handler = inner
                .endpoints
                .get(socket_path)
                .cloned()
                .ok_or_else(|| io::Error::from(io::ErrorKind::ConnectionRefused))?;
            let link_id = inner.next_link_id;
            inner.next_link_id += 1;
            let c2s_cap = capacity_for(
                &inner.plan,
                link_id,
                Direction::ClientToServer,
                socket_buffers,
            );
            let s2c_cap = capacity_for(
                &inner.plan,
                link_id,
                Direction::ServerToClient,
                socket_buffers,
            );
            (handler, link_id, c2s_cap, s2c_cap)
        };
        let link = Arc::new(LinkState {
            link_id,
            network: Arc::downgrade(&self.state),
            inner: Mutex::new(LinkInner {
                protocol: LinkProtocol::Undecided,
                pipes: [PipeState::new(c2s_cap), PipeState::new(s2c_cap)],
                closed: false,
            }),
        });
        lock(&self.state.inner)
            .links
            .push((socket_path.to_path_buf(), Arc::clone(&link)));

        let client_stream = SimStream {
            reader: SimReadHalf {
                link: Arc::clone(&link),
                dir: Direction::ServerToClient,
            },
            writer: SimWriteHalf {
                link: Arc::clone(&link),
                dir: Direction::ClientToServer,
            },
        };
        let server_stream = SimStream {
            reader: SimReadHalf {
                link: Arc::clone(&link),
                dir: Direction::ClientToServer,
            },
            writer: SimWriteHalf {
                link: Arc::clone(&link),
                dir: Direction::ServerToClient,
            },
        };
        let closer = SimCloser { link };
        handler(server_stream);
        Ok((client_stream, closer))
    }

    /// Releases a `Fault::Pause` gate so delivery resumes on that pipe.
    pub fn release_pause(&self, link_id: u64, dir: Direction, frame_index: u64) {
        let maybe_link = {
            let mut inner = lock(&self.state.inner);
            inner.released_pauses.push((link_id, dir, frame_index));
            inner
                .links
                .iter()
                .find(|(_, l)| l.link_id == link_id)
                .map(|(_, l)| Arc::clone(l))
        };
        if let Some(link) = maybe_link {
            let mut link_inner = lock(&link.inner);
            let pipe = &mut link_inner.pipes[dir.index()];
            pipe.paused_frame = None;
        }
        self.state.wake_driver.notify_one();
    }

    /// Releases matching `Fault::Partition` gates so delivery resumes.
    pub fn release_partition(&self, link_id: Option<u64>, dir: Direction) {
        lock(&self.state.inner)
            .released_partitions
            .push((link_id, dir));
        self.state.wake_driver.notify_one();
    }

    /// Waits until a `Fault::Pause` has stopped `link_id` / `dir` at `frame_index`
    /// and the reader has drained the paused prefix into its codec buffer.
    pub async fn wait_paused_and_drained(&self, link_id: u64, dir: Direction, frame_index: u64) {
        loop {
            let notified = self.state.wake_observer.notified();
            let ready = {
                let maybe_link = {
                    let inner = lock(&self.state.inner);
                    inner
                        .links
                        .iter()
                        .find(|(_, l)| l.link_id == link_id)
                        .map(|(_, l)| Arc::clone(l))
                };
                maybe_link.is_some_and(|link| {
                    let inner = lock(&link.inner);
                    let pipe = &inner.pipes[dir.index()];
                    pipe.paused_frame == Some(frame_index) && pipe.rx_buf.is_empty()
                })
            };
            if ready {
                return;
            }
            notified.await;
        }
    }

    /// Waits until `link_id` is marked closed.
    pub async fn wait_closed(&self, link_id: u64) {
        loop {
            let notified = self.state.wake_observer.notified();
            let closed = {
                let maybe_link = {
                    let inner = lock(&self.state.inner);
                    inner
                        .links
                        .iter()
                        .find(|(_, l)| l.link_id == link_id)
                        .map(|(_, l)| Arc::clone(l))
                };
                maybe_link.is_some_and(|link| lock(&link.inner).closed)
            };
            if closed {
                return;
            }
            notified.await;
        }
    }
}

fn capacity_for(
    plan: &FaultPlan,
    link_id: u64,
    dir: Direction,
    socket_buffers: Option<usize>,
) -> usize {
    let mut capacity = socket_buffers.unwrap_or(DEFAULT_LINK_CAPACITY);
    for fault in &plan.faults {
        if let Fault::Capacity {
            link,
            dir: fdir,
            bytes,
        } = fault
        {
            let link_match = link.is_none_or(|id| id == link_id);
            let dir_match = fdir.is_none_or(|d| d == dir);
            if link_match && dir_match {
                capacity = (*bytes).max(1);
            }
        }
    }
    capacity
}

fn chunk_max_for(plan: &FaultPlan) -> usize {
    plan.faults
        .iter()
        .find_map(|fault| match fault {
            Fault::Chunking { max_bytes } => Some((*max_bytes).max(1)),
            _ => None,
        })
        .unwrap_or(DEFAULT_LINK_CAPACITY)
}

fn is_partitioned(
    plan: &FaultPlan,
    released: &[(Option<u64>, Direction)],
    link_id: u64,
    dir: Direction,
    frame_index: u64,
) -> bool {
    plan.faults.iter().any(|fault| {
        let Fault::Partition {
            link,
            dir: fdir,
            from_frame,
            until_frame,
        } = fault
        else {
            return false;
        };
        if *fdir != dir || !link.is_none_or(|id| id == link_id) {
            return false;
        }
        if released
            .iter()
            .any(|(rlink, rdir)| *rdir == dir && (rlink.is_none() || *rlink == Some(link_id)))
        {
            return false;
        }
        frame_index >= *from_frame && until_frame.is_none_or(|end| frame_index < end)
    })
}

fn matching_cut(
    plan: &FaultPlan,
    link_id: u64,
    dir: Direction,
    frame_index: u64,
) -> Option<(CutOffset, CutMode)> {
    plan.faults.iter().find_map(|fault| match fault {
        Fault::Cut {
            link,
            dir: fdir,
            frame_index: fi,
            offset,
            mode,
        } if *link == link_id && *fdir == dir && *fi == frame_index => Some((*offset, *mode)),
        _ => None,
    })
}

fn matching_pause(
    plan: &FaultPlan,
    released: &[(u64, Direction, u64)],
    link_id: u64,
    dir: Direction,
    frame_index: u64,
) -> Option<CutOffset> {
    if released
        .iter()
        .any(|(l, d, f)| *l == link_id && *d == dir && *f == frame_index)
    {
        return None;
    }
    plan.faults.iter().find_map(|fault| match fault {
        Fault::Pause {
            link,
            dir: fdir,
            frame_index: fi,
            offset,
        } if *link == link_id && *fdir == dir && *fi == frame_index => Some(*offset),
        _ => None,
    })
}

async fn drive(weak: Weak<NetworkState>) {
    loop {
        let Some(state) = weak.upgrade() else {
            return;
        };
        let notified = state.wake_driver.notified();
        let moved = step_once(&state);
        if moved {
            drop(notified);
            drop(state);
            tokio::task::yield_now().await;
        } else {
            notified.await;
        }
    }
}

fn collect_candidates(
    links: &[Arc<LinkState>],
    plan: &FaultPlan,
    released_partitions: &[(Option<u64>, Direction)],
) -> Vec<(Arc<LinkState>, Direction, u64, u64)> {
    let mut candidates = Vec::new();
    for link in links {
        let inner = lock(&link.inner);
        if inner.closed {
            continue;
        }
        for dir in [Direction::ClientToServer, Direction::ServerToClient] {
            let pipe = &inner.pipes[dir.index()];
            if pipe.paused_frame.is_some() {
                continue;
            }
            if is_partitioned(
                plan,
                released_partitions,
                link.link_id,
                dir,
                pipe.frame_index,
            ) {
                continue;
            }
            let has_bytes = !pipe.tx_buf.is_empty();
            let can_eof = pipe.tx_buf.is_empty() && pipe.tx_eof && pipe.rx_end == RxEnd::Open;
            if has_bytes || can_eof {
                candidates.push((Arc::clone(link), dir, pipe.frame_index, pipe.chunk_index));
            }
        }
    }
    candidates
}

fn resolve_target_offset(
    offset: CutOffset,
    pipe: &PipeState,
    total_frame_est: usize,
    frame_complete_in_tx: bool,
) -> Option<usize> {
    let is_final = frame_complete_in_tx || pipe.tx_eof;
    match offset {
        CutOffset::Bytes(n) => {
            let ceiling = if is_final {
                total_frame_est.saturating_sub(1).max(1)
            } else {
                n.max(1)
            };
            Some(n.clamp(1, ceiling))
        }
        CutOffset::MidFrame => {
            if is_final {
                Some((total_frame_est / 2).max(1))
            } else if pipe.tx_buf.len() >= pipe.capacity {
                Some((pipe.frame_bytes_delivered.saturating_add(pipe.tx_buf.len()) / 2).max(1))
            } else {
                None
            }
        }
    }
}

fn transfer_chunk(
    pipe: &mut PipeState,
    protocol: LinkProtocol,
    link_id: u64,
    dir: Direction,
    chunk: usize,
    trace_events: &mut Vec<TraceEntry>,
    wakers: &mut Vec<Waker>,
) {
    let mut moved = 0_usize;
    for _ in 0..chunk {
        let Some(byte) = pipe.tx_buf.pop_front() else {
            break;
        };
        pipe.rx_buf.push_back(byte);
        if protocol == LinkProtocol::Control {
            pipe.frame_bytes_accum.push(byte);
        } else if protocol == LinkProtocol::Data {
            pipe.data_framing
                .observe_byte(pipe.frame_bytes_delivered + moved, byte);
        }
        moved += 1;
    }
    let frame_idx = pipe.frame_index;
    pipe.frame_bytes_delivered += moved;
    pipe.chunk_index += 1;
    let frame_label = match protocol {
        LinkProtocol::Control => "control",
        LinkProtocol::Data => "data",
        LinkProtocol::Undecided => "raw",
    };
    trace_events.push(TraceEntry {
        link_id,
        dir,
        frame_index: frame_idx,
        frame_label,
        action: TraceAction::Deliver { bytes: moved },
    });
    if let Some(w) = pipe.reader_waker.take() {
        wakers.push(w);
    }
    if let Some(w) = pipe.writer_waker.take() {
        wakers.push(w);
    }
}

fn apply_link_cut(inner: &mut LinkInner, mode: CutMode, wakers: &mut Vec<Waker>) {
    inner.closed = true;
    for p in &mut inner.pipes {
        match mode {
            CutMode::Eof => {
                p.rx_end = RxEnd::Eof;
                p.write_error.get_or_insert(io::ErrorKind::BrokenPipe);
            }
            CutMode::Reset => {
                p.rx_end = RxEnd::Reset;
                p.write_error.get_or_insert(io::ErrorKind::ConnectionReset);
            }
        }
        if let Some(w) = p.reader_waker.take() {
            wakers.push(w);
        }
        if let Some(w) = p.writer_waker.take() {
            wakers.push(w);
        }
    }
}

struct StepContext<'a> {
    seed: u64,
    max_chunk: usize,
    plan: &'a FaultPlan,
    released_pauses: &'a [(u64, Direction, u64)],
}

fn detect_protocol(inner: &mut LinkInner, dir: Direction) {
    if inner.protocol == LinkProtocol::Undecided
        && dir == Direction::ClientToServer
        && !inner.pipes[Direction::ClientToServer.index()]
            .tx_buf
            .is_empty()
    {
        inner.protocol = if inner.pipes[Direction::ClientToServer.index()].tx_buf[0] == b'{' {
            LinkProtocol::Control
        } else {
            LinkProtocol::Data
        };
    }
}

fn finish_frame(
    pipe: &mut PipeState,
    protocol: LinkProtocol,
    link_id: u64,
    dir: Direction,
    trace_events: &mut Vec<TraceEntry>,
) {
    let frame_idx = pipe.frame_index;
    let label = match protocol {
        LinkProtocol::Control => label_control_frame(&pipe.frame_bytes_accum),
        LinkProtocol::Data => "data_frame",
        LinkProtocol::Undecided => "raw_frame",
    };
    pipe.frame_bytes_accum.clear();
    pipe.frame_bytes_delivered = 0;
    pipe.data_framing = DataFrameFraming::default();
    pipe.chunk_index = 0;
    pipe.frame_index += 1;
    trace_events.push(TraceEntry {
        link_id,
        dir,
        frame_index: frame_idx,
        frame_label: label,
        action: TraceAction::FrameComplete,
    });
}

fn step_link_dir(
    ctx: &StepContext<'_>,
    link: &Arc<LinkState>,
    dir: Direction,
    trace_events: &mut Vec<TraceEntry>,
    wakers: &mut Vec<Waker>,
) -> Option<bool> {
    let mut inner = lock(&link.inner);
    if inner.closed {
        return Some(false);
    }
    detect_protocol(&mut inner, dir);
    let protocol = inner.protocol;
    let pipe = &mut inner.pipes[dir.index()];

    if pipe.tx_buf.is_empty() {
        if pipe.tx_eof && pipe.rx_end == RxEnd::Open {
            pipe.rx_end = RxEnd::Eof;
            pipe.wake_reader();
            trace_events.push(TraceEntry {
                link_id: link.link_id,
                dir,
                frame_index: pipe.frame_index,
                frame_label: "eof",
                action: TraceAction::Closed,
            });
            if inner.pipes.iter().all(|p| p.rx_end != RxEnd::Open) {
                inner.closed = true;
            }
            return Some(true);
        }
        return None;
    }

    let frame_idx = pipe.frame_index;
    let (avail_len, total_frame_est, frame_complete_in_tx) = inspect_frame(protocol, pipe);
    if avail_len == 0 {
        return None;
    }

    let h = step_hash(ctx.seed, link.link_id, dir, frame_idx, pipe.chunk_index);
    let raw_chunk = if ctx.max_chunk == 1 {
        1
    } else {
        (usize::try_from(h).unwrap_or(0) % ctx.max_chunk) + 1
    };
    let mut chunk = raw_chunk.min(avail_len);

    let active_target = matching_cut(ctx.plan, link.link_id, dir, frame_idx)
        .map(|(offset, mode)| (offset, Some(mode)))
        .or_else(|| {
            matching_pause(ctx.plan, ctx.released_pauses, link.link_id, dir, frame_idx)
                .map(|offset| (offset, None))
        });

    let mut hit_target = None;
    if let Some((offset, maybe_mode)) = active_target {
        let cut_at = resolve_target_offset(offset, pipe, total_frame_est, frame_complete_in_tx)?;
        let remaining_before = cut_at.saturating_sub(pipe.frame_bytes_delivered);
        if remaining_before == 0 {
            hit_target = Some(maybe_mode);
            chunk = 0;
        } else if chunk >= remaining_before {
            chunk = remaining_before;
            hit_target = Some(maybe_mode);
        }
    }

    if chunk > 0 {
        transfer_chunk(
            pipe,
            protocol,
            link.link_id,
            dir,
            chunk,
            trace_events,
            wakers,
        );
    }

    let mut notify_observer = false;
    if hit_target.is_none() && chunk == avail_len && frame_complete_in_tx {
        finish_frame(pipe, protocol, link.link_id, dir, trace_events);
        notify_observer = true;
    }

    match hit_target {
        Some(Some(mode)) => {
            apply_link_cut(&mut inner, mode, wakers);
            trace_events.push(TraceEntry {
                link_id: link.link_id,
                dir,
                frame_index: frame_idx,
                frame_label: "cut",
                action: TraceAction::Cut { mode },
            });
            notify_observer = true;
        }
        Some(None) => {
            pipe.paused_frame = Some(frame_idx);
            trace_events.push(TraceEntry {
                link_id: link.link_id,
                dir,
                frame_index: frame_idx,
                frame_label: "pause",
                action: TraceAction::Paused,
            });
            notify_observer = true;
        }
        None => {}
    }
    Some(notify_observer)
}

fn candidate_selection_hash(
    seed: u64,
    candidates: &[(Arc<LinkState>, Direction, u64, u64)],
) -> u64 {
    let mut h = splitmix64(seed);
    for (link, dir, frame_index, chunk_index) in candidates {
        h = splitmix64(h ^ step_hash(seed, link.link_id, *dir, *frame_index, *chunk_index));
    }
    h
}

fn step_once(state: &NetworkState) -> bool {
    let (seed, plan, released_pauses, released_partitions, links) = {
        let inner = lock(&state.inner);
        (
            inner.seed,
            inner.plan.clone(),
            inner.released_pauses.clone(),
            inner.released_partitions.clone(),
            inner
                .links
                .iter()
                .map(|(_, l)| Arc::clone(l))
                .collect::<Vec<_>>(),
        )
    };
    let mut candidates = collect_candidates(&links, &plan, &released_partitions);
    let ctx = StepContext {
        seed,
        max_chunk: chunk_max_for(&plan),
        plan: &plan,
        released_pauses: &released_pauses,
    };
    while !candidates.is_empty() {
        let pick = if candidates.len() == 1 {
            0
        } else {
            let h = candidate_selection_hash(seed, &candidates);
            usize::try_from(h).unwrap_or(0) % candidates.len()
        };
        let (link, dir, _, _) = candidates.swap_remove(pick);
        let mut trace_events = Vec::new();
        let mut wakers = Vec::new();
        if let Some(notify_observer) =
            step_link_dir(&ctx, &link, dir, &mut trace_events, &mut wakers)
        {
            for waker in wakers {
                waker.wake();
            }
            return flush_side_effects(state, trace_events, notify_observer, true);
        }
    }
    false
}

fn flush_side_effects(
    state: &NetworkState,
    events: Vec<TraceEntry>,
    notify_observer: bool,
    moved: bool,
) -> bool {
    if !events.is_empty() {
        lock(&state.inner).trace.extend(events);
    }
    if notify_observer {
        state.wake_observer.notify_waiters();
    }
    moved
}

fn inspect_frame(protocol: LinkProtocol, pipe: &PipeState) -> (usize, usize, bool) {
    match protocol {
        LinkProtocol::Control | LinkProtocol::Undecided => {
            let term = pipe.tx_buf.iter().position(|b| *b == b'\n');
            let avail = term.map_or(pipe.tx_buf.len(), |pos| pos + 1);
            (
                avail,
                pipe.frame_bytes_delivered.saturating_add(avail),
                term.is_some(),
            )
        }
        LinkProtocol::Data => {
            let total_len = pipe
                .data_framing
                .peek_total_len(pipe.frame_bytes_delivered, &pipe.tx_buf);
            if let Some(total) = total_len {
                let remaining = total.saturating_sub(pipe.frame_bytes_delivered);
                let avail = pipe.tx_buf.len().min(remaining);
                let complete = pipe.tx_buf.len() >= remaining;
                (avail, total, complete)
            } else {
                (
                    pipe.tx_buf.len(),
                    pipe.frame_bytes_delivered.saturating_add(pipe.tx_buf.len()),
                    false,
                )
            }
        }
    }
}

fn label_control_frame(line: &[u8]) -> &'static str {
    let trimmed = line.strip_suffix(b"\n").unwrap_or(line);
    let Ok(message) = serde_json::from_slice::<ControlMessage>(trimmed) else {
        return "control_invalid";
    };
    match message {
        ControlMessage::Request(req) => req.kind.label(),
        ControlMessage::Response(resp) => match resp.kind {
            ResponseKind::Negotiated { .. } => "resp:negotiated",
            ResponseKind::ControllerAcquired { .. } => "resp:controller_acquired",
            ResponseKind::Inspected { .. } => "resp:inspected",
            ResponseKind::Initialized { .. } => "resp:initialized",
            ResponseKind::DataStreamOpened { .. } => "resp:data_stream_opened",
            ResponseKind::TerminalSnapshot { .. } => "resp:terminal_snapshot",
            ResponseKind::OutputReadOpened { .. } => "resp:output_read_opened",
            ResponseKind::SearchOpened { .. } => "resp:search_opened",
            ResponseKind::WriteCompleted { .. } => "resp:write_completed",
            ResponseKind::Resized { .. } => "resp:resized",
            ResponseKind::Stopped { .. } => "resp:stopped",
            ResponseKind::TerminalAcknowledged => "resp:terminal_acknowledged",
            ResponseKind::ControllerReleased => "resp:controller_released",
            ResponseKind::ActiveIdentityRecorded { .. } => "resp:active_identity_recorded",
            ResponseKind::Error { .. } => "resp:error",
        },
        ControlMessage::Event(_) => "event",
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::oneshot;

    use super::*;

    fn encode_data_frame(header: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + header.len() + payload.len());
        let hlen = u32::try_from(header.len()).expect("header fits u32");
        let plen = u32::try_from(payload.len()).expect("payload fits u32");
        out.extend_from_slice(&hlen.to_be_bytes());
        out.extend_from_slice(header);
        out.extend_from_slice(&plen.to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn register_read_all_endpoint(network: &SimNetwork, path: &Path) -> oneshot::Receiver<Vec<u8>> {
        let (tx, rx) = oneshot::channel();
        let slot = Arc::new(Mutex::new(Some(tx)));
        network.register_endpoint(
            path.to_path_buf(),
            Arc::new(move |mut server| {
                let slot = Arc::clone(&slot);
                tokio::spawn(async move {
                    let got = read_all_with_timeout(&mut server)
                        .await
                        .expect("server read_to_end");
                    if let Some(done) = lock(&slot).take() {
                        let _ = done.send(got);
                    }
                });
            }),
        );
        rx
    }

    async fn read_all_with_timeout(stream: &mut SimStream) -> io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut buf))
            .await
            .expect("read_to_end timed out")?;
        Ok(buf)
    }

    #[test]
    fn data_frame_framing_handles_split_lengths_and_overflow() {
        let header = br#"{"kind":"output","seq":1,"pad":"0123456789abcdef0123456789abcdef0123456789abcdef"}"#;
        let payload = [0x00, 0x00, 0x00, 0x01, 0x7f, 0xff, 0xff, 0xff, 0x42];
        let frame = encode_data_frame(header, &payload);

        let mut framing = DataFrameFraming::default();
        let mut queue: VecDeque<u8> = frame.iter().copied().collect();
        let mut delivered = 0_usize;

        while let Some(byte) = queue.pop_front() {
            assert_eq!(
                framing.peek_total_len(
                    delivered,
                    &VecDeque::from_iter(std::iter::once(byte).chain(queue.iter().copied()))
                ),
                Some(frame.len()),
                "total length must stay latched at delivered={delivered}"
            );
            framing.observe_byte(delivered, byte);
            delivered += 1;
        }
        assert_eq!(
            framing,
            DataFrameFraming::KnownTotal {
                total_len: frame.len()
            }
        );

        let mut huge = DataFrameFraming::default();
        for (i, b) in u32::MAX.to_be_bytes().into_iter().enumerate() {
            huge.observe_byte(i, b);
        }
        assert_eq!(huge.peek_total_len(4, &VecDeque::new()), None);
        if let Some(expected_offset) = 4_usize.checked_add(usize::try_from(u32::MAX).unwrap_or(0)) {
            assert_eq!(
                huge,
                DataFrameFraming::PayloadLen {
                    payload_len_offset: expected_offset,
                    bytes: [0; 4],
                    len: 0,
                }
            );
        } else {
            assert_eq!(huge, DataFrameFraming::Overflow);
        }
        assert_eq!(
            DataFrameFraming::Overflow.peek_total_len(0, &VecDeque::new()),
            None
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn data_frame_chunked_tracking_and_boundaries() {
        let header0 = br#"{"kind":"data","stream":"s0","pad":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#;
        let header1 = br#"{"kind":"data","stream":"s1","pad":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}"#;
        // Payload starts with bytes that would look like tiny/huge lengths if re-parsed mid-frame.
        let payload0: Vec<u8> = (0_u8..48).map(|i| i.wrapping_mul(17)).collect();
        let payload1: Vec<u8> = (0_u8..40)
            .map(|i| 0xff_u8.wrapping_sub(i.wrapping_mul(7)))
            .collect();
        let frame0 = encode_data_frame(header0, &payload0);
        let frame1 = encode_data_frame(header1, &payload1);
        let mut combined = frame0.clone();
        combined.extend_from_slice(&frame1);

        for max_bytes in [1_usize, 7_usize] {
            let plan = FaultPlan::new().with_fault(Fault::Chunking { max_bytes });
            let network = SimNetwork::new(0x2640_d001, plan);
            let path = PathBuf::from("/sim/data-chunked");
            let server_rx = register_read_all_endpoint(&network, &path);

            let (mut client, _closer) = network.dial(&path, None).expect("dial data link");
            client
                .write_all(&combined)
                .await
                .expect("write back-to-back data frames");
            client.shutdown().await.expect("shutdown data writer");

            let received = tokio::time::timeout(Duration::from_secs(5), server_rx)
                .await
                .expect("wait for server data")
                .expect("server task completed");
            assert_eq!(
                received, combined,
                "byte mismatch for max_bytes={max_bytes}"
            );

            let completed: Vec<u64> = network
                .trace()
                .into_iter()
                .filter(|entry| {
                    entry.dir == Direction::ClientToServer
                        && entry.action == TraceAction::FrameComplete
                })
                .map(|entry| {
                    assert_eq!(entry.frame_label, "data_frame");
                    entry.frame_index
                })
                .collect();
            assert_eq!(
                completed,
                vec![0, 1],
                "expected exact FrameComplete entries for max_bytes={max_bytes}"
            );
        }

        // Combining Chunking with Cut(MidFrame) on frame 1 must finish frame 0 and cut frame 1.
        let plan = FaultPlan::new()
            .with_fault(Fault::Chunking { max_bytes: 7 })
            .with_fault(Fault::Cut {
                link: 0,
                dir: Direction::ClientToServer,
                frame_index: 1,
                offset: CutOffset::MidFrame,
                mode: CutMode::Eof,
            });
        let network = SimNetwork::new(0x2640_d002, plan);
        let path = PathBuf::from("/sim/data-cut");
        let server_rx = register_read_all_endpoint(&network, &path);

        let (mut client, _closer) = network.dial(&path, None).expect("dial data cut link");
        client
            .write_all(&combined)
            .await
            .expect("write back-to-back data frames");
        let received = tokio::time::timeout(Duration::from_secs(5), server_rx)
            .await
            .expect("wait for cut data")
            .expect("server task completed");
        let expected_len = frame0.len() + (frame1.len() / 2).max(1);
        assert_eq!(received.len(), expected_len);
        assert_eq!(&*received, &combined[..expected_len]);

        let trace = network.trace();
        assert!(trace.iter().any(|e| {
            e.frame_index == 0
                && e.frame_label == "data_frame"
                && e.action == TraceAction::FrameComplete
        }));
        assert!(trace.iter().any(|e| {
            e.frame_index == 1 && e.action == TraceAction::Cut { mode: CutMode::Eof }
        }));
        tokio::time::timeout(Duration::from_secs(5), network.wait_closed(0))
            .await
            .expect("cut link must close");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn candidate_scheduling_advances_client_under_continuous_server_output() {
        let mut saw_initial_s2c_pick = false;
        for seed in 0x2640_1000_u64..0x2640_1010_u64 {
            let plan = FaultPlan::new().with_fault(Fault::Chunking { max_bytes: 1 });
            let state = Arc::new(NetworkState {
                inner: Mutex::new(NetworkInner {
                    seed,
                    plan,
                    next_link_id: 1,
                    endpoints: BTreeMap::new(),
                    links: Vec::new(),
                    trace: Vec::new(),
                    released_pauses: Vec::new(),
                    released_partitions: Vec::new(),
                }),
                wake_driver: Notify::new(),
                wake_observer: Notify::new(),
            });
            let link = Arc::new(LinkState {
                link_id: 0,
                network: Arc::downgrade(&state),
                inner: Mutex::new(LinkInner {
                    protocol: LinkProtocol::Control,
                    pipes: [
                        PipeState::new(DEFAULT_LINK_CAPACITY),
                        PipeState::new(DEFAULT_LINK_CAPACITY),
                    ],
                    closed: false,
                }),
            });
            lock(&state.inner)
                .links
                .push((PathBuf::from("/sim/sched"), Arc::clone(&link)));

            let c2s_line = b"{}\n";
            let s2c_line = b"{\"e\":1}\n";
            let mut link_inner = lock(&link.inner);
            link_inner.pipes[Direction::ClientToServer.index()]
                .tx_buf
                .extend(c2s_line);
            link_inner.pipes[Direction::ServerToClient.index()]
                .tx_buf
                .extend(s2c_line);
            drop(link_inner);

            let cands = collect_candidates(&[Arc::clone(&link)], &FaultPlan::new(), &[]);
            assert_eq!(cands.len(), 2);
            if usize::try_from(candidate_selection_hash(seed, &cands)).unwrap_or(0) % 2 == 1 {
                saw_initial_s2c_pick = true;
            }

            let mut c2s_completed_at = None;
            let mut steps = 0_usize;
            while steps < 64 {
                assert!(step_once(&state), "step_once stalled at step {steps}");
                steps += 1;
                // Keep ServerToClient continuously populated.
                let mut link_inner = lock(&link.inner);
                let s2c = &mut link_inner.pipes[Direction::ServerToClient.index()];
                if s2c.tx_buf.len() < 32 {
                    s2c.tx_buf.extend(s2c_line);
                }
                if link_inner.pipes[Direction::ClientToServer.index()].frame_index == 1 {
                    c2s_completed_at = Some(steps);
                    break;
                }
            }
            assert!(
                c2s_completed_at.is_some(),
                "ClientToServer starved under continuous ServerToClient output for seed=0x{seed:x}"
            );
        }
        assert!(
            saw_initial_s2c_pick,
            "test seed range must cover initial ServerToClient pick"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stalled_mid_frame_candidate_does_not_starve_other_ready_pipe() {
        for seed in 0x2640_2000_u64..0x2640_2008_u64 {
            let plan = FaultPlan::new()
                .with_fault(Fault::Chunking { max_bytes: 2 })
                .with_fault(Fault::Pause {
                    link: 0,
                    dir: Direction::ClientToServer,
                    frame_index: 0,
                    offset: CutOffset::MidFrame,
                });
            let network = SimNetwork::new(seed, plan);
            let path = PathBuf::from("/sim/no-starve");
            let (server_tx, server_rx) = oneshot::channel();
            let server_slot = Arc::new(Mutex::new(Some(server_tx)));
            network.register_endpoint(
                path.clone(),
                Arc::new(move |mut server| {
                    let slot = Arc::clone(&server_slot);
                    tokio::spawn(async move {
                        let line = b"{\"ok\":true}\n";
                        server.write_all(line).await.expect("write s2c frame");
                        if let Some(done) = lock(&slot).take() {
                            let _ = done.send(());
                        }
                        // Keep server alive until client finishes reading.
                        let mut scratch = [0_u8; 32];
                        let _ = server.read(&mut scratch).await;
                    });
                }),
            );

            let (mut client, _closer) = network.dial(&path, None).expect("dial no-starve link");
            // Partial control frame (< capacity, no '\n') stalls ClientToServer awaiting MidFrame bytes.
            client
                .write_all(b"{\"partial\":")
                .await
                .expect("write partial c2s frame");
            tokio::time::timeout(Duration::from_secs(5), server_rx)
                .await
                .expect("server write timed out")
                .expect("server task completed");

            let mut received = vec![0_u8; 12];
            tokio::time::timeout(Duration::from_secs(5), client.read_exact(&mut received))
                .await
                .expect("s2c starved behind stalled c2s MidFrame candidate")
                .expect("read s2c line");
            assert_eq!(&received, b"{\"ok\":true}\n");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mid_frame_writer_drop_resolves_cut_pause_and_eof() {
        let partial = b"{\"partial\":1234";

        // Cut(MidFrame, Eof) on dropped partial writer.
        let plan = FaultPlan::new().with_fault(Fault::Cut {
            link: 0,
            dir: Direction::ClientToServer,
            frame_index: 0,
            offset: CutOffset::MidFrame,
            mode: CutMode::Eof,
        });
        let network = SimNetwork::new(0x2640_3001, plan);
        let path = PathBuf::from("/sim/drop-cut-mid");
        let rx = register_read_all_endpoint(&network, &path);
        let (mut client, _closer) = network.dial(&path, None).expect("dial");
        client.write_all(partial).await.expect("write partial");
        drop(client);
        let got = tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .expect("cut-mid wait")
            .expect("server done");
        assert_eq!(got, &partial[..(partial.len() / 2).max(1)]);
        tokio::time::timeout(Duration::from_secs(5), network.wait_closed(0))
            .await
            .expect("wait_closed after mid-frame cut");

        // Cut(Bytes(100), Eof) clamps to frame_len - 1 on dropped partial writer.
        let plan = FaultPlan::new().with_fault(Fault::Cut {
            link: 0,
            dir: Direction::ClientToServer,
            frame_index: 0,
            offset: CutOffset::Bytes(100),
            mode: CutMode::Eof,
        });
        let network = SimNetwork::new(0x2640_3002, plan);
        let rx = register_read_all_endpoint(&network, &path);
        let (mut client, _closer) = network.dial(&path, None).expect("dial");
        client.write_all(partial).await.expect("write partial");
        drop(client);
        let got = tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .expect("cut-bytes wait")
            .expect("server done");
        assert_eq!(got, &partial[..partial.len() - 1]);
        tokio::time::timeout(Duration::from_secs(5), network.wait_closed(0))
            .await
            .expect("wait_closed after clamped byte cut");

        // Pause(MidFrame) on dropped partial writer resolves, then drains remaining bytes + EOF.
        let plan = FaultPlan::new().with_fault(Fault::Pause {
            link: 0,
            dir: Direction::ClientToServer,
            frame_index: 0,
            offset: CutOffset::MidFrame,
        });
        let network = SimNetwork::new(0x2640_3003, plan);
        let rx = register_read_all_endpoint(&network, &path);
        let (mut client, _closer) = network.dial(&path, None).expect("dial");
        client.write_all(partial).await.expect("write partial");
        drop(client);
        tokio::time::timeout(
            Duration::from_secs(5),
            network.wait_paused_and_drained(0, Direction::ClientToServer, 0),
        )
        .await
        .expect("pause must resolve on tx_eof");
        network.release_pause(0, Direction::ClientToServer, 0);
        let got = tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .expect("pause drain wait")
            .expect("server done");
        assert_eq!(got, partial);
        tokio::time::timeout(Duration::from_secs(5), network.wait_closed(0))
            .await
            .expect("wait_closed after pause release and EOF");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wait_closed_completes_on_clean_eof() {
        let network = SimNetwork::new(0x2640_4001, FaultPlan::new());
        let path = PathBuf::from("/sim/clean-eof");
        let (tx, rx) = oneshot::channel();
        let slot = Arc::new(Mutex::new(Some(tx)));
        network.register_endpoint(
            path.clone(),
            Arc::new(move |mut server| {
                let slot = Arc::clone(&slot);
                tokio::spawn(async move {
                    let got = read_all_with_timeout(&mut server).await.expect("read c2s");
                    assert_eq!(got, b"{\"ping\":1}\n");
                    server
                        .write_all(b"{\"pong\":1}\n")
                        .await
                        .expect("write s2c");
                    drop(server);
                    if let Some(done) = lock(&slot).take() {
                        let _ = done.send(());
                    }
                });
            }),
        );
        let (mut client, _closer) = network.dial(&path, None).expect("dial");
        client
            .write_all(b"{\"ping\":1}\n")
            .await
            .expect("write c2s");
        client.shutdown().await.expect("shutdown c2s");
        let reply = read_all_with_timeout(&mut client).await.expect("read s2c");
        assert_eq!(reply, b"{\"pong\":1}\n");
        drop(client);
        tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .expect("server finished")
            .expect("server ok");
        tokio::time::timeout(Duration::from_secs(5), network.wait_closed(0))
            .await
            .expect("wait_closed must resolve on clean EOF");
    }
}
