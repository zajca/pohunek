//! Who the move methods serve, driven through the request handler with a
//! scripted overlay.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};

use overlay::{
    BindAddrError, ConfiguredTransport, DiscoveredPeer, ExternalIdentity, OverlayError,
    OverlayFuture, OverlayId, OverlayRegistry, OverlayTransport, ResolvedPeer,
};
use protocol::{method, HostRef, MoveStep, Request};
use serde_json::{json, Value};

use crate::api::{handle_request, ControlTransport, DaemonState, HealthInfo, OverlaySource};
use crate::session::{SessionRegistry, SessionRegistryConfig};
use crate::store::{MoveOutcome, MoveRecord, MoveRequester, MoveRole};

const CALLER: IpAddr = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 7));
const OVERLAY: &str = "netbird";

/// An overlay whose visible peers the scenario sets.
#[derive(Debug)]
struct ScriptedOverlay {
    id: OverlayId,
    peers: Mutex<Vec<DiscoveredPeer>>,
    unreadable: std::sync::atomic::AtomicBool,
}

impl OverlayTransport for ScriptedOverlay {
    fn id(&self) -> &OverlayId {
        &self.id
    }

    fn validate_bind_addr(&self, _addr: IpAddr) -> Result<(), BindAddrError> {
        Ok(())
    }

    fn listener_addr(&self) -> OverlayFuture<'_, IpAddr> {
        Box::pin(async { Ok(IpAddr::V4(Ipv4Addr::LOCALHOST)) })
    }

    fn resolve_peer<'a>(&'a self, host: &'a str) -> OverlayFuture<'a, ResolvedPeer> {
        let error = OverlayError::HostUnknown {
            host: host.to_owned(),
            overlay: self.id.clone(),
        };
        Box::pin(async move { Err(error) })
    }

    fn resolve_peer_identity<'a>(
        &'a self,
        identity: &'a ExternalIdentity,
    ) -> OverlayFuture<'a, ResolvedPeer> {
        self.resolve_peer(identity.value())
    }

    fn discover_peers(&self) -> OverlayFuture<'_, Vec<DiscoveredPeer>> {
        let peers = self.peers.lock().expect("peer list").clone();
        let listed = if self.unreadable.load(std::sync::atomic::Ordering::SeqCst) {
            Err(OverlayError::HostUnknown {
                host: String::new(),
                overlay: self.id.clone(),
            })
        } else {
            Ok(peers)
        };
        Box::pin(async move { listed })
    }
}

fn peer(peer_id: Option<&str>, address: IpAddr) -> DiscoveredPeer {
    DiscoveredPeer {
        peer_id: peer_id.map(str::to_owned),
        display_name: Some("laptop".to_owned()),
        fqdn: None,
        address: Some(address),
        address_ambiguous: false,
    }
}

struct Host {
    overlay: Arc<ScriptedOverlay>,
    local: DaemonState,
    remote: DaemonState,
    config: tempfile::TempDir,
}

impl Host {
    fn new() -> Self {
        let overlay = Arc::new(ScriptedOverlay {
            id: OverlayId::new(OVERLAY).expect("overlay id"),
            peers: Mutex::new(vec![peer(Some("peer-a"), CALLER)]),
            unreadable: std::sync::atomic::AtomicBool::new(false),
        });
        let transport: Arc<dyn OverlayTransport> = Arc::<ScriptedOverlay>::clone(&overlay);
        let registry = OverlayRegistry::new(vec![
            ConfiguredTransport::new(transport, 18_722).expect("configured overlay")
        ])
        .expect("registry");
        let config = pohunek_test_support::tempdir().expect("config dir");
        std::fs::set_permissions(config.path(), std::fs::Permissions::from_mode(0o700))
            .expect("private config dir");
        let local = DaemonState::new(
            HealthInfo::new("test"),
            SessionRegistry::new(SessionRegistryConfig {
                store_path: Some(config.path().join("metadata.jsonl")),
                ..SessionRegistryConfig::default()
            }),
            Arc::new(crate::governance::HostGovernanceService::open_test()),
            registry,
            OverlaySource::Default,
        )
        .with_move_config_dir(config.path().to_path_buf());
        let remote = local
            .clone()
            .with_transport(ControlTransport::Remote)
            .with_remote_peer(SocketAddr::new(CALLER, 40_000));
        Self {
            overlay,
            local,
            remote,
            config,
        }
    }

    fn write_list(&self, text: &str) {
        let path = self.config.path().join("move.toml");
        std::fs::write(&path, text).expect("write move.toml");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("private move.toml");
    }
}

async fn call(state: &DaemonState, method: &str, params: Value) -> Result<Value, String> {
    let request = Request::new("r-1", method, params).expect("request");
    handle_request(&request, state)
        .await
        .into_result()
        .map_err(|error| format!("{}: {}", error.code, error.msg))
}

fn resolve_params(host_id: &str) -> Value {
    json!({
        "move_id": "m-1",
        "session_id": "s-moved",
        "source_host_id": host_id,
        "epoch_to": 1,
    })
}

