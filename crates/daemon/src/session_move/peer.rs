//! The calls this daemon makes to the daemon of another host about a move.
//!
//! A host is dialled where its overlay lists the peer id the move records, so
//! the address is never stored and a peer the overlay no longer lists is not
//! reached. A call carries no session origin.

// Rust guideline compliant 2026-06-26

use std::net::SocketAddr;
use std::time::Duration;

use overlay::OverlayRegistry;
use pohunek_client::{Client, ClientError, ClientOptions, OriginSource};
use protocol::{ErrorClass, HostRef, ProtocolError};

/// The overlays a daemon reaches its peers over.
#[derive(Debug, Clone)]
pub(crate) struct PeerLinks {
    registry: OverlayRegistry,
}

impl PeerLinks {
    pub(crate) fn new(registry: OverlayRegistry) -> Self {
        Self { registry }
    }

    /// Where the overlay of `peer` currently lists it.
    async fn address(&self, peer: &HostRef) -> Result<SocketAddr, ProtocolError> {
        let entry = self
            .registry
            .entries()
            .iter()
            .find(|entry| entry.transport().id().as_str() == peer.overlay)
            .ok_or_else(|| unreachable("the overlay of the peer is not configured"))?;
        let listed = entry
            .discover_peers()
            .await
            .map_err(|_unread| unreachable("the peers of the overlay cannot be read"))?;
        let mut addresses = listed
            .into_iter()
            .filter(|listed| listed.peer_id.as_deref() == Some(peer.peer_id.as_str()))
            .filter_map(|listed| listed.addr);
        match (addresses.next(), addresses.next()) {
            (Some(address), None) => Ok(address),
            _ => Err(unreachable(
                "the overlay does not list one address for the peer",
            )),
        }
    }

    /// The name `pohunek host list` shows for the peer, when the overlay
    /// lists it with one: its display name, else the first label of its FQDN.
    ///
    /// # Errors
    ///
    /// Returns `move_peer_unreachable` when the overlay cannot be read.
    pub(crate) async fn name(
        &self,
        overlay: &str,
        peer_id: &str,
    ) -> Result<Option<String>, ProtocolError> {
        let Some(entry) = self
            .registry
            .entries()
            .iter()
            .find(|entry| entry.transport().id().as_str() == overlay)
        else {
            return Ok(None);
        };
        let listed = entry
            .discover_peers()
            .await
            .map_err(|_unread| unreachable("the peers of the overlay cannot be read"))?;
        Ok(listed
            .into_iter()
            .find(|listed| listed.peer_id.as_deref() == Some(peer_id))
            .and_then(|listed| {
                listed.display_name.or_else(|| {
                    listed
                        .fqdn
                        .as_deref()
                        .and_then(|fqdn| fqdn.split('.').next())
                        .map(str::to_owned)
                })
            }))
    }

    /// Opens a connection to `peer` on which each call is answered within
    /// `budget`.
    ///
    /// # Errors
    ///
    /// Returns `move_peer_unreachable` or the peer's own refusal.
    /// Whether the daemon of `peer` gives any answer, a refusal included.
    pub(crate) async fn answers(&self, peer: &HostRef, budget: Duration) -> bool {
        let Ok(address) = self.address(peer).await else {
            return false;
        };
        let options = ClientOptions::default()
            .with_request_timeout(budget)
            .with_origin_source(OriginSource::Omitted);
        let connected =
            Client::connect_trusted_tcp_addr_with_options(peer.label.clone(), address, options);
        matches!(
            tokio::time::timeout(budget, connected).await,
            Ok(Ok(_) | Err(ClientError::Protocol(_) | ClientError::RemoteProtocol { .. }))
        )
    }

    pub(crate) async fn connect(
        &self,
        peer: &HostRef,
        budget: Duration,
    ) -> Result<Client, ProtocolError> {
        let address = self.address(peer).await?;
        let options = ClientOptions::default()
            .with_request_timeout(budget)
            .with_origin_source(OriginSource::Omitted);
        Client::connect_trusted_tcp_addr_with_options(peer.label.clone(), address, options)
            .await
            .map_err(call_error)
    }
}

fn unreachable(reason: &str) -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Daemon,
        "move_peer_unreachable",
        format!("the other host of the move cannot be reached: {reason}"),
        None,
    )
}

/// The error of a failed call: what the peer answered, or that it gave no
/// answer.
pub(crate) fn call_error(error: ClientError) -> ProtocolError {
    match error {
        ClientError::Protocol(refused)
        | ClientError::RemoteProtocol {
            source: refused, ..
        } => refused,
        other => unreachable(&other.to_string()),
    }
}
