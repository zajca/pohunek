//! `NetBird` implementation of the generic overlay contract.

use std::fmt;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use overlay::{
    BindAddrError, DiscoveredPeer, ExternalIdentity, ExternalIdentityKind, LocalIdentity,
    OverlayError, OverlayFuture, OverlayId, OverlaySnapshot, OverlayTransport, ResolvedPeer,
    ResolvedSelector,
};

use crate::{NetbirdError, NetbirdStatus, Peer, StaticPeers};

/// Stable identifier used by every `NetBird` route and wire record.
pub const NETBIRD_OVERLAY_ID: &str = "netbird";

/// Longest provider state text carried in an error message.
///
/// The value comes from `netbird status`; a misbehaving CLI must not be able to
/// flood an error or a protocol message with it.
const MAX_STATE_BYTES: usize = 32;

/// What lets an account that does not own the `NetBird` connection reach a peer.
const RESTRICTED_REMEDY: &str = "list the host under [netbird.static_peers.<name>] in overlays.toml with its address, fqdn and the host_id that `pohunek host governance inspect local --json` prints on that host; or, if this account is the only user of the NetBird connection, have root run `sudo netbird profile claim <profile> --owner <account>` (`netbird profile list --show-owner` shows the active profile and its owner); see docs/knowledge/guides/remote-hosts.md";

/// Default age a peer may stay `Connecting` before a resolution fails fast.
///
/// Ten seconds is longer than a healthy `NetBird` handshake and short enough to
/// matter for a read; `overlays.toml` can change it.
pub const DEFAULT_CONNECTING_STALE: Duration = Duration::from_secs(10);

/// One parsed provider snapshot shared by every resolution of one caller.
///
/// A caller that resolves several hosts in one invocation (the CLI's `--host`
/// resolution and its `--all-hosts` fan-out) reads `netbird status` once and
/// reuses the snapshot, so one invocation costs one probe. A failed probe is
/// not cached: the next resolution reports the provider error again.
///
/// The snapshot is stamped with the time it was taken. A peer-state age is
/// measured against that stamp, so a frozen snapshot never turns a still-fresh
/// peer stale, and a caller that lives longer than `max_age` (a long-lived
/// attach or wait) reads the provider again instead of holding one view for the
/// rest of the process. Only the CLI opts in: a registry built from a bare
/// configuration (the daemon and the SDK) has no snapshot and observes every
/// provider read.
#[derive(Clone)]
pub struct SharedStatus {
    inner: Arc<tokio::sync::Mutex<Option<Captured>>>,
    max_age: Duration,
    clock: MonotonicClock,
}

/// One provider read and the two times it was taken.
///
/// `at` is the wall clock a peer-state age is measured against, because the
/// provider's own timestamps are wall clock. `instant` is the monotonic stamp
/// `max_age` is judged on, so a wall clock that steps backwards cannot freeze
/// the snapshot.
#[derive(Debug, Clone)]
struct Captured {
    view: SharedView,
    at: Option<SystemTime>,
    instant: Instant,
}

/// Where a [`SharedStatus`] takes the monotonic time it judges `max_age` on.
///
/// Production uses [`Instant::now`]; a scenario injects a clock so an expired
/// snapshot is proven without waiting on real time.
pub type MonotonicClock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// What one provider read produced, shared by every resolution that reuses it.
#[derive(Debug, Clone)]
enum SharedView {
    Full(Arc<NetbirdStatus>),
    Restricted { daemon_status: String },
}

impl std::fmt::Debug for SharedStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedStatus")
            .field("max_age", &self.max_age)
            .finish_non_exhaustive()
    }
}

impl SharedStatus {
    /// Create an empty snapshot that reads the provider on first use and reads
    /// it again whenever the snapshot is older than `max_age`.
    #[must_use]
    pub fn new(max_age: Duration) -> Self {
        Self::with_clock(max_age, Arc::new(Instant::now))
    }

    /// Like [`Self::new`], with the monotonic clock `max_age` is judged on.
    ///
    /// This is the seam that proves an expired snapshot is read again without
    /// making the scenario wait for the real age to pass.
    #[must_use]
    pub fn with_clock(max_age: Duration, clock: MonotonicClock) -> Self {
        Self {
            inner: Arc::new(tokio::sync::Mutex::new(None)),
            max_age,
            clock,
        }
    }

