//! Framed request/response transport for the public SDK client.

use std::io;
use std::net::SocketAddr;
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::{SinkExt, StreamExt};
use overlay::{ExternalIdentity, HostTarget, OverlayRegistry, RegistryError};
use protocol::compat::{self, CompatError};
use protocol::{
    AttachHeader, DoctorReport, Event, HostGovernanceStatus, Method, ProtocolError,
    ProtocolVersion, ProtocolVersionRange, Request, Response, SessionDetectionParams,
    SessionDetectionResult, SessionId, SessionInputParams, SessionInputResult, SessionListParams,
    SessionNewParams, SessionNewResult, SessionOutputParams, SessionOutputResult,
    SessionReadParams, SessionReadResult, SessionRemoveResult, SessionRemoveTreeParams,
    SessionRemoveTreeResult, SessionResizeParams, SessionResizeResult, SessionResumeParams,
    SessionResumeResult, SessionRetentionParams, SessionScreenParams, SessionScreenResult,
    SessionSearchParams, SessionSearchResult, SessionSetMetadataParams, SessionSetMetadataResult,
    SessionStopResult, SessionWaitParams, SessionWaitResult, SessionWaitTurnParams,
    SessionWaitTurnResult, ATTENTION_CHILDREN_METADATA_KEY, ENV_DAEMON_ID, ENV_SESSION_ID,
    MAX_CONTROL_LINE_BYTES, PROTOCOL_VERSION,
};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};
use tokio_util::codec::{Decoder, Encoder, Framed, LinesCodec, LinesCodecError};

use crate::ClientError;

/// Reserved host name that routes to this machine's Unix socket.
pub const LOCAL_HOST: &str = "local";
/// Response deadline of an ordinary request when the caller sets none.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Default total deadline of one read-only request when the caller sets none.
///
/// A read (listing, inspecting, a screen or detection snapshot) must answer
/// quickly or fail; it never needs the budget a mutation or a wait does. A
/// multi-page read applies it to each page. The value comes from the same
/// constant as the `overlays.toml` default.
pub const DEFAULT_READ_DEADLINE: Duration =
    Duration::from_millis(crate::overlay_config::DEFAULT_READ_DEADLINE_MS);
/// Default connect setup and remote resolution budget of one read-only call.
///
/// It matches the discovery probe timeout, so one read costs at most one health
/// probe against a black-holed peer. The value comes from the same constant as
/// the `overlays.toml` default.
pub const DEFAULT_READ_CONNECT_TIMEOUT: Duration =
    Duration::from_millis(crate::overlay_config::DEFAULT_READ_CONNECT_TIMEOUT_MS);
/// A creation waits for bounded worker startup, the project's create hooks
/// and, with initial input, the host's configured reader grace. In a native
/// service, worker connection, initialization, and reader grace can each reach
/// 10 minutes. The pre-create and post-create hooks each run a host layer and
/// a repository layer capped at 5 minutes, 20 minutes in all. The remaining
/// 10 minutes cover the rest of creation, so this client bound does not race
/// those valid settings. A creation that asks for an input acknowledgement
/// (`input_ack_timeout_ms`) adds that window and the delivery bound
/// ([`protocol::MAX_SESSION_WAIT_MS`]) on top.
pub const SESSION_NEW_REQUEST_BUDGET_MS: u32 = 60 * 60 * 1_000;
/// Longest valid daemon bound of one lifecycle step, in milliseconds.
///
/// Worker connection, worker initialization, a job's exit timeout, and the
/// marker sweep's grace are each validated up to 10 minutes. A daemon test
/// ties this value to the daemon's validation maximum.
pub const LIFECYCLE_STEP_BOUND_MS: u32 = 10 * 60 * 1_000;
/// Signalling passes the daemon's marker sweep makes at most. A daemon test
/// ties this value to the sweep's pass limit.
pub const RESUME_SWEEP_PASSES: u32 = 3;
/// Lifecycle steps of a resume whose daemon bound is [`LIFECYCLE_STEP_BOUND_MS`]:
/// retiring the lost generation's job (1), the cleanup sweep (each signalling
/// pass waits a `SIGTERM` grace and a `SIGKILL` grace, plus one settle window),
/// the new worker's connection and initialization (2), and the rest of the
/// resume, such as the supervisor calls, the version probe and the native
/// store check (1).
const SESSION_RESUME_STEPS: u32 = 1 + (2 * RESUME_SWEEP_PASSES + 1) + 2 + 1;
/// A resume of a lost runtime waits for the previous generation's retirement,
/// a fresh marker sweep, and bounded worker startup, so its response budget
/// covers every step at its longest valid daemon bound rather than the
/// ordinary request timeout.
pub const SESSION_RESUME_REQUEST_BUDGET_MS: u32 = SESSION_RESUME_STEPS * LIFECYCLE_STEP_BOUND_MS;
/// Lifecycle steps of a stop (and of the stop a remove performs): the worker's stop, or the retirement
/// of a conflicted runtime's job (1), the cleanup sweep of a conflicted
/// runtime (each signalling pass waits a `SIGTERM` grace and a `SIGKILL`
/// grace, plus one settle window), and the rest of the call (1). A stop
/// queued behind a resume of the same session waits for that
/// operation's lifecycle lock as well; an elapsed budget then reports an
/// unknown outcome.
const SESSION_STOP_STEPS: u32 = 1 + (2 * RESUME_SWEEP_PASSES + 1) + 1;
/// A stop waits for the worker's bounded stop and, for a conflicted runtime,
/// the job's retirement and the cleanup sweep.
pub const SESSION_STOP_REQUEST_BUDGET_MS: u32 = SESSION_STOP_STEPS * LIFECYCLE_STEP_BOUND_MS;
/// Longest one worktree hook layer runs, in milliseconds. A daemon test ties
/// this value to the hook timeout the daemon enforces.
pub const WORKTREE_HOOK_TIMEOUT_MS: u32 = 5 * 60 * 1_000;
/// Hook runs a removal can wait for: the `pre-remove` and `post-remove` events,
/// each with a host layer and a repository layer.
const SESSION_REMOVE_HOOK_RUNS: u32 = 2 * 2;
/// A remove adds its worktree hooks to the stop it performs first, so its
/// budget is the stop budget plus every hook run at its timeout.
pub const SESSION_REMOVE_REQUEST_BUDGET_MS: u32 =
    SESSION_STOP_REQUEST_BUDGET_MS + SESSION_REMOVE_HOOK_RUNS * WORKTREE_HOOK_TIMEOUT_MS;
/// One `session.remove_tree` call removes up to
/// [`protocol::MAX_SESSION_REMOVE_TREE_SESSIONS`] sessions, each through the
/// normal removal safety, so its budget is the per-remove budget times the
/// cap.
#[allow(clippy::cast_possible_truncation, reason = "the tree cap fits u32")]
pub const SESSION_REMOVE_TREE_REQUEST_BUDGET_MS: u32 =
    protocol::MAX_SESSION_REMOVE_TREE_SESSIONS as u32 * SESSION_REMOVE_REQUEST_BUDGET_MS;
/// Transport headroom added to a `session.search`'s validated deadline.
///
/// One second covers capability probing, request framing, fan-out scheduling,
/// response serialization and local mesh latency beyond the daemon's own
/// bounded scan deadline.
pub const SESSION_SEARCH_RESPONSE_HEADROOM_MS: u64 = 1_000;
/// Transport processing budget added after a validated daemon-side deadline.
///
/// One second leaves room for request framing, waiter teardown, scheduling,
/// response serialization, and local mesh latency without racing the daemon's
/// authoritative overall delivery-and-wait deadline.
const DEDICATED_WAIT_TRANSPORT_HEADROOM: Duration = Duration::from_secs(1);
const REMOTE_PORT_SEPARATOR: char = '@';

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RemoteTarget<'a> {
    selector: &'a str,
    port: Option<NonZeroU16>,
}

impl<'a> RemoteTarget<'a> {
    fn parse(route: &'a str) -> Result<Self, ClientError> {
        let Some((selector, raw_port)) = route.rsplit_once(REMOTE_PORT_SEPARATOR) else {
            return Ok(Self {
                selector: route,
                port: None,
            });
        };
        if selector.is_empty() || selector.contains(REMOTE_PORT_SEPARATOR) {
            return Err(invalid_remote_route(
                route,
                "the selector must be non-empty and cannot contain '@'",
            ));
        }
        let port = raw_port
            .parse::<u16>()
            .ok()
            .and_then(NonZeroU16::new)
            .ok_or_else(|| invalid_remote_route(route, "the port must be a non-zero u16"))?;
        Ok(Self {
            selector,
            port: Some(port),
        })
    }
}

fn invalid_remote_route(route: &str, detail: &'static str) -> ClientError {
    ClientError::InvalidRemoteRoute {
        route: route.to_owned(),
        detail,
    }
}

/// Format a stable overlay selector with an explicit daemon port.
///
/// The returned value is accepted anywhere an SDK or CLI remote host is
/// accepted. The selector is still resolved through current overlay state;
/// only the discovered daemon port is retained.
///
/// # Errors
///
/// Returns [`ClientError::InvalidRemoteRoute`] when the selector is empty,
/// contains the reserved `@` separator, or `port` is zero.
pub fn remote_host_with_port(host: &str, port: u16) -> Result<String, ClientError> {
    if host.is_empty() || host.contains(REMOTE_PORT_SEPARATOR) {
        return Err(invalid_remote_route(
            host,
            "the selector must be non-empty and cannot contain '@'",
        ));
    }
    NonZeroU16::new(port)
        .ok_or_else(|| invalid_remote_route(host, "the port must be a non-zero u16"))?;
    Ok(format!("{host}{REMOTE_PORT_SEPARATOR}{port}"))
}

/// A connected SDK client over either the local Unix socket or remote TCP.
#[derive(Debug)]
pub struct Client {
    inner: ClientInner,
    endpoint: Endpoint,
    options: ClientOptions,
    selected_version: Option<ProtocolVersion>,
    origin: Option<RequestOrigin>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RequestOrigin {
    session_id: SessionId,
    daemon_id: String,
}

impl RequestOrigin {
    pub(crate) fn from_values(
        session_id: Option<String>,
        daemon_id: Option<String>,
    ) -> Result<Option<Self>, ClientError> {
        match (session_id, daemon_id) {
            (None, None) => Ok(None),
            (Some(session_id), Some(daemon_id)) => {
                let origin = Self {
                    session_id: SessionId(session_id),
                    daemon_id,
                };
                origin
                    .apply(
                        Request::new("origin-validation", "daemon.health", Value::Null)
                            .expect("constant validation request is valid"),
                    )
                    .map_err(|_error| ClientError::InvalidOriginEnvironment)?;
                Ok(Some(origin))
            }
            _ => Err(ClientError::IncompleteOriginEnvironment),
        }
    }

    pub(crate) fn apply(&self, request: Request) -> Result<Request, ClientError> {
        request
            .with_origin(Some(self.session_id.clone()), Some(self.daemon_id.clone()))
            .map_err(|_error| ClientError::InvalidOriginEnvironment)
    }
}

fn read_origin_environment(name: &str) -> Result<Option<String>, ClientError> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_value)) => Err(ClientError::InvalidOriginEnvironment),
    }
}

/// Options of [`Client::subscribe_with_options`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubscribeOptions {
    /// Ask the daemon for a `heartbeat` event whenever the stream has been
    /// quiet this long. Whole milliseconds; the daemon bounds the interval
    /// (see `host.inspect` `subscribe_heartbeat`) and refuses one outside them.
    pub heartbeat: Option<Duration>,
}

impl SubscribeOptions {
    /// Options that ask for a heartbeat every `interval` of quiet.
    #[must_use]
    pub fn with_heartbeat(interval: Duration) -> Self {
        Self {
            heartbeat: Some(interval),
        }
    }
}

/// A live subscription connection that yields raw event JSON lines.
#[derive(Debug)]
pub struct Subscription {
    inner: SubscriptionInner,
    selected_version: ProtocolVersion,
}

/// A raw, unframed control connection used for attach byte streams.
#[derive(Debug)]
#[non_exhaustive]
pub enum RawStream {
    /// Local Unix-socket transport.
    Local(UnixStream),
    /// Remote overlay TCP transport.
    Remote(TcpStream),
    /// Remote SSH transport: the stdout and stdin of `ssh <host> pohunek bridge`.
    Ssh(crate::ssh::SshStream),
}

/// Where an SDK connection takes its request origin from.
///
/// The origin is the `(session id, daemon id)` pair that attributes a request
/// to the pohunek session issuing it. Both values are an atomic pair: a
/// partial or invalid pair is rejected instead of being sent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum OriginSource {
    /// Read the pair from the `POHUNEK_SESSION_ID` and `POHUNEK_DAEMON_ID`
    /// environment variables of the calling process. Both absent means no
    /// origin; exactly one present or an invalid value is an error.
    #[default]
    Environment,
    /// Attach no origin of the connection's own and never read the process
    /// environment. A request the caller built with an explicit origin
    /// (`Request::with_origin`) keeps it, as with an environment that holds
    /// neither variable.
    Omitted,
}

impl OriginSource {
    /// Resolve the origin for one connection or discovery run.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::IncompleteOriginEnvironment`] or
    /// [`ClientError::InvalidOriginEnvironment`] for [`Self::Environment`]
    /// when the environment holds a partial or invalid pair.
    pub(crate) fn resolve(self) -> Result<Option<RequestOrigin>, ClientError> {
        self.resolve_with(read_origin_environment)
    }

    /// Resolve against an injected variable lookup; [`Self::Omitted`] never
    /// calls it.
    pub(crate) fn resolve_with(
        self,
        lookup: impl Fn(&str) -> Result<Option<String>, ClientError>,
    ) -> Result<Option<RequestOrigin>, ClientError> {
        match self {
            Self::Environment => {
                RequestOrigin::from_values(lookup(ENV_SESSION_ID)?, lookup(ENV_DAEMON_ID)?)
            }
            Self::Omitted => Ok(None),
        }
    }
}

/// Client transport settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClientOptions {
    /// Maximum time to wait for one daemon response.
    pub request_timeout: Duration,
    /// Maximum time to wait for connection setup and remote discovery.
    pub connect_timeout: Duration,
    /// Where the request origin is taken from.
    pub origin_source: OriginSource,
    request_timeout_explicit: bool,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            origin_source: OriginSource::default(),
            request_timeout_explicit: false,
        }
    }
}

impl ClientOptions {
    /// Transport settings of one read-only call.
    ///
    /// Both bounds come from the caller's configuration (`overlays.toml`):
    /// `read_connect_timeout` bounds connection setup and remote resolution,
    /// `read_deadline` bounds one response. `read_deadline` is also the
    /// caller's total budget for the call, so a caller that measures the whole
    /// operation uses it as the outer bound too.
    #[must_use]
    pub fn read(read_connect_timeout: Duration, read_deadline: Duration) -> Self {
        Self {
            request_timeout: read_deadline,
            connect_timeout: read_connect_timeout,
            origin_source: OriginSource::default(),
            request_timeout_explicit: true,
        }
    }

    /// Return options with a custom per-request response timeout.
    #[must_use]
    pub fn with_request_timeout(mut self, request_timeout: Duration) -> Self {
        self.request_timeout = request_timeout;
        self.request_timeout_explicit = true;
        self
    }

    /// Return options with a custom connection setup timeout.
    #[must_use]
    pub fn with_connect_timeout(mut self, connect_timeout: Duration) -> Self {
        self.connect_timeout = connect_timeout;
        self
    }

    /// Return options that take the request origin from `origin_source`.
    #[must_use]
    pub fn with_origin_source(mut self, origin_source: OriginSource) -> Self {
        self.origin_source = origin_source;
        self
    }
}

#[derive(Debug)]
enum ClientInner {
    Local(Conn<UnixStream>),
    Remote(Conn<TcpStream>),
    Ssh(Conn<crate::ssh::SshStream>),
}

/// Reconnectable destination for dedicated bounded wait connections.
#[derive(Debug, Clone)]
enum Endpoint {
    Local(PathBuf),
    Remote {
        host: String,
        /// Overlay the address was resolved through, when known.
        overlay: Option<String>,
        addr: SocketAddr,
        /// Host id the daemon at `addr` must report, for a static peer.
        expected_host_id: Option<String>,
    },
    /// An explicit SSH host; the same route spawns every connection.
    Ssh(crate::ssh::SshHost),
}

#[derive(Debug)]
enum SubscriptionInner {
    Local(Conn<UnixStream>),
    Remote(Conn<TcpStream>),
    Ssh(Conn<crate::ssh::SshStream>),
}

/// Newline-delimited lines in which only a terminated line is a line.
///
/// The daemon ends every line it writes with a newline. A fragment that the
/// stream ends on, as when the daemon stops in the middle of an event, is a
/// closed connection and not a line to parse.
#[derive(Debug)]
struct TerminatedLines(LinesCodec);

impl TerminatedLines {
    fn new(max_length: usize) -> Self {
        Self(LinesCodec::new_with_max_length(max_length))
    }
}

impl Decoder for TerminatedLines {
    type Item = String;
    type Error = LinesCodecError;

    fn decode(
        &mut self,
        src: &mut tokio_util::bytes::BytesMut,
    ) -> Result<Option<String>, Self::Error> {
        self.0.decode(src)
    }

    fn decode_eof(
        &mut self,
        buf: &mut tokio_util::bytes::BytesMut,
    ) -> Result<Option<String>, Self::Error> {
        let line = self.0.decode(buf)?;
        buf.clear();
        Ok(line)
    }
}

impl Encoder<String> for TerminatedLines {
    type Error = LinesCodecError;

    fn encode(
        &mut self,
        item: String,
        dst: &mut tokio_util::bytes::BytesMut,
    ) -> Result<(), Self::Error> {
        self.0.encode(item, dst)
    }
}

#[derive(Debug)]
struct Conn<S> {
    framed: Framed<S, TerminatedLines>,
    remote_host: Option<String>,
    request_timeout: Duration,
    poisoned: Option<String>,
}

/// One `session.list` page at a time over a client's connection.
struct SessionPages<'a> {
    client: &'a mut Client,
    params: protocol::SessionListParams,
}