/// A move this host is the target of, sent by `host-a` behind `peer-a`.
fn incoming(move_id: &str, outcome: Option<MoveOutcome>) -> MoveRecord {
    MoveRecord {
        schema_version: crate::store::STORE_SCHEMA_VERSION,
        move_id: move_id.to_owned(),
        session_id: "s-moved".to_owned(),
        role: MoveRole::Target,
        epoch_from: 0,
        epoch_to: 1,
        peer: HostRef {
            host_id: "host-a".to_owned(),
            overlay: OVERLAY.to_owned(),
            peer_id: "peer-a".to_owned(),
            label: "laptop".to_owned(),
        },
        step: MoveStep::Staged,
        manifest_digest: None,
        reason: None,
        requested_by: MoveRequester::Owner,
        outcome,
        restart_on_rollback: false,
        notice_epoch: None,
        notice_owner: None,
        created_at: "2026-12-22T00:00:00Z".to_owned(),
        updated_at: "2026-12-22T00:00:00Z".to_owned(),
        peer_acknowledged: false,
    }
}

#[tokio::test]
async fn a_removed_peer_still_settles_the_moves_it_made_and_nothing_else() {
    let host = Host::new();
    let store = crate::store::Store::new(host.config.path().join("metadata.jsonl"));
    store
        .record_move(&incoming("m-done", Some(MoveOutcome::Committed)))
        .expect("a committed move");
    store
        .record_move(&incoming("m-open", None))
        .expect("a staged move");
    // The owner removed every peer, without a restart.
    host.write_list("");

    let resolve = |move_id: &str| {
        json!({
            "move_id": move_id,
            "session_id": "s-moved",
            "source_host_id": "host-a",
            "epoch_to": 1,
        })
    };
    for (move_id, outcome) in [("m-done", "committed"), ("m-open", "revoked")] {
        let answer = call(&host.remote, method::HANDOVER_RESOLVE, resolve(move_id))
            .await
            .expect("the recorded source is answered");
        assert_eq!(answer, json!({"outcome": outcome}), "{move_id}");
    }

    let refused = call(&host.remote, method::HANDOVER_RESOLVE, resolve("m-unseen")).await;
    assert!(refused.unwrap_err().contains("reason=not_listed"));
    assert!(store.load_move("m-unseen").expect("moves").is_none());

    // Another peer cannot use the recorded move.
    *host.overlay.peers.lock().expect("peers") = vec![peer(Some("peer-b"), CALLER)];
    let refused = call(&host.remote, method::HANDOVER_RESOLVE, resolve("m-done")).await;
    assert!(refused.unwrap_err().contains("reason=not_listed"));
}

#[tokio::test]
async fn an_overlay_that_cannot_be_read_refuses_and_is_named() {
    let host = Host::new();
    host.write_list(LISTED);
    host.overlay
        .unreadable
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let refused = call(
        &host.remote,
        method::HANDOVER_RESOLVE,
        resolve_params("host-a"),
    )
    .await;
    let message = refused.unwrap_err();
    assert!(
        message.contains("reason=overlay_unavailable overlay=netbird"),
        "{message}"
    );
}

const LISTED: &str = "[[receive]]\nhost_id = \"host-a\"\npeer = \"netbird:peer-a\"\n";

#[tokio::test]
async fn a_peer_method_is_served_only_to_the_listed_host_behind_its_overlay_identity() {
    let host = Host::new();

    // No file admits nobody.
    let refused = call(
        &host.remote,
        method::HANDOVER_RESOLVE,
        resolve_params("host-a"),
    )
    .await;
    assert!(refused.unwrap_err().contains("reason=not_listed"));

    host.write_list(LISTED);
    let refused = call(
        &host.remote,
        method::HANDOVER_RESOLVE,
        resolve_params("host-b"),
    )
    .await;
    assert!(refused.unwrap_err().contains("reason=not_listed"));

    // A listed HostId behind another overlay peer.
    *host.overlay.peers.lock().expect("peers") = vec![peer(Some("peer-z"), CALLER)];
    let refused = call(
        &host.remote,
        method::HANDOVER_RESOLVE,
        resolve_params("host-a"),
    )
    .await;
    assert!(refused.unwrap_err().contains("reason=not_listed"));

    *host.overlay.peers.lock().expect("peers") =
        vec![peer(Some("peer-a"), CALLER), peer(Some("peer-z"), CALLER)];
    let refused = call(
        &host.remote,
        method::HANDOVER_RESOLVE,
        resolve_params("host-a"),
    )
    .await;
    assert!(refused.unwrap_err().contains("reason=address_not_one_peer"));

    *host.overlay.peers.lock().expect("peers") = vec![peer(None, CALLER)];
    let refused = call(
        &host.remote,
        method::HANDOVER_RESOLVE,
        resolve_params("host-a"),
    )
    .await;
    assert!(refused
        .unwrap_err()
        .contains("reason=peer_without_identity"));

    *host.overlay.peers.lock().expect("peers") = vec![peer(Some("peer-a"), CALLER)];
    let refused = call(
        &host.local,
        method::HANDOVER_RESOLVE,
        resolve_params("host-a"),
    )
    .await;
    assert!(refused
        .unwrap_err()
        .contains("reason=not_an_overlay_caller"));

    host.write_list("[[receive]]\nhost_id = \"host-a\"\n");
    let refused = call(
        &host.remote,
        method::HANDOVER_RESOLVE,
        resolve_params("host-a"),
    )
    .await;
    assert!(refused.unwrap_err().starts_with("move_config_invalid"));
}