    /// Create a snapshot that already holds `status`, taken at `captured_at`.
    ///
    /// Later resolutions reuse it without running the provider. This is the
    /// seam scenarios use to feed a provider state the host does not report.
    #[must_use]
    pub fn from_status_at(status: NetbirdStatus, captured_at: SystemTime) -> Self {
        Self {
            inner: Arc::new(tokio::sync::Mutex::new(Some(Captured {
                view: SharedView::Full(Arc::new(status)),
                at: Some(captured_at),
                instant: Instant::now(),
            }))),
            max_age: Duration::MAX,
            clock: Arc::new(Instant::now),
        }
    }

    async fn view<F, Fut>(&self, clock: &Clock, read: F) -> Result<Captured, NetbirdError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<SharedView, NetbirdError>>,
    {
        let mut slot = self.inner.lock().await;
        if let Some(captured) = slot.as_ref() {
            let age = (self.clock)().saturating_duration_since(captured.instant);
            if age <= self.max_age {
                return Ok(captured.clone());
            }
        }
        let captured = Captured {
            view: read().await?,
            at: Some(clock()),
            instant: (self.clock)(),
        };
        *slot = Some(captured.clone());
        Ok(captured)
    }
}

/// Where the transport takes "now" from when it judges a peer-state age.
///
/// Production uses [`SystemTime::now`]; a scenario injects a fixed clock so the
/// threshold is judged without waiting on real time.
pub type Clock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// How a peer's provider state gates a resolution.
///
/// `Disconnected` always fails fast; `Connecting` fails only after
/// `connecting_stale` measured from the provider's last status update; `Idle`
/// and `Connected` never fail. An unknown or absent state keeps today's
/// behaviour so a provider that renames a state does not lock a host out.
#[derive(Clone)]
pub struct PeerStatePolicy {
    connecting_stale: Duration,
    clock: Clock,
}

impl fmt::Debug for PeerStatePolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PeerStatePolicy")
            .field("connecting_stale", &self.connecting_stale)
            .finish_non_exhaustive()
    }
}

impl PeerStatePolicy {
    /// Judge a `Connecting` peer against `connecting_stale` measured with the
    /// system clock.
    #[must_use]
    pub fn new(connecting_stale: Duration) -> Self {
        Self::with_clock(connecting_stale, Arc::new(SystemTime::now))
    }

    /// Judge a `Connecting` peer against `connecting_stale` measured with
    /// `clock`.
    #[must_use]
    pub fn with_clock(connecting_stale: Duration, clock: Clock) -> Self {
        Self {
            connecting_stale,
            clock,
        }
    }
}

impl Default for PeerStatePolicy {
    fn default() -> Self {
        Self::new(DEFAULT_CONNECTING_STALE)
    }
}

/// `NetBird` provider adapter.
pub struct NetbirdTransport {
    id: OverlayId,
    status_deadline: Duration,
    static_peers: Option<StaticPeers>,
    shared_status: Option<SharedStatus>,
    peer_state: PeerStatePolicy,
}

impl fmt::Debug for NetbirdTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NetbirdTransport")
            .field("id", &self.id)
            .field("status_deadline", &self.status_deadline)
            .field("has_static_peers", &self.static_peers.is_some())
            .field("shared_status", &self.shared_status.is_some())
            .field("peer_state", &self.peer_state)
            .finish_non_exhaustive()
    }
}

impl NetbirdTransport {
    /// Create the `NetBird` provider adapter with the default status deadline.
    #[must_use]
    pub fn new() -> Self {
        Self::with_status_deadline(overlay::DEFAULT_STATUS_DEADLINE)
    }

    /// Create the adapter with `status_deadline` as the longest a status probe
    /// may run.
    #[must_use]
    pub fn with_status_deadline(status_deadline: Duration) -> Self {
        Self::configured(status_deadline, None, None, PeerStatePolicy::default())
    }

    /// Create the adapter with `status_deadline` and owner-configured static
    /// peers. The peers are used only while `NetBird` withholds its status.
    #[must_use]
    pub fn with_static_peers(status_deadline: Duration, static_peers: Option<StaticPeers>) -> Self {
        Self::configured(
            status_deadline,
            static_peers,
            None,
            PeerStatePolicy::default(),
        )
    }