impl crate::paging::PageSource<protocol::SessionInfo> for SessionPages<'_> {
    async fn fetch(
        &mut self,
        limit: u32,
        cursor: Option<String>,
    ) -> Result<Vec<protocol::SessionInfo>, ClientError> {
        let mut page = self.params.clone();
        page.limit = Some(limit);
        page.cursor = cursor;
        self.client
            .call_direct::<protocol::method::SessionList>(page)
            .await
    }
}

/// One `project.list` page at a time over a client's connection.
struct ProjectPages<'a> {
    client: &'a mut Client,
    params: protocol::ProjectListParams,
}

impl crate::paging::PageSource<protocol::ProjectInfo> for ProjectPages<'_> {
    async fn fetch(
        &mut self,
        limit: u32,
        cursor: Option<String>,
    ) -> Result<Vec<protocol::ProjectInfo>, ClientError> {
        let mut page = self.params.clone();
        page.limit = Some(limit);
        page.cursor = cursor;
        self.client
            .call_direct::<protocol::method::ProjectList>(page)
            .await
    }
}

/// The outcome of routing one generic `call` through the gated typed helpers:
/// either the helper already answered, or the params come back unclaimed.
enum CallGate<Params> {
    Routed(serde_json::Value),
    Unclaimed(Params),
}

impl Client {
    /// Connect to a daemon, selecting local or remote transport from `host`.
    ///
    /// Empty `host` and `"local"` connect to `socket_path`; any other host is
    /// resolved through the configured overlay and dialed over TCP.
    pub async fn connect(host: &str, socket_path: impl AsRef<Path>) -> Result<Self, ClientError> {
        Self::connect_with_options(host, socket_path, ClientOptions::default()).await
    }

    /// Connect to a daemon with explicit transport settings.
    pub async fn connect_with_options(
        host: &str,
        socket_path: impl AsRef<Path>,
        options: ClientOptions,
    ) -> Result<Self, ClientError> {
        // Validate the atomic pair before local dialing or remote discovery so
        // a partial marker can never escape on a request or be masked by I/O.
        options.origin_source.resolve()?;
        if is_local_host(host) {
            Self::connect_local_with_options(socket_path, options).await
        } else {
            let registry = crate::default_overlay_registry()?;
            Self::connect_overlay_host(host, socket_path, registry, options).await
        }
    }

    /// Connect through an explicit configured overlay registry.
    ///
    /// # Errors
    ///
    /// Returns typed registry, provider, connection, and protocol errors.
    pub async fn connect_with_registry(
        host: &str,
        socket_path: impl AsRef<Path>,
        registry: OverlayRegistry,
    ) -> Result<Self, ClientError> {
        Self::connect_with_registry_and_options(
            host,
            socket_path,
            registry,
            ClientOptions::default(),
        )
        .await
    }

    /// Connect through an explicit registry with transport settings.
    ///
    /// # Errors
    ///
    /// Returns typed registry, provider, connection, and protocol errors.
    pub async fn connect_with_registry_and_options(
        host: &str,
        socket_path: impl AsRef<Path>,
        registry: OverlayRegistry,
        options: ClientOptions,
    ) -> Result<Self, ClientError> {
        options.origin_source.resolve()?;
        if is_local_host(host) {
            Self::connect_local_with_options(socket_path, options).await
        } else {
            Self::connect_overlay_host(host, socket_path, registry, options).await
        }
    }

    /// Dial `host` after one lookup: this machine's own overlay name reaches the
    /// local socket, a peer its overlay address.
    async fn connect_overlay_host(
        host: &str,
        socket_path: impl AsRef<Path>,
        registry: OverlayRegistry,
        options: ClientOptions,
    ) -> Result<Self, ClientError> {
        match select_host(host, options.connect_timeout, &registry).await? {
            Selected::Local => Self::connect_local_with_options(socket_path, options).await,
            Selected::Route { route, port } => {
                let addr = SocketAddr::new(
                    route.addr.ip(),
                    port.map_or(route.addr.port(), NonZeroU16::get),
                );
                Self::connect_overlay_addr(
                    host.to_owned(),
                    Some(route.overlay.to_string()),
                    addr,
                    route.expected_host_id,
                    options,
                )
                .await
            }
        }
    }

    /// Connect to a host resolved once by [`resolve_host_target`].
    ///
    /// A remote host is looked up by the identity in its pinned route and
    /// errors name the host as the caller typed it.
    ///
    /// # Errors
    ///
    /// Returns typed registry, provider, connection, and protocol errors.
    pub async fn connect_resolved_with_options(
        resolved: &ResolvedHost,
        socket_path: impl AsRef<Path>,
        options: ClientOptions,
    ) -> Result<Self, ClientError> {
        options.origin_source.resolve()?;
        match resolved {
            ResolvedHost::Local => Self::connect_local_with_options(socket_path, options).await,
            ResolvedHost::Remote { .. } => {
                let registry = crate::default_overlay_registry()?;
                Self::connect_resolved_with_registry_and_options(
                    resolved,
                    socket_path,
                    registry,
                    options,
                )
                .await
            }
        }
    }

    /// Connect to a host resolved once by [`resolve_host_target`], through an
    /// explicit overlay registry.
    ///
    /// A caller that resolves several hosts in one invocation passes the same
    /// registry, so the provider is read once for all of them.
    ///
    /// # Errors
    ///
    /// Returns typed registry, provider, connection, and protocol errors.
    pub async fn connect_resolved_with_registry_and_options(
        resolved: &ResolvedHost,
        socket_path: impl AsRef<Path>,
        registry: OverlayRegistry,
        options: ClientOptions,
    ) -> Result<Self, ClientError> {
        options.origin_source.resolve()?;
        match resolved {
            ResolvedHost::Local => Self::connect_local_with_options(socket_path, options).await,
            ResolvedHost::Remote {
                pinned_route,
                display,
            } => {
                let (overlay, addr, expected_host_id) =
                    resolve_remote_addr(pinned_route.clone(), options.connect_timeout, registry)
                        .await
                        .map_err(|error| name_typed_host(error, pinned_route, display))?;
                Self::connect_overlay_addr(
                    display.clone(),
                    Some(overlay),
                    addr,
                    expected_host_id,
                    options,
                )
                .await
            }
        }
    }

    /// Connect to a local daemon Unix socket.
    pub async fn connect_local(socket_path: impl AsRef<Path>) -> Result<Self, ClientError> {
        Self::connect_local_with_options(socket_path, ClientOptions::default()).await
    }

    /// Connect to a local daemon Unix socket with explicit transport settings.
    pub async fn connect_local_with_options(
        socket_path: impl AsRef<Path>,
        options: ClientOptions,
    ) -> Result<Self, ClientError> {
        let origin = options.origin_source.resolve()?;
        let socket_path = socket_path.as_ref();
        let stream = connect_unix(socket_path, options.connect_timeout).await?;

        Ok(Self {
            inner: ClientInner::Local(Conn::new(stream, None, options)),
            endpoint: Endpoint::Local(socket_path.to_path_buf()),
            options,
            selected_version: None,
            origin,
        })
    }