#[tokio::test]
async fn an_unknown_move_is_revoked_for_its_source_and_no_other_host() {
    let host = Host::new();
    host.write_list(&format!(
        "{LISTED}[[receive]]\nhost_id = \"host-b\"\npeer = \"netbird:peer-b\"\n"
    ));

    for _ in 0..2 {
        let answer = call(
            &host.remote,
            method::HANDOVER_RESOLVE,
            resolve_params("host-a"),
        )
        .await
        .expect("resolve");
        assert_eq!(answer, json!({"outcome": "revoked"}));
    }

    *host.overlay.peers.lock().expect("peers") = vec![peer(Some("peer-b"), CALLER)];
    let refused = call(
        &host.remote,
        method::HANDOVER_RESOLVE,
        resolve_params("host-b"),
    )
    .await;
    assert!(refused.unwrap_err().contains("reason=not_the_move_source"));

    // A host with no move of the session cannot claim it either; this daemon
    // has no copy, so the notice changes nothing.
    let answer = call(
        &host.remote,
        method::HANDOVER_SUPERSEDE,
        json!({
            "move_id": "m-9",
            "session_id": "s-moved",
            "source_host_id": "host-b",
            "epoch": 9,
            "owner": {"host_id": "host-b", "overlay": OVERLAY, "peer_id": "", "label": "b"},
        }),
    )
    .await
    .expect("supersede");
    assert_eq!(answer["effect"], "unchanged");
}

#[tokio::test]
async fn a_listed_project_is_a_repository_identity_without_credentials() {
    let host = Host::new();
    let target = |project: &str| {
        json!({
            "peer": {"host_id": "host-a", "overlay": OVERLAY, "peer_id": "peer-a"},
            "projects": [project],
        })
    };

    for remote in [
        "https://someone:token-value@GitHub.com/acme/app.git",
        "git@github.com:acme/app.git",
        "ssh://git@github.com:22/acme/app/",
        "github.com/acme/app",
    ] {
        let listed = call(&host.local, method::MOVE_ALLOW_TARGET, target(remote))
            .await
            .expect("allow the target");
        assert_eq!(
            listed["send"][0]["projects"],
            json!(["github.com/acme/app"])
        );
        let written =
            std::fs::read_to_string(host.config.path().join("move.toml")).expect("move.toml");
        assert!(!written.contains("token-value"), "{written}");
    }

    for local in ["/srv/repos/app", "file:///srv/repos/app", "../app", "app"] {
        let refused = call(&host.local, method::MOVE_ALLOW_TARGET, target(local)).await;
        assert!(
            refused.unwrap_err().starts_with("move_config_invalid"),
            "{local}"
        );
    }
}

#[tokio::test]
async fn the_allow_list_is_written_on_the_local_socket_only() {
    let host = Host::new();
    let target = json!({
        "peer": {"host_id": "host-a", "overlay": OVERLAY, "peer_id": "peer-a"},
        "projects": ["github.com/acme/app"],
    });
    let peer_a = json!({"host_id": "host-a", "overlay": OVERLAY, "peer_id": "peer-a"});
    let source = json!({"peer": peer_a});

    for (name, params) in [
        (method::MOVE_ALLOW_TARGET, &target),
        (method::MOVE_ALLOW_SOURCE, &source),
    ] {
        let refused = call(&host.remote, name, params.clone()).await;
        assert!(refused.unwrap_err().starts_with("move_allow_local_only"));
    }
    assert!(!host.config.path().join("move.toml").exists());

    call(&host.local, method::MOVE_ALLOW_TARGET, target.clone())
        .await
        .expect("allow the target");
    call(&host.local, method::MOVE_ALLOW_SOURCE, source.clone())
        .await
        .expect("allow the source");
    // Admitting a peer again replaces its entry.
    let listed = call(&host.local, method::MOVE_ALLOW_TARGET, target)
        .await
        .expect("allow again");

    assert_eq!(listed["send"].as_array().map(Vec::len), Some(1));
    assert_eq!(listed["send"][0]["session_may_move"], "ask");
    assert_eq!(listed["receive"], json!([peer_a]));
    assert_eq!(
        call(&host.local, method::MOVE_PEERS, Value::Null)
            .await
            .expect("read the list"),
        listed
    );
    let mode = std::fs::metadata(host.config.path().join("move.toml"))
        .expect("move.toml")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}