    /// Create the adapter with a shared provider snapshot and a peer-state
    /// policy.
    ///
    /// `shared_status` is `None` for a caller that must observe every provider
    /// read (the daemon); `Some` shares one probe across resolutions of one
    /// invocation (the CLI).
    #[must_use]
    pub fn configured(
        status_deadline: Duration,
        static_peers: Option<StaticPeers>,
        shared_status: Option<SharedStatus>,
        peer_state: PeerStatePolicy,
    ) -> Self {
        Self {
            id: OverlayId::new(NETBIRD_OVERLAY_ID)
                .expect("the static NetBird overlay identifier is valid"),
            status_deadline,
            static_peers,
            shared_status,
            peer_state,
        }
    }

    async fn load_view(&self) -> Result<LoadedView, OverlayError> {
        let (view, captured_at) = match &self.shared_status {
            None => (
                read_view(self.status_deadline, crate::status::ProbeRunner::Supervised)
                    .await
                    .map_err(|error| map_error(error, &self.id))?,
                None,
            ),
            Some(shared) => {
                let captured = shared
                    .view(&self.peer_state.clock, || async {
                        read_view(self.status_deadline, crate::status::ProbeRunner::Direct).await
                    })
                    .await
                    .map_err(|error| map_error(error, &self.id))?;
                (captured.view, captured.at)
            }
        };
        Ok(LoadedView {
            view: match view {
                SharedView::Full(status) => View::Full(status),
                SharedView::Restricted { daemon_status } => View::Restricted { daemon_status },
            },
            captured_at,
        })
    }

    async fn load_status(&self) -> Result<Arc<NetbirdStatus>, OverlayError> {
        match self.load_view().await?.view {
            View::Full(status) => Ok(status),
            View::Restricted { daemon_status } => Err(map_error(
                NetbirdError::DetailRestricted { daemon_status },
                &self.id,
            )),
        }
    }
}

/// One provider read: the view and, for a shared snapshot, when it was taken.
struct LoadedView {
    view: View,
    captured_at: Option<SystemTime>,
}

/// Run one status probe with the given spawn form.
async fn read_view(
    deadline: Duration,
    runner: crate::status::ProbeRunner,
) -> Result<SharedView, NetbirdError> {
    let status = match runner {
        crate::status::ProbeRunner::Supervised => crate::run_status_async(deadline).await,
        crate::status::ProbeRunner::Direct => crate::run_status_async_direct(deadline).await,
    };
    match status {
        Ok(status) => Ok(SharedView::Full(Arc::new(status))),
        Err(NetbirdError::DetailRestricted { daemon_status }) => {
            Ok(SharedView::Restricted { daemon_status })
        }
        Err(error) => Err(error),
    }
}

enum View {
    Full(Arc<NetbirdStatus>),
    Restricted { daemon_status: String },
}

impl Default for NetbirdTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl OverlayTransport for NetbirdTransport {
    fn id(&self) -> &OverlayId {
        &self.id
    }

    fn validate_bind_addr(&self, addr: IpAddr) -> Result<(), BindAddrError> {
        crate::validate_netbird_bind_addr(addr).map_err(|error| match error {
            crate::BindAddrError::Forbidden(_) => BindAddrError::Forbidden(addr),
            crate::BindAddrError::NotNetbird(_) => BindAddrError::NotMember(addr),
        })
    }