    /// Connect to an explicit SSH host.
    ///
    /// The connection is the stdin and stdout of `ssh <host> pohunek bridge`,
    /// so the remote bridge reaches the daemon's owner-only Unix socket and the
    /// daemon sees a local owner connection. The fixed host key policy and the
    /// owner options of `host` are part of [`crate::SshHost`].
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::SshUnavailable`] when `ssh` cannot be started, and
    /// the usual transport errors otherwise.
    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "one async connect surface for every transport, so a caller does not change \
                  when the SSH setup grows a wait"
    )]
    pub async fn connect_ssh(
        host: &crate::ssh::SshHost,
        options: ClientOptions,
    ) -> Result<Self, ClientError> {
        let origin = options.origin_source.resolve()?;
        let stream = crate::ssh::spawn(host, options.connect_timeout)?;
        Ok(Self {
            inner: ClientInner::Ssh(Conn::new(stream, Some(host.name().to_owned()), options)),
            endpoint: Endpoint::Ssh(host.clone()),
            options,
            selected_version: None,
            origin,
        })
    }

    /// Connect to a daemon on a caller-validated `addr`.
    ///
    /// This explicit escape hatch preserves `host` for remote errors. Callers
    /// must pass a route already validated by configured overlay discovery;
    /// untrusted selectors belong in [`Self::connect_with_registry`].
    pub async fn connect_trusted_tcp_addr(
        host: impl Into<String>,
        addr: SocketAddr,
    ) -> Result<Self, ClientError> {
        Self::connect_trusted_tcp_addr_with_options(host, addr, ClientOptions::default()).await
    }

    /// Connect to a daemon on a caller-validated `addr` with transport settings.
    pub async fn connect_trusted_tcp_addr_with_options(
        host: impl Into<String>,
        addr: SocketAddr,
        options: ClientOptions,
    ) -> Result<Self, ClientError> {
        Self::connect_overlay_addr(host.into(), None, addr, None, options).await
    }

    /// Connect to a daemon on `addr`, which `overlay` resolved when it is known.
    async fn connect_overlay_addr(
        host: String,
        overlay: Option<String>,
        addr: SocketAddr,
        expected_host_id: Option<String>,
        options: ClientOptions,
    ) -> Result<Self, ClientError> {
        let origin = options.origin_source.resolve()?;
        let stream = connect_tcp(&host, overlay.as_deref(), addr, options.connect_timeout).await?;

        let mut client = Self {
            inner: ClientInner::Remote(Conn::new(stream, Some(host.clone()), options)),
            endpoint: Endpoint::Remote {
                host,
                overlay,
                addr,
                expected_host_id,
            },
            options,
            selected_version: None,
            origin,
        };
        let expected = client.expected_host_id().map(str::to_owned);
        if let Some(expected) = expected {
            client.verify_host_identity(&expected).await?;
        }
        Ok(client)
    }

    /// Send one framed control request and return the daemon's `ok` payload.
    ///
    /// The request carries the current protocol shape, the only shape in the
    /// window, so it is sent as written. A peer of another protocol version
    /// fails the call with `daemon/version_mismatch` instead of running the
    /// method: a daemon refuses the request before dispatch, and a reply that
    /// carries another version is refused on the client.
    ///
    /// A request that times out, or is answered with another request's reply,
    /// leaves its connection untrustworthy: a late reply could be read as the
    /// next request's answer. The call fails, and the next call opens a fresh
    /// connection to the same endpoint and learns the daemon's version again,
    /// so a long-lived client survives one slow reply. A timed-out request is
    /// never sent again on its own.
    pub async fn request(&mut self, request: &Request) -> Result<Value, ClientError> {
        self.replace_poisoned_connection().await?;
        let request = match &self.origin {
            Some(origin) => origin.apply(request.clone())?,
            None => request.clone(),
        };
        let request = self.negotiated_request(request).await?;
        self.send(&request).await
    }

    /// Whether the shared connection was marked unusable by a timeout or a
    /// reply that did not belong to the request.
    fn connection_is_poisoned(&self) -> bool {
        match &self.inner {
            ClientInner::Local(conn) => conn.poisoned.is_some(),
            ClientInner::Remote(conn) => conn.poisoned.is_some(),
            ClientInner::Ssh(conn) => conn.poisoned.is_some(),
        }
    }

    /// Opens a fresh connection in place of a poisoned one. Nothing learned on
    /// the old connection is kept: the daemon may have restarted on another
    /// version. When the connect fails the client stays poisoned, so the next
    /// call tries again.
    async fn replace_poisoned_connection(&mut self) -> Result<(), ClientError> {
        if !self.connection_is_poisoned() {
            return Ok(());
        }
        let fresh = self.connect_dedicated(self.options).await?;
        self.inner = fresh.inner;
        self.selected_version = None;
        Ok(())
    }

    /// Exchange one already-translated request on this connection.
    async fn send(&mut self, request: &Request) -> Result<Value, ClientError> {
        match &mut self.inner {
            ClientInner::Local(conn) => conn.request(request, &mut self.selected_version).await,
            ClientInner::Remote(conn) => conn.request(request, &mut self.selected_version).await,
            ClientInner::Ssh(conn) => conn.request(request, &mut self.selected_version).await,
        }
    }

    /// Route of the remote host this client talks to, `None` for the local daemon.
    pub(crate) fn remote_host(&self) -> Option<&str> {
        match &self.endpoint {
            Endpoint::Remote { host, .. } => Some(host),
            Endpoint::Local(_) => None,
            Endpoint::Ssh(host) => Some(host.name()),
        }
    }

    /// The host-id pin of the endpoint, `None` for the local daemon and for an
    /// SSH host, which carries no pin.
    fn expected_host_id(&self) -> Option<&str> {
        match &self.endpoint {
            Endpoint::Remote {
                expected_host_id, ..
            } => expected_host_id.as_deref(),
            Endpoint::Local(_) | Endpoint::Ssh(_) => None,
        }
    }

    /// Prove the pinned host id of this connection before any other request.
    ///
    /// The only exchange allowed before the check is the `daemon.health`
    /// version probe of the negotiation. Any failure returns that error
    /// unchanged and the connection is dropped: fail closed.
    async fn verify_host_identity(&mut self, expected: &str) -> Result<(), ClientError> {
        let request = Request::new(
            next_request_id(protocol::method::HOST_GOVERNANCE_INSPECT),
            protocol::method::HOST_GOVERNANCE_INSPECT,
            Value::Null,
        )?;
        let request = match &self.origin {
            Some(origin) => origin.apply(request)?,
            None => request,
        };
        let request = self.negotiated_request(request).await?;
        let value = self.send(&request).await?;
        let status: HostGovernanceStatus = protocol::tolerant::from_value(value)?;
        if status.host_id().as_str() == expected {
            Ok(())
        } else {
            let (host, overlay, address) = match &self.endpoint {
                Endpoint::Remote {
                    host,
                    overlay,
                    addr,
                    ..
                } => (host.clone(), overlay.clone(), addr.ip()),
                Endpoint::Local(_) => unreachable!("the pin check runs only on a remote endpoint"),
                Endpoint::Ssh(_) => unreachable!("an SSH host carries no host-id pin"),
            };
            Err(ClientError::HostIdentityMismatch {
                host,
                overlay,
                address,
                expected: expected.to_owned(),
                reported: status.host_id().as_str().to_owned(),
            })
        }
    }

    /// Translate `request` into the version this connection speaks.
    ///
    /// A connection that has not selected a version yet sends a request that
    /// means the same in every version of the window as it is; any other
    /// request waits for a `daemon.health` probe that selects the version. The
    /// probe offers only the versions the request itself allows, and a selected
    /// version outside the request's own range is refused before anything is
    /// rewritten or sent.
    async fn negotiated_request(&mut self, request: Request) -> Result<Request, ClientError> {
        let allowed = request.version_range();
        let version = match self.selected_version {
            Some(version) => version,
            None if compat::request_is_version_independent(request.method(), request.params()) => {
                return Ok(request);
            }
            None => {
                let probe_range = narrow_to_window(allowed).ok_or_else(|| {
                    ClientError::Protocol(ProtocolError::version_mismatch(
                        allowed,
                        protocol::CLIENT_PROTOCOL_VERSIONS,
                    ))
                })?;
                self.probe_version(probe_range).await?
            }
        };
        if !allowed.contains(version) {
            return Err(out_of_range_error(
                self.remote_host(),
                request.method(),
                allowed,
                version,
            ));
        }
        // The request carries exactly the version the reply will be read with, so
        // a daemon that no longer speaks it refuses the request before executing.
        // A method that forwards the asking range keeps the client's whole window
        // on the current version; it is read-only, so nothing needs refusing.
        let pinned = if version == PROTOCOL_VERSION
            && compat::RANGE_FORWARDING_METHODS.contains(&request.method())
        {
            request
        } else {
            request.with_exact_version(version)
        };
        compat::downgrade_request(pinned, version)
            .map_err(|error| request_translation_error(self.remote_host(), version, error))
    }

    /// Learn the daemon's version with a `daemon.health` exchange offering `range`.
    async fn probe_version(
        &mut self,
        range: ProtocolVersionRange,
    ) -> Result<ProtocolVersion, ClientError> {
        let probe = Request::new(
            next_request_id(protocol::method::DAEMON_HEALTH),
            protocol::method::DAEMON_HEALTH,
            Value::Null,
        )?
        .with_version_range(range);
        let probe = match &self.origin {
            Some(origin) => origin.apply(probe)?,
            None => probe,
        };
        self.send(&probe).await?;
        self.selected_version.ok_or_else(|| {
            ClientError::Framing(
                "daemon health response did not select a protocol version".to_owned(),
            )
        })
    }

    /// Send one typed control-method request and decode its success payload.
    ///
    /// This is the public SDK path for normal request/response methods.
    /// `session.input`, `session.new`, `session.resume`,
    /// `session.stop`, `session.remove`, `session.remove_accepting_unconfirmed`,
    /// `session.wait`, `session.wait_turn`, `session.output`, `session.list`,
    /// `project.list`, `session.retention.sweep`, and `session.remove_tree`
    /// take the same
    /// dedicated-connection budgets and capability gates as their typed
    /// helpers. The lower-level
    /// [`Self::request`] remains available for callers that need raw JSON
    /// envelopes or are testing framing behavior directly.
    pub async fn call<M>(&mut self, params: M::Params) -> Result<M::Output, ClientError>
    where
        M: Method,
    {
        match self.call_gated::<M>(M::NAME, params).await? {
            CallGate::Routed(value) => Ok(protocol::tolerant::from_value(value)?),
            CallGate::Unclaimed(params) => self.call_direct::<M>(params).await,
        }
    }

    /// Routes one generic `call` through the gated typed helper when the
    /// method name matches, handing the params back for an unclaimed method.
    async fn call_gated<M>(
        &mut self,
        name: &'static str,
        params: M::Params,
    ) -> Result<CallGate<M::Params>, ClientError>
    where
        M: Method,
    {
        if name == protocol::method::SESSION_INPUT {
            let params =
                serde_json::from_value::<SessionInputParams>(serde_json::to_value(params)?)?;
            let result = self.session_input(params).await?;
            return Ok(CallGate::Routed(serde_json::to_value(result)?));
        }
        if name == protocol::method::SESSION_WAIT_TURN {
            let params =
                serde_json::from_value::<SessionWaitTurnParams>(serde_json::to_value(params)?)?;
            let result = self.session_wait_turn(params).await?;
            return Ok(CallGate::Routed(serde_json::to_value(result)?));
        }
        if name == protocol::method::SESSION_NEW {
            let params = serde_json::from_value::<SessionNewParams>(serde_json::to_value(params)?)?;
            let result = self.session_new(params).await?;
            return Ok(CallGate::Routed(serde_json::to_value(result)?));
        }
        if name == protocol::method::SESSION_RESUME {
            let params =
                serde_json::from_value::<SessionResumeParams>(serde_json::to_value(params)?)?;
            let result = self.session_resume_with(params).await?;
            return Ok(CallGate::Routed(serde_json::to_value(result)?));
        }
        if name == protocol::method::SESSION_STOP {
            let session_id = serde_json::from_value::<SessionId>(serde_json::to_value(params)?)?;
            let result = self.session_stop(session_id).await?;
            return Ok(CallGate::Routed(serde_json::to_value(result)?));
        }
        if name == protocol::method::SESSION_REMOVE {
            let session_id = serde_json::from_value::<SessionId>(serde_json::to_value(params)?)?;
            let result = self.session_remove(session_id).await?;
            return Ok(CallGate::Routed(serde_json::to_value(result)?));
        }
        if name == protocol::method::SESSION_REMOVE_ACCEPTING_UNCONFIRMED {
            let session_id = serde_json::from_value::<SessionId>(serde_json::to_value(params)?)?;
            let result = self
                .session_remove_accepting_unconfirmed(session_id)
                .await?;
            return Ok(CallGate::Routed(serde_json::to_value(result)?));
        }
        if name == protocol::method::SESSION_WAIT {
            let params =
                serde_json::from_value::<SessionWaitParams>(serde_json::to_value(params)?)?;
            let result = self.session_wait(params).await?;
            return Ok(CallGate::Routed(serde_json::to_value(result)?));
        }
        if name == protocol::method::COMMAND_RUN {
            let params = serde_json::from_value::<protocol::CommandRunParams>(
                serde_json::to_value(params)?,
            )?;
            let result = self.command_run(params).await?;
            return Ok(CallGate::Routed(serde_json::to_value(result)?));
        }
        if name == protocol::method::SESSION_OUTPUT {
            let params =
                serde_json::from_value::<SessionOutputParams>(serde_json::to_value(params)?)?;
            let result = self.session_output(params).await?;
            return Ok(CallGate::Routed(serde_json::to_value(result)?));
        }
        if name == protocol::method::SESSION_SEARCH {
            let params =
                serde_json::from_value::<SessionSearchParams>(serde_json::to_value(params)?)?;
            let result = self.session_search(params).await?;
            return Ok(CallGate::Routed(serde_json::to_value(result)?));
        }
        if name == protocol::method::PROJECT_LIST {
            let params = serde_json::from_value::<protocol::ProjectListParams>(
                serde_json::to_value(params)?,
            )?;
            let result = self.project_list(params).await?;
            return Ok(CallGate::Routed(serde_json::to_value(result)?));
        }
        if name == protocol::method::SESSION_LIST {
            let params =
                serde_json::from_value::<SessionListParams>(serde_json::to_value(params)?)?;
            let result = self.session_list(params).await?;
            return Ok(CallGate::Routed(serde_json::to_value(result)?));
        }
        if name == protocol::method::SESSION_RETENTION_SWEEP {
            let params =
                serde_json::from_value::<SessionRetentionParams>(serde_json::to_value(params)?)?;
            let result = self.session_retention_sweep(params).await?;
            return Ok(CallGate::Routed(serde_json::to_value(result)?));
        }
        if name == protocol::method::SESSION_REMOVE_TREE {
            let params =
                serde_json::from_value::<SessionRemoveTreeParams>(serde_json::to_value(params)?)?;
            let result = self.session_remove_tree(params).await?;
            return Ok(CallGate::Routed(serde_json::to_value(result)?));
        }
        Ok(CallGate::Unclaimed(params))
    }

    /// Start a session on a dedicated connection whose response budget covers
    /// the daemon's bounded creation: worker startup, the project's create
    /// hooks and, with initial input, the wait for the agent's reader.
    pub async fn session_new(
        &mut self,
        params: SessionNewParams,
    ) -> Result<SessionNewResult, ClientError> {
        self.session_new_asking(params, false).await
    }

    /// [`Self::session_new`] for a caller that shows the owner the repository
    /// hook scripts without an answer: with `ask_repo_hooks` such a start
    /// fails with `hook_answer_needed` before anything is made (see
    /// [`protocol::SessionNewHookQuestion`]).
    ///
    /// # Errors
    ///
    /// As [`Self::session_new`].
    pub async fn session_new_asking(
        &mut self,
        mut params: SessionNewParams,
        ask_repo_hooks: bool,
    ) -> Result<SessionNewResult, ClientError> {
        if params.input.is_some() {
            params.extended_input_ready_wait = Some(true);
        }
        let timeout = lifecycle_request_timeout(self.options, session_new_budget_ms(&params));
        let mut client = self
            .connect_dedicated(self.options.with_request_timeout(timeout))
            .await?;
        // A daemon that predates `secret_env` drops the field and would start the
        // agent without its credential, one that predates `client_request_id`
        // would create a second session on a retry, one that predates
        // `context_package_digest` would leave the context files unpinned, one
        // that predates `fetch_ref` would silently drop the extra fetch, one
        // that predates `agent_options` would launch every option with its
        // default, one that predates `skip_repo_hooks` would run the
        // repository's hooks, and one that predates attention isolation would
        // store the reserved flag without honoring it, so the flags are
        // checked on the same connection before any of them leaves the
        // process.
        if !params.secret_env.is_empty()
            || params.client_request_id.is_some()
            || params.context_package_digest.is_some()
            || params.fetch_ref.is_some()
            || !params.agent_options.is_empty()
            || params.skip_repo_hooks
            || new_params_set_attention_flag(&params)
        {
            let capabilities = client
                .host_inspect_with(protocol::HostInspectParams {
                    skip_runtime_probes: Some(true),
                })
                .await?;
            if !params.secret_env.is_empty() && !capabilities.session_new_secret_env_supported {
                return Err(ClientError::Protocol(
                    ProtocolError::session_new_secret_env_unsupported(self.remote_host()),
                ));
            }
            if params.client_request_id.is_some() && !capabilities.session_new_request_id_supported
            {
                return Err(ClientError::Protocol(
                    ProtocolError::session_new_request_id_unsupported(self.remote_host()),
                ));
            }
            if params.context_package_digest.is_some()
                && !capabilities.session_new_context_pin_supported
            {
                return Err(ClientError::Protocol(
                    ProtocolError::session_new_context_pin_unsupported(self.remote_host()),
                ));
            }
            if params.fetch_ref.is_some() && !capabilities.session_new_fetch_ref_supported {
                return Err(ClientError::Protocol(
                    ProtocolError::session_new_fetch_ref_unsupported(self.remote_host()),
                ));
            }
            if !params.agent_options.is_empty() && !capabilities.session_new_agent_options_supported
            {
                return Err(ClientError::Protocol(
                    ProtocolError::session_new_agent_options_unsupported(self.remote_host()),
                ));
            }
            if params.skip_repo_hooks && !capabilities.session_new_skip_repo_hooks_supported {
                return Err(ClientError::Protocol(
                    ProtocolError::session_new_skip_repo_hooks_unsupported(self.remote_host()),
                ));
            }
            if new_params_set_attention_flag(&params)
                && !capabilities.session_attention_isolation_supported
            {
                return Err(ClientError::Protocol(
                    ProtocolError::session_attention_isolation_unsupported(self.remote_host()),
                ));
            }
        }
        if !ask_repo_hooks {
            return client
                .call_direct::<protocol::method::SessionNew>(params)
                .await;
        }
        let mut wire = serde_json::to_value(params)?;
        if let (Some(wire), serde_json::Value::Object(question)) = (
            wire.as_object_mut(),
            serde_json::to_value(protocol::SessionNewHookQuestion { ask_repo_hooks })?,
        ) {
            wire.extend(question);
        }
        let request = Request::new(
            next_request_id(protocol::method::SESSION_NEW),
            protocol::method::SESSION_NEW,
            wire,
        )?;
        let value = client.request(&request).await?;
        Ok(protocol::tolerant::from_value(value)?)
    }

    async fn call_direct<M>(&mut self, params: M::Params) -> Result<M::Output, ClientError>
    where
        M: Method,
    {
        let request = Request::new(
            next_request_id(M::NAME),
            M::NAME,
            serde_json::to_value(params)?,
        )?;
        let value = self.request(&request).await?;
        Ok(protocol::tolerant::from_value(value)?)
    }

    /// `host.inspect` with explicit parameters.
    ///
    /// [`Self::call`] with [`protocol::method::HostInspect`] sends canonical
    /// `null` parameters and gets the full inventory; this sends `params`, for
    /// example to skip the runtime inventory. A daemon that predates the
    /// parameters ignores them and answers the full inventory.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when transport, protocol, or decoding fails.
    pub async fn host_inspect_with(
        &mut self,
        params: protocol::HostInspectParams,
    ) -> Result<protocol::HostCapabilities, ClientError> {
        let request = Request::new(
            next_request_id(protocol::method::HOST_INSPECT),
            protocol::method::HOST_INSPECT,
            serde_json::to_value(params)?,
        )?;
        let value = self.request(&request).await?;
        Ok(protocol::tolerant::from_value(value)?)
    }

    /// Probe the daemon and return the negotiated protocol version it reports.
    pub async fn handshake(&mut self) -> Result<ProtocolVersion, ClientError> {
        let _result = self.call::<protocol::method::DaemonHealth>(()).await?;
        self.selected_version.ok_or_else(|| {
            ClientError::Framing(
                "daemon health response did not select a protocol version".to_owned(),
            )
        })
    }

    /// Inspect the host's stable identity and safe governance status.
    ///
    /// This is a read-only request with canonical `null` parameters. The
    /// returned status intentionally contains no approval private material.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the selected transport cannot exchange the
    /// request or the daemon returns an invalid or unsuccessful response.
    pub async fn host_governance_inspect(&mut self) -> Result<HostGovernanceStatus, ClientError> {
        self.call::<protocol::method::HostGovernanceInspect>(())
            .await
    }

    /// Run the daemon's redacted host diagnostics.
    ///
    /// This read-only request uses canonical `null` parameters and returns the
    /// report without exposing daemon persistence details through the SDK.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when transport or response decoding fails.
    pub async fn daemon_doctor(&mut self) -> Result<DoctorReport, ClientError> {
        let result = self.call::<protocol::method::DaemonDoctor>(()).await?;
        Ok(result.report)
    }

    /// Returns the version selected by the first valid response on this connection.
    #[must_use]
    pub const fn selected_version(&self) -> Option<ProtocolVersion> {
        self.selected_version
    }

    /// Read one current terminal screen from the connected host.
    pub async fn session_screen(
        &mut self,
        params: SessionScreenParams,
    ) -> Result<SessionScreenResult, ClientError> {
        self.call::<protocol::method::SessionScreen>(params).await
    }

    /// Preview the active detector's manifest regions.
    pub async fn session_detection(
        &mut self,
        params: SessionDetectionParams,
    ) -> Result<SessionDetectionResult, ClientError> {
        self.call::<protocol::method::SessionDetection>(params)
            .await
    }

    /// Read bounded current-screen text without attaching.
    pub async fn session_read(
        &mut self,
        params: SessionReadParams,
    ) -> Result<SessionReadResult, ClientError> {
        self.call::<protocol::method::SessionRead>(params).await
    }

    /// Read bounded retained output, using a dedicated connection when it waits.
    pub async fn session_output(
        &mut self,
        params: SessionOutputParams,
    ) -> Result<SessionOutputResult, ClientError> {
        if let Some(wait_ms) = params.wait_ms() {
            self.call_dedicated::<protocol::method::SessionOutput>(params, wait_ms)
                .await
        } else {
            self.call_direct::<protocol::method::SessionOutput>(params)
                .await
        }
    }

    /// Search the retained output rings of the selected sessions.
    ///
    /// The daemon must advertise `session_search_supported`: an older daemon
    /// answers `method_not_found` before it touches anything, so the client
    /// refuses to send without the flag. The call runs on a dedicated
    /// connection whose response budget is the requested or default deadline
    /// plus headroom, so the search cannot outlive its own wire timeout.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the transport fails, the daemon lacks the
    /// method, or the daemon reports an error such as
    /// `session_search_pattern_invalid`.
    pub async fn session_search(
        &mut self,
        params: SessionSearchParams,
    ) -> Result<SessionSearchResult, ClientError> {
        let mut probe = self
            .connect_dedicated(
                self.options
                    .with_request_timeout(self.options.request_timeout),
            )
            .await?;
        let capabilities = probe
            .host_inspect_with(protocol::HostInspectParams {
                skip_runtime_probes: Some(true),
            })
            .await?;
        if !capabilities.session_search_supported {
            return Err(ClientError::Protocol(
                protocol::ProtocolError::session_search_unsupported(self.remote_host()),
            ));
        }
        let budget = u64::from(
            params
                .timeout_ms()
                .unwrap_or(protocol::DEFAULT_SESSION_SEARCH_TIMEOUT_MS),
        ) + SESSION_SEARCH_RESPONSE_HEADROOM_MS;
        self.call_dedicated::<protocol::method::SessionSearch>(
            params,
            u32::try_from(budget).unwrap_or(u32::MAX),
        )
        .await
    }

    /// List projects. An explicit `limit` is one request, in id order; without
    /// one the whole matching set is collected by following `cursor` page by
    /// page (see [`crate::paging::every_page`]), so it never has to fit one
    /// control line, and is returned ordered by label, then id.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the transport fails, the daemon reports an
    /// error, or a page does not follow its cursor.
    pub async fn project_list(
        &mut self,
        params: protocol::ProjectListParams,
    ) -> Result<Vec<protocol::ProjectInfo>, ClientError> {
        if params.limit.is_some() {
            return self
                .call_direct::<protocol::method::ProjectList>(params)
                .await;
        }
        let mut source = ProjectPages {
            client: self,
            params,
        };
        let mut projects =
            crate::paging::every_page(&crate::paging::PROJECT_LIST, &mut source).await?;
        // Pages follow the id; the listing reads by label.
        projects.sort_by(|a, b| a.label.cmp(&b.label).then_with(|| a.id.cmp(&b.id)));
        Ok(projects)
    }

    /// List sessions, refusing before sending when a tree filter needs a
    /// daemon that does not advertise it.
    ///
    /// A filter of `TopLevel` or `HasSpawnedBy` is checked on the same
    /// connection first: a daemon that predates the filters would ignore
    /// them silently and return the wrong set, so the check fails with
    /// `session_list_tree_filters_unsupported` before `session.list` goes
    /// out. Any other filter list skips the probe and is sent directly.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the transport fails, the daemon reports
    /// an error, or the daemon predates tree list filters.
    pub async fn session_list(
        &mut self,
        params: protocol::SessionListParams,
    ) -> Result<Vec<protocol::SessionInfo>, ClientError> {
        let needs_tree = params.filters.iter().any(|filter| {
            matches!(
                filter,
                protocol::SessionListFilter::TopLevel | protocol::SessionListFilter::HasSpawnedBy
            )
        });
        if needs_tree {
            let mut probe = self
                .connect_dedicated(
                    self.options
                        .with_request_timeout(self.options.request_timeout),
                )
                .await?;
            let capabilities = probe
                .host_inspect_with(protocol::HostInspectParams {
                    skip_runtime_probes: Some(true),
                })
                .await?;
            if !capabilities.session_list_tree_filters_supported {
                return Err(ClientError::Protocol(
                    protocol::ProtocolError::session_list_tree_filters_unsupported(
                        self.remote_host(),
                    ),
                ));
            }
        }
        if params.limit.is_some() {
            return self
                .call_direct::<protocol::method::SessionList>(params)
                .await;
        }
        let mut source = SessionPages {
            client: self,
            params,
        };
        crate::paging::every_page(&crate::paging::SESSION_LIST, &mut source).await
    }

    /// Run a retention sweep, refusing a selector the daemon cannot honor.
    ///
    /// A sweep with `spawned_by` or `session_ids` set is checked on the same
    /// connection first: a daemon that predates the selector would ignore it
    /// and sweep everything eligible, so the check fails with
    /// `session_retention_selector_unsupported` before `session.retention.sweep`
    /// goes out. A selector-free sweep is sent directly.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the transport fails, the daemon reports
    /// an error, or the daemon predates sweep selectors.
    pub async fn session_retention_sweep(
        &mut self,
        params: protocol::SessionRetentionParams,
    ) -> Result<protocol::SessionRetentionResult, ClientError> {
        if params.spawned_by.is_some() || params.session_ids.is_some() {
            let mut probe = self
                .connect_dedicated(
                    self.options
                        .with_request_timeout(self.options.request_timeout),
                )
                .await?;
            let capabilities = probe
                .host_inspect_with(protocol::HostInspectParams {
                    skip_runtime_probes: Some(true),
                })
                .await?;
            if !capabilities.session_retention_selector_supported {
                return Err(ClientError::Protocol(
                    protocol::ProtocolError::session_retention_selector_unsupported(
                        self.remote_host(),
                    ),
                ));
            }
        }
        self.call_direct::<protocol::method::SessionRetentionSweep>(params)
            .await
    }

    /// Run a command an installed package declared, on a dedicated connection
    /// whose response budget follows the run's wire timeout.
    ///
    /// A request that omits `timeout_ms` is bounded by
    /// [`protocol::MAX_COMMAND_TIMEOUT_MS`], the ceiling the daemon applies.
    /// A daemon of the current protocol version that does not implement the
    /// method fails with `command_unsupported`; a daemon of another protocol
    /// version fails the call with `daemon/version_mismatch` instead.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the transport fails or the daemon reports a
    /// `command_*` error.
    pub async fn command_run(
        &mut self,
        params: protocol::CommandRunParams,
    ) -> Result<protocol::CommandRunResult, ClientError> {
        let timeout_ms = params
            .timeout_ms
            .map_or(protocol::MAX_COMMAND_TIMEOUT_MS, |ms| {
                ms.min(protocol::MAX_COMMAND_TIMEOUT_MS)
            });
        self.call_dedicated::<protocol::method::CommandRun>(params, timeout_ms)
            .await
            .map_err(command_unsupported)
    }

    /// Resolve one setup entry of a package to its verified program path.
    ///
    /// The daemon only resolves the entry; the caller runs the program. The
    /// method is local-only, so a remote daemon answers `command_setup_not_local`.
    /// A daemon that does not implement the method maps the same way as
    /// [`Self::command_run`]: `command_unsupported` for the current protocol
    /// version, `daemon/version_mismatch` for another.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the transport fails or the daemon reports a
    /// `command_*` error.
    pub async fn package_setup_resolve(
        &mut self,
        params: protocol::SetupResolveParams,
    ) -> Result<protocol::SetupResolveResult, ClientError> {
        self.call_direct::<protocol::method::PackageSetupResolve>(params)
            .await
            .map_err(command_unsupported)
    }

    /// Wait for a session predicate on a dedicated bounded connection.
    pub async fn session_wait(
        &mut self,
        params: SessionWaitParams,
    ) -> Result<SessionWaitResult, ClientError> {
        let timeout_ms = params.timeout_ms();
        self.call_dedicated::<protocol::method::SessionWait>(params, timeout_ms)
            .await
    }

    /// Wait for the next turn event of one or more sessions on a dedicated
    /// connection.
    ///
    /// The connection deadline follows `timeout_ms` plus transport headroom.
    /// When the request leaves the duration to the daemon default, the client
    /// cannot know that default and bounds the connection by
    /// [`protocol::MAX_SESSION_WAIT_TURN_MS`], the ceiling no daemon setting
    /// may exceed. A daemon of another protocol version fails the call with
    /// `daemon/version_mismatch` before any method runs.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the transport fails or the daemon reports
    /// an error such as `session_wait_limit_exceeded`, `session_not_found`, or
    /// `session_waiter_limit_reached`.
    pub async fn session_wait_turn(
        &mut self,
        params: SessionWaitTurnParams,
    ) -> Result<SessionWaitTurnResult, ClientError> {
        let timeout_ms = params
            .timeout_ms()
            .unwrap_or(protocol::MAX_SESSION_WAIT_TURN_MS);
        self.call_dedicated::<protocol::method::SessionWaitTurn>(params, timeout_ms)
            .await
    }

    /// Deliver input with an optional dedicated overall-deadline connection.
    pub async fn session_input(
        &mut self,
        mut params: SessionInputParams,
    ) -> Result<SessionInputResult, ClientError> {
        if let Some(wait) = params.wait.as_mut() {
            wait.until.get_or_insert_with(Vec::new);
            let wait = wait.clone();
            let timeout_ms = validated_input_wait_timeout(&wait)?;
            let result = self
                .call_dedicated::<protocol::method::SessionInput>(params, timeout_ms)
                .await?;
            validate_input_wait_result(&wait, &result)?;
            Ok(result)
        } else {
            self.call_direct::<protocol::method::SessionInput>(params)
                .await
        }
    }

    /// Resume one logical session through the typed lifecycle API.
    ///
    /// Refuses a host profile that changed since the session was launched; use
    /// [`Self::session_resume_with`] to accept the change.
    pub async fn session_resume(
        &mut self,
        session_id: SessionId,
    ) -> Result<SessionResumeResult, ClientError> {
        self.session_resume_with(SessionResumeParams::new(session_id, false))
            .await
    }

    /// Resume one logical session with an explicit decision on a changed host
    /// profile. The daemon honors `accept_profile_change` on its local control
    /// socket only.
    ///
    /// Runs on a dedicated connection whose response budget covers the
    /// daemon's bounded retirement, cleanup sweep, and worker startup; an
    /// explicit request timeout overrides it. An elapsed deadline returns
    /// [`ClientError::SessionResumeOutcomeUnknown`]: the resume may still
    /// complete.
    pub async fn session_resume_with(
        &mut self,
        params: SessionResumeParams,
    ) -> Result<SessionResumeResult, ClientError> {
        self.call_lifecycle::<protocol::method::SessionResume>(
            params,
            SESSION_RESUME_REQUEST_BUDGET_MS,
            |host, timeout| ClientError::SessionResumeOutcomeUnknown { host, timeout },
        )
        .await
    }

    /// Stop one live session through the typed lifecycle API.
    ///
    /// Runs on a dedicated connection whose response budget covers the
    /// worker's bounded stop and a conflicted runtime's retirement and cleanup
    /// sweep; an explicit request timeout overrides it. An elapsed deadline
    /// returns [`ClientError::SessionStopOutcomeUnknown`]: the stop may still
    /// complete, and a repeated stop is idempotent.
    pub async fn session_stop(
        &mut self,
        session_id: SessionId,
    ) -> Result<SessionStopResult, ClientError> {
        self.call_lifecycle::<protocol::method::SessionStop>(
            session_id,
            SESSION_STOP_REQUEST_BUDGET_MS,
            |host, timeout| ClientError::SessionStopOutcomeUnknown { host, timeout },
        )
        .await
    }

    /// Remove one session from the daemon's registry, stopping it first when
    /// it is live.
    ///
    /// The budget is the stop's plus the worktree hooks a removal runs; the
    /// call returns [`ClientError::SessionRemoveOutcomeUnknown`] when the
    /// deadline elapses.
    pub async fn session_remove(
        &mut self,
        session_id: SessionId,
    ) -> Result<SessionRemoveResult, ClientError> {
        self.call_lifecycle::<protocol::method::SessionRemove>(
            session_id,
            SESSION_REMOVE_REQUEST_BUDGET_MS,
            |host, timeout| ClientError::SessionRemoveOutcomeUnknown { host, timeout },
        )
        .await
    }

    /// Remove one session, consenting for this call only to accept processes
    /// whose runtime membership cannot be proven.
    ///
    /// The budget is the stop's plus the worktree hooks a removal runs; the
    /// call returns [`ClientError::SessionRemoveOutcomeUnknown`] when the
    /// deadline elapses.
    pub async fn session_remove_accepting_unconfirmed(
        &mut self,
        session_id: SessionId,
    ) -> Result<SessionRemoveResult, ClientError> {
        self.call_lifecycle::<protocol::method::SessionRemoveAcceptingUnconfirmed>(
            session_id,
            SESSION_REMOVE_REQUEST_BUDGET_MS,
            |host, timeout| ClientError::SessionRemoveOutcomeUnknown { host, timeout },
        )
        .await
    }

    /// Remove a session together with its descendants, deepest first.
    ///
    /// The daemon must advertise
    /// `session_remove_tree_supported`: an older daemon answers
    /// `method_not_found` before it touches anything, so the client refuses
    /// to send without the flag. The budget is the per-remove budget times
    /// the tree cap; the call returns
    /// [`ClientError::SessionRemoveTreeOutcomeUnknown`] when the deadline
    /// elapses.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the transport fails, the daemon lacks
    /// the method, or the daemon reports an error such as
    /// `session_not_found`.
    pub async fn session_remove_tree(
        &mut self,
        params: SessionRemoveTreeParams,
    ) -> Result<SessionRemoveTreeResult, ClientError> {
        let mut probe = self
            .connect_dedicated(
                self.options
                    .with_request_timeout(self.options.request_timeout),
            )
            .await?;
        let capabilities = probe
            .host_inspect_with(protocol::HostInspectParams {
                skip_runtime_probes: Some(true),
            })
            .await?;
        if !capabilities.session_remove_tree_supported {
            return Err(ClientError::Protocol(
                protocol::ProtocolError::session_remove_tree_unsupported(self.remote_host()),
            ));
        }
        self.call_lifecycle::<protocol::method::SessionRemoveTree>(
            params,
            SESSION_REMOVE_TREE_REQUEST_BUDGET_MS,
            |host, timeout| ClientError::SessionRemoveTreeOutcomeUnknown { host, timeout },
        )
        .await
    }

    /// Run one lifecycle request on a dedicated connection whose response
    /// budget is `budget_ms`; an elapsed deadline becomes the method's
    /// outcome-unknown error.
    async fn call_lifecycle<M>(
        &mut self,
        params: M::Params,
        budget_ms: u32,
        outcome_unknown: fn(Option<String>, Duration) -> ClientError,
    ) -> Result<M::Output, ClientError>
    where
        M: Method,
    {
        let timeout = lifecycle_request_timeout(self.options, budget_ms);
        let mut client = self
            .connect_dedicated(self.options.with_request_timeout(timeout))
            .await?;
        client
            .call_direct::<M>(params)
            .await
            .map_err(|error| match error {
                ClientError::RequestTimeout { host, timeout } => outcome_unknown(host, timeout),
                other => other,
            })
    }

    /// Resize one managed terminal through the typed lifecycle API.
    pub async fn session_resize(
        &mut self,
        params: SessionResizeParams,
    ) -> Result<SessionResizeResult, ClientError> {
        self.call::<protocol::method::SessionResize>(params).await
    }

    /// Merge owner-controlled session metadata through the typed lifecycle API.
    pub async fn session_set_metadata(
        &mut self,
        params: SessionSetMetadataParams,
    ) -> Result<SessionSetMetadataResult, ClientError> {
        // A daemon that predates attention isolation stores the reserved flag
        // without honoring it; clearing the key is always sent.
        if metadata_sets_attention_flag(&params.metadata) {
            let capabilities = self
                .connect_dedicated(self.options)
                .await?
                .host_inspect_with(protocol::HostInspectParams {
                    skip_runtime_probes: Some(true),
                })
                .await?;
            if !capabilities.session_attention_isolation_supported {
                return Err(ClientError::Protocol(
                    ProtocolError::session_attention_isolation_unsupported(self.remote_host()),
                ));
            }
        }
        self.call::<protocol::method::SessionSetMetadata>(params)
            .await
    }

    pub(crate) async fn call_dedicated<M>(
        &self,
        params: M::Params,
        wire_timeout_ms: u32,
    ) -> Result<M::Output, ClientError>
    where
        M: Method,
    {
        let request_timeout =
            dedicated_request_timeout(self.options.request_timeout, wire_timeout_ms);
        let options = self.options.with_request_timeout(request_timeout);
        let mut client = self.connect_dedicated(options).await?;
        client.call_direct::<M>(params).await
    }

    /// The version a dedicated connection starts with: the one this connection
    /// selected, unless the connection went bad and nothing it learned counts.
    fn inherited_version(&self) -> Option<ProtocolVersion> {
        if self.connection_is_poisoned() {
            None
        } else {
            self.selected_version
        }
    }

    async fn connect_dedicated(&self, options: ClientOptions) -> Result<Self, ClientError> {
        match &self.endpoint {
            Endpoint::Local(socket_path) => {
                let stream = connect_unix(socket_path, options.connect_timeout).await?;
                Ok(Self {
                    inner: ClientInner::Local(Conn::new(stream, None, options)),
                    endpoint: Endpoint::Local(socket_path.clone()),
                    options,
                    selected_version: self.inherited_version(),
                    origin: self.origin.clone(),
                })
            }
            Endpoint::Remote {
                host,
                overlay,
                addr,
                expected_host_id,
            } => {
                let stream =
                    connect_tcp(host, overlay.as_deref(), *addr, options.connect_timeout).await?;
                let mut client = Self {
                    inner: ClientInner::Remote(Conn::new(stream, Some(host.clone()), options)),
                    endpoint: Endpoint::Remote {
                        host: host.clone(),
                        overlay: overlay.clone(),
                        addr: *addr,
                        expected_host_id: expected_host_id.clone(),
                    },
                    options,
                    selected_version: self.inherited_version(),
                    origin: self.origin.clone(),
                };
                if let Some(expected) = expected_host_id {
                    client.verify_host_identity(expected).await?;
                }
                Ok(client)
            }
            Endpoint::Ssh(host) => {
                let stream = crate::ssh::spawn(host, options.connect_timeout)?;
                Ok(Self {
                    inner: ClientInner::Ssh(Conn::new(
                        stream,
                        Some(host.name().to_owned()),
                        options,
                    )),
                    endpoint: Endpoint::Ssh(host.clone()),
                    options,
                    selected_version: self.inherited_version(),
                    origin: self.origin.clone(),
                })
            }
        }
    }

    /// Subscribe with typed options and return a live event stream.
    ///
    /// A heartbeat is requested only after `host.inspect` shows the daemon
    /// serves it, so a daemon that predates heartbeats is never sent
    /// `heartbeat_ms`.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Protocol`] with `subscribe_heartbeat_unsupported`
    /// when a heartbeat is requested from a daemon that does not serve it, with
    /// `heartbeat_out_of_range` when the interval is outside the daemon's
    /// bounds, and the usual transport errors otherwise.
    pub async fn subscribe_with_options(
        mut self,
        options: SubscribeOptions,
    ) -> Result<Subscription, ClientError> {
        let params = options.heartbeat.map(|interval| protocol::SubscribeParams {
            heartbeat_ms: Some(u32::try_from(interval.as_millis()).unwrap_or(u32::MAX)),
        });
        if params.is_some() {
            let capabilities = self
                .host_inspect_with(protocol::HostInspectParams {
                    skip_runtime_probes: Some(true),
                })
                .await?;
            if capabilities.subscribe_heartbeat.is_none() {
                return Err(ClientError::Protocol(
                    ProtocolError::subscribe_heartbeat_unsupported(self.remote_host()),
                ));
            }
        }
        let params = match params {
            Some(params) => serde_json::to_value(params)?,
            None => Value::Null,
        };
        let request = Request::new(
            next_request_id(protocol::method::SUBSCRIBE),
            protocol::method::SUBSCRIBE,
            params,
        )?;
        self.subscribe(&request).await
    }

    /// Send a subscription request and return a live raw event-line stream.
    ///
    /// The connection is consumed because a successful subscription turns the
    /// request/response channel into a one-way event stream.
    pub async fn subscribe(mut self, request: &Request) -> Result<Subscription, ClientError> {
        let request = match &self.origin {
            Some(origin) => origin.apply(request.clone())?,
            None => request.clone(),
        };
        let request = self.negotiated_request(request).await?;
        let Self {
            inner,
            mut selected_version,
            ..
        } = self;
        match inner {
            ClientInner::Local(mut conn) => {
                let selected_version = conn.subscribe(&request, &mut selected_version).await?;
                Ok(Subscription {
                    inner: SubscriptionInner::Local(conn),
                    selected_version,
                })
            }
            ClientInner::Remote(mut conn) => {
                let selected_version = conn.subscribe(&request, &mut selected_version).await?;
                Ok(Subscription {
                    inner: SubscriptionInner::Remote(conn),
                    selected_version,
                })
            }
            ClientInner::Ssh(mut conn) => {
                let selected_version = conn.subscribe(&request, &mut selected_version).await?;
                Ok(Subscription {
                    inner: SubscriptionInner::Ssh(conn),
                    selected_version,
                })
            }
        }
    }

    /// Open an attach stream on this client's exact selected endpoint.
    ///
    /// Remote clients reuse the already-resolved socket route rather than
    /// resolving the host again, preventing control/raw route drift. For a
    /// static peer the raw stream itself is not verified: a separate framed
    /// connection first proves the pin at the same address, and that check is
    /// the same class of residual gap as the pin itself.
    ///
    /// # Errors
    ///
    /// Returns connection, I/O, origin-environment, or serialization errors.
    pub async fn attach_raw(&self, stream_id: &str) -> Result<RawStream, ClientError> {
        let mut stream = match &self.endpoint {
            Endpoint::Local(socket_path) => {
                connect_raw_local_with_options(socket_path, self.options).await?
            }
            Endpoint::Ssh(host) => connect_raw_ssh_with_options(host, self.options).await?,
            Endpoint::Remote {
                host,
                overlay,
                addr,
                expected_host_id,
            } => {
                if let Some(expected) = expected_host_id {
                    Self::connect_overlay_addr(
                        host.clone(),
                        overlay.clone(),
                        *addr,
                        Some(expected.clone()),
                        self.options,
                    )
                    .await?;
                }
                connect_raw_overlay_addr(host, overlay.as_deref(), *addr, self.options).await?
            }
        };
        stream.write_attach_header(stream_id).await?;
        Ok(stream)
    }
}

