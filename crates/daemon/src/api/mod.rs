//! Control server (local Unix socket + overlay TCP).
//!
//! Binds the control socket with owner-private permissions, recovers from a
//! stale socket left by a previous run, and serves newline-delimited JSON
//! requests using the shared `protocol` crate. Each connection is handled on its
//! own Tokio task, tracked by a [`ConnectionTasks`] of its transport, so one
//! client cannot stall another, a panicking handler cannot take down the daemon
//! (per `docs/architecture.md` "Concurrency and supervision"), and the
//! connections stop with the daemon.
//!
//! The same connection-serving code drives two transports: the local
//! [`ControlServer`] over a Unix socket and the [`RemoteServer`] over an overlay
//! TCP listener (milestone 11). Everything below the accept loop is generic over
//! any `AsyncRead + AsyncWrite` stream, so the protocol and attach semantics are
//! identical across transports.
//!
//! The server handles `daemon.health` (milestone 2), the `session.*` lifecycle
//! methods (milestone 3), and `host.inspect` (milestone 11), and a `subscribe`
//! request turns the connection into a one-way stream of session lifecycle
//! events. Unknown methods receive a typed `method_not_found` error (the contract
//! for later milestones is already in the `protocol` crate).
//!
//! Attach streaming uses a separate connection: the first line carries an attach
//! prelude, then the connection switches from newline JSON to raw PTY bytes.

mod audit;
mod connections;
mod handler;
mod handover_stream;
mod hangup;
mod keepalive;
mod nodelay;

pub use self::connections::ConnectionTasks;
use self::connections::{Connection, ConnectionState};
use self::hangup::{ClientTransport, HangupWatch};
use crate::session::MOVE_STREAM_PREFIX;

use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use futures::{FutureExt as _, SinkExt, StreamExt};
use pohunek_worker_protocol::{
    read_frame, write_frame, ControlCode, ControlError, DataFrame, FrameHeader, FrameKind, WriteId,
};
use protocol::{
    method, negotiate, ErrorClass, Event, ProtocolError, ProtocolVersion, ProtocolVersionRange,
    Request, Response, MAX_CONTROL_LINE_BYTES, SUPPORTED_PROTOCOL_VERSIONS,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::sync::broadcast;
use tokio_util::codec::{Framed, LinesCodec, LinesCodecError};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use overlay::OverlayTransport;
use pohunek_platform::filesystem::{
    EntryIdentity, EntryKind, FsError, MoveOutcome, StageOutcome, TrustedDir,
};
use pohunek_platform::paths::{
    validate_staged_socket_path, Platform, SocketKind, STAGED_SOCKET_PREFIX,
};

use crate::error::DaemonError;
use crate::governance::HostGovernanceService;
use crate::session::{ControlPeer, RedeemedAttach, RedeemedRuntime, SessionRegistry};

use handler::ControlLine;
#[cfg(not(test))]
use handler::Dispatch;
#[cfg(test)]
pub(crate) use handler::{dispatch_line, Dispatch};
pub use handler::{handle_request, ControlTransport, DaemonState, HealthInfo, OverlaySource};

/// Directory mode for the runtime dir: owner rwx only (`0700`).
///
/// The runtime dir holds the control socket and the daemon's local state.
/// Granting any group or other access would let a second local user reach
/// into the directory to connect to the control plane or read daemon state,
/// so it is restricted to the owning user. This is the outer access-control
/// boundary that backs the per-socket mode below.
const DIR_MODE: u32 = 0o700;
/// Socket mode: owner rw only (`0600`).
///
/// Anyone able to open the control socket can drive the daemon (create and
/// attach sessions, inspect the host). There is no further authentication on
/// the local transport, so the file mode *is* the access-control boundary:
/// limiting read/write to the owner keeps other local users off the control
/// plane.
const SOCKET_MODE: u32 = 0o600;
/// The bound control server, ready to accept connections.
#[derive(Debug)]
pub struct ControlServer {
    listener: UnixListener,
    socket_path: PathBuf,
    socket_dir: TrustedDir,
    socket_name: OsString,
    socket_identity: EntryIdentity,
    state: DaemonState,
}

struct PendingSocket<'a> {
    directory: &'a TrustedDir,
    name: OsString,
    identity: EntryIdentity,
    armed: bool,
}

impl<'a> PendingSocket<'a> {
    fn new(directory: &'a TrustedDir, name: OsString, identity: EntryIdentity) -> Self {
        Self {
            directory,
            name,
            identity,
            armed: true,
        }
    }

    fn published_as(&mut self, name: &OsStr) {
        self.name = name.to_os_string();
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingSocket<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = remove_expected_socket(self.directory, &self.name, self.identity);
        }
    }
}

impl ControlServer {
    /// Bind the control socket at `socket_path` with a validated overlay registry
    /// and the [`OverlaySource`] that registry was built from.
    ///
    /// The parent directory is created (mode `0700`) if missing. If a socket
    /// file already exists, it is probed: a live daemon there is a hard error
    /// (the single-instance lock should have caught this first), while a stale
    /// socket (nothing listening) is removed and rebound (stale-socket recovery,
    /// per the plan's milestone 2).
    ///
    /// # Errors
    ///
    /// Returns [`DaemonError`] on directory, permission, probe, or bind failure.
    pub async fn bind(
        socket_path: &Path,
        health: HealthInfo,
        governance: Arc<HostGovernanceService>,
        registry: pohunek_client::OverlayRegistry,
        overlay_source: crate::api::OverlaySource,
    ) -> Result<Self, DaemonError> {
        Self::bind_with_state(
            socket_path,
            DaemonState::new(
                health,
                SessionRegistry::default(),
                governance,
                registry,
                overlay_source,
            ),
        )
        .await
    }

    /// Bind the control socket with explicit shared daemon state.
    pub async fn bind_with_state(
        socket_path: &Path,
        state: DaemonState,
    ) -> Result<Self, DaemonError> {
        let platform = Platform::current().map_err(DaemonError::Paths)?;
        validate_staged_socket_path(socket_path, platform, SocketKind::Daemon)
            .map_err(DaemonError::Paths)?;
        let dir = socket_path.parent().ok_or_else(|| DaemonError::Socket {
            path: socket_path.to_path_buf(),
            source: io::Error::new(
                io::ErrorKind::InvalidInput,
                "socket path has no parent directory",
            ),
        })?;
        let socket_name = socket_path
            .file_name()
            .ok_or_else(|| DaemonError::Socket {
                path: socket_path.to_path_buf(),
                source: io::Error::new(io::ErrorKind::InvalidInput, "socket has no filename"),
            })?
            .to_os_string();

        let socket_dir = TrustedDir::open_or_create_absolute(dir, DIR_MODE)?;
        recover_stale_socket(&socket_dir, &socket_name, socket_path).await?;

        let (bind_name, std_listener, socket_identity) =
            socket_dir.bind_unix_listener_staged(STAGED_SOCKET_PREFIX, SOCKET_MODE)?;
        let mut pending = PendingSocket::new(&socket_dir, bind_name.clone(), socket_identity);
        let bind_path = dir.join(&bind_name);
        std_listener
            .set_nonblocking(true)
            .map_err(|source| DaemonError::Socket {
                path: bind_path.clone(),
                source,
            })?;
        let listener =
            UnixListener::from_std(std_listener).map_err(|source| DaemonError::Socket {
                path: bind_path.clone(),
                source,
            })?;
        match socket_dir.move_no_replace(&bind_name, &socket_dir, &socket_name) {
            Ok(MoveOutcome::Moved) => pending.published_as(&socket_name),
            Err(error @ FsError::CommittedDurabilityUncertain { .. }) => {
                pending.published_as(&socket_name);
                return Err(error.into());
            }
            Err(error) => return Err(error.into()),
            Ok(MoveOutcome::DestinationExists) => {
                drop(listener);
                return Err(DaemonError::Socket {
                    path: socket_path.to_path_buf(),
                    source: io::Error::new(
                        io::ErrorKind::AddrInUse,
                        "daemon socket destination became occupied while binding",
                    ),
                });
            }
            Ok(_) => {
                return Err(DaemonError::Socket {
                    path: socket_path.to_path_buf(),
                    source: io::Error::new(
                        io::ErrorKind::Unsupported,
                        "unsupported socket activation outcome",
                    ),
                });
            }
        }
        if socket_dir.entry_identity_with_mode(&socket_name, EntryKind::Socket, SOCKET_MODE)?
            != Some(socket_identity)
        {
            drop(listener);
            return Err(DaemonError::Socket {
                path: socket_path.to_path_buf(),
                source: io::Error::other("activated daemon socket identity changed"),
            });
        }
        pending.disarm();
        drop(pending);

        info!(socket = %socket_path.display(), "control socket bound");
        Ok(Self {
            listener,
            socket_path: socket_path.to_path_buf(),
            socket_dir,
            socket_name,
            socket_identity,
            state: state.with_transport(ControlTransport::Local),
        })
    }

    /// The bound socket path.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Run the accept loop until `shutdown` resolves.
    ///
    /// Each accepted connection is served on a task of `connections`. The loop
    /// itself never returns an error for a single bad connection; transient
    /// accept errors are logged and the loop continues.
    pub async fn serve(
        self,
        connections: ConnectionTasks,
        shutdown: impl std::future::Future<Output = ()>,
    ) {
        tokio::pin!(shutdown);
        let state = self.state.clone();
        loop {
            tokio::select! {
                () = &mut shutdown => {
                    info!("shutdown signal received; stopping accept loop");
                    break;
                }
                accepted = self.listener.accept() => {
                    match accepted {
                        Ok((stream, _addr)) => {
                            let state = state.clone();
                            connections.spawn(None, |connection| async move {
                                // The peer is read from the accepted socket before any request
                                // byte is parsed, so it names the process that connected.
                                let peer = ControlPeer::capture(&stream).map(Arc::new);
                                let state = state.with_control_peer(peer);
                                if let Err(err) =
                                    Box::pin(serve_connection(stream, state, connection)).await
                                {
                                    warn!(error = %err, "control connection ended with error");
                                }
                            });
                        }
                        Err(err) => {
                            // A failed accept is transient (e.g. fd limit); log
                            // and keep serving rather than crashing the daemon.
                            error!(error = %err, "accept failed");
                        }
                    }
                }
            }
        }
        // Best-effort cleanup so the next start does not need stale-socket
        // recovery. A failure here is non-fatal.
        if let Err(err) =
            remove_expected_socket(&self.socket_dir, &self.socket_name, self.socket_identity)
        {
            warn!(error = %err, socket = %self.socket_path.display(), "failed to remove socket on shutdown");
        }
    }
}

/// A listening socket produced by the opener passed to [`RemoteServer::bind_with`].
///
/// The constructor records how much [`RemoteServer::bind_with`] may trust the
/// socket's address.
#[derive(Debug)]
pub struct OpenedListener {
    listener: TcpListener,
    verify: bool,
}

impl OpenedListener {
    /// Wrap a socket the OS bound for exactly the requested address.
    ///
    /// The address is not compared again: the kernel (or a libc-level test
    /// interposer standing in for an overlay interface) owns the mapping from
    /// the requested address to the bound one.
    #[must_use]
    pub fn os_bound(listener: TcpListener) -> Self {
        Self {
            listener,
            verify: false,
        }
    }

    /// Wrap a socket the caller bound earlier.
    ///
    /// [`RemoteServer::bind_with`] requires its local address to equal the
    /// validated address exactly and rejects it otherwise.
    #[must_use]
    pub fn held(listener: TcpListener) -> Self {
        Self {
            listener,
            verify: true,
        }
    }
}

/// The bound remote (overlay TCP) control server, ready to accept connections.
///
/// Identical protocol and attach semantics to [`ControlServer`]; only the
/// transport differs. Binding is gated by [`OverlayTransport::validate_bind_addr`]
/// so the daemon never exposes the control port on a non-overlay interface.
#[derive(Debug)]
pub struct RemoteServer {
    listener: TcpListener,
    local_addr: SocketAddr,
    state: DaemonState,
}

impl RemoteServer {
    /// Bind a TCP control listener at `addr`.
    ///
    /// FAILS CLOSED: `addr.ip()` must be a unicast address, inside the overlay's
    /// trusted range ([`OverlayTransport::validate_bind_addr`]) and equal to the
    /// overlay's current [`OverlayTransport::listener_addr`] **before** the
    /// socket is opened, so an invalid or non-member address never reaches the
    /// OS bind. This is the authoritative gate that keeps the control port off
    /// public, RFC1918, and loopback interfaces.
    ///
    /// # Errors
    ///
    /// Returns [`DaemonError::OverlayBind`] when the address is not a valid
    /// member of the overlay's range or differs from its current listener
    /// address, or [`DaemonError::Socket`] on bind failure.
    pub async fn bind(
        addr: SocketAddr,
        state: DaemonState,
        transport: &dyn OverlayTransport,
    ) -> Result<Self, DaemonError> {
        Self::bind_with(addr, state, transport, |addr| async move {
            TcpListener::bind(addr).await.map(OpenedListener::os_bound)
        })
        .await
    }