    fn listener_addr(&self) -> OverlayFuture<'_, IpAddr> {
        Box::pin(async move {
            let status = self.load_status().await?;
            status
                .self_netbird_ip()
                .ok_or_else(|| OverlayError::ListenerAddressMissing {
                    overlay: self.id.clone(),
                    reason: None,
                })
        })
    }

    fn resolve_peer<'a>(&'a self, host: &'a str) -> OverlayFuture<'a, ResolvedPeer> {
        Box::pin(async move {
            let loaded = self.load_view().await?;
            match loaded.view {
                View::Full(status) => {
                    self.cross_check(&status)?;
                    resolve_from_status(
                        &status,
                        host,
                        self.id(),
                        &self.peer_state,
                        loaded.captured_at,
                    )
                }
                View::Restricted { daemon_status } => self.static_peer(host, &daemon_status),
            }
        })
    }

    fn resolve_peer_identity<'a>(
        &'a self,
        identity: &'a ExternalIdentity,
    ) -> OverlayFuture<'a, ResolvedPeer> {
        Box::pin(async move {
            let loaded = self.load_view().await?;
            match loaded.view {
                View::Full(status) => {
                    self.cross_check(&status)?;
                    resolve_identity_from_status(
                        &status,
                        identity,
                        self.id(),
                        &self.peer_state,
                        loaded.captured_at,
                    )
                }
                View::Restricted { daemon_status } => {
                    if self.static_peers.is_none() {
                        return Err(restricted_error(
                            &daemon_status,
                            RestrictedReason::NoTable,
                            self.id(),
                        ));
                    }
                    if !connected_restricted(&daemon_status) {
                        return Err(restricted_error(
                            &daemon_status,
                            RestrictedReason::NotConnected,
                            self.id(),
                        ));
                    }
                    match identity.kind() {
                        ExternalIdentityKind::Fqdn => self
                            .static_peers
                            .as_ref()
                            .and_then(|peers| peers.match_fqdn(identity.value()))
                            .map(static_peer)
                            .ok_or_else(|| {
                                restricted_error(
                                    &daemon_status,
                                    RestrictedReason::NotListed,
                                    self.id(),
                                )
                            }),
                        ExternalIdentityKind::PeerId => Err(restricted_error(
                            &daemon_status,
                            RestrictedReason::NotListed,
                            self.id(),
                        )),
                    }
                }
            }
        })
    }

    fn discover_peers(&self) -> OverlayFuture<'_, Vec<DiscoveredPeer>> {
        Box::pin(async move {
            let status = self.load_status().await?;
            Ok(discover_from_status(&status))
        })
    }

    fn discover_snapshot(&self) -> OverlayFuture<'_, OverlaySnapshot> {
        Box::pin(async move {
            let status = self.load_status().await?;
            Ok(OverlaySnapshot {
                peers: discover_from_status(&status),
                local: local_identity_from_status(&status, self.id()),
            })
        })
    }

    fn resolve_selector<'a>(&'a self, host: &'a str) -> OverlayFuture<'a, ResolvedSelector> {
        Box::pin(async move {
            let loaded = self.load_view().await?;
            match loaded.view {
                View::Full(status) => {
                    self.cross_check(&status)?;
                    selector_from_status(
                        &status,
                        host,
                        self.id(),
                        &self.peer_state,
                        loaded.captured_at,
                    )
                }
                View::Restricted { daemon_status } => Ok(ResolvedSelector::Peer(
                    self.static_peer(host, &daemon_status)?,
                )),
            }
        })
    }

    fn local_identity(&self) -> OverlayFuture<'_, Option<LocalIdentity>> {
        Box::pin(async move {
            let status = self.load_status().await?;
            Ok(local_identity_from_status(&status, self.id()))
        })
    }
}

impl NetbirdTransport {
    fn static_peer(&self, host: &str, daemon_status: &str) -> Result<ResolvedPeer, OverlayError> {
        if self.static_peers.is_none() {
            return Err(restricted_error(
                daemon_status,
                RestrictedReason::NoTable,
                self.id(),
            ));
        }
        if !connected_restricted(daemon_status) {
            return Err(restricted_error(
                daemon_status,
                RestrictedReason::NotConnected,
                self.id(),
            ));
        }
        self.static_peers
            .as_ref()
            .and_then(|peers| peers.match_selector(host))
            .map(static_peer)
            .ok_or_else(|| restricted_error(daemon_status, RestrictedReason::NotListed, self.id()))
    }