fn validated_input_wait_timeout(wait: &protocol::SessionInputWait) -> Result<u32, ClientError> {
    match wait.timeout_ms {
        Some(0) => Err(ClientError::Protocol(ProtocolError::observation(
            "session_input_invalid_wait",
            "timeout_ms must be greater than zero",
        ))),
        Some(timeout_ms) if timeout_ms > protocol::MAX_SESSION_WAIT_MS => Err(
            ClientError::Protocol(ProtocolError::session_wait_limit_exceeded()),
        ),
        Some(timeout_ms) => Ok(timeout_ms),
        None => Ok(protocol::MAX_SESSION_WAIT_MS),
    }
}

fn validate_input_wait_result(
    wait: &protocol::SessionInputWait,
    result: &SessionInputResult,
) -> Result<(), ClientError> {
    if !result.accepted {
        return Err(ClientError::InputWaitContract {
            detail: "the daemon reported that delivered input was not accepted",
        });
    }
    if result.activity.is_none() && wait.allow_prompt_accepted == Some(true) {
        return validate_prompt_only_result(wait, result);
    }
    let activity = result.activity.ok_or(ClientError::InputWaitContract {
        detail: "the response omitted the post-submission activity",
    })?;
    if result.activity_source.is_none()
        || result.runtime.is_none()
        || result.activity_epoch.as_deref().is_none_or(str::is_empty)
        || result.activity_revision.is_none()
    {
        return Err(ClientError::InputWaitContract {
            detail: "the response omitted epoch- and runtime-scoped activity evidence",
        });
    }
    let until = wait.until.as_deref().unwrap_or_default();
    let target_matches = if until.is_empty() {
        matches!(
            activity,
            protocol::AgentActivity::Idle | protocol::AgentActivity::Blocked
        )
    } else {
        until.contains(&activity)
    };
    if !target_matches {
        return Err(ClientError::InputWaitContract {
            detail: "the response activity did not match the requested wait target",
        });
    }
    Ok(())
}

