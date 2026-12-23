//! CLI compatibility wrapper around the public SDK client.

use std::time::Duration;

use protocol::{DoctorReport, Method, Request, SessionInputParams, SessionInputResult};
use serde_json::Value;

use crate::error::CliError;
use crate::paths::Paths;

pub(crate) use pohunek_client::RawStream;

/// A host resolved once for every connection of one CLI operation.
///
/// A remote host is pinned to the peer identity its name selected when the
/// operation started; `label` keeps the name the user typed for errors and
/// output. An explicit SSH host is pinned to its configured route instead: the
/// same `ssh <destination> pohunek bridge` process is spawned for every
/// connection of the operation.
#[derive(Debug, Clone)]
pub(crate) struct PinnedHost {
    route: PinnedRoute,
    label: String,
}

/// What one operation pinned its host to.
#[derive(Debug, Clone)]
enum PinnedRoute {
    /// The local daemon, or an overlay peer of the configured provider.
    Overlay(pohunek_client::ResolvedHost),
    /// An owner-configured SSH host.
    Ssh(pohunek_client::SshHost),
}

impl PinnedHost {
    /// Resolve `host` once. This machine's own names and `local` need no lookup.
    ///
    /// A host the owner configured as SSH is pinned to that route and never
    /// consulted on an overlay, even when the overlay would report the name as
    /// this machine's own; every other name resolves as before.
    pub(crate) async fn resolve(host: &str) -> Result<Self, CliError> {
        let route = if crate::target::is_local_host(host) {
            PinnedRoute::Overlay(pohunek_client::ResolvedHost::Local)
        } else if let Some(ssh) = crate::hosts::ssh_route(host)? {
            PinnedRoute::Ssh(ssh)
        } else {
            let timeout = pohunek_client::ClientOptions::default().connect_timeout;
            let config_dir = crate::paths::Paths::config_dir_only()?;
            let registry = crate::overlays::registry_at(&config_dir)?;
            PinnedRoute::Overlay(
                pohunek_client::resolve_host_target_in(host, timeout, &registry)
                    .await
                    .map_err(map_connect_error)?,
            )
        };
        Ok(Self {
            route,
            label: host.to_owned(),
        })
    }

    /// Resolve `host` once under the read connect budget.
    ///
    /// A provider that outlasts the budget reports its typed error instead of
    /// letting the read fail as a daemon response timeout.
    pub(crate) async fn resolve_read(host: &str, paths: &Paths) -> Result<Self, CliError> {
        if crate::target::is_local_host(host) {
            return Ok(Self {
                route: PinnedRoute::Overlay(pohunek_client::ResolvedHost::Local),
                label: host.to_owned(),
            });
        }
        if let Some(ssh) = crate::hosts::ssh_route(host)? {
            return Ok(Self {
                route: PinnedRoute::Ssh(ssh),
                label: host.to_owned(),
            });
        }
        let budget = paths.read_options()?.connect_timeout;
        let resolved =
            resolve_within_connect_budget(host, budget, paths.overlay_registry()?).await?;
        Ok(Self {
            route: PinnedRoute::Overlay(resolved),
            label: host.to_owned(),
        })
    }

    /// The local daemon.
    #[cfg(test)]
    pub(crate) fn local() -> Self {
        Self {
            route: PinnedRoute::Overlay(pohunek_client::ResolvedHost::Local),
            label: crate::target::LOCAL_HOST.to_owned(),
        }
    }

    /// The host name as the user typed it.
    pub(crate) fn label(&self) -> &str {
        &self.label
    }
}

/// A connected control client used by CLI commands.
#[derive(Debug)]
pub(crate) struct Client {
    inner: pohunek_client::Client,
}

impl Client {
    /// Connect to the daemon for `host`.
    pub(crate) async fn connect(host: &str, paths: &Paths) -> Result<Self, CliError> {
        Self::connect_with_options(host, paths, options_for(paths)).await
    }

