//! A resolved peer is gated by the provider's own state.
//!
//! The provider snapshot is injected instead of read, and the clock is fixed,
//! so a `Connecting` threshold is judged without waiting on real time.

// Rust guideline compliant 2026-11-30

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use netbird::{NetbirdTransport, PeerStatePolicy, SharedStatus};
use overlay::OverlayError;
use pohunek_client::{ConfiguredTransport, OverlayRegistry, RegistryError};

/// Selector the scenario asks for.
const PEER: &str = "peer-box";

/// The peer's provider address.
const PEER_ADDRESS: &str = "100.64.0.9";

/// Age a `Connecting` peer may reach before the resolution fails fast.
const CONNECTING_STALE: Duration = Duration::from_secs(10);

/// The daemon port the configured route carries.
const PORT: u16 = 18_722;

/// A provider status holding one peer in `state`, last updated at `last`.
fn provider_status(state: &str, last: Option<&str>) -> netbird::NetbirdStatus {
    let mut entry = serde_json::json!({
        "fqdn": "peer-box.netbird.cloud",
        "netbirdIp": PEER_ADDRESS,
        "publicKey": "peer-key",
        "status": state,
    });
    if let Some(last) = last {
        entry["lastStatusUpdate"] = serde_json::json!(last);
    }
    let document = serde_json::json!({
        "daemonStatus": "Connected",
        "netbirdIp": "100.64.0.7",
        "fqdn": "self.netbird.cloud",
        "peers": { "details": [entry] },
    });
    netbird::parse_status(&document.to_string()).expect("the fixture status parses")
}

/// A registry whose provider read is `status`, with a fixed clock placed
/// `now_after_last` after the peer's last status update.
fn registry(state: &str, last: Option<&str>, now_after_last: Duration) -> OverlayRegistry {
    let status = provider_status(state, last);
    let now = status.peers()[0]
        .last_status_update_time()
        .map_or(SystemTime::UNIX_EPOCH, |last_time| {
            last_time + now_after_last
        });
    let clock = Arc::new(move || now);
    let transport = NetbirdTransport::configured(
        Duration::from_secs(1),
        None,
        Some(SharedStatus::from_status(status)),
        PeerStatePolicy::with_clock(CONNECTING_STALE, clock),
    );
    let entry = ConfiguredTransport::new(Arc::new(transport), PORT).expect("one overlay entry");
    OverlayRegistry::new(vec![entry]).expect("the registry holds one overlay")
}

/// The `PeerNotConnected` state a failed resolution reports.
fn refused_state(error: RegistryError) -> String {
    let RegistryError::HostUnavailable { failures, .. } = error else {
        panic!("a refused peer is reported as one unavailable overlay: {error:?}");
    };
    let [failure] = failures.as_slice() else {
        panic!("one configured overlay answers with one failure");
    };
    let OverlayError::PeerNotConnected { host, state, .. } = &failure.error else {
        panic!(
            "a refused peer is a peer-state refusal: {:?}",
            failure.error
        );
    };
    assert_eq!(host, PEER);
    state.clone()
}

#[tokio::test]
async fn a_disconnected_peer_fails_fast_with_its_state() {
    let registry = registry(
        "Disconnected",
        Some("2026-11-30T03:00:00Z"),
        Duration::from_secs(1),
    );

    let error = registry
        .resolve_host(PEER)
        .await
        .expect_err("a disconnected peer is never dialed");
    assert_eq!(refused_state(error), "Disconnected");
}

#[tokio::test]
async fn a_peer_connecting_past_the_threshold_fails_fast() {
    let registry = registry(
        "Connecting",
        Some("2026-11-30T03:00:00Z"),
        Duration::from_secs(30),
    );

    let error = registry
        .resolve_host(PEER)
        .await
        .expect_err("a stale connecting peer is never dialed");
    assert_eq!(refused_state(error), "Connecting");
}

#[tokio::test]
async fn a_peer_connecting_within_the_threshold_resolves() {
    let registry = registry(
        "Connecting",
        Some("2026-11-30T03:00:00Z"),
        Duration::from_secs(2),
    );

    let route = registry
        .resolve_host(PEER)
        .await
        .expect("a fresh connecting peer is dialable");
    assert_eq!(route.addr.ip().to_string(), PEER_ADDRESS);
}

#[tokio::test]
async fn an_idle_peer_still_resolves() {
    let registry = registry(
        "Idle",
        Some("2026-11-30T03:00:00Z"),
        Duration::from_secs(3_600),
    );

    let route = registry
        .resolve_host(PEER)
        .await
        .expect("an idle peer is dialable and wakes on demand");
    assert_eq!(route.addr.ip().to_string(), PEER_ADDRESS);
}

#[tokio::test]
async fn a_peer_with_an_unknown_state_keeps_todays_behaviour() {
    let registry = registry("Sleeping", None, Duration::from_secs(1));

    let route = registry
        .resolve_host(PEER)
        .await
        .expect("an unknown provider state never locks a host out");
    assert_eq!(route.addr.ip().to_string(), PEER_ADDRESS);
}

#[test]
fn a_provider_timestamp_with_an_offset_and_nanoseconds_parses() {
    // The shape a current `netbird status --json` reports.
    let status = provider_status("Connecting", Some("2026-11-30T03:02:48.476606443+01:00"));
    assert!(status.peers()[0].last_status_update_time().is_some());
}

#[test]
fn an_unparseable_provider_timestamp_is_ignored() {
    let status = provider_status("Connecting", Some("not-a-timestamp"));
    assert_eq!(status.peers()[0].last_status_update_time(), None);
}