/// Checks a result that carries no activity: valid only for a caller that
/// opted in to a prompt acceptance, asked for `working`, and received the
/// acceptance with its runtime and epoch and without any invented activity.
fn validate_prompt_only_result(
    wait: &protocol::SessionInputWait,
    result: &SessionInputResult,
) -> Result<(), ClientError> {
    let until = wait.until.as_deref().unwrap_or_default();
    if result.prompt_accepted != Some(true) {
        return Err(ClientError::InputWaitContract {
            detail: "the response omitted the post-submission activity",
        });
    }
    if !until.contains(&protocol::AgentActivity::Working) {
        return Err(ClientError::InputWaitContract {
            detail: "a prompt acceptance does not satisfy the requested wait target",
        });
    }
    if result.activity_source.is_some()
        || result.activity_revision.is_some()
        || result.runtime.is_none()
        || result.activity_epoch.as_deref().is_none_or(str::is_empty)
    {
        return Err(ClientError::InputWaitContract {
            detail: "the prompt acceptance response omitted its runtime and epoch or carried partial activity evidence",
        });
    }
    Ok(())
}

/// Build a unique correlation id for one SDK control request.
///
/// Format: `sdk-<method>-<run-token>-<seq>`. The method keeps ids readable in
/// daemon logs; the run token and sequence keep repeated and concurrent calls
/// distinct across one process lifetime.
#[must_use]
pub fn next_request_id(method: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("sdk-{method}-{}-{seq}", run_token())
}

fn run_token() -> &'static str {
    static TOKEN: OnceLock<String> = OnceLock::new();
    TOKEN.get_or_init(|| {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        format!("{:x}{:x}", std::process::id(), nanos)
    })
}

/// Whether `session.new` params set the reserved attention flag.
///
/// Only the reserved metadata value sets the flag; `session.new` carries
/// plain `String` values with no clearing form.
fn new_params_set_attention_flag(params: &SessionNewParams) -> bool {
    params
        .metadata
        .contains_key(ATTENTION_CHILDREN_METADATA_KEY)
}

/// Whether a metadata patch sets the reserved attention flag to a value.
///
/// Clearing the key (`None`) always passes through; only `Some(_)` counts.
fn metadata_sets_attention_flag(
    metadata: &std::collections::BTreeMap<String, Option<String>>,
) -> bool {
    metadata
        .get(ATTENTION_CHILDREN_METADATA_KEY)
        .is_some_and(Option::is_some)
}

impl Subscription {
    /// Return the next raw event JSON line, or `None` when the daemon closes.
    ///
    /// A line is always a current-shape event: the connection selects the
    /// current version, the only one the window holds, so nothing is
    /// translated.
    pub async fn next_line(&mut self) -> Result<Option<String>, ClientError> {
        match &mut self.inner {
            SubscriptionInner::Local(conn) => conn.next_adapted_line(self.selected_version).await,
            SubscriptionInner::Remote(conn) => conn.next_adapted_line(self.selected_version).await,
            SubscriptionInner::Ssh(conn) => conn.next_adapted_line(self.selected_version).await,
        }
    }

    /// Return the next decoded [`Event`], or `None` when the daemon closes.
    ///
    /// This is the typed counterpart to [`Self::next_line`]: it reads one line
    /// and decodes it into a protocol [`Event`] in the current shape. A
    /// malformed line surfaces as a typed error, mapped by transport exactly
    /// like an unparseable reply.
    pub async fn next_event(&mut self) -> Result<Option<Event>, ClientError> {
        match &mut self.inner {
            SubscriptionInner::Local(conn) => conn.next_event(self.selected_version).await,
            SubscriptionInner::Remote(conn) => conn.next_event(self.selected_version).await,
            SubscriptionInner::Ssh(conn) => conn.next_event(self.selected_version).await,
        }
    }
}

impl<S> Conn<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn new(stream: S, remote_host: Option<String>, options: ClientOptions) -> Self {
        Self {
            framed: Framed::new(stream, TerminatedLines::new(MAX_CONTROL_LINE_BYTES)),
            remote_host,
            request_timeout: options.request_timeout,
            poisoned: None,
        }
    }

    async fn request(
        &mut self,
        request: &Request,
        selected_version: &mut Option<ProtocolVersion>,
    ) -> Result<Value, ClientError> {
        if let Some(reason) = &self.poisoned {
            return Err(ClientError::Framing(format!(
                "connection is unusable: {reason}"
            )));
        }

        let line = serde_json::to_string(request)?;
        match tokio::time::timeout(
            self.request_timeout,
            self.exchange(request, line, selected_version),
        )
        .await
        {
            Ok(result) => result,
            Err(_elapsed) => {
                self.poisoned = Some(
                    "previous request timed out; pending daemon response may be stale".to_owned(),
                );
                Err(request_timeout_error(
                    self.remote_host.as_deref(),
                    self.request_timeout,
                ))
            }
        }
    }

    async fn subscribe(
        &mut self,
        request: &Request,
        selected_version: &mut Option<ProtocolVersion>,
    ) -> Result<ProtocolVersion, ClientError> {
        if let Some(reason) = &self.poisoned {
            return Err(ClientError::Framing(format!(
                "connection is unusable: {reason}"
            )));
        }

        let line = serde_json::to_string(request)?;
        match tokio::time::timeout(
            self.request_timeout,
            self.exchange(request, line, selected_version),
        )
        .await
        {
            Ok(result) => result.map(|_ok| {
                (*selected_version).expect("response validation always selects a protocol version")
            }),
            Err(_elapsed) => Err(request_timeout_error(
                self.remote_host.as_deref(),
                self.request_timeout,
            )),
        }
    }

    async fn exchange(
        &mut self,
        request: &Request,
        line: String,
        selected_version: &mut Option<ProtocolVersion>,
    ) -> Result<Value, ClientError> {
        let host = self.remote_host.as_deref();

        self.framed
            .send(line)
            .await
            .map_err(|err| map_codec_err_for(host, err))?;

        let reply = match self.framed.next().await {
            Some(reply) => reply.map_err(|err| map_codec_err_for(host, err))?,
            None => {
                return Err(no_response_error(
                    host,
                    "daemon closed the connection without a response",
                ));
            }
        };

        let response: Response = match protocol::tolerant::from_str(&reply) {
            Ok(response) => response,
            Err(err) => return Err(unparseable_reply_error(host, err)),
        };

        if response.id() != request.id() {
            let err = response_id_mismatch_error(host, request.id(), response.id());
            self.poisoned = Some(format!(
                "previous response id mismatch; expected '{}', got '{}'",
                request.id(),
                response.id()
            ));
            return Err(err);
        }

        let response_version = response.version();
        match response.into_result() {
            Err(err) if err.code == "version_mismatch" => Err(map_daemon_error(host, err)),
            result => {
                validate_selected_version(
                    request.version_range(),
                    response_version,
                    selected_version,
                )
                .map_err(|error| map_version_validation_error(host, &error))?;
                let value = result.map_err(|err| map_daemon_error(host, err))?;
                compat::upgrade_result(response_version, request.method(), value)
                    .map_err(|error| response_translation_error(host, response_version, error))
            }
        }
    }

    async fn next_line(&mut self) -> Result<Option<String>, ClientError> {
        let host = self.remote_host.as_deref();
        match self.framed.next().await {
            Some(line) => line.map(Some).map_err(|err| map_codec_err_for(host, err)),
            None => Ok(None),
        }
    }

    async fn next_event(
        &mut self,
        selected_version: ProtocolVersion,
    ) -> Result<Option<Event>, ClientError> {
        let Some(line) = self.next_line().await? else {
            return Ok(None);
        };
        self.decode_event(&line, selected_version).map(Some)
    }

    async fn next_adapted_line(
        &mut self,
        selected_version: ProtocolVersion,
    ) -> Result<Option<String>, ClientError> {
        let Some(line) = self.next_line().await? else {
            return Ok(None);
        };
        if selected_version == PROTOCOL_VERSION {
            return Ok(Some(line));
        }
        let event = self.decode_event(&line, selected_version)?;
        Ok(Some(serde_json::to_string(&event)?))
    }

    /// Decode one event line of the connection's selected version into the
    /// current shape.
    fn decode_event(
        &self,
        line: &str,
        selected_version: ProtocolVersion,
    ) -> Result<Event, ClientError> {
        let host = self.remote_host.as_deref();
        match protocol::tolerant::from_str::<Event>(line) {
            Ok(event) if event.version() == selected_version => compat::upgrade_event(event)
                .map_err(|error| response_translation_error(host, selected_version, error)),
            Ok(event) => Err(map_version_validation_error(
                host,
                &ClientError::ProtocolVersionMismatch {
                    expected: exact_version_range(selected_version),
                    received: event.version(),
                },
            )),
            Err(err) => Err(unparseable_reply_error(host, err)),
        }
    }
}

fn validate_selected_version(
    request_range: ProtocolVersionRange,
    received: ProtocolVersion,
    selected_version: &mut Option<ProtocolVersion>,
) -> Result<(), ClientError> {
    let expected = selected_version.map_or(request_range, exact_version_range);
    if !request_range.contains(received)
        || selected_version.is_some_and(|selected| selected != received)
    {
        return Err(ClientError::ProtocolVersionMismatch { expected, received });
    }
    *selected_version = Some(received);
    Ok(())
}

fn exact_version_range(version: ProtocolVersion) -> ProtocolVersionRange {
    ProtocolVersionRange::new(version, version)
        .expect("a protocol version is always a valid exact range")
}

/// Narrows `allowed` to the client window; `None` when they do not overlap.
fn narrow_to_window(allowed: ProtocolVersionRange) -> Option<ProtocolVersionRange> {
    ProtocolVersionRange::new(
        allowed
            .minimum()
            .max(protocol::CLIENT_PROTOCOL_VERSIONS.minimum()),
        allowed
            .maximum()
            .min(protocol::CLIENT_PROTOCOL_VERSIONS.maximum()),
    )
    .ok()
}

/// Refuses a request whose own version range excludes the connection's version.
///
/// A daemon older than the request's minimum cannot define what the request
/// needs; a connection already frozen on a version newer than the request's
/// maximum cannot speak it.
fn out_of_range_error(
    host: Option<&str>,
    method: &str,
    allowed: ProtocolVersionRange,
    selected: ProtocolVersion,
) -> ClientError {
    if selected < allowed.minimum() {
        ClientError::DaemonProtocolTooOld {
            host: host.map(str::to_owned),
            method: method.to_owned(),
            daemon_version: selected,
            required_version: allowed.minimum(),
        }
    } else {
        map_version_validation_error(
            host,
            &ClientError::ProtocolVersionMismatch {
                expected: allowed,
                received: selected,
            },
        )
    }
}

/// Maps an adapter failure on an outgoing request to its typed client error.
///
/// A method the negotiated version never defined needs the daemon's host
/// upgraded; any other failure is a translation fault.
fn request_translation_error(
    host: Option<&str>,
    version: ProtocolVersion,
    error: CompatError,
) -> ClientError {
    match error {
        CompatError::MethodNotDefined { method } => ClientError::DaemonProtocolTooOld {
            host: host.map(str::to_owned),
            method,
            daemon_version: version,
            required_version: PROTOCOL_VERSION,
        },
        other => response_translation_error(host, version, other),
    }
}

/// Maps an adapter failure on a payload of the negotiated version.
fn response_translation_error(
    host: Option<&str>,
    version: ProtocolVersion,
    error: CompatError,
) -> ClientError {
    ClientError::VersionTranslation {
        host: host.map(str::to_owned),
        daemon_version: version,
        source: error,
    }
}

fn map_version_validation_error(remote_host: Option<&str>, error: &ClientError) -> ClientError {
    map_daemon_error(remote_host, error.to_protocol_error())
}

fn dedicated_request_timeout(configured: Duration, wire_timeout_ms: u32) -> Duration {
    Duration::from_millis(u64::from(wire_timeout_ms))
        .checked_add(DEDICATED_WAIT_TRANSPORT_HEADROOM)
        .unwrap_or(Duration::MAX)
        .max(configured)
}

/// The error a daemon that lacks `command.run` or `package.setup_resolve`
/// produces, as the typed `command_unsupported`.
///
/// A daemon of the current protocol version that predates the method answers
/// `method_not_found`; the mapping also covers a connection frozen below the
/// method's own version range, which fails with
/// [`ClientError::DaemonProtocolTooOld`] before anything is sent. Both mean the
/// same to the caller. A daemon of another protocol version does not reach this
/// mapping: the call fails with `daemon/version_mismatch` first.
fn command_unsupported(error: ClientError) -> ClientError {
    let unsupported = || ProtocolError::from(protocol::CommandErrorKind::Unsupported);
    match error {
        ClientError::Protocol(source) if source.code == "method_not_found" => {
            ClientError::Protocol(unsupported())
        }
        ClientError::RemoteProtocol { host, source } if source.code == "method_not_found" => {
            ClientError::RemoteProtocol {
                host,
                source: unsupported(),
            }
        }
        ClientError::DaemonProtocolTooOld { host, method, .. }
            if method == protocol::method::COMMAND_RUN
                || method == protocol::method::PACKAGE_SETUP_RESOLVE =>
        {
            match host {
                Some(host) => ClientError::RemoteProtocol {
                    host,
                    source: unsupported(),
                },
                None => ClientError::Protocol(unsupported()),
            }
        }
        other => other,
    }
}

/// Milliseconds of daemon work `session.new` with `params` may take.
fn session_new_budget_ms(params: &SessionNewParams) -> u32 {
    SESSION_NEW_REQUEST_BUDGET_MS.saturating_add(params.input_ack_timeout_ms.map_or(0, |ack_ms| {
        ack_ms.saturating_add(protocol::MAX_SESSION_WAIT_MS)
    }))
}

/// The response deadline [`Client::session_new`] applies to `params`.
///
/// `explicit` is the caller's own request timeout, which wins; without one the
/// deadline is the dedicated creation budget plus transport headroom. A caller
/// that splits one budget across attempts starts from this value.
#[must_use]
pub fn session_new_request_deadline(
    params: &SessionNewParams,
    explicit: Option<Duration>,
) -> Duration {
    explicit.unwrap_or_else(|| {
        dedicated_request_timeout(DEFAULT_REQUEST_TIMEOUT, session_new_budget_ms(params))
    })
}

/// Response timeout of a lifecycle request whose daemon work is bounded by
/// `budget_ms`; an explicit or nondefault `request_timeout` wins.
fn lifecycle_request_timeout(options: ClientOptions, budget_ms: u32) -> Duration {
    if options.request_timeout_explicit || options.request_timeout != DEFAULT_REQUEST_TIMEOUT {
        options.request_timeout
    } else {
        dedicated_request_timeout(options.request_timeout, budget_ms)
    }
}

/// Open a raw, unframed control connection, selecting local or remote transport
/// from `host`.
pub async fn connect_raw(
    host: &str,
    socket_path: impl AsRef<Path>,
) -> Result<RawStream, ClientError> {
    connect_raw_with_options(host, socket_path, ClientOptions::default()).await
}

/// Open a raw, unframed control connection with explicit transport settings.
///
/// For a static peer the raw stream itself is not verified: a separate framed
/// connection first proves the pin at the same address, and that check is the
/// same class of residual gap as the pin itself.
pub async fn connect_raw_with_options(
    host: &str,
    socket_path: impl AsRef<Path>,
    options: ClientOptions,
) -> Result<RawStream, ClientError> {
    options.origin_source.resolve()?;
    if is_local_host(host) {
        connect_raw_local_with_options(socket_path, options).await
    } else {
        let registry = crate::default_overlay_registry()?;
        let (overlay, addr, expected_host_id) =
            resolve_remote_addr(host.to_owned(), options.connect_timeout, registry).await?;
        if let Some(expected) = expected_host_id {
            // A raw stream cannot carry a framed request: prove the pin on one
            // framed connection first. The raw stream itself is not verified.
            Client::connect_overlay_addr(
                host.to_owned(),
                Some(overlay.clone()),
                addr,
                Some(expected),
                options,
            )
            .await?;
        }
        connect_raw_overlay_addr(host, Some(&overlay), addr, options).await
    }
}

/// Open a raw, unframed connection to the local daemon Unix socket.
pub async fn connect_raw_local(socket_path: impl AsRef<Path>) -> Result<RawStream, ClientError> {
    connect_raw_local_with_options(socket_path, ClientOptions::default()).await
}

/// Open a raw, unframed connection to the local daemon Unix socket with explicit
/// transport settings.
pub async fn connect_raw_local_with_options(
    socket_path: impl AsRef<Path>,
    options: ClientOptions,
) -> Result<RawStream, ClientError> {
    options.origin_source.resolve()?;
    Ok(RawStream::Local(
        connect_unix(socket_path.as_ref(), options.connect_timeout).await?,
    ))
}

/// Open a raw, unframed connection to an explicit SSH host.
pub async fn connect_raw_ssh(host: &crate::ssh::SshHost) -> Result<RawStream, ClientError> {
    connect_raw_ssh_with_options(host, ClientOptions::default()).await
}

/// Open a raw, unframed connection to an explicit SSH host with explicit
/// transport settings.
pub async fn connect_raw_ssh_with_options(
    host: &crate::ssh::SshHost,
    options: ClientOptions,
) -> Result<RawStream, ClientError> {
    options.origin_source.resolve()?;
    Ok(RawStream::Ssh(crate::ssh::spawn(
        host,
        options.connect_timeout,
    )?))
}

/// Open an SSH attach byte stream and write the daemon's attach prelude before
/// returning the raw transport to the caller.
pub async fn attach_raw_ssh(
    host: &crate::ssh::SshHost,
    stream_id: &str,
) -> Result<RawStream, ClientError> {
    attach_raw_ssh_with_options(host, stream_id, ClientOptions::default()).await
}

/// Open an SSH attach byte stream with explicit transport settings.
pub async fn attach_raw_ssh_with_options(
    host: &crate::ssh::SshHost,
    stream_id: &str,
    options: ClientOptions,
) -> Result<RawStream, ClientError> {
    let mut stream = connect_raw_ssh_with_options(host, options).await?;
    stream.write_attach_header(stream_id).await?;
    Ok(stream)
}

/// Open a raw, unframed TCP connection to a daemon on `addr`.
pub async fn connect_raw_tcp_addr(
    host: impl Into<String>,
    addr: SocketAddr,
) -> Result<RawStream, ClientError> {
    connect_raw_tcp_addr_with_options(host, addr, ClientOptions::default()).await
}