    /// Bind a TCP control listener at `addr` using a caller-supplied socket opener.
    ///
    /// Runs the same fail-closed overlay validation as [`bind`](Self::bind)
    /// before `open` is called, so the opener only ever sees validated
    /// addresses. `open` supplies the listening socket for that address, which
    /// lets a caller that already holds a bound socket hand it over instead of
    /// releasing and re-binding the port. An [`OpenedListener::held`] listener
    /// must be bound to exactly `addr` (IP and port); any other socket is
    /// dropped unserved so the control port cannot leave the validated overlay
    /// address. An [`OpenedListener::os_bound`] listener comes straight from
    /// the OS bind of `addr` and is trusted to match it.
    ///
    /// # Errors
    ///
    /// Returns [`DaemonError::OverlayBind`] when the address is not a valid
    /// member of the overlay's range, differs from the overlay's current
    /// listener address, or when `open` returns a listener bound
    /// to a different address or port, or [`DaemonError::Socket`] when `open`
    /// fails or the listener's local address cannot be read.
    pub async fn bind_with<F, Fut>(
        addr: SocketAddr,
        state: DaemonState,
        transport: &dyn OverlayTransport,
        open: F,
    ) -> Result<Self, DaemonError>
    where
        F: FnOnce(SocketAddr) -> Fut,
        Fut: std::future::Future<Output = std::io::Result<OpenedListener>>,
    {
        if let Some(category) = forbidden_bind_category(addr.ip()) {
            return Err(DaemonError::OverlayBind {
                addr: addr.ip(),
                reason: format!("{category} addresses are never valid for the remote listener"),
            });
        }
        if let Err(err) = transport.validate_bind_addr(addr.ip()) {
            return Err(DaemonError::OverlayBind {
                addr: addr.ip(),
                reason: err.to_string(),
            });
        }
        // The provider's range check cannot tell this host's address from any
        // other member of a shared range, so the address must also be the one
        // the provider reports now. A state change between the caller's query
        // and this bind is refused here and retried by the caller.
        match transport.listener_addr().await {
            Ok(current) if current == addr.ip() => {}
            Ok(current) => {
                return Err(DaemonError::OverlayBind {
                    addr: addr.ip(),
                    reason: format!(
                        "the overlay now reports {current} as its listener address, not {}",
                        addr.ip()
                    ),
                });
            }
            Err(err) => {
                return Err(DaemonError::OverlayBind {
                    addr: addr.ip(),
                    reason: format!("the overlay reports no listener address: {err}"),
                });
            }
        }

        let OpenedListener { listener, verify } =
            open(addr).await.map_err(|source| DaemonError::Socket {
                path: PathBuf::from(addr.to_string()),
                source,
            })?;
        let local_addr = listener
            .local_addr()
            .map_err(|source| DaemonError::Socket {
                path: PathBuf::from(addr.to_string()),
                source,
            })?;

        if verify && local_addr != addr {
            return Err(DaemonError::OverlayBind {
                addr: local_addr.ip(),
                reason: format!(
                    "opener returned a listener bound to {local_addr} instead of the validated {addr}"
                ),
            });
        }

        info!(addr = %local_addr, "remote control listener bound");
        Ok(Self {
            listener,
            local_addr,
            state: state.with_transport(ControlTransport::Remote),
        })
    }

    /// Wrap an already-bound listener WITHOUT overlay validation.
    ///
    /// For tests and internal use only: the loopback-TCP stand-in in CI binds
    /// `127.0.0.1:0` and wraps it here, which the production [`bind`](Self::bind)
    /// path would (correctly) refuse. Production code must use
    /// [`bind`](Self::bind) so the fail-closed validation runs.
    #[must_use]
    pub fn from_listener(listener: TcpListener, state: DaemonState) -> Self {
        // local_addr() on an already-bound listener is infallible in practice;
        // fall back to the unspecified address rather than panicking if the OS
        // ever surprises us, so a test helper cannot bring down the process.
        let local_addr = listener.local_addr().unwrap_or_else(|err| {
            warn!(error = %err, "remote listener local_addr unavailable; reporting 0.0.0.0:0");
            SocketAddr::from(([0, 0, 0, 0], 0))
        });
        Self {
            listener,
            local_addr,
            state: state.with_transport(ControlTransport::Remote),
        }
    }

    /// The bound local address.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Run the accept loop until `shutdown` resolves.
    ///
    /// Each accepted connection is served on a task of `connections` via the same
    /// [`serve_connection`] used by the Unix server. The loop never returns an
    /// error for a single bad connection; transient accept errors are logged and
    /// the loop continues. The peer address is logged at info on each accept.
    /// Each accepted connection gets the TCP keepalive of
    /// [`SessionRegistry::remote_keepalive`](crate::session::SessionRegistry::remote_keepalive),
    /// so a peer that vanishes without closing the connection fails its read
    /// and releases the slot of an in-flight wait. Each connection also gets
    /// `TCP_NODELAY`, so small replies leave without waiting for the previous
    /// ACK (Nagle would space them into RTT-sized bursts on a real link).
    pub async fn serve(
        self,
        connections: ConnectionTasks,
        shutdown: impl std::future::Future<Output = ()>,
    ) {
        tokio::pin!(shutdown);
        let state = self.state.clone();
        let keepalive = state.sessions.remote_keepalive();
        loop {
            tokio::select! {
                () = &mut shutdown => {
                    info!("shutdown signal received; stopping remote accept loop");
                    break;
                }
                accepted = self.listener.accept() => {
                    match accepted {
                        Ok((stream, peer)) => {
                            info!(peer = %peer, "remote control connection accepted");
                            keepalive::apply(&stream, peer, keepalive);
                            nodelay::apply(&stream, peer);
                            let state = state.clone().with_remote_peer(peer);
                            connections.spawn(Some(peer.to_string()), |connection| async move {
                                if let Err(err) =
                                    Box::pin(serve_connection(stream, state, connection)).await
                                {
                                    warn!(error = %err, "remote control connection ended with error");
                                }
                            });
                        }
                        Err(err) => {
                            // A failed accept is transient (e.g. fd limit); log
                            // and keep serving rather than crashing the daemon.
                            error!(error = %err, "remote accept failed");
                        }
                    }
                }
            }
        }
    }
}

/// Methods whose in-flight request is cancelled when the client hangs up.
///
/// Each one is a read-only wait that can hold a waiter slot until its bounded
/// timeout: an observation slot for `session.wait` and `session.output`, turn
/// slots for `session.wait_turn`. Every slot is an RAII permit owned by the
/// request future, so dropping the future on hangup releases it at once and
/// changes no session state. A method that mutates state, or one whose permit
/// a spawned task holds, must run to completion and never belongs here;
/// supporting another read-only wait is one more entry in this list.
///
/// `command.run` is the other kind of member: its run is a blocking task that
/// owns its admission until the process group is gone, and dropping the request
/// future sets the run's cancel flag, so a hangup stops the program and frees
/// its slot without leaving state behind.
const CANCEL_ON_HANGUP: &[&str] = &[
    method::SESSION_WAIT,
    method::SESSION_OUTPUT,
    method::SESSION_WAIT_TURN,
    method::SESSION_SEARCH,
    method::SESSION_LOSS_GROUPS,
    method::COMMAND_RUN,
];

/// Serves every connection to a loopback listener as `state`, until `stop` is
/// cancelled: for scenarios that need a real stream.
#[cfg(test)]
pub(crate) async fn serve_loopback(
    state: DaemonState,
    stop: &CancellationToken,
) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind loopback");
    let address = listener.local_addr().expect("local address");
    let connections = ConnectionTasks::new("test", stop);
    let stop = stop.clone();
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                () = stop.cancelled() => break,
                accepted = listener.accept() => accepted,
            };
            let Ok((stream, _peer)) = accepted else { break };
            let state = state.clone();
            connections.spawn(None, |connection| async move {
                // A scenario reads the answer lines; the result has no other reader.
                let _served = Box::pin(serve_connection(stream, state, connection)).await;
            });
        }
    });
    address
}

/// Serve one control connection: read newline-delimited JSON requests, dispatch
/// each, and write back one response line per request.
///
/// Generic over the underlying stream so the same logic serves a local Unix
/// connection ([`ControlServer`]) and an overlay TCP connection ([`RemoteServer`])
/// without divergence.
///
/// Requests are answered strictly in order. While a [`CANCEL_ON_HANGUP`] method
/// runs, the read side is watched (see [`dispatch_until_hangup`]): a hangup
/// cancels the wait and ends the connection, and a pipelined line is held and
/// answered after the wait's reply.
///
/// When the daemon starts stopping (the connection's token), an idle connection
/// closes, a request in flight finishes and is answered, and every request line
/// the connection already holds is answered with `daemon_shutting_down` and not
/// dispatched; no line is dispatched after the signal.
///
/// A `subscribe` request is the exception: after its OK ack the connection turns
/// into a one-way stream of session lifecycle events ([`run_event_subscription`])
/// and is consumed there until the client disconnects or the daemon stops.
async fn serve_connection<S>(
    stream: S,
    state: DaemonState,
    connection: Connection,
) -> Result<(), io::Error>
where
    S: AsyncRead + AsyncWrite + ClientTransport + Unpin + Send,
{
    let codec = LinesCodec::new_with_max_length(MAX_CONTROL_LINE_BYTES);
    let mut framed = Framed::new(stream, codec);
    let mut negotiated_version = None;
    let mut pending = None;

    loop {
        if connection.token().is_cancelled() {
            refuse_buffered(&mut framed, pending.take(), negotiated_version).await?;
            return Ok(());
        }
        let line = if let Some(line) = pending.take() {
            line
        } else {
            connection.set_state(ConnectionState::Idle);
            let next = tokio::select! {
                biased;
                () = connection.token().cancelled() => continue,
                next = framed.next() => next,
            };
            match read_control_line(next)? {
                Some(line) => line,
                None => break,
            }
        };

        let control_line = ControlLine::parse(&line);
        let mut watched_request = None;
        if let ControlLine::Request(request) = &control_line {
            if let Some(rejection) = enforce_connection_version(
                request,
                &mut negotiated_version,
                SUPPORTED_PROTOCOL_VERSIONS,
            ) {
                let response = serde_json::to_string(&rejection)
                    .expect("validated response serialization is infallible");
                framed.send(response).await.map_err(codec_to_io)?;
                continue;
            }
            if let (true, Some(version)) = (connection.token().is_cancelled(), negotiated_version) {
                framed
                    .send(shutting_down_reply(request, version))
                    .await
                    .map_err(codec_to_io)?;
                continue;
            }
            connection.set_state(ConnectionState::Request(request.method().to_owned()));
            if CANCEL_ON_HANGUP.contains(&request.method()) {
                watched_request = Some(request);
            }
        }

        let dispatch = handler::dispatch_control_line(&control_line, &state, negotiated_version);
        let dispatch = match watched_request {
            Some(request) => {
                // Boxed: the future holds the whole request dispatch.
                match Box::pin(dispatch_until_hangup(
                    dispatch,
                    &mut framed,
                    &mut pending,
                    (request, connection.token(), negotiated_version),
                ))
                .await?
                {
                    Some(dispatch) => dispatch,
                    None => return Ok(()),
                }
            }
            None => dispatch.await,
        };
        match dispatch {
            Dispatch::Reply(response_line) => {
                framed.send(response_line).await.map_err(codec_to_io)?;
            }
            Dispatch::Subscribe(ack_line, version, heartbeat) => {
                serve_subscription(
                    &mut framed,
                    &state,
                    (ack_line, version, heartbeat),
                    &connection,
                )
                .await?;
                // The connection is consumed by the subscription stream.
                return Ok(());
            }
            Dispatch::Attach(stream_id) if stream_id.starts_with(MOVE_STREAM_PREFIX) => {
                return handover_stream::run(framed, &state, stream_id, &connection).await;
            }
            Dispatch::Attach(stream_id) => {
                let hangup = framed.get_ref().hangup_watch(&stream_id);
                run_attach_connection(
                    framed,
                    state.sessions.clone(),
                    stream_id,
                    (hangup, &connection, audit::Caller::of(&state)),
                )
                .await?;
                return Ok(());
            }
        }
    }
    Ok(())
}