    /// Connect for a single-shot read-only call.
    ///
    /// A remote host resolves under the read connect budget and answers under
    /// the read deadline, each request on its own. A local read never consults
    /// `overlays.toml`, so an invalid file cannot break it, and it keeps the
    /// client defaults. A waiting or streaming call must keep [`Self::connect`]
    /// instead.
    pub(crate) async fn connect_read(host: &str, paths: &Paths) -> Result<Self, CliError> {
        if crate::target::is_local_host(host) {
            return Self::connect_with_options(host, paths, options_for(paths)).await;
        }
        if let Some(ssh) = crate::hosts::ssh_route(host)? {
            let inner = pohunek_client::Client::connect_ssh(&ssh, paths.read_options()?)
                .await
                .map_err(map_connect_error)?;
            return Ok(Self { inner });
        }
        let options = paths.read_options()?;
        let registry = paths.overlay_registry()?;
        let resolved =
            resolve_within_connect_budget(host, options.connect_timeout, registry.clone()).await?;
        let inner = pohunek_client::Client::connect_resolved_with_registry_and_options(
            &resolved,
            &paths.socket,
            registry,
            options,
        )
        .await
        .map_err(map_connect_error)?;
        Ok(Self { inner })
    }

    /// Connect to a host resolved once for the whole operation.
    ///
    /// A local route never consults `overlays.toml`: an invalid file cannot
    /// break a local command, and the connection keeps the client defaults.
    pub(crate) async fn connect_pinned(host: &PinnedHost, paths: &Paths) -> Result<Self, CliError> {
        Self::connect_pinned_with(host, paths, options_for(paths)).await
    }

    /// [`Self::connect_pinned`] with a custom daemon response timeout.
    pub(crate) async fn connect_pinned_with_request_timeout(
        host: &PinnedHost,
        paths: &Paths,
        request_timeout: Duration,
    ) -> Result<Self, CliError> {
        let options = options_for(paths).with_request_timeout(request_timeout);
        Self::connect_pinned_with(host, paths, options).await
    }

    async fn connect_pinned_with(
        host: &PinnedHost,
        paths: &Paths,
        options: pohunek_client::ClientOptions,
    ) -> Result<Self, CliError> {
        match &host.route {
            PinnedRoute::Overlay(pohunek_client::ResolvedHost::Local) => {
                let inner =
                    pohunek_client::Client::connect_local_with_options(&paths.socket, options)
                        .await
                        .map_err(map_connect_error)?;
                Ok(Self { inner })
            }
            PinnedRoute::Ssh(ssh) => {
                let inner = pohunek_client::Client::connect_ssh(ssh, options)
                    .await
                    .map_err(map_connect_error)?;
                Ok(Self { inner })
            }
            PinnedRoute::Overlay(resolved) => {
                let registry = paths.overlay_registry()?;
                let inner = pohunek_client::Client::connect_resolved_with_registry_and_options(
                    resolved,
                    &paths.socket,
                    registry,
                    options,
                )
                .await
                .map_err(map_connect_error)?;
                Ok(Self { inner })
            }
        }
    }

    /// Connect to a pinned host for a single-shot read-only call.
    ///
    /// A local route never consults `overlays.toml` and keeps the client
    /// defaults, so a broken file cannot break a local read either.
    pub(crate) async fn connect_pinned_read(
        host: &PinnedHost,
        paths: &Paths,
    ) -> Result<Self, CliError> {
        match &host.route {
            PinnedRoute::Overlay(pohunek_client::ResolvedHost::Local) => {
                Self::connect_local(paths).await
            }
            PinnedRoute::Ssh(ssh) => {
                let inner = pohunek_client::Client::connect_ssh(ssh, paths.read_options()?)
                    .await
                    .map_err(map_connect_error)?;
                Ok(Self { inner })
            }
            PinnedRoute::Overlay(resolved) => {
                let registry = paths.overlay_registry()?;
                let inner = pohunek_client::Client::connect_resolved_with_registry_and_options(
                    resolved,
                    &paths.socket,
                    registry,
                    paths.read_options()?,
                )
                .await
                .map_err(map_connect_error)?;
                Ok(Self { inner })
            }
        }
    }