/// Open a raw, unframed TCP connection to a daemon on `addr` with explicit
/// transport settings.
pub async fn connect_raw_tcp_addr_with_options(
    host: impl Into<String>,
    addr: SocketAddr,
    options: ClientOptions,
) -> Result<RawStream, ClientError> {
    connect_raw_overlay_addr(&host.into(), None, addr, options).await
}

/// Open a raw, unframed TCP connection to `addr`, which `overlay` resolved when
/// it is known.
async fn connect_raw_overlay_addr(
    host: &str,
    overlay: Option<&str>,
    addr: SocketAddr,
    options: ClientOptions,
) -> Result<RawStream, ClientError> {
    options.origin_source.resolve()?;
    Ok(RawStream::Remote(
        connect_tcp(host, overlay, addr, options.connect_timeout).await?,
    ))
}

/// Open an attach byte stream and write the daemon's attach prelude before
/// returning the raw transport to the caller.
pub async fn attach_raw(
    host: &str,
    socket_path: impl AsRef<Path>,
    stream_id: &str,
) -> Result<RawStream, ClientError> {
    attach_raw_with_options(host, socket_path, stream_id, ClientOptions::default()).await
}

/// Open an attach byte stream with explicit transport settings.
pub async fn attach_raw_with_options(
    host: &str,
    socket_path: impl AsRef<Path>,
    stream_id: &str,
    options: ClientOptions,
) -> Result<RawStream, ClientError> {
    let mut stream = connect_raw_with_options(host, socket_path, options).await?;
    stream.write_attach_header(stream_id).await?;
    Ok(stream)
}

/// Open a local attach byte stream and write the daemon's attach prelude before
/// returning the raw transport to the caller.
pub async fn attach_raw_local(
    socket_path: impl AsRef<Path>,
    stream_id: &str,
) -> Result<RawStream, ClientError> {
    attach_raw_local_with_options(socket_path, stream_id, ClientOptions::default()).await
}

/// Open a local attach byte stream with explicit transport settings.
pub async fn attach_raw_local_with_options(
    socket_path: impl AsRef<Path>,
    stream_id: &str,
    options: ClientOptions,
) -> Result<RawStream, ClientError> {
    let mut stream = connect_raw_local_with_options(socket_path, options).await?;
    stream.write_attach_header(stream_id).await?;
    Ok(stream)
}

/// Open a TCP attach byte stream and write the daemon's attach prelude before
/// returning the raw transport to the caller.
pub async fn attach_raw_tcp_addr(
    host: impl Into<String>,
    addr: SocketAddr,
    stream_id: &str,
) -> Result<RawStream, ClientError> {
    attach_raw_tcp_addr_with_options(host, addr, stream_id, ClientOptions::default()).await
}

/// Open a TCP attach byte stream with explicit transport settings.
pub async fn attach_raw_tcp_addr_with_options(
    host: impl Into<String>,
    addr: SocketAddr,
    stream_id: &str,
    options: ClientOptions,
) -> Result<RawStream, ClientError> {
    let mut stream = connect_raw_tcp_addr_with_options(host, addr, options).await?;
    stream.write_attach_header(stream_id).await?;
    Ok(stream)
}

impl RawStream {
    async fn write_attach_header(&mut self, stream_id: &str) -> Result<(), ClientError> {
        match self {
            RawStream::Local(stream) => write_attach_header(stream, stream_id).await,
            RawStream::Remote(stream) => write_attach_header(stream, stream_id).await,
            RawStream::Ssh(stream) => write_attach_header(stream, stream_id).await,
        }
    }
}

async fn write_attach_header<S>(stream: &mut S, stream_id: &str) -> Result<(), ClientError>
where
    S: AsyncWrite + Unpin,
{
    let mut header = serde_json::to_vec(&AttachHeader {
        attach: stream_id.to_owned(),
    })?;
    header.push(b'\n');
    stream.write_all(&header).await?;
    stream.flush().await?;
    Ok(())
}

async fn connect_unix(
    socket_path: &Path,
    connect_timeout: Duration,
) -> Result<UnixStream, ClientError> {
    match tokio::time::timeout(connect_timeout, UnixStream::connect(socket_path)).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(source)) => Err(map_unix_connect_error(socket_path, source)),
        Err(_elapsed) => Err(ClientError::DaemonUnreachable {
            socket: socket_path.to_path_buf(),
            source: timeout_error("daemon socket connect", connect_timeout),
        }),
    }
}

fn map_unix_connect_error(socket_path: &Path, source: io::Error) -> ClientError {
    match source.raw_os_error() {
        Some(libc::EMFILE) => ClientError::ClientFileDescriptorsExhausted {
            socket: socket_path.to_path_buf(),
            source,
        },
        Some(libc::ENFILE) => ClientError::SystemFileDescriptorsExhausted {
            socket: socket_path.to_path_buf(),
            source,
        },
        _ => ClientError::DaemonUnreachable {
            socket: socket_path.to_path_buf(),
            source,
        },
    }
}

async fn connect_tcp(
    host: &str,
    overlay: Option<&str>,
    addr: SocketAddr,
    connect_timeout: Duration,
) -> Result<TcpStream, ClientError> {
    let unreachable = |source: io::Error| ClientError::HostUnreachable {
        host: host.to_owned(),
        overlay: overlay.map(str::to_owned),
        address: addr.ip(),
        port: addr.port(),
        source,
    };
    match tokio::time::timeout(connect_timeout, TcpStream::connect(addr)).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(source)) => Err(unreachable(source)),
        Err(_elapsed) => Err(unreachable(timeout_error(
            "daemon tcp connect",
            connect_timeout,
        ))),
    }
}

/// Return whether `host` denotes the local machine.
#[must_use]
pub fn is_local_host(host: &str) -> bool {
    host.is_empty() || host == LOCAL_HOST
}

/// Return whether `host` names this machine by its own overlay identity.
///
/// Literal `local` and empty names answer `false` here without consulting any
/// overlay; [`is_local_host`] covers them. A route with an explicit `@port`
/// always selects TCP. A name that resolves to no peer but to this machine on
/// one or more overlays is this machine. A name that names this machine and a
/// peer is the typed ambiguous-host error. An unknown name, an unavailable
/// provider, or a missing overlay configuration answers `false`, so the
/// connection that follows reports what it reports today.
///
/// # Errors
///
/// Returns [`ClientError`] for an ambiguous selector and for an invalid route.
pub async fn names_this_machine(
    host: &str,
    connect_timeout: Duration,
) -> Result<bool, ClientError> {
    if is_local_host(host) {
        return Ok(false);
    }
    let Ok(registry) = crate::default_overlay_registry() else {
        return Ok(false);
    };
    names_this_machine_in(host, connect_timeout, &registry).await
}

/// [`names_this_machine`] through an explicit overlay registry.
///
/// # Errors
///
/// Returns [`ClientError`] for an ambiguous selector and for an invalid route.
pub async fn names_this_machine_in(
    host: &str,
    connect_timeout: Duration,
    registry: &OverlayRegistry,
) -> Result<bool, ClientError> {
    if is_local_host(host) {
        return Ok(false);
    }
    let target = RemoteTarget::parse(host)?;
    if target.port.is_some() {
        return Ok(false);
    }
    match tokio::time::timeout(
        registry.outer_budget(connect_timeout),
        registry.resolve_target(target.selector),
    )
    .await
    {
        Ok(Ok(HostTarget::Local)) => Ok(true),
        Ok(Err(error @ RegistryError::AmbiguousHost { .. })) => Err(ClientError::from(error)),
        Ok(Ok(HostTarget::Remote(_)) | Err(_)) | Err(_) => Ok(false),
    }
}

/// A host route resolved once for all connections of one operation.
///
/// Built by [`resolve_host_target`]. A remote host carries a route pinned to
/// the peer identity the name selected at that moment, so a later connection
/// cannot follow the name to another peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedHost {
    /// The local daemon's Unix socket.
    Local,
    /// One remote peer, addressed by its stable identity.
    Remote {
        /// `<overlay>:peer~<id>@<port>`, or `<overlay>:fqdn~<fqdn>@<port>` when
        /// the provider reports no peer id. Accepted wherever a remote host is.
        pinned_route: String,
        /// Host name as the caller typed it, for errors and output.
        display: String,
    },
}

/// Format the stable `<overlay>:<identity selector>` of a peer.
///
/// The peer id wins over the FQDN. Returns `None` when the provider reports
/// neither, or an empty value for both.
#[must_use]
pub fn pinned_host_id(overlay: &str, peer_id: Option<&str>, fqdn: Option<&str>) -> Option<String> {
    let identity = peer_id
        .filter(|identity| !identity.is_empty())
        .map(ExternalIdentity::peer_id)
        .or_else(|| {
            fqdn.filter(|fqdn| !fqdn.is_empty())
                .map(ExternalIdentity::fqdn)
        })?
        .ok()?;
    Some(format!("{overlay}:{}", identity.selector()))
}

/// What a host name selected on the overlays.
enum Selected {
    Local,
    Route {
        route: overlay::OverlayRoute,
        port: Option<NonZeroU16>,
    },
}

/// Resolve `host` once through `registry`.
///
/// An explicit `@port` always selects a peer; without one this machine's own
/// overlay name selects the local daemon.
async fn select_host(
    host: &str,
    connect_timeout: Duration,
    registry: &OverlayRegistry,
) -> Result<Selected, ClientError> {
    let target = RemoteTarget::parse(host)?;
    let selected = async {
        if target.port.is_some() {
            crate::resolution_notes::resolve_host(registry, target.selector)
                .await
                .map(|route| Selected::Route {
                    route,
                    port: target.port,
                })
        } else {
            crate::resolution_notes::resolve_target(registry, target.selector)
                .await
                .map(|selected| match selected {
                    HostTarget::Local => Selected::Local,
                    HostTarget::Remote(route) => Selected::Route { route, port: None },
                })
        }
    };
    let budget = registry.outer_budget(connect_timeout);
    match tokio::time::timeout(budget, selected).await {
        Ok(result) => result.map_err(ClientError::from),
        Err(_elapsed) => Err(ClientError::RemoteDiscoveryFailed {
            detail: format!("timed out resolving remote host '{host}' after {budget:?}"),
        }),
    }
}

/// Resolve `host` once to a target whose later connections cannot change peer.
///
/// `local`, the empty name and this machine's own overlay name resolve to
/// [`ResolvedHost::Local`]. A remote name resolves to the pinned route of the
/// peer it names now; connecting to that route looks the peer up by identity,
/// so a renamed or reassigned short name never selects another peer. The
/// address may change.
///
/// # Errors
///
/// Returns the typed registry errors of the lookup, and
/// [`ClientError::HostIdentityUnpinnable`] when the peer reports neither a peer
/// id nor an FQDN.
pub async fn resolve_host_target(
    host: &str,
    connect_timeout: Duration,
) -> Result<ResolvedHost, ClientError> {
    if is_local_host(host) {
        return Ok(ResolvedHost::Local);
    }
    let registry = crate::default_overlay_registry()?;
    resolve_host_target_in(host, connect_timeout, &registry).await
}

/// [`resolve_host_target`] through an explicit overlay registry.
///
/// # Errors
///
/// Same as [`resolve_host_target`].
pub async fn resolve_host_target_in(
    host: &str,
    connect_timeout: Duration,
    registry: &OverlayRegistry,
) -> Result<ResolvedHost, ClientError> {
    Ok(
        match resolve_host_peer_in(host, connect_timeout, registry).await? {
            None => ResolvedHost::Local,
            Some(peer) => ResolvedHost::Remote {
                pinned_route: peer.pinned_route,
                display: host.to_owned(),
            },
        },
    )
}

/// The peer a host name selected, with the endpoint it is dialed at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPeer {
    /// The identity route of the peer; see [`ResolvedHost::Remote`].
    pub pinned_route: String,
    /// The address and effective daemon port the peer is dialed at.
    pub address: SocketAddr,
    /// The overlay that reported the peer.
    pub overlay: String,
    /// The provider's stable peer identity, when it reports one.
    pub peer_id: Option<String>,
    /// The peer's provider-qualified DNS name, when it reports one.
    pub fqdn: Option<String>,
}

/// Resolve `host` once; `None` names this machine.
///
/// The selection rules are those of [`resolve_host_target`]: `local`, the empty
/// name and this machine's own overlay name select the local daemon, and a
/// remote name is pinned to the identity it selects now. For a static peer,
/// `address` is safe only behind the host-id check that [`Client`] runs when
/// it dials `pinned_route`; a caller that dials `address` itself skips that
/// check.
///
/// # Errors
///
/// Same as [`resolve_host_target`].
pub async fn resolve_host_peer_in(
    host: &str,
    connect_timeout: Duration,
    registry: &OverlayRegistry,
) -> Result<Option<ResolvedPeer>, ClientError> {
    if is_local_host(host) {
        return Ok(None);
    }
    match select_host(host, connect_timeout, registry).await? {
        Selected::Local => Ok(None),
        Selected::Route { route, port } => {
            let host_id = pinned_host_id(
                route.overlay.as_str(),
                route.peer_id.as_deref(),
                route.fqdn.as_deref(),
            )
            .ok_or_else(|| ClientError::HostIdentityUnpinnable {
                host: host.to_owned(),
            })?;
            let port = port.map_or(route.addr.port(), NonZeroU16::get);
            Ok(Some(ResolvedPeer {
                pinned_route: remote_host_with_port(&host_id, port)?,
                address: SocketAddr::new(route.addr.ip(), port),
                overlay: route.overlay.as_str().to_owned(),
                peer_id: route.peer_id,
                fqdn: route.fqdn,
            }))
        }
    }
}

/// Report a failed lookup of a pinned route under the name the caller typed.
fn name_typed_host(error: ClientError, pinned_route: &str, display: &str) -> ClientError {
    match error {
        ClientError::OverlayRegistry(RegistryError::HostUnknown(_)) => {
            RegistryError::HostUnknown(display.to_owned()).into()
        }
        ClientError::OverlayRegistry(RegistryError::AmbiguousHost {
            candidates,
            unlisted,
            ..
        }) => RegistryError::AmbiguousHost {
            host: display.to_owned(),
            candidates,
            unlisted,
        }
        .into(),
        ClientError::OverlayRegistry(RegistryError::HostUnavailable { failures, .. }) => {
            let failures = failures
                .into_iter()
                .map(|mut failure| {
                    match &mut failure.error {
                        overlay::OverlayError::HostUnknown { host, .. }
                        | overlay::OverlayError::PeerCollision { host, .. } => {
                            display.clone_into(host);
                        }
                        _ => {}
                    }
                    failure
                })
                .collect();
            RegistryError::HostUnavailable {
                host: display.to_owned(),
                failures,
            }
            .into()
        }
        ClientError::RemoteDiscoveryFailed { detail } => ClientError::RemoteDiscoveryFailed {
            detail: detail.replace(pinned_route, display),
        },
        other => other,
    }
}

async fn resolve_remote_addr(
    host: String,
    connect_timeout: Duration,
    registry: OverlayRegistry,
) -> Result<(String, SocketAddr, Option<String>), ClientError> {
    let target = RemoteTarget::parse(&host)?;
    let budget = registry.outer_budget(connect_timeout);
    match tokio::time::timeout(budget, registry.resolve_host(target.selector)).await {
        Ok(result) => result
            .map(|route| {
                (
                    route.overlay.to_string(),
                    SocketAddr::new(
                        route.addr.ip(),
                        target.port.map_or(route.addr.port(), NonZeroU16::get),
                    ),
                    route.expected_host_id,
                )
            })
            .map_err(ClientError::from),
        Err(_elapsed) => Err(ClientError::RemoteDiscoveryFailed {
            detail: format!("timed out resolving remote host '{host}' after {budget:?}"),
        }),
    }
}

fn timeout_error(action: &str, timeout: Duration) -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!("{action} timed out after {timeout:?}"),
    )
}

fn no_response_error(remote_host: Option<&str>, local_msg: &str) -> ClientError {
    match remote_host {
        Some(host) => ClientError::RemoteDaemonUnavailable {
            host: host.to_owned(),
        },
        None => ClientError::Framing(local_msg.to_owned()),
    }
}

fn request_timeout_error(remote_host: Option<&str>, timeout: Duration) -> ClientError {
    ClientError::RequestTimeout {
        host: remote_host.map(str::to_owned),
        timeout,
    }
}

fn map_daemon_error(remote_host: Option<&str>, err: ProtocolError) -> ClientError {
    match remote_host {
        Some(host) => ClientError::RemoteProtocol {
            host: host.to_owned(),
            source: err,
        },
        None => ClientError::Protocol(err),
    }
}

fn map_codec_err_for(remote_host: Option<&str>, err: LinesCodecError) -> ClientError {
    match remote_host {
        Some(host) => ClientError::RemoteDaemonUnavailable {
            host: host.to_owned(),
        },
        None => map_codec_err(err),
    }
}

fn map_codec_err(err: LinesCodecError) -> ClientError {
    match err {
        LinesCodecError::Io(io) => ClientError::Io(io),
        LinesCodecError::MaxLineLengthExceeded => {
            ClientError::Framing("control line exceeded maximum length".to_owned())
        }
    }
}

fn unparseable_reply_error(remote_host: Option<&str>, err: serde_json::Error) -> ClientError {
    match remote_host {
        Some(host) => ClientError::RemoteDaemonUnavailable {
            host: host.to_owned(),
        },
        None => ClientError::Json(err),
    }
}