/// Acknowledges a `subscribe` request and streams events on the connection
/// until the client disconnects or the daemon stops.
async fn serve_subscription<S>(
    framed: &mut Framed<S, LinesCodec>,
    state: &DaemonState,
    (ack_line, version, heartbeat): (String, ProtocolVersion, Option<std::time::Duration>),
    connection: &Connection,
) -> Result<(), io::Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // Subscribe BEFORE sending the ack so no event emitted between the ack and
    // the recv loop is missed.
    let mut session_events = state.sessions.subscribe();
    let (_notification_sender, mut notification_events) =
        if let Some(notifications) = &state.notifications {
            (None, notifications.subscribe())
        } else {
            let (sender, receiver) = broadcast::channel(1);
            (Some(sender), receiver)
        };
    framed.send(ack_line).await.map_err(codec_to_io)?;
    connection.set_state(ConnectionState::Subscription);
    run_event_subscription(
        framed,
        (&mut session_events, &mut notification_events),
        version,
        heartbeat,
        connection.token(),
    )
    .await
}

/// The most request lines [`refuse_buffered`] answers after the stop signal.
/// The cap bounds how many buffered lines are read and refused, so a client that
/// floods the socket cannot keep the connection open; no real client pipelines
/// more than a handful of requests, and 64 is far above that.
const MAX_REFUSED_LINES: usize = 64;

/// The reply to a request that arrives, or is still waiting, once the daemon is
/// stopping: a definite "did not complete" in the connection's protocol version.
fn shutting_down_reply(request: &Request, version: ProtocolVersion) -> String {
    let error = ProtocolError::new(
        ErrorClass::Daemon,
        "daemon_shutting_down",
        "the daemon is shutting down",
        None,
    );
    let response = Response::err(version, request.id(), error)
        .expect("deserialized request ids satisfy response validation");
    handler::serialize_response(&response)
}

/// Answers every request line the connection already holds, `pending` first and
/// then the lines its codec buffered, with `daemon_shutting_down`. Nothing is
/// awaited from the peer, and no line is dispatched.
async fn refuse_buffered<S>(
    framed: &mut Framed<S, LinesCodec>,
    pending: Option<String>,
    version: Option<ProtocolVersion>,
) -> Result<(), io::Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut lines: Vec<String> = pending.into_iter().collect();
    while lines.len() < MAX_REFUSED_LINES {
        let Some(Some(Ok(line))) = framed.next().now_or_never() else {
            break;
        };
        lines.push(line);
    }
    for line in lines {
        let ControlLine::Request(request) = ControlLine::parse(&line) else {
            continue;
        };
        let version = version
            .or_else(|| negotiate(request.version_range(), SUPPORTED_PROTOCOL_VERSIONS).ok());
        if let Some(version) = version {
            framed
                .send(shutting_down_reply(&request, version))
                .await
                .map_err(codec_to_io)?;
        }
    }
    Ok(())
}

/// Names the address category that is never a remote listener address:
/// unspecified, loopback, link-local, multicast or the IPv4 broadcast.
fn forbidden_bind_category(ip: std::net::IpAddr) -> Option<&'static str> {
    use std::net::IpAddr;
    // An IPv4-mapped IPv6 address binds as the IPv4 address it wraps.
    let ip = ip.to_canonical();
    if ip.is_unspecified() {
        Some("unspecified")
    } else if ip.is_loopback() {
        Some("loopback")
    } else if ip.is_multicast() {
        Some("multicast")
    } else {
        match ip {
            IpAddr::V4(v4) if v4.is_link_local() => Some("link-local"),
            IpAddr::V4(v4) if v4.is_broadcast() => Some("broadcast"),
            IpAddr::V6(v6) if (v6.segments()[0] & 0xffc0) == 0xfe80 => Some("link-local"),
            _ => None,
        }
    }
}

/// Maps one read from the control codec to the next request line.
///
/// `None` ends the connection: the client closed its side, or sent a line
/// longer than [`MAX_CONTROL_LINE_BYTES`], which is logged.
///
/// # Errors
///
/// Returns the transport error of a failed read.
fn read_control_line(
    item: Option<Result<String, LinesCodecError>>,
) -> Result<Option<String>, io::Error> {
    match item {
        Some(Ok(line)) => Ok(Some(line)),
        None => Ok(None),
        Some(Err(LinesCodecError::MaxLineLengthExceeded)) => {
            warn!("control line exceeded max length; closing connection");
            Ok(None)
        }
        Some(Err(LinesCodecError::Io(err))) => Err(err),
    }
}

/// Awaits `dispatch` for `request` while watching the read side of `framed`.
///
/// When the read side ends first (EOF, an over-long line, or a read error),
/// `dispatch` is dropped, which releases the waiter slot it holds, and `None`
/// tells the caller to end the connection without a reply. A client that
/// closes only its write side is treated the same way, because EOF on the
/// control socket is the only hangup signal the daemon gets.
///
/// A complete line that arrives while `dispatch` runs is stored in `pending`
/// for the caller to answer after this reply, so pipelined requests keep
/// their order. The read side then stays unpolled until `dispatch`
/// finishes: holding at most one line bounds the look-ahead to
/// [`MAX_CONTROL_LINE_BYTES`], and bytes behind that line, such as raw attach
/// input after an attach prelude, stay unread in the codec buffer. A hangup
/// after a pipelined line is therefore noticed only when the wait ends.
///
/// Dropping `framed.next()` when `dispatch` wins is cancel-safe: the codec
/// keeps every byte it has read in its own buffer.
///
/// When `stopping` is cancelled first, `dispatch` is dropped like on a hangup
/// and the reply is `daemon_shutting_down`. Every method of
/// [`CANCEL_ON_HANGUP`] is safe to drop, which is why only they get this arm.
///
/// # Errors
///
/// Returns the transport error of a failed read after cancelling `dispatch`.
async fn dispatch_until_hangup<S>(
    dispatch: impl Future<Output = Dispatch>,
    framed: &mut Framed<S, LinesCodec>,
    pending: &mut Option<String>,
    (request, stopping, version): (&Request, &CancellationToken, Option<ProtocolVersion>),
) -> Result<Option<Dispatch>, io::Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let started = Instant::now();
    tokio::pin!(dispatch);
    loop {
        tokio::select! {
            biased;
            dispatched = &mut dispatch => return Ok(Some(dispatched)),
            () = stopping.cancelled() => {
                let version = version.unwrap_or(protocol::PROTOCOL_VERSION);
                debug!(
                    method = %request.method(),
                    id = %request.id(),
                    elapsed_ms = started.elapsed().as_millis(),
                    "daemon shutdown cancelled the in-flight wait"
                );
                return Ok(Some(Dispatch::Reply(shutting_down_reply(request, version))));
            }
            incoming = framed.next(), if pending.is_none() => match read_control_line(incoming) {
                Ok(Some(line)) => *pending = Some(line),
                Ok(None) => {
                    debug!(
                        method = %request.method(),
                        id = %request.id(),
                        elapsed_ms = started.elapsed().as_millis(),
                        "control connection closed; cancelled the in-flight wait"
                    );
                    return Ok(None);
                }
                Err(err) => {
                    debug!(
                        method = %request.method(),
                        id = %request.id(),
                        elapsed_ms = started.elapsed().as_millis(),
                        error = %err,
                        "control connection read failed; cancelled the in-flight wait"
                    );
                    return Err(err);
                }
            }
        }
    }
}

fn enforce_connection_version(
    request: &Request,
    frozen: &mut Option<ProtocolVersion>,
    supported: ProtocolVersionRange,
) -> Option<Response> {
    let Ok(selected) = negotiate(request.version_range(), supported) else {
        let current = (*frozen)?;
        let frozen_range = ProtocolVersionRange::new(current, current)
            .expect("a frozen protocol version forms a valid singleton range");
        return Some(
            Response::err(
                current,
                request.id(),
                ProtocolError::version_mismatch(request.version_range(), frozen_range),
            )
            .expect("deserialized request ids satisfy response validation"),
        );
    };
    match frozen {
        None => {
            *frozen = Some(selected);
            None
        }
        Some(current) if *current == selected => None,
        Some(current) => {
            let frozen_range = ProtocolVersionRange::new(*current, *current)
                .expect("a frozen protocol version forms a valid singleton range");
            Some(
                Response::err(
                    *current,
                    request.id(),
                    ProtocolError::version_mismatch(request.version_range(), frozen_range),
                )
                .expect("deserialized request ids satisfy response validation"),
            )
        }
    }
}

async fn run_attach_connection<S>(
    mut framed: Framed<S, LinesCodec>,
    registry: SessionRegistry,
    stream_id: String,
    (hangup, connection, caller): (Option<HangupWatch>, &Connection, audit::Caller),
) -> Result<(), io::Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let stopping = connection.token();
    let mut attach = match registry.redeem_attach(&stream_id).await {
        Ok(attach) => attach,
        Err(err) => {
            audit::record_attach(caller, None, Some(err.code.as_str()));
            // An attach connection starts with a prelude that carries no version
            // range and no request precedes it, so nothing is negotiated for it
            // and the daemon's current version is the only honest stamp.
            let response = Response::err(protocol::PROTOCOL_VERSION, stream_id, err)
                .expect("validated stream ids satisfy response validation");
            framed
                .send(handler::serialize_response(&response))
                .await
                .map_err(codec_to_io)?;
            return Ok(());
        }
    };

    audit::record_attach(caller, Some(attach.session_id.0.as_str()), None);
    connection.set_state(ConnectionState::Attach(attach.session_id.clone()));
    let parts = framed.into_parts();
    let mut stream = parts.io;
    let submitted = attach.session_id.clone();
    let owner_session = attach.session_id.clone();
    let owner_stream = attach.stream_id.clone();
    let is_owner = || registry.is_attach_owner(&owner_session, &owner_stream);
    let bridge_result = run_attach_bridge(
        &mut stream,
        &mut attach,
        &is_owner,
        (parts.read_buf.to_vec(), hangup, stopping),
        &|| {
            registry.note_input(&submitted);
        },
    )
    .await;
    let failure = bridge_result
        .as_ref()
        .err()
        .and_then(AttachBridgeError::protocol_error);
    registry.finish_attach(&attach.stream_id, failure).await;
    bridge_result.map_err(AttachBridgeError::into_io)
}

async fn run_attach_bridge<S>(
    stream: &mut S,
    attach: &mut RedeemedAttach,
    is_owner: &(dyn Fn() -> bool + Sync),
    (initial_input, hangup, stopping): (Vec<u8>, Option<HangupWatch>, &CancellationToken),
    on_submit: &(dyn Fn() + Sync),
) -> Result<(), AttachBridgeError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let attach_stream_id = attach.stream_id.clone();
    let session_id = attach.session_id.clone();
    let cancel = attach.cancel.clone();
    let ownership = attach.owner_watch.clone();
    let framed = attach
        .framed
        .then(|| attach.runtime_identity.clone())
        .flatten();
    match &mut attach.runtime {
        RedeemedRuntime::Worker(data) => {
            run_worker_attach_bridge(
                stream,
                &attach_stream_id,
                &session_id,
                is_owner,
                ownership,
                AttachControl {
                    cancel: &cancel,
                    stopping,
                    on_submit,
                    hangup,
                },
                data,
                initial_input,
                framed,
                attach.resume_sent,
                attach.role_sent,
            )
            .await
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "redemption validated every stream claim before the bridge consumes it"
)]
async fn run_worker_attach_bridge<S>(
    stream: &mut S,
    attach_stream_id: &str,
    session_id: &protocol::SessionId,
    is_owner: &(dyn Fn() -> bool + Sync),
    ownership: tokio::sync::watch::Receiver<Option<String>>,
    control: AttachControl<'_>,
    data: &mut crate::runtime::DataStream,
    initial_input: Vec<u8>,
    framed_identity: Option<protocol::SessionRuntimeIdentity>,
    resume_sent: bool,
    role_sent: Option<bool>,
) -> Result<(), AttachBridgeError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let identity = WorkerFrameIdentity {
        version: data.version,
        stream_id: data.stream_id.clone(),
        worker_instance_id: data.worker_instance_id.clone(),
    };
    bridge_worker_frames(
        stream,
        &mut data.stream,
        &identity,
        attach_stream_id,
        session_id,
        is_owner,
        ownership,
        control,
        initial_input,
        framed_identity,
        resume_sent,
        role_sent,
    )
    .await
}