    fn cross_check(&self, status: &NetbirdStatus) -> Result<(), OverlayError> {
        let Some(peers) = &self.static_peers else {
            return Ok(());
        };
        let invalid = |detail: String| OverlayError::InvalidConfig {
            overlay: self.id.clone(),
            detail,
        };
        if let Some(own) = status.self_netbird_ip() {
            if !peers.contains(own) {
                return Err(invalid(
                    "this host's NetBird address is outside netbird.subnet".to_owned(),
                ));
            }
        }
        for entry in peers.peers() {
            let entry_ip = IpAddr::V4(entry.address);
            if status.self_netbird_ip() == Some(entry_ip) {
                return Err(invalid(format!(
                    "netbird.static_peers.{} lists this host's own NetBird address",
                    entry.name
                )));
            }
            for peer in status.peers() {
                let peer_ip = peer.ip();
                let peer_fqdn = peer.fqdn.as_deref();
                if peer_fqdn.is_some_and(|fqdn| fqdn.eq_ignore_ascii_case(&entry.fqdn))
                    && peer_ip.is_some_and(|ip| ip != entry_ip)
                {
                    return Err(invalid(format!(
                        "netbird.static_peers.{}: NetBird status lists its fqdn at another address",
                        entry.name
                    )));
                }
                if peer_ip == Some(entry_ip)
                    && peer_fqdn.is_some_and(|fqdn| !fqdn.eq_ignore_ascii_case(&entry.fqdn))
                {
                    return Err(invalid(format!(
                        "netbird.static_peers.{}: NetBird status gives its address to another peer",
                        entry.name
                    )));
                }
            }
        }
        Ok(())
    }
}

fn connected_restricted(daemon_status: &str) -> bool {
    daemon_status.trim().eq_ignore_ascii_case("Connected")
}

#[derive(Copy, Clone)]
enum RestrictedReason {
    NoTable,
    NotConnected,
    NotListed,
}

fn restricted_detail(daemon_status: &str) -> String {
    format!("this account does not own the active NetBird profile (daemon status: {daemon_status})")
}

fn restricted_error(daemon_status: &str, reason: RestrictedReason, id: &OverlayId) -> OverlayError {
    let base = restricted_detail(daemon_status);
    let detail = match reason {
        RestrictedReason::NoTable => base,
        RestrictedReason::NotConnected => format!(
            "{base}; static peers are used only while the NetBird daemon status is Connected"
        ),
        RestrictedReason::NotListed => {
            format!("{base}; the host is not listed in netbird.static_peers")
        }
    };
    OverlayError::StateRestricted {
        overlay: id.clone(),
        detail,
        remedy: RESTRICTED_REMEDY.to_owned(),
    }
}

fn static_peer(entry: &crate::StaticPeer) -> ResolvedPeer {
    ResolvedPeer {
        peer_id: None,
        display_name: Some(entry.name.clone()),
        fqdn: Some(entry.fqdn.clone()),
        address: IpAddr::V4(entry.address),
        expected_host_id: Some(entry.host_id.clone()),
    }
}

fn map_error(error: NetbirdError, id: &OverlayId) -> OverlayError {
    match error {
        NetbirdError::CliMissing { refused } => OverlayError::CliMissing {
            overlay: id.clone(),
            refused,
        },
        NetbirdError::StateUnavailable(detail) | NetbirdError::Parse(detail) => {
            OverlayError::StateUnavailable {
                overlay: id.clone(),
                detail,
            }
        }
        NetbirdError::DetailRestricted { daemon_status } => OverlayError::StateRestricted {
            overlay: id.clone(),
            detail: format!(
                "{}; static peers are used only by `--host <name>` and never appear in discovery",
                restricted_detail(&daemon_status)
            ),
            remedy: RESTRICTED_REMEDY.to_owned(),
        },
        NetbirdError::HostUnknown(host) => OverlayError::HostUnknown {
            host,
            overlay: id.clone(),
        },
        NetbirdError::HostAmbiguous { host, candidates } => OverlayError::PeerCollision {
            host,
            overlay: id.clone(),
            candidates,
        },
    }
}

fn resolve_from_status(
    status: &NetbirdStatus,
    host: &str,
    id: &OverlayId,
    peer_state: &PeerStatePolicy,
    captured_at: Option<SystemTime>,
) -> Result<ResolvedPeer, OverlayError> {
    let peer = crate::host::resolve_peer(status, host).map_err(|error| map_error(error, id))?;
    check_peer_state(peer_state, peer, captured_at, host, id)?;
    Ok(resolved_peer(peer))
}

fn selector_from_status(
    status: &NetbirdStatus,
    host: &str,
    id: &OverlayId,
    peer_state: &PeerStatePolicy,
    captured_at: Option<SystemTime>,
) -> Result<ResolvedSelector, OverlayError> {
    match crate::host::resolve_selector(status, host).map_err(|error| map_error(error, id))? {
        crate::host::Selected::LocalHost => Ok(ResolvedSelector::LocalHost),
        crate::host::Selected::Peer(peer) => {
            check_peer_state(peer_state, peer, captured_at, host, id)?;
            Ok(ResolvedSelector::Peer(resolved_peer(peer)))
        }
    }
}