fn response_id_mismatch_error(
    remote_host: Option<&str>,
    expected: &str,
    actual: &str,
) -> ClientError {
    match remote_host {
        Some(host) => ClientError::RemoteDaemonUnavailable {
            host: host.to_owned(),
        },
        None => ClientError::Framing(format!(
            "response id mismatch: expected '{expected}', got '{actual}'"
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use std::sync::{Arc, RwLock};

    use super::*;
    use overlay::{
        BindAddrError, ConfiguredTransport, DiscoveredPeer, ExternalIdentityKind, OverlayError,
        OverlayFuture, OverlayId, OverlayTransport, ResolvedPeer,
    };
    use tokio::io::{AsyncBufReadExt as _, BufReader};
    use tokio::net::TcpListener;

    /// Options that send no request origin, so a test result never depends on
    /// the `POHUNEK_*` variables of the developer's own session.
    fn no_origin_options() -> ClientOptions {
        ClientOptions::default().with_origin_source(OriginSource::Omitted)
    }

    #[derive(Debug)]
    struct PolicyTransport {
        id: OverlayId,
        member: IpAddr,
    }

    #[derive(Debug)]
    struct MutablePolicyTransport {
        id: OverlayId,
        member: Arc<RwLock<IpAddr>>,
    }

    impl OverlayTransport for PolicyTransport {
        fn id(&self) -> &OverlayId {
            &self.id
        }

        fn validate_bind_addr(&self, addr: IpAddr) -> Result<(), BindAddrError> {
            if addr == self.member {
                Ok(())
            } else {
                Err(BindAddrError::NotMember(addr))
            }
        }

        fn listener_addr(&self) -> OverlayFuture<'_, IpAddr> {
            let member = self.member;
            Box::pin(async move { Ok(member) })
        }

        fn resolve_peer<'a>(&'a self, host: &'a str) -> OverlayFuture<'a, ResolvedPeer> {
            let result = if host == self.member.to_string() || host == "member" {
                Ok(ResolvedPeer {
                    peer_id: Some("policy-member".to_owned()),
                    display_name: Some("member".to_owned()),
                    fqdn: Some("member.test".to_owned()),
                    address: self.member,
                    expected_host_id: None,
                })
            } else {
                Err(OverlayError::HostUnknown {
                    host: host.to_owned(),
                    overlay: self.id.clone(),
                })
            };
            Box::pin(async move { result })
        }

        fn resolve_peer_identity<'a>(
            &'a self,
            identity: &'a ExternalIdentity,
        ) -> OverlayFuture<'a, ResolvedPeer> {
            let matches = match identity.kind() {
                ExternalIdentityKind::PeerId => identity.value() == "policy-member",
                ExternalIdentityKind::Fqdn => identity.value() == "member.test",
            };
            let result = if matches {
                Ok(ResolvedPeer {
                    peer_id: Some("policy-member".to_owned()),
                    display_name: Some("member".to_owned()),
                    fqdn: Some("member.test".to_owned()),
                    address: self.member,
                    expected_host_id: None,
                })
            } else {
                Err(OverlayError::HostUnknown {
                    host: identity.value().to_owned(),
                    overlay: self.id.clone(),
                })
            };
            Box::pin(async move { result })
        }

        fn discover_peers(&self) -> OverlayFuture<'_, Vec<DiscoveredPeer>> {
            let peer = DiscoveredPeer {
                peer_id: Some("policy-member".to_owned()),
                display_name: Some("member".to_owned()),
                fqdn: Some("member.test".to_owned()),
                address: Some(self.member),
                address_ambiguous: false,
            };
            Box::pin(async move { Ok(vec![peer]) })
        }
    }

    impl OverlayTransport for MutablePolicyTransport {
        fn id(&self) -> &OverlayId {
            &self.id
        }

        fn validate_bind_addr(&self, addr: IpAddr) -> Result<(), BindAddrError> {
            if addr == *self.member.read().expect("member read lock") {
                Ok(())
            } else {
                Err(BindAddrError::NotMember(addr))
            }
        }

        fn listener_addr(&self) -> OverlayFuture<'_, IpAddr> {
            let member = *self.member.read().expect("member read lock");
            Box::pin(async move { Ok(member) })
        }

        fn resolve_peer<'a>(&'a self, host: &'a str) -> OverlayFuture<'a, ResolvedPeer> {
            let result = if host == "stable-peer" {
                Ok(ResolvedPeer {
                    peer_id: Some("stable-peer".to_owned()),
                    display_name: Some("member".to_owned()),
                    fqdn: Some("member.test".to_owned()),
                    address: *self.member.read().expect("member read lock"),
                    expected_host_id: None,
                })
            } else {
                Err(OverlayError::HostUnknown {
                    host: host.to_owned(),
                    overlay: self.id.clone(),
                })
            };
            Box::pin(async move { result })
        }

        fn resolve_peer_identity<'a>(
            &'a self,
            identity: &'a ExternalIdentity,
        ) -> OverlayFuture<'a, ResolvedPeer> {
            let result = if identity.kind() == ExternalIdentityKind::PeerId
                && identity.value() == "stable-peer"
            {
                Ok(ResolvedPeer {
                    peer_id: Some("stable-peer".to_owned()),
                    display_name: Some("member".to_owned()),
                    fqdn: Some("member.test".to_owned()),
                    address: *self.member.read().expect("member read lock"),
                    expected_host_id: None,
                })
            } else {
                Err(OverlayError::HostUnknown {
                    host: identity.value().to_owned(),
                    overlay: self.id.clone(),
                })
            };
            Box::pin(async move { result })
        }

        fn discover_peers(&self) -> OverlayFuture<'_, Vec<DiscoveredPeer>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    fn policy_registry(member: IpAddr, port: u16) -> OverlayRegistry {
        let transport = Arc::new(PolicyTransport {
            id: OverlayId::new("policy").expect("policy overlay id"),
            member,
        });
        let configured =
            ConfiguredTransport::new(transport, port).expect("configured policy transport");
        OverlayRegistry::new(vec![configured]).expect("policy registry")
    }

    fn mutable_policy_registry(member: Arc<RwLock<IpAddr>>, port: u16) -> OverlayRegistry {
        let transport = Arc::new(MutablePolicyTransport {
            id: OverlayId::new("policy").expect("policy overlay id"),
            member,
        });
        let configured =
            ConfiguredTransport::new(transport, port).expect("configured policy transport");
        OverlayRegistry::new(vec![configured]).expect("policy registry")
    }

    #[test]
    fn explicit_remote_route_format_is_canonical_and_validated() {
        assert_eq!(
            remote_host_with_port("policy:stable-peer", 18722).expect("valid route"),
            "policy:stable-peer@18722"
        );
        assert!(matches!(
            remote_host_with_port("policy:stable-peer", 0),
            Err(ClientError::InvalidRemoteRoute { .. })
        ));
        assert!(matches!(
            RemoteTarget::parse("policy:stable-peer@not-a-port"),
            Err(ClientError::InvalidRemoteRoute { .. })
        ));
    }

    #[tokio::test]
    async fn registry_connect_rejects_socket_literal_before_dialing() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind policy fixture");
        let address = listener.local_addr().expect("policy fixture address");
        let selector = address.to_string();
        let error = Client::connect_with_registry_and_options(
            &selector,
            "/unused/local.sock",
            policy_registry(address.ip(), address.port()),
            no_origin_options(),
        )
        .await
        .expect_err("socket literal must not bypass overlay policy");

        assert!(matches!(
            error,
            ClientError::OverlayRegistry(overlay::RegistryError::InvalidQualifiedHost(host))
                if host == selector
        ));
        tokio::time::timeout(Duration::from_millis(25), listener.accept())
            .await
            .expect_err("rejected selector must not reach the socket");
    }

    #[tokio::test]
    async fn registry_connect_uses_policy_member_and_configured_port() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind policy fixture");
        let address = listener.local_addr().expect("policy fixture address");
        let accepted = tokio::spawn(async move {
            let (_stream, peer) = listener.accept().await.expect("accept policy client");
            peer
        });

        let client = Client::connect_with_registry_and_options(
            &address.ip().to_string(),
            "/unused/local.sock",
            policy_registry(address.ip(), address.port()),
            no_origin_options(),
        )
        .await
        .expect("current member IP resolves through provider policy");

        accepted.await.expect("policy accept task");
        drop(client);
    }

    /// Loopback addresses that can stand in for a member IP distinct from
    /// `127.0.0.1`, in order of preference.
    ///
    /// Linux routes the whole `127.0.0.0/8` block to the loopback interface, so
    /// `127.0.0.2` is bindable without configuration. macOS configures only
    /// `127.0.0.1` (plus `::1`) on `lo0` and answers a bind to any other
    /// `127.x.y.z` with `AddrNotAvailable`, so the IPv6 loopback is the second
    /// address there.
    const ALTERNATE_LOOPBACKS: [IpAddr; 2] = [
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ];

    /// Binds `port` on the first of [`ALTERNATE_LOOPBACKS`] this host can
    /// bind, skipping only an address the host does not configure.
    async fn bind_alternate_loopback(port: u16) -> (IpAddr, TcpListener) {
        for address in ALTERNATE_LOOPBACKS {
            match TcpListener::bind(SocketAddr::new(address, port)).await {
                Ok(listener) => return (address, listener),
                Err(error) if error.kind() == io::ErrorKind::AddrNotAvailable => {}
                Err(error) => panic!("bind alternate loopback {address}:{port}: {error}"),
            }
        }
        panic!("this host configures no loopback address besides 127.0.0.1 for port {port}");
    }

    #[tokio::test]
    async fn fresh_clients_reresolve_stable_peer_and_avoid_reassigned_ip() {
        let first_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let first_listener = TcpListener::bind(SocketAddr::new(first_ip, 0))
            .await
            .expect("first listener");
        let port = first_listener.local_addr().expect("first address").port();
        let (second_ip, second_listener) = bind_alternate_loopback(port).await;
        let current_ip = Arc::new(RwLock::new(first_ip));
        let registry = mutable_policy_registry(Arc::clone(&current_ip), port);
        let identity = overlay::ExternalIdentity::peer_id("stable-peer")
            .expect("stable identity")
            .selector();
        let route =
            remote_host_with_port(&format!("policy:{identity}"), port).expect("stable route");

        let first_client = Client::connect_with_registry_and_options(
            &route,
            "/unused/local.sock",
            registry.clone(),
            no_origin_options(),
        )
        .await
        .expect("first long-lived client connection");
        let (_stream, _) = tokio::time::timeout(Duration::from_secs(1), first_listener.accept())
            .await
            .expect("first accept deadline")
            .expect("first accept");
        drop(first_client);

        *current_ip.write().expect("member write lock") = second_ip;
        let second_client = Client::connect_with_registry_and_options(
            &route,
            "/unused/local.sock",
            registry,
            no_origin_options(),
        )
        .await
        .expect("reconnected long-lived client");
        let (_stream, _) = tokio::time::timeout(Duration::from_secs(1), second_listener.accept())
            .await
            .expect("second accept deadline")
            .expect("second accept");
        tokio::time::timeout(Duration::from_millis(25), first_listener.accept())
            .await
            .expect_err("reassigned old IP must not receive the reconnect");
        drop(second_client);
    }

    #[tokio::test]
    async fn remote_raw_request_carries_complete_origin_pair() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind fixture daemon");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept client");
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.expect("read request");
            let request: Request = serde_json::from_str(&line).expect("decode request");
            let response = Response::ok(
                request.version_range().maximum(),
                request.id().to_owned(),
                serde_json::json!({"healthy": true}),
            )
            .expect("response");
            let mut encoded = serde_json::to_vec(&response).expect("encode response");
            encoded.push(b'\n');
            stream
                .get_mut()
                .write_all(&encoded)
                .await
                .expect("write response");
            request
        });

        let mut client = Client::connect_trusted_tcp_addr_with_options(
            "fixture-remote",
            address,
            no_origin_options(),
        )
        .await
        .expect("connect remote");
        client.origin = Some(RequestOrigin {
            session_id: SessionId("s-origin".to_owned()),
            daemon_id: "daemon-origin".to_owned(),
        });
        let request = Request::new("request-1", "daemon.health", Value::Null).expect("request");
        let response = client.request(&request).await.expect("request succeeds");
        assert_eq!(response, serde_json::json!({"healthy": true}));
        let received = server.await.expect("fixture task");
        assert_eq!(
            received.origin_session_id(),
            Some(&SessionId("s-origin".to_owned()))
        );
        assert_eq!(received.origin_daemon_id(), Some("daemon-origin"));
    }

    #[tokio::test]
    async fn omitted_origin_source_keeps_an_explicit_request_origin() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind fixture daemon");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept client");
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.expect("read request");
            let request: Request = serde_json::from_str(&line).expect("decode request");
            let response = Response::ok(
                request.version_range().maximum(),
                request.id().to_owned(),
                serde_json::json!({"healthy": true}),
            )
            .expect("response");
            let mut encoded = serde_json::to_vec(&response).expect("encode response");
            encoded.push(b'\n');
            stream
                .get_mut()
                .write_all(&encoded)
                .await
                .expect("write response");
            request
        });

        let mut client = Client::connect_trusted_tcp_addr_with_options(
            "fixture-remote",
            address,
            no_origin_options(),
        )
        .await
        .expect("connect remote");
        assert!(
            client.origin.is_none(),
            "Omitted attaches no origin of its own"
        );
        let request = Request::new("request-1", "daemon.health", Value::Null)
            .expect("request")
            .with_origin(
                Some(SessionId("s-explicit".to_owned())),
                Some("daemon-explicit".to_owned()),
            )
            .expect("explicit origin");
        client.request(&request).await.expect("request succeeds");
        let received = server.await.expect("fixture task");
        assert_eq!(
            received.origin_session_id(),
            Some(&SessionId("s-explicit".to_owned()))
        );
        assert_eq!(received.origin_daemon_id(), Some("daemon-explicit"));
    }

    #[tokio::test]
    async fn lifecycle_fallback_requests_carry_the_inherited_origin() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind lifecycle fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept client");
            let mut stream = BufReader::new(stream);
            let mut requests = Vec::new();
            for _ in 0..3 {
                let mut line = String::new();
                stream.read_line(&mut line).await.expect("read request");
                let request: Request = serde_json::from_str(&line).expect("decode request");
                write_test_response(&mut stream, &request, Value::Null).await;
                requests.push(request);
            }
            requests
        });
        let options = ClientOptions::default();
        let stream = TcpStream::connect(address).await.expect("connect remote");
        let mut client = Client {
            inner: ClientInner::Remote(Conn::new(
                stream,
                Some("fixture-remote".to_owned()),
                options,
            )),
            endpoint: Endpoint::Remote {
                host: "fixture-remote".to_owned(),
                overlay: None,
                addr: address,
                expected_host_id: None,
            },
            options,
            selected_version: None,
            origin: Some(test_request_origin()),
        };

        for (index, method) in [
            protocol::method::SESSION_REPORT_AGENT,
            protocol::method::SESSION_RELEASE_AGENT,
            protocol::method::SESSION_REPORT_NATIVE_ID,
        ]
        .into_iter()
        .enumerate()
        {
            let request = Request::new(format!("lifecycle-{index}"), method, Value::Null)
                .expect("valid request");
            client.request(&request).await.expect("request succeeds");
        }

        let requests = server.await.expect("fixture task");
        for request in requests {
            assert_test_request_origin(&request);
        }
    }

    #[tokio::test]
    async fn dedicated_waiting_output_carries_the_connection_origin() {
        let result = serde_json::json!({
            "session_id": "s-target",
            "worker_instance_id": "runtime-1",
            "runtime_generation": "1",
            "history_start_offset": "0",
            "start_offset": "0",
            "next_offset": "0",
            "runtime_end_offset": "0",
            "data_base64": "",
            "has_more": false,
            "timed_out": true
        });
        let (address, server) = spawn_dedicated_capture_server(result).await;
        let mut client = Client::connect_trusted_tcp_addr_with_options(
            "fixture-remote",
            address,
            no_origin_options(),
        )
        .await
        .expect("connect remote");
        client.origin = Some(test_request_origin());
        // A connection that already selected the current version needs no probe
        // before the runtime-bearing request.
        client.selected_version = Some(PROTOCOL_VERSION);
        let runtime =
            protocol::SessionRuntimeIdentity::new("runtime-1", protocol::RuntimeGeneration::new(1))
                .expect("valid runtime identity");
        let params = SessionOutputParams::new(
            SessionId("s-target".to_owned()),
            Some(runtime),
            Some(protocol::OutputOffset::new(0)),
            16,
            Some(1),
        )
        .expect("valid waiting output params");

        client
            .session_output(params)
            .await
            .expect("waiting output succeeds");
        let request = server.await.expect("capture server");
        assert_eq!(request.method(), protocol::method::SESSION_OUTPUT);
        assert_test_request_origin(&request);
    }

    #[tokio::test]
    async fn dedicated_session_wait_carries_the_connection_origin() {
        let result = serde_json::json!({
            "reason": "timeout",
            "session": test_session_json(),
            "terminal_watermark": "0",
            "output_offset": "0"
        });
        let (address, server) = spawn_dedicated_capture_server(result).await;
        let mut client = Client::connect_trusted_tcp_addr_with_options(
            "fixture-remote",
            address,
            no_origin_options(),
        )
        .await
        .expect("connect remote");
        client.origin = Some(test_request_origin());
        let params = SessionWaitParams::new(
            SessionId("s-target".to_owned()),
            None,
            None,
            None,
            None,
            Some(vec![protocol::SessionState::Done]),
            None,
            1,
        )
        .expect("valid wait params");

        client
            .session_wait(params)
            .await
            .expect("session wait succeeds");
        let request = server.await.expect("capture server");
        assert_eq!(request.method(), protocol::method::SESSION_WAIT);
        assert_test_request_origin(&request);
    }

    #[tokio::test]
    async fn dedicated_input_wait_carries_the_connection_origin() {
        let result = serde_json::json!({
            "accepted": true,
            "activity": "idle",
            "activity_source": "report",
            "runtime": {
                "worker_instance_id": "runtime-1",
                "runtime_generation": "1"
            },
            "activity_epoch": "d-epoch-1",
            "activity_revision": "2"
        });
        let (address, server) = spawn_dedicated_capture_server(result).await;
        let mut client = Client::connect_trusted_tcp_addr_with_options(
            "fixture-remote",
            address,
            no_origin_options(),
        )
        .await
        .expect("connect remote");
        client.origin = Some(test_request_origin());
        let params = SessionInputParams {
            session_id: SessionId("s-target".to_owned()),
            text: "hello".to_owned(),
            wait: Some(protocol::SessionInputWait {
                until: Some(vec![protocol::AgentActivity::Idle]),
                timeout_ms: None,
                allow_prompt_accepted: None,
            }),
        };

        client
            .session_input(params)
            .await
            .expect("session input wait succeeds");
        let request = server.await.expect("capture server");
        assert_eq!(request.method(), protocol::method::SESSION_INPUT);
        assert_test_request_origin(&request);
    }

    #[tokio::test]
    async fn input_wait_rejects_legacy_success_without_runtime_evidence() {
        let result = serde_json::json!({"accepted": true});
        let (address, server) = spawn_dedicated_capture_server(result).await;
        let mut client = Client::connect_trusted_tcp_addr_with_options(
            "fixture-remote",
            address,
            no_origin_options(),
        )
        .await
        .expect("connect remote");
        let params = SessionInputParams {
            session_id: SessionId("s-target".to_owned()),
            text: "hello".to_owned(),
            wait: Some(protocol::SessionInputWait {
                until: Some(vec![protocol::AgentActivity::Idle]),
                timeout_ms: None,
                allow_prompt_accepted: None,
            }),
        };

        let error = client
            .session_input(params)
            .await
            .expect_err("legacy success must fail closed");
        assert!(matches!(error, ClientError::InputWaitContract { .. }));
        assert_eq!(
            error.to_protocol_error().code,
            "session_input_wait_contract_mismatch"
        );
        let recovery = error
            .to_protocol_error()
            .recover
            .expect("contract mismatch recovery");
        assert!(recovery.contains("outcome is unknown"));
        assert!(recovery.contains("do not retry blindly"));
        let request = server.await.expect("capture server");
        assert_eq!(request.method(), protocol::method::SESSION_INPUT);
    }

    #[tokio::test]
    async fn generic_typed_call_routes_input_wait_through_contract_validation() {
        let (address, server) =
            spawn_dedicated_capture_server(serde_json::json!({"accepted": true})).await;
        let mut client = Client::connect_trusted_tcp_addr_with_options(
            "fixture-remote",
            address,
            no_origin_options(),
        )
        .await
        .expect("connect remote");

        let error = client
            .call::<protocol::method::SessionInput>(SessionInputParams {
                session_id: SessionId("s-target".to_owned()),
                text: "hello".to_owned(),
                wait: Some(protocol::SessionInputWait {
                    until: None,
                    timeout_ms: Some(100),
                    allow_prompt_accepted: None,
                }),
            })
            .await
            .expect_err("generic typed wait must reject a legacy success");

        assert_eq!(
            error.to_protocol_error().code,
            "session_input_wait_contract_mismatch"
        );
        let request = server.await.expect("capture server");
        assert_eq!(request.method(), protocol::method::SESSION_INPUT);
        assert_eq!(request.params()["wait"]["until"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn input_wait_rejects_invalid_timeout_before_dedicated_transport() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind invalid-wait fixture");
        let address = listener.local_addr().expect("fixture address");
        let mut client = Client::connect_trusted_tcp_addr_with_options(
            "fixture-remote",
            address,
            no_origin_options(),
        )
        .await
        .expect("connect shared client");
        let (_shared_stream, _) = listener.accept().await.expect("accept shared client");

        for (timeout_ms, expected_code) in [
            (0, "session_input_invalid_wait"),
            (
                protocol::MAX_SESSION_WAIT_MS + 1,
                "session_wait_limit_exceeded",
            ),
        ] {
            let error = client
                .session_input(SessionInputParams {
                    session_id: SessionId("s-target".to_owned()),
                    text: "hello".to_owned(),
                    wait: Some(protocol::SessionInputWait {
                        until: Some(vec![protocol::AgentActivity::Idle]),
                        timeout_ms: Some(timeout_ms),
                        allow_prompt_accepted: None,
                    }),
                })
                .await
                .expect_err("invalid wait timeout must fail locally");
            assert_eq!(error.to_protocol_error().code, expected_code);
            assert!(
                tokio::time::timeout(Duration::from_millis(25), listener.accept())
                    .await
                    .is_err(),
                "invalid wait opened a dedicated connection"
            );
        }
    }

    #[tokio::test]
    async fn input_wait_rejects_success_without_activity_epoch() {
        let result = serde_json::json!({
            "accepted": true,
            "activity": "idle",
            "activity_source": "report",
            "runtime": {
                "worker_instance_id": "runtime-1",
                "runtime_generation": "1"
            },
            "activity_revision": "2"
        });
        let (address, server) = spawn_dedicated_capture_server(result).await;
        let mut client = Client::connect_trusted_tcp_addr_with_options(
            "fixture-remote",
            address,
            no_origin_options(),
        )
        .await
        .expect("connect remote");
        let params = SessionInputParams {
            session_id: SessionId("s-target".to_owned()),
            text: "hello".to_owned(),
            wait: Some(protocol::SessionInputWait {
                until: Some(vec![protocol::AgentActivity::Idle]),
                timeout_ms: None,
                allow_prompt_accepted: None,
            }),
        };

        let error = client
            .session_input(params)
            .await
            .expect_err("unscoped revision must fail closed");
        assert!(matches!(error, ClientError::InputWaitContract { .. }));
        assert_eq!(
            error.to_protocol_error().code,
            "session_input_wait_contract_mismatch"
        );
        let request = server.await.expect("capture server");
        assert_eq!(request.method(), protocol::method::SESSION_INPUT);
    }

    /// The hook-only success the daemon answers an opted-in `working` wait with.
    fn prompt_only_result() -> serde_json::Value {
        serde_json::json!({
            "accepted": true,
            "submitted": true,
            "prompt_accepted": true,
            "runtime": {"worker_instance_id": "runtime-1", "runtime_generation": "1"},
            "activity_epoch": "daemon-epoch",
        })
    }

    /// Sends one waited input through a dedicated-connection fixture that
    /// answers `result`, and returns the client's verdict with the request the
    /// fixture captured.
    async fn waited_input_against(
        result: serde_json::Value,
        until: Vec<protocol::AgentActivity>,
        allow_prompt_accepted: Option<bool>,
    ) -> (Result<SessionInputResult, ClientError>, Request) {
        let (address, server) = spawn_probing_capture_server(result).await;
        let mut client = Client::connect_trusted_tcp_addr_with_options(
            "fixture-remote",
            address,
            no_origin_options(),
        )
        .await
        .expect("connect remote");
        let verdict = client
            .session_input(SessionInputParams {
                session_id: SessionId("s-target".to_owned()),
                text: "hello".to_owned(),
                wait: Some(protocol::SessionInputWait {
                    until: Some(until),
                    timeout_ms: None,
                    allow_prompt_accepted,
                }),
            })
            .await;
        (verdict, server.await.expect("capture server"))
    }

    #[tokio::test]
    async fn input_wait_accepts_a_prompt_only_success_from_an_opted_in_working_wait() {
        let (verdict, request) = waited_input_against(
            prompt_only_result(),
            vec![protocol::AgentActivity::Working],
            Some(true),
        )
        .await;

        let result = verdict.expect("the acceptance satisfies the opted-in working wait");
        assert_eq!(result.prompt_accepted, Some(true));
        assert_eq!(result.activity, None);
        assert_eq!(request.params()["wait"]["allow_prompt_accepted"], true);
    }

    #[tokio::test]
    async fn input_wait_rejects_a_prompt_only_success_that_the_caller_did_not_earn() {
        for (name, result, until, opt_in) in [
            (
                "not opted in",
                prompt_only_result(),
                vec![protocol::AgentActivity::Working],
                None,
            ),
            (
                "an idle wait",
                prompt_only_result(),
                vec![protocol::AgentActivity::Idle],
                Some(true),
            ),
            (
                "no acceptance claimed",
                serde_json::json!({
                    "accepted": true,
                    "runtime": {"worker_instance_id": "runtime-1", "runtime_generation": "1"},
                    "activity_epoch": "daemon-epoch",
                }),
                vec![protocol::AgentActivity::Working],
                Some(true),
            ),
            (
                "partial activity evidence",
                {
                    let mut partial = prompt_only_result();
                    partial["activity_revision"] = serde_json::json!("3");
                    partial
                },
                vec![protocol::AgentActivity::Working],
                Some(true),
            ),
            (
                "no epoch",
                {
                    let mut unscoped = prompt_only_result();
                    unscoped
                        .as_object_mut()
                        .expect("object")
                        .remove("activity_epoch");
                    unscoped
                },
                vec![protocol::AgentActivity::Working],
                Some(true),
            ),
        ] {
            let (verdict, _request) = waited_input_against(result, until, opt_in).await;
            let error = verdict.expect_err(name);
            assert_eq!(
                error.to_protocol_error().code,
                "session_input_wait_contract_mismatch",
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn subscription_request_carries_the_connection_origin() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind subscription fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept client");
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.expect("read request");
            let request: Request = serde_json::from_str(&line).expect("decode request");
            write_test_response(
                &mut stream,
                &request,
                serde_json::json!({"subscribed": true}),
            )
            .await;
            request
        });
        let mut client = Client::connect_trusted_tcp_addr_with_options(
            "fixture-remote",
            address,
            no_origin_options(),
        )
        .await
        .expect("connect remote");
        client.origin = Some(test_request_origin());
        let request = Request::new("subscribe-origin", protocol::method::SUBSCRIBE, Value::Null)
            .expect("valid subscribe request");

        let _subscription = client
            .subscribe(&request)
            .await
            .expect("subscribe succeeds");
        let received = server.await.expect("subscription fixture");
        assert_test_request_origin(&received);
    }

    #[tokio::test]
    async fn client_attach_raw_reuses_the_selected_tcp_endpoint() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind selected endpoint");
        let address = listener.local_addr().expect("selected endpoint address");
        let decoy = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind decoy endpoint");
        let server = tokio::spawn(async move {
            let (_control, _) = listener.accept().await.expect("accept control connection");
            let (raw, _) = listener.accept().await.expect("accept raw connection");
            let mut raw = BufReader::new(raw);
            let mut line = String::new();
            raw.read_line(&mut line).await.expect("read attach header");
            line
        });
        let client = Client::connect_trusted_tcp_addr_with_options(
            "overlay-qualified-peer",
            address,
            no_origin_options(),
        )
        .await
        .expect("connect selected endpoint");

        let raw = client
            .attach_raw("stream-same-route")
            .await
            .expect("attach exact endpoint");
        let line = server.await.expect("selected endpoint server");
        assert_eq!(line, "{\"attach\":\"stream-same-route\"}\n");
        tokio::time::timeout(Duration::from_millis(25), decoy.accept())
            .await
            .expect_err("the decoy endpoint must remain unused");
        drop(raw);
    }

    async fn spawn_dedicated_capture_server(
        result: Value,
    ) -> (SocketAddr, tokio::task::JoinHandle<Request>) {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind dedicated fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (_idle_stream, _) = listener.accept().await.expect("accept shared client");
            let (stream, _) = listener.accept().await.expect("accept dedicated client");
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.expect("read request");
            let request: Request = serde_json::from_str(&line).expect("decode request");
            write_test_response(&mut stream, &request, result).await;
            request
        });
        (address, server)
    }

    /// Like [`spawn_dedicated_capture_server`] for a request that may be
    /// version dependent: the dedicated connection then first learns the
    /// daemon's version with a `daemon.health` probe, which the fixture
    /// answers, and the fixture returns the request that follows it.
    async fn spawn_probing_capture_server(
        result: Value,
    ) -> (SocketAddr, tokio::task::JoinHandle<Request>) {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind probing fixture");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (_idle_stream, _) = listener.accept().await.expect("accept shared client");
            let (stream, _) = listener.accept().await.expect("accept dedicated client");
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            loop {
                line.clear();
                stream.read_line(&mut line).await.expect("read request");
                let request: Request = serde_json::from_str(&line).expect("decode request");
                if request.method() == protocol::method::DAEMON_HEALTH {
                    write_test_response(
                        &mut stream,
                        &request,
                        serde_json::json!({"healthy": true}),
                    )
                    .await;
                    continue;
                }
                write_test_response(&mut stream, &request, result).await;
                return request;
            }
        });
        (address, server)
    }

    async fn write_test_response<S>(stream: &mut BufReader<S>, request: &Request, result: Value)
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let response = Response::ok(
            request.version_range().maximum(),
            request.id().to_owned(),
            result,
        )
        .expect("response");
        let mut encoded = serde_json::to_vec(&response).expect("encode response");
        encoded.push(b'\n');
        stream
            .get_mut()
            .write_all(&encoded)
            .await
            .expect("write response");
    }

    fn test_request_origin() -> RequestOrigin {
        RequestOrigin {
            session_id: SessionId("s-origin".to_owned()),
            daemon_id: "daemon-origin".to_owned(),
        }
    }

    fn assert_test_request_origin(request: &Request) {
        assert_eq!(
            request.origin_session_id(),
            Some(&SessionId("s-origin".to_owned()))
        );
        assert_eq!(request.origin_daemon_id(), Some("daemon-origin"));
    }

    fn test_session_json() -> Value {
        serde_json::json!({
            "id": "s-target",
            "agent": "codex",
            "agent_base": "codex",
            "capabilities": {"fork": false, "resume": true},
            "cwd": "/workspace/pohunek",
            "pid": 42424,
            "state": "running",
            "state_source": "process",
            "cols": 80,
            "rows": 24,
            "created_at": "2026-07-08T00:00:00Z",
            "updated_at": "2026-07-08T00:01:00Z"
        })
    }

    #[test]
    fn unix_connect_emfile_is_client_descriptor_exhaustion() {
        let socket = Path::new("/run/pohunek/daemon.sock");
        let err = map_unix_connect_error(socket, io::Error::from_raw_os_error(libc::EMFILE));

        assert!(matches!(
            err,
            ClientError::ClientFileDescriptorsExhausted {
                socket: path,
                source
            } if path == socket && source.raw_os_error() == Some(libc::EMFILE)
        ));
    }

    #[test]
    fn unix_connect_enfile_is_system_descriptor_exhaustion() {
        let socket = Path::new("/run/pohunek/daemon.sock");
        let err = map_unix_connect_error(socket, io::Error::from_raw_os_error(libc::ENFILE));

        assert!(matches!(
            err,
            ClientError::SystemFileDescriptorsExhausted {
                socket: path,
                source
            } if path == socket && source.raw_os_error() == Some(libc::ENFILE)
        ));
    }

    #[test]
    fn other_unix_connect_errors_remain_daemon_unreachable() {
        let socket = Path::new("/run/pohunek/daemon.sock");
        let err = map_unix_connect_error(socket, io::Error::from_raw_os_error(libc::ENOENT));

        assert!(matches!(
            err,
            ClientError::DaemonUnreachable {
                socket: path,
                source
            } if path == socket && source.raw_os_error() == Some(libc::ENOENT)
        ));
    }

    #[test]
    fn dedicated_timeout_covers_overall_deadline_and_transport_headroom() {
        assert_eq!(
            dedicated_request_timeout(Duration::from_secs(5), 8_000),
            Duration::from_secs(9)
        );
        assert_eq!(
            dedicated_request_timeout(Duration::from_secs(5), 5_000),
            Duration::from_secs(6)
        );
        assert_eq!(
            dedicated_request_timeout(Duration::from_secs(12), 5_000),
            Duration::from_secs(12)
        );
    }

    #[tokio::test]
    async fn a_previous_only_request_on_a_current_connection_is_refused_before_sending() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind fixture daemon");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept client");
            let mut stream = BufReader::new(stream);
            let mut lines = Vec::new();
            loop {
                let mut line = String::new();
                match stream.read_line(&mut line).await {
                    Ok(0) | Err(_) => return lines,
                    Ok(_) => lines.push(line),
                }
            }
        });
        let mut client = Client::connect_trusted_tcp_addr_with_options(
            "fixture-remote",
            address,
            no_origin_options(),
        )
        .await
        .expect("connect remote");
        // The connection froze on the current version with an earlier reply.
        client.selected_version = Some(PROTOCOL_VERSION);
        let previous = protocol::ProtocolVersion::new(PROTOCOL_VERSION.get() - 1)
            .expect("nonzero previous version");
        let request = Request::new("request-1", "session.list", serde_json::json!({}))
            .expect("request")
            .with_exact_version(previous);

        let error = client
            .request(&request)
            .await
            .expect_err("a previous-only request cannot use a current connection");
        assert_eq!(
            error.to_protocol_error().code,
            "version_mismatch",
            "{error:?}"
        );
        drop(client);
        assert_eq!(
            server.await.expect("fixture task"),
            Vec::<String>::new(),
            "nothing was written"
        );
    }

    #[tokio::test]
    async fn a_connection_rejects_a_daemon_that_changes_protocol_version() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind fixture daemon");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept client");
            let mut stream = BufReader::new(stream);
            let mut requests = Vec::new();
            let previous = protocol::ProtocolVersion::new(protocol::PROTOCOL_VERSION.get() - 1)
                .expect("nonzero previous version");
            for version in [protocol::PROTOCOL_VERSION, previous] {
                let mut line = String::new();
                stream.read_line(&mut line).await.expect("read request");
                let request: Request = serde_json::from_str(&line).expect("decode request");
                let response =
                    Response::ok(version, request.id().to_owned(), serde_json::json!({}))
                        .expect("response");
                let mut encoded = serde_json::to_vec(&response).expect("encode response");
                encoded.push(b'\n');
                stream
                    .get_mut()
                    .write_all(&encoded)
                    .await
                    .expect("write response");
                requests.push(request);
            }
            requests
        });

        let mut client = Client::connect_trusted_tcp_addr_with_options(
            "fixture-remote",
            address,
            no_origin_options(),
        )
        .await
        .expect("connect remote");
        let first = Request::new("request-1", protocol::method::HOST_DISCOVER, Value::Null)
            .expect("first request");
        client
            .request(&first)
            .await
            .expect("first version accepted");
        assert_eq!(client.selected_version(), Some(protocol::PROTOCOL_VERSION));

        let second = Request::new("request-2", protocol::method::HOST_DISCOVER, Value::Null)
            .expect("second request");
        let error = client
            .request(&second)
            .await
            .expect_err("connection must retain its selected version");
        assert_eq!(error.to_protocol_error().code, "version_mismatch");
        assert_eq!(client.selected_version(), Some(protocol::PROTOCOL_VERSION));

        let requests = server.await.expect("fixture task");
        assert_eq!(requests.len(), 2);
        for request in requests {
            assert_eq!(request.method(), protocol::method::HOST_DISCOVER);
            assert_eq!(request.version_range(), protocol::CLIENT_PROTOCOL_VERSIONS);
        }
    }
}