/// What ends an attach bridge and what it reports about the client's input.
struct AttachControl<'a> {
    cancel: &'a tokio_util::sync::CancellationToken,
    /// Cancelled when the daemon is stopping. The bridge ends without a
    /// failure, like a detach, so the attach is recorded as closed and a client
    /// reconnects to the restarted daemon.
    stopping: &'a tokio_util::sync::CancellationToken,
    on_submit: &'a (dyn Fn() + Sync),
    /// Resolves when the client closed its connection completely; absent for
    /// transports that report a peer's close only through reads and writes.
    hangup: Option<HangupWatch>,
}

/// Frame identity every frame of one worker attach stream carries.
#[derive(Debug)]
struct WorkerFrameIdentity {
    version: pohunek_worker_protocol::Version,
    stream_id: pohunek_worker_protocol::StreamId,
    worker_instance_id: pohunek_worker_protocol::WorkerInstanceId,
}

/// Copies worker frames to the public stream and public bytes to the worker.
///
/// One worker read stays pending across every `select!` iteration (see
/// [`read_owned_frame`]), so public input arriving while a worker frame is
/// only partly received never discards the bytes already consumed.
///
/// A send of public input to the worker stays pending across iterations as
/// well. The worker reads the next input frame only once the PTY accepted the
/// previous one, so a paste into a program that does not read fills the
/// socket; worker output keeps being forwarded meanwhile, and public input is
/// read again only once the send completed.
#[expect(
    clippy::too_many_lines,
    reason = "one select loop keeps the worker frame and public input directions in a single view"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "the bridge keeps the stream pair, identity, ownership callback and control in one select loop"
)]
async fn bridge_worker_frames<S, W>(
    stream: &mut S,
    worker: &mut W,
    identity: &WorkerFrameIdentity,
    attach_stream_id: &str,
    session_id: &protocol::SessionId,
    is_owner: &(dyn Fn() -> bool + Sync),
    mut ownership: tokio::sync::watch::Receiver<Option<String>>,
    mut control: AttachControl<'_>,
    initial_input: Vec<u8>,
    framed_identity: Option<protocol::SessionRuntimeIdentity>,
    resume_sent: bool,
    role_sent: Option<bool>,
) -> Result<(), AttachBridgeError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
    W: AsyncRead + AsyncWrite + Unpin + Send,
{
    let (worker_read, worker_write) = tokio::io::split(worker);
    let (mut client_read, client_write) = tokio::io::split(&mut *stream);
    let mut client_write = Some(client_write);
    let mut pending_output: Option<PendingClientWrite<'_, S>> = None;
    let mut worker_write = Some(worker_write);
    let mut write_sequence = 1_u64;
    // The id of the last input frame handed to the worker, and whether the
    // worker has acknowledged it. Once the client finished its input, the
    // acknowledgement of that frame ends the stream.
    let mut last_input_id: Option<WriteId> = None;
    let mut last_input_acked = false;
    let mut input_ended = false;
    // Only the owner's input reaches the PTY. Ownership is re-read on every
    // read, so a viewer that takes ownership midstream starts forwarding, and
    // an owner that loses it (a `take` from another client) stops.
    if !initial_input.is_empty() && is_owner() {
        last_input_id = Some(
            attach_write_id(identity, write_sequence).map_err(AttachBridgeError::worker_stream)?,
        );
        let writer = worker_write.as_mut().expect("the worker writer is idle");
        send_worker_attach_input(
            writer,
            identity,
            (write_sequence, control.on_submit),
            initial_input,
        )
        .await
        .map_err(AttachBridgeError::worker_stream)?;
        write_sequence = next_attach_sequence(write_sequence)?;
    }
    let mut pending_send: Option<(WorkerSendKind, PendingWorkerSend<'_, W>)> = None;
    let mut input = [0_u8; 8 * 1024];
    let framed = framed_identity.is_some();
    // The worker counts the streams that own the session, not the plain attach
    // streams, to decide whether it answers the basic terminal queries itself.
    // The role the worker holds now is the one its open frame carried, decided
    // at mint; a worker opened without a role counts every stream as its
    // owner and gets no role frames at all, exactly as before.
    let mut role_frames = role_sent.is_some();
    let mut owner_sent = role_sent.unwrap_or(false);
    // The mint-time role can already be stale: another client's `take` or a
    // grace lapse between mint and redeem changes the live role without a
    // watch change (the watch was subscribed at redeem). Reconcile once, before
    // the first frame, so the worker never runs on the role the session had
    // when the token was minted.
    if role_frames {
        let live = is_owner();
        if live != owner_sent {
            owner_sent = live;
            let writer = worker_write.take().expect("the worker writer is idle");
            pending_send = Some((
                WorkerSendKind::Ownership,
                Box::pin(send_owned_attach_ownership(writer, identity, owner_sent)),
            ));
        }
    }
    // A framed resume counts as started before its first frame: a resume at
    // the ring end sends no replay and no repaint, so the first live `output`
    // frame is the stream's start and must be accepted.
    let mut snapshot_started = framed && resume_sent;
    let next_frame = read_owned_frame(worker_read);
    tokio::pin!(next_frame);

    // A framed stream opens with the runtime its offsets belong to, so the
    // client can build its next resume point from the frames it applies.
    if let Some(runtime) = framed_identity {
        let writer = client_write.take().expect("the client writer is idle");
        pending_output = Some(Box::pin(write_owned_client_frame(
            writer,
            protocol::AttachStreamFrame::metadata(protocol::AttachStreamFrameKind::Runtime {
                runtime,
            })
            .map_err(|error: protocol::AttachFrameError| {
                AttachBridgeError::client_io(frame_encode_to_io(&error))
            })?,
        )));
    }

    loop {
        if input_ended && pending_send.is_none() && (last_input_id.is_none() || last_input_acked) {
            break;
        }
        tokio::select! {
            (worker_read, frame) = &mut next_frame, if pending_output.is_none() => {
                next_frame.set(read_owned_frame(worker_read));
                let Some(frame) = frame.map_err(AttachBridgeError::worker_stream)? else {
                    break;
                };
                let (header, payload) = frame.into_parts();
                if header.stream_id != identity.stream_id || header.worker_instance_id != identity.worker_instance_id {
                    return Err(AttachBridgeError::worker_message(
                        "worker attach frame identity mismatch",
                    ));
                }
                // What the bridge sends to the client for this worker frame:
                // a public attach frame, the raw payload, or nothing.
                let send: Option<ClientOutput> = match header.kind {
                    FrameKind::Replay { offset } => {
                        if !framed {
                            return Err(AttachBridgeError::worker_message(
                                "snapshot attachment received historical replay",
                            ));
                        }
                        // A resume attach replays the missing ring bytes; live
                        // output may follow directly.
                        snapshot_started = true;
                        Some(ClientOutput::Frame(
                            protocol::AttachStreamFrame::with_payload(
                                protocol::AttachStreamFrameKind::Replay {
                                    offset: protocol::OutputOffset::new(offset),
                                },
                                payload.as_slice(),
                            )
                            .map_err(|error: protocol::AttachFrameError| AttachBridgeError::client_io(frame_encode_to_io(&error)))?,
                        ))
                    }
                    FrameKind::ObservationStart { .. } => {
                        return Err(AttachBridgeError::worker_message(
                            "attach stream received an observation frame",
                        ));
                    }
                    FrameKind::Output { offset } => {
                        if !snapshot_started {
                            return Err(AttachBridgeError::worker_message(
                                "snapshot attachment received live output before its repaint",
                            ));
                        }
                        if framed {
                            Some(ClientOutput::Frame(
                                protocol::AttachStreamFrame::with_payload(
                                    protocol::AttachStreamFrameKind::Output {
                                        offset: protocol::OutputOffset::new(offset),
                                    },
                                    payload.as_slice(),
                                )
                                .map_err(|error: protocol::AttachFrameError| AttachBridgeError::client_io(frame_encode_to_io(&error)))?,
                            ))
                        } else {
                            Some(ClientOutput::Raw(payload))
                        }
                    }
                    FrameKind::TerminalSnapshot { snapshot, fragment } => {
                        snapshot_started = true;
                        if framed {
                            Some(ClientOutput::Frame(public_attach_snapshot_frame(
                                snapshot,
                                fragment,
                                payload.as_slice(),
                            )?))
                        } else {
                            Some(ClientOutput::Raw(payload))
                        }
                    }
                    FrameKind::Gap { missing_start, missing_end, watermark } => {
                        snapshot_started = false;
                        if framed {
                            Some(ClientOutput::Frame(
                                protocol::AttachStreamFrame::metadata(
                                    protocol::AttachStreamFrameKind::Gap {
                                        missing_start: protocol::OutputOffset::new(missing_start),
                                        missing_end: protocol::OutputOffset::new(missing_end),
                                        watermark: protocol::OutputOffset::new(watermark),
                                    },
                                )
                                .map_err(|error: protocol::AttachFrameError| AttachBridgeError::client_io(frame_encode_to_io(&error)))?,
                            ))
                        } else {
                            None
                        }
                    }
                    FrameKind::InputAck { write_id, .. } => {
                        if last_input_id.as_ref() == Some(&write_id) {
                            last_input_acked = true;
                        }
                        None
                    }
                    FrameKind::Exit { .. } | FrameKind::Close { .. } => {
                        if framed {
                            // A framed client sees the runtime's end as a
                            // frame; the raw passthrough ends with the EOF it
                            // already knows.
                            let writer = client_write.take().expect("the client writer is idle");
                            let frame = protocol::AttachStreamFrame::metadata(
                                protocol::AttachStreamFrameKind::Exit,
                            )
                            .map_err(|error: protocol::AttachFrameError| AttachBridgeError::client_io(frame_encode_to_io(&error)))?;
                            let (writer, written) = write_owned_client_frame(writer, frame).await;
                            let _ = writer;
                            written.map_err(AttachBridgeError::client_io)?;
                        }
                        break;
                    }
                    FrameKind::Error { error } => {
                        warn!(
                            stream_id = attach_stream_id,
                            session_id = %session_id.0,
                            code = ?error.code,
                            "worker attach stream reported an error"
                        );
                        return Err(AttachBridgeError::worker_control(error));
                    }
                    FrameKind::Open { .. }
                    | FrameKind::AttachReady { .. }
                    | FrameKind::SearchHit { .. }
                    | FrameKind::SearchResult { .. }
                    | FrameKind::Input { .. }
                    | FrameKind::AttachOwnership { .. } => {
                        return Err(AttachBridgeError::worker_message(
                            "worker sent an invalid attach frame",
                        ));
                    }
                };
                if let Some(send) = send {
                    // The write stays pending across iterations: client
                    // input keeps being read and forwarded meanwhile, and
                    // no further worker frame is read until it completes,
                    // which pushes back into the worker's bounded queues.
                    let writer = client_write.take().expect("the client writer is idle");
                    pending_output = Some(match send {
                        ClientOutput::Frame(frame) => {
                            Box::pin(write_owned_client_frame(writer, frame)) as PendingClientWrite<'_, S>
                        }
                        ClientOutput::Raw(payload) => Box::pin(write_owned_client_output(writer, payload)),
                    });
                }
            }
            (writer, written) = async {
                pending_output.as_mut().expect("guarded pending client write").await
            }, if pending_output.is_some() => {
                pending_output = None;
                client_write = Some(writer);
                written.map_err(AttachBridgeError::client_io)?;
            }
            (kind, writer, sent) = async {
                let (kind, pending) = pending_send.as_mut().expect("guarded pending worker send");
                let kind = *kind;
                let (writer, sent) = pending.await;
                (kind, writer, sent)
            }, if pending_send.is_some() => {
                pending_send = None;
                worker_write = Some(writer);
                sent.map_err(AttachBridgeError::worker_stream)?;
                if kind == WorkerSendKind::Input {
                    write_sequence = next_attach_sequence(write_sequence)?;
                }
            }
            read = client_read.read(&mut input), if pending_send.is_none() && !input_ended => {
                let count = read.map_err(AttachBridgeError::client_io)?;
                if count == 0 {
                    // The client finished its input: output keeps flowing
                    // until the worker acknowledged the last frame.
                    input_ended = true;
                    continue;
                }
                if !is_owner() {
                    // A viewer's input is acknowledged by dropping it: it never
                    // reaches the PTY, and it does not extend the input stream.
                    continue;
                }
                last_input_id = Some(
                    attach_write_id(identity, write_sequence)
                        .map_err(AttachBridgeError::worker_stream)?,
                );
                last_input_acked = false;
                let writer = worker_write.take().expect("the worker writer is idle");
                pending_send = Some((
                    WorkerSendKind::Input,
                    Box::pin(send_owned_attach_input(
                        writer,
                        identity,
                        (write_sequence, control.on_submit),
                        input[..count].to_vec(),
                    )),
                ));
            }
            changed = ownership.changed(), if role_frames && pending_send.is_none() => {
                if changed.is_err() {
                    // The ownership entry is gone with the session: no further
                    // role can arrive for this stream.
                    role_frames = false;
                    continue;
                }
                let owner = ownership.borrow().as_deref() == Some(attach_stream_id);
                if owner == owner_sent {
                    continue;
                }
                owner_sent = owner;
                let writer = worker_write.take().expect("the worker writer is idle");
                pending_send = Some((
                    WorkerSendKind::Ownership,
                    Box::pin(send_owned_attach_ownership(writer, identity, owner)),
                ));
            }
            () = async {
                match control.hangup.as_mut() {
                    Some(hangup) => hangup.closed().await,
                    None => std::future::pending().await,
                }
            }, if pending_send.is_some() || input_ended => break,
            () = control.cancel.cancelled() => break,
            () = control.stopping.cancelled() => break,
        }
    }
    Ok(())
}

/// Calls `on_submit` when the attached client's `bytes` carry a line end: a
/// submitted line is input the agent answers, while terminal replies and
/// lone keystrokes are not.
fn note_submission(bytes: &[u8], on_submit: &(dyn Fn() + Sync)) {
    if bytes.iter().any(|byte| matches!(byte, b'\r' | b'\n')) {
        on_submit();
    }
}

/// Reads one worker frame and hands the reader back with the result.
///
/// [`read_frame`] is not cancel-safe: dropping it after part of a frame was
/// consumed loses those bytes and desynchronizes the stream. Owning the reader
/// lets the caller keep one read pending across `select!` iterations instead.
async fn read_owned_frame<R>(
    mut reader: R,
) -> (
    R,
    Result<Option<DataFrame>, pohunek_worker_protocol::FrameError>,
)
where
    R: AsyncRead + Unpin + Send,
{
    let frame = read_frame(&mut reader).await;
    (reader, frame)
}

fn next_attach_sequence(sequence: u64) -> Result<u64, AttachBridgeError> {
    sequence
        .checked_add(1)
        .ok_or_else(|| AttachBridgeError::worker_message("attach input sequence was exhausted"))
}

#[derive(Debug)]
struct AttachBridgeError {
    source: io::Error,
    protocol: Option<ProtocolError>,
}

impl AttachBridgeError {
    fn client_io(source: io::Error) -> Self {
        Self {
            source,
            protocol: None,
        }
    }

    fn worker_stream(error: impl std::fmt::Display) -> Self {
        Self::worker_message(error.to_string())
    }

    fn worker_message(message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            source: io::Error::other(message.clone()),
            protocol: Some(ProtocolError::new(
                ErrorClass::Runtime,
                "worker_attach_stream_failed",
                message,
                None,
            )),
        }
    }

    fn worker_control(error: ControlError) -> Self {
        let code = match error.code {
            ControlCode::WorkerProtocolIncompatible => "worker_protocol_incompatible",
            ControlCode::ControllerBusy => "worker_controller_busy",
            ControlCode::IdentityMismatch => "worker_identity_mismatch",
            ControlCode::InvalidState => "worker_invalid_state",
            ControlCode::InvalidRequest => "worker_invalid_request",
            ControlCode::InvalidDataToken => "worker_invalid_data_token",
            ControlCode::WriteOutcomeUnknown => "worker_write_outcome_unknown",
            ControlCode::RuntimeFault => "worker_runtime_fault",
            ControlCode::WorkerFeatureUnavailable => "worker_feature_unavailable",
            ControlCode::ObservationLimitExceeded => "worker_observation_limit_exceeded",
            ControlCode::InputStalled => "session_input_stalled",
            ControlCode::LaunchCwdMissing => "session_cwd_missing",
            ControlCode::SandboxUnavailable => "sandbox_unavailable",
            ControlCode::SandboxNotApplied => "sandbox_not_applied",
        };
        Self {
            source: io::Error::other(error.message.clone()),
            protocol: Some(ProtocolError::new(
                ErrorClass::Runtime,
                code,
                error.message,
                None,
            )),
        }
    }

    fn protocol_error(&self) -> Option<ProtocolError> {
        self.protocol.clone()
    }

    fn into_io(self) -> io::Error {
        self.source
    }
}