    /// The local daemon with the client defaults, never reading `overlays.toml`.
    async fn connect_local(paths: &Paths) -> Result<Self, CliError> {
        let inner =
            pohunek_client::Client::connect_local_with_options(&paths.socket, options_for(paths))
                .await
                .map_err(map_connect_error)?;
        Ok(Self { inner })
    }

    /// Connect with a custom daemon response timeout.
    pub(crate) async fn connect_with_request_timeout(
        host: &str,
        paths: &Paths,
        request_timeout: Duration,
    ) -> Result<Self, CliError> {
        let options = options_for(paths).with_request_timeout(request_timeout);
        Self::connect_with_options(host, paths, options).await
    }

    async fn connect_with_options(
        host: &str,
        paths: &Paths,
        options: pohunek_client::ClientOptions,
    ) -> Result<Self, CliError> {
        // This machine's own overlay name dials the local socket, like `local`.
        let host = if crate::target::is_local_host(host) {
            crate::target::LOCAL_HOST
        } else {
            host
        };
        // An explicit SSH host never touches an overlay: the configured route is
        // the whole transport, and a broken or absent overlay cannot break it.
        if let Some(ssh) = crate::hosts::ssh_route(host)? {
            let inner = pohunek_client::Client::connect_ssh(&ssh, options)
                .await
                .map_err(map_connect_error)?;
            return Ok(Self { inner });
        }
        // A local connection never consults an overlay, so a broken
        // `overlays.toml` keeps local commands working.
        let inner = if pohunek_client::is_local_host(host) {
            pohunek_client::Client::connect_local_with_options(&paths.socket, options).await
        } else {
            pohunek_client::Client::connect_with_registry_and_options(
                host,
                &paths.socket,
                paths.overlay_registry()?,
                options,
            )
            .await
        }
        .map_err(map_connect_error)?;
        Ok(Self { inner })
    }

    #[cfg(test)]
    async fn connect_with_registry(
        host: &str,
        registry: pohunek_client::OverlayRegistry,
    ) -> Result<Self, CliError> {
        // No origin: the test result must not depend on the `POHUNEK_*`
        // variables of the developer's own session.
        let options = pohunek_client::ClientOptions::default()
            .with_origin_source(pohunek_client::OriginSource::Omitted);
        let inner = pohunek_client::Client::connect_with_registry_and_options(
            host,
            "/unused/local.sock",
            registry,
            options,
        )
        .await
        .map_err(map_connect_error)?;
        Ok(Self { inner })
    }

    /// Send a request and await its response payload.
    pub(crate) async fn request(&mut self, request: &Request) -> Result<Value, CliError> {
        self.inner.request(request).await.map_err(map_client_error)
    }

    /// Send one typed SDK method request.
    pub(crate) async fn call<M>(&mut self, params: M::Params) -> Result<M::Output, CliError>
    where
        M: Method,
    {
        self.inner.call::<M>(params).await.map_err(map_client_error)
    }

    /// `session.new`, asking about unanswered repository scripts when
    /// `ask_repo_hooks` is set.
    pub(crate) async fn session_new_asking(
        &mut self,
        params: protocol::SessionNewParams,
        ask_repo_hooks: bool,
    ) -> Result<protocol::SessionNewResult, CliError> {
        self.inner
            .session_new_asking(params, ask_repo_hooks)
            .await
            .map_err(map_client_error)
    }

    /// `host.inspect` with explicit parameters.
    pub(crate) async fn host_inspect_with(
        &mut self,
        params: protocol::HostInspectParams,
    ) -> Result<protocol::HostCapabilities, CliError> {
        self.inner
            .host_inspect_with(params)
            .await
            .map_err(map_client_error)
    }

    /// Deliver input with dedicated transport when the request waits.
    pub(crate) async fn session_input(
        &mut self,
        params: SessionInputParams,
    ) -> Result<SessionInputResult, CliError> {
        self.inner
            .session_input(params)
            .await
            .map_err(map_client_error)
    }

