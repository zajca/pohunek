//! Which host is on the other end of an overlay connection.
//!
//! A peer method is served to a caller whose claimed `HostId` and whose overlay
//! peer id, derived from the connection's address, are both in one `receive`
//! entry of the allow-list. The `HostId` is self-reported; the peer id is bound
//! to the address by the overlay.

// Rust guideline compliant 2026-06-26

use std::net::IpAddr;

use overlay::OverlayRegistry;
use protocol::{HostRef, MovePeer, MovePeersResult, ProtocolError};

/// The overlay identity of the host at one address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerIdentity {
    /// Overlay the address belongs to.
    pub overlay: String,
    /// The overlay's identity of the host.
    pub peer_id: String,
    /// Display name, when the overlay has one.
    pub label: Option<String>,
}

/// Finds the one peer of the configured overlays that lists `address`.
///
/// Every overlay is asked afresh: admission never rests on a cached snapshot.
///
/// # Errors
///
/// Returns `move_peer_not_allowed` when an overlay cannot be read, when no peer
/// or more than one peer lists the address, or when the peer has no identity.
pub async fn identify(
    registry: &OverlayRegistry,
    address: IpAddr,
) -> Result<PeerIdentity, ProtocolError> {
    let address = address.to_canonical();
    let mut found = Vec::new();
    for entry in registry.entries() {
        let transport = entry.transport();
        // An unread overlay could list the address too.
        let peers = transport.discover_peers().await.map_err(|error| {
            tracing::warn!(overlay = %transport.id(), error = %error, "the peers of an overlay cannot be read");
            ProtocolError::move_peer_not_allowed(&format!(
                "overlay_unavailable overlay={}",
                transport.id()
            ))
        })?;
        found.extend(
            peers
                .into_iter()
                .filter(|peer| peer.address.map(|listed| listed.to_canonical()) == Some(address))
                .map(|peer| (transport.id().as_str().to_owned(), peer)),
        );
    }
    let mut found = found.into_iter();
    let (Some((overlay, peer)), None) = (found.next(), found.next()) else {
        return Err(ProtocolError::move_peer_not_allowed("address_not_one_peer"));
    };
    let peer_id = peer
        .peer_id
        .filter(|id| !id.is_empty())
        .ok_or_else(|| ProtocolError::move_peer_not_allowed("peer_without_identity"))?;
    Ok(PeerIdentity {
        overlay,
        peer_id,
        label: peer.display_name.or(peer.fqdn),
    })
}

/// Admits the source of a move: the claimed `host_id` and the peer identity of
/// the connection must be one `receive` entry.
///
/// # Errors
///
/// Returns `move_peer_not_allowed`.
pub fn admit_source(
    list: &MovePeersResult,
    host_id: &str,
    identity: &PeerIdentity,
) -> Result<HostRef, ProtocolError> {
    let claimed = MovePeer {
        host_id: host_id.to_owned(),
        overlay: identity.overlay.clone(),
        peer_id: identity.peer_id.clone(),
    };
    if !list.receive.contains(&claimed) {
        return Err(ProtocolError::move_peer_not_allowed("not_listed"));
    }
    Ok(HostRef {
        label: identity
            .label
            .clone()
            // `--host` takes the overlay's peer id and not the daemon's id.
            .unwrap_or_else(|| claimed.peer_id.clone()),
        host_id: claimed.host_id,
        overlay: claimed.overlay,
        peer_id: claimed.peer_id,
    })
}