/// A send of public input to the worker that has not completed; it hands the
/// worker writer back with its result.
type PendingWorkerSend<'a, W> = Pin<
    Box<dyn Future<Output = (tokio::io::WriteHalf<&'a mut W>, Result<(), io::Error>)> + Send + 'a>,
>;

/// A write of worker output to the public client that has not completed; it
/// hands the client writer back with its result.
type PendingClientWrite<'a, S> = Pin<
    Box<dyn Future<Output = (tokio::io::WriteHalf<&'a mut S>, Result<(), io::Error>)> + Send + 'a>,
>;

/// Writes `payload` to the client over an owned writer, which it returns with
/// the result so the write can stay pending across `select!` iterations.
async fn write_owned_client_output<S>(
    mut writer: tokio::io::WriteHalf<&mut S>,
    payload: Vec<u8>,
) -> (tokio::io::WriteHalf<&mut S>, Result<(), io::Error>)
where
    S: AsyncWrite + Unpin + Send,
{
    let written = writer.write_all(&payload).await;
    (writer, written)
}

/// What one worker frame becomes on the client side of the bridge.
enum ClientOutput {
    /// One encoded public attach frame.
    Frame(protocol::AttachStreamFrame),
    /// The raw payload bytes, today's opaque stream.
    Raw(Vec<u8>),
}

/// Writes one encoded public attach frame over an owned writer, which it
/// returns with the result so the write can stay pending across `select!`
/// iterations.
async fn write_owned_client_frame<S>(
    mut writer: tokio::io::WriteHalf<&mut S>,
    frame: protocol::AttachStreamFrame,
) -> (tokio::io::WriteHalf<&mut S>, Result<(), io::Error>)
where
    S: AsyncWrite + Unpin + Send,
{
    let encoded = match frame.encode() {
        Ok(encoded) => encoded,
        Err(error) => return (writer, Err(frame_encode_to_io(&error))),
    };
    let written = writer.write_all(&encoded).await;
    (writer, written)
}

/// Encodes a frame failure as the transport error the bridge reports.
fn frame_encode_to_io(error: &protocol::AttachFrameError) -> io::Error {
    io::Error::other(error.to_string())
}

/// Maps one worker terminal-snapshot frame onto a public `snapshot` frame.
fn public_attach_snapshot_frame(
    snapshot: pohunek_worker_protocol::TerminalSnapshot,
    fragment: Option<pohunek_worker_protocol::RepaintFragment>,
    payload: &[u8],
) -> Result<protocol::AttachStreamFrame, AttachBridgeError> {
    let dimensions = protocol::TerminalDimensions::new(
        snapshot.dimensions.columns(),
        snapshot.dimensions.rows(),
    )
    .map_err(|error| {
        AttachBridgeError::worker_message(format!(
            "worker attach snapshot had invalid dimensions: {error}"
        ))
    })?;
    let public = protocol::AttachSnapshot {
        watermark: protocol::OutputOffset::new(snapshot.watermark),
        dimensions,
        cursor: protocol::TerminalCursor {
            row: snapshot.cursor.row,
            col: snapshot.cursor.column,
            visible: snapshot.cursor.visible,
        },
        alternate_screen: snapshot.alternate_screen,
        model: snapshot.model.map(public_screen_model),
        format_version: snapshot.format_version,
        title: snapshot.title,
        progress: snapshot.progress,
        visible_lines: snapshot.visible_lines,
    };
    protocol::AttachStreamFrame::with_payload(
        protocol::AttachStreamFrameKind::Snapshot {
            snapshot: Box::new(public),
            fragment: fragment.map(|fragment| protocol::AttachRepaintFragment {
                offset: fragment.offset,
                total_bytes: fragment.total_bytes,
            }),
        },
        payload,
    )
    .map_err(|error: protocol::AttachFrameError| {
        AttachBridgeError::client_io(frame_encode_to_io(&error))
    })
}

/// Maps the worker's screen model onto the public type.
fn public_screen_model(model: pohunek_worker_protocol::ScreenModelId) -> protocol::ScreenModelId {
    match model {
        pohunek_worker_protocol::ScreenModelId::Vt100 => protocol::ScreenModelId::Vt100,
        pohunek_worker_protocol::ScreenModelId::Libghostty => protocol::ScreenModelId::Libghostty,
    }
}

/// What a pending worker send carries, so the completion arm knows whether it
/// consumed an input sequence number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerSendKind {
    /// One chunk of the attached client's input.
    Input,
    /// The stream's ownership role after a mid-stream change.
    Ownership,
}

/// [`send_worker_attach_input`] over an owned writer, which it returns with
/// the result so the send can stay pending across `select!` iterations.
async fn send_owned_attach_input<'a, W>(
    mut writer: tokio::io::WriteHalf<&'a mut W>,
    identity: &'a WorkerFrameIdentity,
    sequence: (u64, &'a (dyn Fn() + Sync)),
    bytes: Vec<u8>,
) -> (tokio::io::WriteHalf<&'a mut W>, Result<(), io::Error>)
where
    W: AsyncWrite + Unpin + Send,
{
    let sent = send_worker_attach_input(&mut writer, identity, sequence, bytes).await;
    (writer, sent)
}

/// Sends the stream's changed ownership role over the worker attach stream.
///
/// The worker counts live owner streams to decide whether it answers the basic
/// terminal queries itself, so a demoted owner stops it and a promoted viewer
/// starts it. The frame carries no payload and no input sequence.
async fn send_owned_attach_ownership<'a, W>(
    mut writer: tokio::io::WriteHalf<&'a mut W>,
    identity: &'a WorkerFrameIdentity,
    owner: bool,
) -> (tokio::io::WriteHalf<&'a mut W>, Result<(), io::Error>)
where
    W: AsyncWrite + Unpin + Send,
{
    let sent = async {
        let frame = DataFrame::new(
            FrameHeader {
                version: identity.version,
                stream_id: identity.stream_id.clone(),
                worker_instance_id: identity.worker_instance_id.clone(),
                kind: FrameKind::AttachOwnership { owner },
            },
            Vec::new(),
        )
        .map_err(io::Error::other)?;
        write_frame(&mut writer, &frame)
            .await
            .map_err(io::Error::other)
    }
    .await;
    (writer, sent)
}

fn attach_write_id(identity: &WorkerFrameIdentity, sequence: u64) -> Result<WriteId, io::Error> {
    WriteId::new(format!("attach-{}-{sequence}", identity.stream_id))
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}

async fn send_worker_attach_input<W>(
    writer: &mut W,
    identity: &WorkerFrameIdentity,
    (sequence, on_submit): (u64, &(dyn Fn() + Sync)),
    bytes: Vec<u8>,
) -> Result<(), io::Error>
where
    W: AsyncWrite + Unpin + Send,
{
    // Raw attach input uses stream-scoped monotonic write IDs (RFC §13.1). The
    // per-bridge `sequence` restarts at 1 for every attach stream, so it must be
    // salted with the stream identity; otherwise a reattach or a second
    // concurrent attach to the same session reuses `attach-1` with different
    // content, and the worker's per-runtime input dedup rejects it as a reused
    // write id with conflicting content, closing the stream.
    let write_id = attach_write_id(identity, sequence)?;
    let frame = DataFrame::new(
        FrameHeader {
            version: identity.version,
            stream_id: identity.stream_id.clone(),
            worker_instance_id: identity.worker_instance_id.clone(),
            kind: FrameKind::Input { write_id },
        },
        bytes,
    )
    .map_err(io::Error::other)?;
    // The send starts here: a line the client submitted is input from now on.
    note_submission(frame.payload(), on_submit);
    write_frame(writer, &frame).await.map_err(io::Error::other)
}

/// Stream control-plane events to a subscribed client until it disconnects.
///
/// Each received [`Event`] is written as one JSON line. Further input from the
/// client is ignored (a subscription is one-way in this milestone); a closed or
/// broken connection ends the stream. A lagging subscriber (slow reader) drops
/// the oldest events and is told with a `subscription_lagged` event naming that
/// channel, before any later event of that channel (a lag is per channel, not
/// per connection), rather than having the connection torn down.
///
/// With a `heartbeat` interval the stream sends a `heartbeat` event whenever
/// that long passes without a line written to the client.
async fn run_event_subscription<S>(
    framed: &mut Framed<S, LinesCodec>,
    (session_events, notification_events): (
        &mut broadcast::Receiver<Arc<Event>>,
        &mut broadcast::Receiver<Arc<Event>>,
    ),
    version: protocol::ProtocolVersion,
    heartbeat: Option<std::time::Duration>,
    stopping: &CancellationToken,
) -> Result<(), io::Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // The sleep is armed only when a heartbeat was requested; otherwise the
    // select branch below is disabled and this deadline is never polled.
    let quiet = tokio::time::sleep(heartbeat.unwrap_or_default());
    tokio::pin!(quiet);
    loop {
        let outgoing = tokio::select! {
            biased;
            () = stopping.cancelled() => break,
            incoming = framed.next() => match incoming {
                // Client closed the connection or sent an unframeable line.
                None | Some(Err(_)) => break,
                // Ignore any further input on a one-way subscription in M3.
                Some(Ok(_)) => continue,
            },
            evt = session_events.recv() => match evt {
                Ok(event) => event,
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    lagged_event(protocol::SubscriptionChannel::Session, skipped)
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
            evt = notification_events.recv() => match evt {
                Ok(event) => event,
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    lagged_event(protocol::SubscriptionChannel::Notification, skipped)
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
            () = &mut quiet, if heartbeat.is_some() => {
                Arc::new(crate::events::event(protocol::event::HEARTBEAT, serde_json::json!({})))
            }
        };
        if !forward_until_stopped(framed, outgoing, version, stopping).await? {
            break;
        }
        if let Some(interval) = heartbeat {
            quiet.as_mut().reset(tokio::time::Instant::now() + interval);
        }
    }
    Ok(())
}

/// The `subscription_lagged` event for `skipped` events dropped from `channel`.
fn lagged_event(channel: protocol::SubscriptionChannel, skipped: u64) -> Arc<Event> {
    warn!(
        ?channel,
        skipped, "event subscriber lagged; some events were dropped"
    );
    let payload = serde_json::to_value(protocol::SubscriptionLaggedEvent { channel, skipped })
        .expect("lag payload serialization is infallible");
    Arc::new(crate::events::event(
        protocol::event::SUBSCRIPTION_LAGGED,
        payload,
    ))
}

/// Forwards `event` unless `stopping` is cancelled first; returns whether the
/// subscription goes on. A subscriber that has stopped reading holds the write
/// open, so the stop signal has to end it.
async fn forward_until_stopped<S>(
    framed: &mut Framed<S, LinesCodec>,
    event: Arc<Event>,
    version: protocol::ProtocolVersion,
    stopping: &CancellationToken,
) -> Result<bool, io::Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    tokio::select! {
        biased;
        () = stopping.cancelled() => Ok(false),
        sent = forward_event(framed, event, version) => sent.map(|()| true),
    }
}

/// Writes `event` in the shape of the connection's negotiated `version`.
///
/// An event the version never defined is not sent. An event that cannot be
/// expressed in the version is logged and skipped so one bad event does not end
/// the subscription.
async fn forward_event<S>(
    framed: &mut Framed<S, LinesCodec>,
    event: Arc<Event>,
    version: protocol::ProtocolVersion,
) -> Result<(), io::Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if version == protocol::PROTOCOL_VERSION {
        // Bus events are built at the current version (`crate::events::event`).
        return send_event_line(framed, &event).await;
    }
    let name = event.event().to_owned();
    match protocol::compat::downgrade_event(Event::clone(&event), version) {
        Ok(Some(adapted)) => send_event_line(framed, &adapted).await,
        Ok(None) => Ok(()),
        Err(error) => {
            error!(
                event = %name,
                protocol_version = version.get(),
                %error,
                "event cannot be expressed in the negotiated protocol version; skipped"
            );
            Ok(())
        }
    }
}

async fn send_event_line<S>(
    framed: &mut Framed<S, LinesCodec>,
    event: &Event,
) -> Result<(), io::Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let line = serde_json::to_string(event).expect("Event serialization is infallible");
    framed.send(line).await.map_err(codec_to_io)
}