    /// List sessions, refusing before sending when a tree filter needs a
    /// daemon that does not advertise it.
    pub(crate) async fn session_list(
        &mut self,
        params: protocol::SessionListParams,
    ) -> Result<Vec<protocol::SessionInfo>, CliError> {
        self.inner
            .session_list(params)
            .await
            .map_err(map_client_error)
    }

    /// Run a retention sweep, refusing a selector the daemon cannot honor.
    pub(crate) async fn session_retention_sweep(
        &mut self,
        params: protocol::SessionRetentionParams,
    ) -> Result<protocol::SessionRetentionResult, CliError> {
        self.inner
            .session_retention_sweep(params)
            .await
            .map_err(map_client_error)
    }

    /// Search the retained output rings of the selected sessions, refusing
    /// before sending when the daemon does not advertise `session.search`.
    pub(crate) async fn session_search(
        &mut self,
        params: protocol::SessionSearchParams,
    ) -> Result<protocol::SessionSearchResult, CliError> {
        self.inner
            .session_search(params)
            .await
            .map_err(map_client_error)
    }

    /// Remove a session together with its descendants, refusing before
    /// sending when the daemon does not advertise `session.remove_tree`.
    pub(crate) async fn session_remove_tree(
        &mut self,
        params: protocol::SessionRemoveTreeParams,
    ) -> Result<protocol::SessionRemoveTreeResult, CliError> {
        self.inner
            .session_remove_tree(params)
            .await
            .map_err(map_client_error)
    }

    /// Run the daemon's redacted host diagnostics.
    pub(crate) async fn daemon_doctor(&mut self) -> Result<DoctorReport, CliError> {
        self.inner.daemon_doctor().await.map_err(map_client_error)
    }

    /// Convert this compatibility wrapper into the SDK client.
    pub(crate) fn into_sdk(self) -> pohunek_client::Client {
        self.inner
    }

    /// Open raw attach bytes on this client's selected route.
    pub(crate) async fn attach_raw(&self, stream_id: &str) -> Result<RawStream, CliError> {
        self.inner
            .attach_raw(stream_id)
            .await
            .map_err(map_connect_error)
    }
}

/// Default transport settings with the origin source carried by `paths`.
fn options_for(paths: &Paths) -> pohunek_client::ClientOptions {
    pohunek_client::ClientOptions::default().with_origin_source(paths.origin_source)
}

/// Resolve `host` under the read connect budget.
///
/// A provider that outlasts the budget reports its own typed
/// `*_state_unavailable` error, not a daemon response timeout, which would name
/// the wrong side of the connection.
async fn resolve_within_connect_budget(
    host: &str,
    budget: Duration,
    registry: pohunek_client::OverlayRegistry,
) -> Result<pohunek_client::ResolvedHost, CliError> {
    match tokio::time::timeout(
        budget,
        pohunek_client::resolve_host_target_in(host, budget, &registry),
    )
    .await
    {
        Ok(result) => result.map_err(map_connect_error),
        Err(_elapsed) => Err(CliError::Client(
            pohunek_client::ClientError::overlay_state_budget(&registry, budget),
        )),
    }
}

pub(crate) fn map_connect_error(err: pohunek_client::ClientError) -> CliError {
    match err {
        pohunek_client::ClientError::DaemonUnreachable { socket, source } => {
            CliError::DaemonUnreachable { socket, source }
        }
        other => map_client_error(other),
    }
}