/// This machine's identity from its own status: the root fqdn and the
/// `NetBird` IP, never the OS hostname.
fn local_identity_from_status(status: &NetbirdStatus, id: &OverlayId) -> Option<LocalIdentity> {
    let fqdn = status.self_fqdn().map(str::to_owned);
    let address = status.self_netbird_ip();
    (fqdn.is_some() || address.is_some()).then(|| LocalIdentity {
        overlay: id.clone(),
        fqdn,
        address,
    })
}

fn resolve_identity_from_status(
    status: &NetbirdStatus,
    identity: &ExternalIdentity,
    id: &OverlayId,
    peer_state: &PeerStatePolicy,
    captured_at: Option<SystemTime>,
) -> Result<ResolvedPeer, OverlayError> {
    let peer = crate::host::resolve_peer_identity(status, identity)
        .map_err(|error| map_error(error, id))?;
    check_peer_state(peer_state, peer, captured_at, identity.value(), id)?;
    Ok(resolved_peer(peer))
}

/// Fail fast when the provider reports a peer that cannot be routed right now.
///
/// Streamed and discovery reads keep every peer; only resolving one peer for a
/// dial consults the state. `captured_at` is the time the provider snapshot was
/// taken when the caller shares one: the age of a `Connecting` peer is measured
/// against that stamp, so a frozen snapshot keeps a fresh peer dialable instead
/// of turning stale with the process age.
fn check_peer_state(
    policy: &PeerStatePolicy,
    peer: &Peer,
    captured_at: Option<SystemTime>,
    host: &str,
    id: &OverlayId,
) -> Result<(), OverlayError> {
    let Some(state) = peer.connection_status() else {
        return Ok(());
    };
    if state.eq_ignore_ascii_case("Connected") || state.eq_ignore_ascii_case("Idle") {
        return Ok(());
    }
    let blocked = |state: &str| OverlayError::PeerNotConnected {
        overlay: id.clone(),
        host: host.to_owned(),
        state: clamp_state(state),
    };
    if state.eq_ignore_ascii_case("Disconnected") {
        return Err(blocked(state));
    }
    if state.eq_ignore_ascii_case("Connecting") {
        let Some(last) = peer.last_status_update_time() else {
            return Ok(());
        };
        let age = captured_at
            .unwrap_or_else(|| (policy.clock)())
            .duration_since(last)
            .unwrap_or_default();
        if age > policy.connecting_stale {
            return Err(blocked(state));
        }
    }
    Ok(())
}

/// Bound and sanitize a provider state string for an error message.
fn clamp_state(state: &str) -> String {
    let trimmed = state.trim();
    let mut end = trimmed.len().min(MAX_STATE_BYTES);
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end]
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

fn resolved_peer(peer: &Peer) -> ResolvedPeer {
    let address = peer
        .ip()
        .expect("NetBird peer resolution only returns policy-valid addresses");
    ResolvedPeer {
        peer_id: peer.peer_id().map(str::to_owned),
        display_name: short_name(peer),
        fqdn: peer.fqdn.clone(),
        address,
        expected_host_id: None,
    }
}

fn discover_from_status(status: &NetbirdStatus) -> Vec<DiscoveredPeer> {
    let mut peers = status.peers().iter().map(map_peer).collect::<Vec<_>>();
    overlay::withhold_shared_addresses(&mut peers);
    // A peer that lists this machine's own address is no route either.
    let own = status.self_netbird_ip();
    for peer in &mut peers {
        if own.is_some() && peer.address == own {
            peer.address = None;
            peer.address_ambiguous = true;
        }
    }
    peers
}

fn map_peer(peer: &Peer) -> DiscoveredPeer {
    let parsed = peer.ip();
    DiscoveredPeer {
        peer_id: peer.peer_id().map(str::to_owned),
        display_name: short_name(peer),
        fqdn: peer.fqdn.clone(),
        address: parsed.filter(|address| crate::is_netbird_ip(*address)),
        address_ambiguous: false,
    }
}

fn short_name(peer: &Peer) -> Option<String> {
    peer.fqdn.as_deref().and_then(short_fqdn)
}

fn short_fqdn(fqdn: &str) -> Option<String> {
    fqdn.split('.')
        .next()
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}