/// Map a line-codec send error to an [`io::Error`] for connection-level handling.
fn codec_to_io(err: LinesCodecError) -> io::Error {
    match err {
        LinesCodecError::Io(io) => io,
        LinesCodecError::MaxLineLengthExceeded => io::Error::new(
            io::ErrorKind::InvalidData,
            "response exceeded max line length",
        ),
    }
}

/// Probe an existing socket file and recover if it is stale.
///
/// If `path` does not exist, do nothing. If it exists and is connectable, a live
/// daemon is there (the single-instance lock should normally prevent reaching
/// here): return an error. If it exists but refuses connection, treat it as a
/// stale socket from a previous run and remove it.
async fn recover_stale_socket(
    directory: &TrustedDir,
    name: &OsStr,
    path: &Path,
) -> Result<(), DaemonError> {
    let Some(identity) =
        directory.entry_identity_with_mode(name, EntryKind::Socket, SOCKET_MODE)?
    else {
        return Ok(());
    };
    match UnixStream::connect(path).await {
        Ok(_) => Err(DaemonError::Socket {
            path: path.to_path_buf(),
            source: io::Error::new(
                io::ErrorKind::AddrInUse,
                "a live daemon is already listening on this socket",
            ),
        }),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ) =>
        {
            warn!(socket = %path.display(), "removing stale socket from a previous run");
            remove_expected_socket(directory, name, identity)?;
            Ok(())
        }
        Err(source) => Err(DaemonError::Socket {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn remove_expected_socket(
    directory: &TrustedDir,
    name: &OsStr,
    identity: EntryIdentity,
) -> Result<(), DaemonError> {
    match directory.stage_random(name, ".pohunek-socket-stale-", identity)? {
        StageOutcome::Staged(entry) => {
            let _ = entry.remove()?;
        }
        StageOutcome::Missing | StageOutcome::IdentityChanged => {}
        StageOutcome::DestinationExists => {
            return Err(DaemonError::Socket {
                path: directory.path().to_path_buf(),
                source: io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "socket cleanup collision budget exhausted",
                ),
            });
        }
        _ => {
            return Err(DaemonError::Socket {
                path: directory.path().to_path_buf(),
                source: io::Error::new(
                    io::ErrorKind::Unsupported,
                    "unsupported socket staging outcome",
                ),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod pending_socket_tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    #[test]
    fn pending_socket_guard_cleans_staged_and_published_names() {
        let temporary = pohunek_test_support::tempdir().expect("create socket guard fixture");
        std::fs::set_permissions(temporary.path(), std::fs::Permissions::from_mode(DIR_MODE))
            .expect("set private fixture mode");
        let directory = TrustedDir::open_absolute(temporary.path(), DIR_MODE)
            .expect("open socket guard fixture");

        let (staged_name, listener, identity) = directory
            .bind_unix_listener_staged(".s", SOCKET_MODE)
            .expect("bind staged socket");
        drop(listener);
        drop(PendingSocket::new(
            &directory,
            staged_name.clone(),
            identity,
        ));
        assert!(!temporary.path().join(&staged_name).exists());

        let (staged_name, listener, identity) = directory
            .bind_unix_listener_staged(".s", SOCKET_MODE)
            .expect("bind second staged socket");
        let mut pending = PendingSocket::new(&directory, staged_name.clone(), identity);
        assert_eq!(
            directory
                .move_no_replace(&staged_name, &directory, "daemon.sock")
                .expect("publish socket"),
            MoveOutcome::Moved
        );
        pending.published_as(OsStr::new("daemon.sock"));
        drop(listener);
        drop(pending);
        assert!(!temporary.path().join("daemon.sock").exists());
    }
}

#[cfg(test)]
mod tests {
    use pohunek_worker_protocol::{
        CloseReason, ControlCode, ControlError, Cursor, DataFrame, Dimensions, FrameHeader,
        FrameKind, StreamId, TerminalSnapshot, Version, WorkerInstanceId,
    };
    use protocol::{ProtocolVersion, ProtocolVersionRange, Request};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;
    use tokio_util::sync::CancellationToken;

    use super::{
        bridge_worker_frames, enforce_connection_version, read_frame, run_worker_attach_bridge,
        send_owned_attach_input, write_frame, AttachControl, WorkerFrameIdentity,
    };
    use crate::runtime::DataStream;

    /// Worker-side buffering of the partial-frame regression stream.
    ///
    /// With one byte of buffering a fake-worker write returns only after the
    /// bridge has read every earlier byte, which pins the bridge mid-frame.
    const ONE_BYTE_BUFFER: usize = 1;
    /// Bytes of the first worker frame sent before public input arrives: the
    /// four-byte header length plus the opening bytes of its JSON header.
    const PARTIAL_FRAME_BYTES: usize = 6;
    /// Buffering of the public side of the partial-frame regression stream.
    const PUBLIC_BUFFER: usize = 1024;

    fn data_stream(stream: UnixStream) -> DataStream {
        DataStream {
            stream: crate::runtime::WorkerStream::from(stream),
            version: Version::new(1).expect("version"),
            stream_id: StreamId::new("a-typed-error").expect("stream id"),
            worker_instance_id: WorkerInstanceId::new("runtime-typed-error").expect("runtime id"),
            dimension_update: None,
            owner_sent: None,
        }
    }

    #[test]
    fn connection_freezes_first_negotiated_version_and_rejects_switches() {
        let v1 = ProtocolVersion::new(1).expect("v1");
        let v2 = ProtocolVersion::new(2).expect("v2");
        let supported = ProtocolVersionRange::new(v1, v2).expect("supported range");
        let first: Request = serde_json::from_value(serde_json::json!({
            "v": {"minimum": 1, "maximum": 1},
            "id": "first",
            "method": "daemon.health",
            "params": null
        }))
        .expect("first request");
        let switching: Request = serde_json::from_value(serde_json::json!({
            "v": {"minimum": 1, "maximum": 2},
            "id": "switch",
            "method": "subscribe",
            "params": null
        }))
        .expect("switch request");
        let incompatible: Request = serde_json::from_value(serde_json::json!({
            "v": {"minimum": 3, "maximum": 3},
            "id": "incompatible",
            "method": "daemon.health",
            "params": null
        }))
        .expect("later incompatible request");
        let mut frozen = None;

        assert!(enforce_connection_version(&first, &mut frozen, supported).is_none());
        assert_eq!(frozen, Some(v1));
        let rejection = enforce_connection_version(&switching, &mut frozen, supported)
            .expect("later version switch must be rejected before subscription");
        assert_eq!(rejection.version(), v1);
        assert_eq!(
            rejection.into_result().expect_err("switch rejection").code,
            "version_mismatch"
        );
        assert_eq!(frozen, Some(v1), "subscription events remain pinned to v1");
        let incompatible_rejection =
            enforce_connection_version(&incompatible, &mut frozen, supported)
                .expect("later no-overlap request uses the frozen envelope");
        assert_eq!(incompatible_rejection.version(), v1);
        assert_eq!(
            incompatible_rejection
                .into_result()
                .expect_err("no-overlap rejection")
                .code,
            "version_mismatch"
        );
    }

    #[tokio::test]
    async fn worker_attach_bridge_preserves_typed_worker_error() {
        let (daemon_worker, mut fake_worker) = UnixStream::pair().expect("worker stream pair");
        let mut data = data_stream(daemon_worker);
        let frame = DataFrame::new(
            FrameHeader {
                version: data.version,
                stream_id: data.stream_id.clone(),
                worker_instance_id: data.worker_instance_id.clone(),
                kind: FrameKind::Error {
                    error: ControlError {
                        code: ControlCode::RuntimeFault,
                        message: "retained replay could not be framed".to_owned(),
                        retryable: false,
                    },
                },
            },
            Vec::new(),
        )
        .expect("error frame");
        write_frame(&mut fake_worker, &frame)
            .await
            .expect("write worker error");
        let (mut public_stream, _public_peer) = tokio::io::duplex(64);

        let failure = run_worker_attach_bridge(
            &mut public_stream,
            "a-typed-error",
            &protocol::SessionId("s-typed-error".to_owned()),
            &|| true,
            tokio::sync::watch::channel(None).1,
            AttachControl {
                cancel: &CancellationToken::new(),
                stopping: &CancellationToken::new(),
                on_submit: &|| {},
                hangup: None,
            },
            &mut data,
            Vec::new(),
            None,
            false,
            None,
        )
        .await
        .expect_err("worker error frame must fail the raw bridge");
        let error = failure
            .protocol_error()
            .expect("typed worker error must survive bridge");
        assert_eq!(error.class, protocol::ErrorClass::Runtime);
        assert_eq!(error.code, "worker_runtime_fault");
        assert_eq!(error.msg, "retained replay could not be framed");
    }

    #[tokio::test]
    async fn worker_attach_bridge_types_frame_read_failure() {
        let (daemon_worker, mut fake_worker) = UnixStream::pair().expect("worker stream pair");
        let mut data = data_stream(daemon_worker);
        fake_worker
            .write_all(&[1])
            .await
            .expect("write partial worker frame");
        fake_worker
            .shutdown()
            .await
            .expect("close partial worker frame");
        let (mut public_stream, _public_peer) = tokio::io::duplex(64);

        let failure = run_worker_attach_bridge(
            &mut public_stream,
            "a-frame-error",
            &protocol::SessionId("s-frame-error".to_owned()),
            &|| true,
            tokio::sync::watch::channel(None).1,
            AttachControl {
                cancel: &CancellationToken::new(),
                stopping: &CancellationToken::new(),
                on_submit: &|| {},
                hangup: None,
            },
            &mut data,
            Vec::new(),
            None,
            false,
            None,
        )
        .await
        .expect_err("partial worker frame must fail the raw bridge");
        let error = failure
            .protocol_error()
            .expect("frame read failure must be typed");
        assert_eq!(error.class, protocol::ErrorClass::Runtime);
        assert_eq!(error.code, "worker_attach_stream_failed");
        assert!(
            error.msg.contains("ended partway"),
            "worker frame cause must remain visible: {error:?}"
        );
    }

    /// A framed bridge relays the worker's frames with ring offsets: the
    /// runtime first, then replay, snapshot, live output and the exit, as
    /// public attach frames. (#2536)
    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "one scenario builds the worker frames, the bridge and the decoded public frames inline"
    )]
    async fn framed_attach_bridge_relays_worker_frames_with_offsets() {
        let identity = WorkerFrameIdentity {
            version: Version::new(9).expect("version"),
            stream_id: StreamId::new("a-framed").expect("stream id"),
            worker_instance_id: WorkerInstanceId::new("runtime-framed").expect("runtime id"),
        };
        let framed_identity = protocol::SessionRuntimeIdentity::new(
            "runtime-framed",
            protocol::RuntimeGeneration::new(7),
        )
        .expect("runtime identity");
        let frame = |kind, payload: &[u8]| {
            DataFrame::new(
                FrameHeader {
                    version: identity.version,
                    stream_id: identity.stream_id.clone(),
                    worker_instance_id: identity.worker_instance_id.clone(),
                    kind,
                },
                payload.to_vec(),
            )
            .expect("worker frame")
        };
        let mut worker_bytes = Vec::new();
        for worker_frame in [
            frame(
                FrameKind::TerminalSnapshot {
                    snapshot: TerminalSnapshot {
                        watermark: 5,
                        dimensions: Dimensions::new(80, 24).expect("dimensions"),
                        cursor: Cursor {
                            column: 0,
                            row: 0,
                            visible: true,
                        },
                        alternate_screen: false,
                        model: None,
                        format_version: None,
                        title: None,
                        progress: None,
                        visible_lines: Vec::new(),
                        links: Vec::new(),
                    },
                    fragment: None,
                },
                b"repaint",
            ),
            frame(FrameKind::Replay { offset: 5 }, b"replayed"),
            frame(FrameKind::Output { offset: 13 }, b"live"),
            frame(
                FrameKind::Close {
                    reason: CloseReason::RuntimeExited,
                },
                &[],
            ),
        ] {
            write_frame(&mut worker_bytes, &worker_frame)
                .await
                .expect("encode worker frame");
        }

        let (mut daemon_worker, mut fake_worker) = tokio::io::duplex(PUBLIC_BUFFER);
        let (mut public_stream, mut public_peer) = tokio::io::duplex(PUBLIC_BUFFER);
        let bridge = tokio::spawn(async move {
            bridge_worker_frames(
                &mut public_stream,
                &mut daemon_worker,
                &identity,
                "a-framed",
                &protocol::SessionId("s-framed".to_owned()),
                &|| true,
                tokio::sync::watch::channel(None).1,
                AttachControl {
                    cancel: &CancellationToken::new(),
                    stopping: &CancellationToken::new(),
                    on_submit: &|| {},
                    hangup: None,
                },
                Vec::new(),
                Some(framed_identity),
                false,
                Some(true),
            )
            .await
        });
        fake_worker
            .write_all(&worker_bytes)
            .await
            .expect("feed the worker frames");
        bridge.await.expect("bridge task").expect("framed bridge");

        let mut delivered = Vec::new();
        public_peer
            .read_to_end(&mut delivered)
            .await
            .expect("read public frames");
        let mut cursor: &[u8] = &delivered;
        let mut frames = Vec::new();
        while !cursor.is_empty() {
            frames.push(
                protocol::AttachStreamFrame::decode(&mut cursor).expect("public attach frame"),
            );
        }
        assert_eq!(frames.len(), 5, "runtime, snapshot, replay, output, exit");
        assert_eq!(
            frames[0].kind,
            protocol::AttachStreamFrameKind::Runtime {
                runtime: protocol::SessionRuntimeIdentity::new(
                    "runtime-framed",
                    protocol::RuntimeGeneration::new(7)
                )
                .expect("runtime identity"),
            }
        );
        let protocol::AttachStreamFrameKind::Snapshot { snapshot, fragment } = &frames[1].kind
        else {
            panic!("expected a snapshot frame, got {:?}", frames[1].kind);
        };
        assert_eq!(snapshot.watermark, protocol::OutputOffset::new(5));
        assert_eq!(*fragment, None, "the test worker sent no fragment");
        assert_eq!(frames[1].payload(), b"repaint".to_vec());
        assert_eq!(
            frames[2].kind,
            protocol::AttachStreamFrameKind::Replay {
                offset: protocol::OutputOffset::new(5),
            }
        );
        assert_eq!(frames[2].payload(), b"replayed".to_vec());
        assert_eq!(
            frames[3].kind,
            protocol::AttachStreamFrameKind::Output {
                offset: protocol::OutputOffset::new(13),
            }
        );
        assert_eq!(frames[3].payload(), b"live".to_vec());
        assert_eq!(frames[4].kind, protocol::AttachStreamFrameKind::Exit);
    }

    /// A framed resume at the ring end sends no replay and no repaint: the
    /// first live `output` frame the worker sends is accepted as the stream's
    /// start instead of failing with "live output before repaint". (#2536 R12,
    /// review finding 1)
    #[tokio::test]
    async fn framed_resume_at_the_ring_end_accepts_live_output_first() {
        let identity = WorkerFrameIdentity {
            version: Version::new(9).expect("version"),
            stream_id: StreamId::new("a-resume-end").expect("stream id"),
            worker_instance_id: WorkerInstanceId::new("runtime-resume-end").expect("runtime id"),
        };
        let framed_identity = protocol::SessionRuntimeIdentity::new(
            "runtime-resume-end",
            protocol::RuntimeGeneration::new(3),
        )
        .expect("runtime identity");
        let frame = |kind, payload: &[u8]| {
            DataFrame::new(
                FrameHeader {
                    version: identity.version,
                    stream_id: identity.stream_id.clone(),
                    worker_instance_id: identity.worker_instance_id.clone(),
                    kind,
                },
                payload.to_vec(),
            )
            .expect("worker frame")
        };
        let mut worker_bytes = Vec::new();
        for worker_frame in [
            frame(FrameKind::Output { offset: 42 }, b"live-at-end"),
            frame(
                FrameKind::Close {
                    reason: CloseReason::RuntimeExited,
                },
                &[],
            ),
        ] {
            write_frame(&mut worker_bytes, &worker_frame)
                .await
                .expect("encode worker frame");
        }

        let (mut daemon_worker, mut fake_worker) = tokio::io::duplex(PUBLIC_BUFFER);
        let (mut public_stream, mut public_peer) = tokio::io::duplex(PUBLIC_BUFFER);
        let bridge = tokio::spawn(async move {
            bridge_worker_frames(
                &mut public_stream,
                &mut daemon_worker,
                &identity,
                "a-resume-end",
                &protocol::SessionId("s-resume-end".to_owned()),
                &|| true,
                tokio::sync::watch::channel(None).1,
                AttachControl {
                    cancel: &CancellationToken::new(),
                    stopping: &CancellationToken::new(),
                    on_submit: &|| {},
                    hangup: None,
                },
                Vec::new(),
                Some(framed_identity),
                true,
                Some(true),
            )
            .await
        });
        fake_worker
            .write_all(&worker_bytes)
            .await
            .expect("feed the worker frames");
        bridge.await.expect("bridge task").expect("framed bridge");

        let mut delivered = Vec::new();
        public_peer
            .read_to_end(&mut delivered)
            .await
            .expect("read public frames");
        let mut cursor: &[u8] = &delivered;
        let mut frames = Vec::new();
        while !cursor.is_empty() {
            frames.push(
                protocol::AttachStreamFrame::decode(&mut cursor).expect("public attach frame"),
            );
        }
        assert_eq!(frames.len(), 3, "runtime, output, exit");
        assert_eq!(
            frames[1].kind,
            protocol::AttachStreamFrameKind::Output {
                offset: protocol::OutputOffset::new(42),
            }
        );
        assert_eq!(frames[1].payload(), b"live-at-end".to_vec());
        assert_eq!(frames[2].kind, protocol::AttachStreamFrameKind::Exit);
    }

    /// Without a resume point, the same live-first worker stream is rejected:
    /// a framed attach that sent no resume must still start with a repaint or
    /// replay. (#2536 R12 control)
    #[tokio::test]
    async fn framed_attach_without_resume_rejects_live_output_first() {
        let identity = WorkerFrameIdentity {
            version: Version::new(9).expect("version"),
            stream_id: StreamId::new("a-no-resume").expect("stream id"),
            worker_instance_id: WorkerInstanceId::new("runtime-no-resume").expect("runtime id"),
        };
        let framed_identity = protocol::SessionRuntimeIdentity::new(
            "runtime-no-resume",
            protocol::RuntimeGeneration::new(3),
        )
        .expect("runtime identity");
        let mut worker_bytes = Vec::new();
        write_frame(
            &mut worker_bytes,
            &DataFrame::new(
                FrameHeader {
                    version: identity.version,
                    stream_id: identity.stream_id.clone(),
                    worker_instance_id: identity.worker_instance_id.clone(),
                    kind: FrameKind::Output { offset: 42 },
                },
                b"live".to_vec(),
            )
            .expect("worker frame"),
        )
        .await
        .expect("encode worker frame");

        let (mut daemon_worker, mut fake_worker) = tokio::io::duplex(PUBLIC_BUFFER);
        let (mut public_stream, _public_peer) = tokio::io::duplex(PUBLIC_BUFFER);
        let bridge = tokio::spawn(async move {
            bridge_worker_frames(
                &mut public_stream,
                &mut daemon_worker,
                &identity,
                "a-no-resume",
                &protocol::SessionId("s-no-resume".to_owned()),
                &|| true,
                tokio::sync::watch::channel(None).1,
                AttachControl {
                    cancel: &CancellationToken::new(),
                    stopping: &CancellationToken::new(),
                    on_submit: &|| {},
                    hangup: None,
                },
                Vec::new(),
                Some(framed_identity),
                false,
                Some(true),
            )
            .await
        });
        fake_worker
            .write_all(&worker_bytes)
            .await
            .expect("feed the worker frames");
        let failure = bridge
            .await
            .expect("bridge task")
            .expect_err("live output before a repaint must fail without a resume");
        let protocol = failure
            .protocol_error()
            .expect("the refusal carries a typed protocol error");
        assert_eq!(protocol.code, "worker_attach_stream_failed");
        assert!(
            format!("{protocol:?}").contains("live output before its repaint"),
            "the refusal names the missing repaint: {protocol:?}"
        );
    }

    /// A viewer's input never reaches the worker: bytes typed before the
    /// attach and during it are acknowledged by dropping them. (#2533)
    #[tokio::test]
    async fn viewer_attach_bridge_drops_client_input() {
        let identity = WorkerFrameIdentity {
            version: Version::new(1).expect("version"),
            stream_id: StreamId::new("a-viewer").expect("stream id"),
            worker_instance_id: WorkerInstanceId::new("runtime-viewer").expect("runtime id"),
        };
        let mut close = Vec::new();
        write_frame(
            &mut close,
            &DataFrame::new(
                FrameHeader {
                    version: identity.version,
                    stream_id: identity.stream_id.clone(),
                    worker_instance_id: identity.worker_instance_id.clone(),
                    kind: FrameKind::Close {
                        reason: CloseReason::RuntimeExited,
                    },
                },
                Vec::new(),
            )
            .expect("close frame"),
        )
        .await
        .expect("encode close frame");

        let (mut daemon_worker, mut fake_worker) = tokio::io::duplex(PUBLIC_BUFFER);
        let (mut public_stream, mut public_peer) = tokio::io::duplex(PUBLIC_BUFFER);
        let bridge = tokio::spawn(async move {
            bridge_worker_frames(
                &mut public_stream,
                &mut daemon_worker,
                &identity,
                "a-viewer",
                &protocol::SessionId("s-viewer".to_owned()),
                &|| false,
                tokio::sync::watch::channel(None).1,
                AttachControl {
                    cancel: &CancellationToken::new(),
                    stopping: &CancellationToken::new(),
                    on_submit: &|| {},
                    hangup: None,
                },
                b"pre-attach-input".to_vec(),
                None,
                false,
                Some(false),
            )
            .await
        });
        // The bridge is alive while it reads the worker, so this write lands
        // before the runtime closes.
        public_peer
            .write_all(b"viewer-keys")
            .await
            .expect("send viewer input");
        fake_worker
            .write_all(&close)
            .await
            .expect("close the worker stream");
        pohunek_test_support::wait::guard(
            "the viewer bridge ends without waiting for input acks",
            bridge,
        )
        .await
        .expect("the viewer bridge task ends")
        .expect("the raw viewer bridge ends without a failure");
        let forwarded = read_frame(&mut fake_worker)
            .await
            .expect("read the worker side");
        assert!(
            forwarded.is_none(),
            "a viewer's input never reaches the worker, got {forwarded:?}"
        );
    }

    /// The role the worker got at open is the mint-time decision: a grace
    /// lapse between mint and redeem can promote the stream before its bridge
    /// starts, and a `take` can demote it. The bridge reconciles its mirror
    /// with the live role once, before it forwards anything, so the worker
    /// never runs on the role the token was minted with.
    #[tokio::test]
    async fn worker_attach_bridge_reconciles_a_stale_role_at_start() {
        for (minted, live) in [(false, true), (true, false)] {
            let identity = WorkerFrameIdentity {
                version: Version::new(9).expect("version"),
                stream_id: StreamId::new("a-stale-role").expect("stream id"),
                worker_instance_id: WorkerInstanceId::new("runtime-stale-role")
                    .expect("runtime id"),
            };
            let (mut daemon_worker, mut fake_worker) = tokio::io::duplex(PUBLIC_BUFFER);
            let (mut public_stream, public_peer) = tokio::io::duplex(PUBLIC_BUFFER);
            let bridge = tokio::spawn(async move {
                bridge_worker_frames(
                    &mut public_stream,
                    &mut daemon_worker,
                    &identity,
                    "a-stale-role",
                    &protocol::SessionId("s-stale-role".to_owned()),
                    &move || live,
                    tokio::sync::watch::channel(None).1,
                    AttachControl {
                        cancel: &CancellationToken::new(),
                        stopping: &CancellationToken::new(),
                        on_submit: &|| {},
                        hangup: None,
                    },
                    Vec::new(),
                    None,
                    false,
                    Some(minted),
                )
                .await
            });

            let sent = read_frame(&mut fake_worker)
                .await
                .expect("read the worker side")
                .expect("the bridge sends the reconciling frame first");
            let (header, _) = sent.into_parts();
            assert_eq!(
                header.kind,
                FrameKind::AttachOwnership { owner: live },
                "the worker learns the live role of a stream minted {minted}"
            );

            drop(fake_worker);
            drop(public_peer);
            pohunek_test_support::wait::guard("the stale-role bridge ends", bridge)
                .await
                .expect("the bridge task ends")
                .expect("the bridge ends without a failure");
        }
    }

    /// Public input that arrives while a worker frame is only partly read must
    /// not discard the consumed bytes: the bridge keeps its pending read and
    /// still delivers that frame intact after forwarding the input.
    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "one scenario builds the worker frames, the bridge and the socket pair inline"
    )]
    async fn worker_attach_bridge_keeps_a_partly_read_frame_across_public_input() {
        let identity = WorkerFrameIdentity {
            version: Version::new(1).expect("version"),
            stream_id: StreamId::new("a-partial").expect("stream id"),
            worker_instance_id: WorkerInstanceId::new("runtime-partial").expect("runtime id"),
        };
        let frame = |kind, payload: &[u8]| {
            DataFrame::new(
                FrameHeader {
                    version: identity.version,
                    stream_id: identity.stream_id.clone(),
                    worker_instance_id: identity.worker_instance_id.clone(),
                    kind,
                },
                payload.to_vec(),
            )
            .expect("worker frame")
        };
        let mut repaint = Vec::new();
        write_frame(
            &mut repaint,
            &frame(
                FrameKind::TerminalSnapshot {
                    snapshot: TerminalSnapshot {
                        watermark: 0,
                        dimensions: Dimensions::new(80, 24).expect("dimensions"),
                        cursor: Cursor {
                            column: 0,
                            row: 0,
                            visible: true,
                        },
                        alternate_screen: false,
                        model: None,
                        format_version: None,
                        title: None,
                        progress: None,
                        visible_lines: Vec::new(),
                        links: Vec::new(),
                    },
                    fragment: None,
                },
                b"repaint-before-input",
            ),
        )
        .await
        .expect("encode repaint frame");
        let mut close = Vec::new();
        write_frame(
            &mut close,
            &frame(
                FrameKind::Close {
                    reason: CloseReason::RuntimeExited,
                },
                &[],
            ),
        )
        .await
        .expect("encode close frame");

        let (mut daemon_worker, mut fake_worker) = tokio::io::duplex(ONE_BYTE_BUFFER);
        let (mut public_stream, mut public_peer) = tokio::io::duplex(PUBLIC_BUFFER);
        let bridge = tokio::spawn(async move {
            bridge_worker_frames(
                &mut public_stream,
                &mut daemon_worker,
                &identity,
                "a-partial",
                &protocol::SessionId("s-partial".to_owned()),
                &|| true,
                tokio::sync::watch::channel(None).1,
                AttachControl {
                    cancel: &CancellationToken::new(),
                    stopping: &CancellationToken::new(),
                    on_submit: &|| {},
                    hangup: None,
                },
                Vec::new(),
                None,
                false,
                Some(true),
            )
            .await
        });

        fake_worker
            .write_all(&repaint[..PARTIAL_FRAME_BYTES])
            .await
            .expect("start the worker frame");
        public_peer
            .write_all(b"typed-mid-frame")
            .await
            .expect("send public input");
        let input = read_frame(&mut fake_worker)
            .await
            .expect("read forwarded input")
            .expect("bridge forwards public input");
        assert!(matches!(input.header().kind, FrameKind::Input { .. }));
        assert_eq!(input.payload(), b"typed-mid-frame");
        let remainder = fake_worker.write_all(&repaint[PARTIAL_FRAME_BYTES..]).await;
        let closed = fake_worker.write_all(&close).await;

        bridge
            .await
            .expect("bridge task")
            .expect("a partly read worker frame must survive public input");
        remainder.expect("finish the worker frame");
        closed.expect("close the worker stream");
        let mut delivered = Vec::new();
        public_peer
            .read_to_end(&mut delivered)
            .await
            .expect("read public output");
        assert_eq!(delivered, b"repaint-before-input");
    }

    /// A client write that carries a line end is a submitted line the agent
    /// answers; terminal replies and lone keystrokes are not.
    #[tokio::test]
    async fn worker_attach_bridge_reports_only_submitted_lines_as_input() {
        let identity = WorkerFrameIdentity {
            version: Version::new(1).expect("version"),
            stream_id: StreamId::new("a-submit").expect("stream id"),
            worker_instance_id: WorkerInstanceId::new("runtime-submit").expect("runtime id"),
        };
        let mut close = Vec::new();
        write_frame(
            &mut close,
            &DataFrame::new(
                FrameHeader {
                    version: identity.version,
                    stream_id: identity.stream_id.clone(),
                    worker_instance_id: identity.worker_instance_id.clone(),
                    kind: FrameKind::Close {
                        reason: CloseReason::RuntimeExited,
                    },
                },
                Vec::new(),
            )
            .expect("close frame"),
        )
        .await
        .expect("encode close frame");

        let submitted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (mut daemon_worker, mut fake_worker) = tokio::io::duplex(PUBLIC_BUFFER);
        let (mut public_stream, mut public_peer) = tokio::io::duplex(PUBLIC_BUFFER);
        let bridge = tokio::spawn({
            let submitted = std::sync::Arc::clone(&submitted);
            async move {
                bridge_worker_frames(
                    &mut public_stream,
                    &mut daemon_worker,
                    &identity,
                    "a-submit",
                    &protocol::SessionId("s-submit".to_owned()),
                    &|| true,
                    tokio::sync::watch::channel(None).1,
                    AttachControl {
                        cancel: &CancellationToken::new(),
                        stopping: &CancellationToken::new(),
                        on_submit: &|| {
                            submitted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        },
                        hangup: None,
                    },
                    Vec::new(),
                    None,
                    false,
                    Some(true),
                )
                .await
            }
        });

        for (typed, expected) in [(&b"\x1b[1;1R"[..], 0), (b"\x1b[I", 0), (b"ls\r", 1)] {
            public_peer.write_all(typed).await.expect("send input");
            let forwarded = read_frame(&mut fake_worker)
                .await
                .expect("read forwarded input")
                .expect("bridge forwards public input");
            assert_eq!(forwarded.payload(), typed);
            assert_eq!(
                submitted.load(std::sync::atomic::Ordering::SeqCst),
                expected,
                "after {typed:?}"
            );
        }
        fake_worker.write_all(&close).await.expect("close");
        bridge.await.expect("bridge task").expect("bridge ends");
    }

    /// The client's line counts as input when its send starts, not when the
    /// send is prepared: a send dropped before it is polled arms nothing.
    #[tokio::test]
    async fn an_attach_send_that_never_starts_reports_no_input() {
        let identity = WorkerFrameIdentity {
            version: Version::new(1).expect("version"),
            stream_id: StreamId::new("a-unstarted").expect("stream id"),
            worker_instance_id: WorkerInstanceId::new("runtime-unstarted").expect("runtime id"),
        };
        let submitted = std::sync::atomic::AtomicUsize::new(0);
        let on_submit = || {
            submitted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        };
        let (mut worker, _peer) = tokio::io::duplex(PUBLIC_BUFFER);
        let (_read, writer) = tokio::io::split(&mut worker);

        let unpolled =
            send_owned_attach_input(writer, &identity, (1, &on_submit), b"ls\r".to_vec());
        drop(unpolled);
        assert_eq!(submitted.load(std::sync::atomic::Ordering::SeqCst), 0);

        let (_read, writer) = tokio::io::split(&mut worker);
        let (_writer, sent) =
            send_owned_attach_input(writer, &identity, (2, &on_submit), b"ls\r".to_vec()).await;
        sent.expect("the send completes");
        assert_eq!(submitted.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn worker_attach_bridge_rejects_historical_replay() {
        let (daemon_worker, mut fake_worker) = UnixStream::pair().expect("worker stream pair");
        let mut data = data_stream(daemon_worker);
        let frame = DataFrame::new(
            FrameHeader {
                version: data.version,
                stream_id: data.stream_id.clone(),
                worker_instance_id: data.worker_instance_id.clone(),
                kind: FrameKind::Replay { offset: 0 },
            },
            b"historical bytes".to_vec(),
        )
        .expect("replay frame");
        write_frame(&mut fake_worker, &frame)
            .await
            .expect("write replay frame");
        let (mut public_stream, _public_peer) = tokio::io::duplex(64);

        let failure = run_worker_attach_bridge(
            &mut public_stream,
            "a-replay",
            &protocol::SessionId("s-replay".to_owned()),
            &|| true,
            tokio::sync::watch::channel(None).1,
            AttachControl {
                cancel: &CancellationToken::new(),
                stopping: &CancellationToken::new(),
                on_submit: &|| {},
                hangup: None,
            },
            &mut data,
            Vec::new(),
            None,
            false,
            None,
        )
        .await
        .expect_err("fresh attach must reject retained history replay");
        let error = failure
            .protocol_error()
            .expect("replay contract failure must be typed");
        assert_eq!(error.code, "worker_attach_stream_failed");
        assert!(error.msg.contains("historical replay"));
    }
}