pub(crate) fn map_client_error(err: pohunek_client::ClientError) -> CliError {
    match err {
        pohunek_client::ClientError::Protocol(source) => CliError::Protocol(source),
        other => CliError::Client(other),
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::path::PathBuf;
    use std::sync::Arc;

    use overlay::{
        BindAddrError, ConfiguredTransport, DiscoveredPeer, ExternalIdentity, ExternalIdentityKind,
        OverlayError, OverlayFuture, OverlayId, OverlayRegistry, OverlayTransport, ResolvedPeer,
    };
    use tokio::net::TcpListener;

    use super::*;

    #[derive(Debug)]
    struct RouteTransport {
        id: OverlayId,
        address: IpAddr,
    }

    impl RouteTransport {
        fn new(id: &str, address: IpAddr) -> Self {
            Self {
                id: OverlayId::new(id).expect("overlay id"),
                address,
            }
        }
    }

    impl OverlayTransport for RouteTransport {
        fn id(&self) -> &OverlayId {
            &self.id
        }

        fn validate_bind_addr(&self, addr: IpAddr) -> Result<(), BindAddrError> {
            if addr == self.address {
                Ok(())
            } else {
                Err(BindAddrError::NotMember(addr))
            }
        }

        fn listener_addr(&self) -> OverlayFuture<'_, IpAddr> {
            let address = self.address;
            Box::pin(async move { Ok(address) })
        }

        fn resolve_peer<'a>(&'a self, host: &'a str) -> OverlayFuture<'a, ResolvedPeer> {
            let result = if host == self.address.to_string() || host == "stable-peer" {
                Ok(ResolvedPeer {
                    peer_id: Some(format!("{}-peer", self.id)),
                    display_name: Some(format!("{} host", self.id)),
                    fqdn: None,
                    address: self.address,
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
                    peer_id: Some(format!("{}-peer", self.id)),
                    display_name: Some(format!("{} host", self.id)),
                    fqdn: None,
                    address: self.address,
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

    fn configured(id: &str, address: IpAddr, port: u16) -> ConfiguredTransport {
        ConfiguredTransport::new(Arc::new(RouteTransport::new(id, address)), port)
            .expect("configured route")
    }

    #[tokio::test]
    async fn discovered_port_route_overrides_registry_port() {
        let address = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let registry_listener = TcpListener::bind(SocketAddr::new(address, 0))
            .await
            .expect("registry listener");
        let discovered_listener = TcpListener::bind(SocketAddr::new(address, 0))
            .await
            .expect("discovered listener");
        let registry_addr = registry_listener.local_addr().expect("registry address");
        let discovered_addr = discovered_listener
            .local_addr()
            .expect("discovered address");
        let registry =
            OverlayRegistry::new(vec![configured("policy", address, registry_addr.port())])
                .expect("registry");
        let identity = pohunek_client::ExternalIdentity::peer_id("stable-peer")
            .expect("stable identity")
            .selector();
        let route = pohunek_client::remote_host_with_port(
            &format!("policy:{identity}"),
            discovered_addr.port(),
        )
        .expect("discovered route");
        let selector = route.as_str();

        let client = Client::connect_with_registry(selector, registry)
            .await
            .expect("CLI registry connection");
        let (_stream, _) =
            tokio::time::timeout(Duration::from_secs(1), discovered_listener.accept())
                .await
                .expect("discovered port accept deadline")
                .expect("discovered port accept");
        tokio::time::timeout(Duration::from_millis(25), registry_listener.accept())
            .await
            .expect_err("CLI registry port must not replace the discovered port");
        drop(client);
    }

    #[test]
    fn maps_sdk_daemon_unreachable_to_cli_bootstrap_error() {
        let err = map_connect_error(pohunek_client::ClientError::DaemonUnreachable {
            socket: PathBuf::from("/run/pohunek/daemon.sock"),
            source: io::Error::new(io::ErrorKind::NotFound, "missing"),
        });

        assert!(matches!(err, CliError::DaemonUnreachable { .. }));
    }

    #[test]
    fn preserves_local_descriptor_exhaustion_as_typed_sdk_error() {
        let err = map_connect_error(
            pohunek_client::ClientError::ClientFileDescriptorsExhausted {
                socket: PathBuf::from("/run/pohunek/daemon.sock"),
                source: io::Error::from_raw_os_error(libc::EMFILE),
            },
        );

        assert!(matches!(
            err,
            CliError::Client(pohunek_client::ClientError::ClientFileDescriptorsExhausted { .. })
        ));
    }

    #[test]
    fn maps_local_sdk_protocol_error_to_cli_protocol_error() {
        let err = map_client_error(pohunek_client::ClientError::Protocol(
            protocol::ProtocolError::method_not_found("assistant.materialize"),
        ));

        assert!(matches!(err, CliError::Protocol(source) if source.code == "method_not_found"));
    }
}
