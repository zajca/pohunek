//! `session.move` between two hosts that can take a session, over loopback: the
//! source drives, the target stages and takes over.

// Rust guideline compliant 2026-06-26

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use overlay::{ConfiguredTransport, OverlayRegistry, OverlayTransport};
use protocol::{CustodyState, MoveStep, SessionMoveResult};
use tokio_util::sync::CancellationToken;

use super::move_import::{capture, commit, record_of, send, stage, started, REFERENCE, SESSION};
use super::move_preflight::Target;
use super::*;
use crate::api::{ControlTransport, OverlaySource};
use crate::governance::HostGovernanceService;
use crate::session_move::drive::Driver;
use crate::session_move::peer::PeerLinks;
use crate::session_move::settle::Settler;
use crate::session_move::tests::{peer, ScriptedOverlay, CALLER};
use crate::store::{MoveOutcome, MoveRole, Store};

const SOURCE: &str = "h-a";

fn session() -> SessionId {
    SessionId(SESSION.to_owned())
}

fn private(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::write(path, text).expect("write");
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).expect("private file");
}

fn overlays(peer_id: &str, address: IpAddr, port: u16) -> OverlayRegistry {
    let transport: Arc<dyn OverlayTransport> =
        Arc::new(ScriptedOverlay::listing(vec![peer(Some(peer_id), address)]));
    OverlayRegistry::new(vec![
        ConfiguredTransport::new(transport, port).expect("configured overlay")
    ])
    .expect("registry")
}

/// Serves `target` to the source, which its overlay lists as `peer-a`.
async fn serve(target: &Target, stop: &CancellationToken) -> (String, u16) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(&target.root, fs::Permissions::from_mode(0o700)).expect("private root");
    private(
        &target.root.join("move.toml"),
        &format!("[[receive]]\nhost_id = \"{SOURCE}\"\npeer = \"netbird:peer-a\"\n"),
    );
    let governance = Arc::new(HostGovernanceService::open_test());
    let host_id = governance.host_id().expect("host id").to_string();
    let state = DaemonState::new(
        HealthInfo::new("test"),
        target.registry.clone(),
        governance,
        overlays("peer-a", CALLER, 18_722),
        OverlaySource::Default,
    )
    .with_move_config_dir(target.root.clone())
    .with_transport(ControlTransport::Remote)
    .with_remote_peer(SocketAddr::new(CALLER, 40_000));
    let address = crate::api::serve_loopback(state, stop).await;
    (host_id, address.port())
}

/// The driver of `source`, whose `send` list names `host_id` as `peer-b`.
fn driver(source: &Target, host_id: &str, port: u16) -> Driver {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(&source.root, fs::Permissions::from_mode(0o700)).expect("private root");
    private(
        &source.root.join("move.toml"),
        &format!(
            "[[send]]\nhost_id = \"{host_id}\"\npeer = \"netbird:peer-b\"\n\
             projects = [\"github.com/acme/app\"]\n"
        ),
    );
    Driver {
        sessions: source.registry.clone(),
        peers: PeerLinks::new(overlays("peer-b", IpAddr::V4(Ipv4Addr::LOCALHOST), port)),
        host_id: SOURCE.to_owned(),
        config_dir: source.root.clone().into(),
    }
}

/// Gives `source` a running session in a worktree of its own, with a
/// conversation: one an earlier move brought to it.
async fn with_session(source: &Target) {
    let checkpoint = capture(source, "move-0000", 0);
    send(source, "move-0000", &checkpoint).await;
    stage(source, "move-0000", &checkpoint.digest)
        .await
        .expect("stage");
    commit(source, "move-0000", &checkpoint.digest)
        .await
        .expect("commit");
    assert_eq!(started(source, "move-0000").await, MoveStep::Running);
}

fn custody(host: &Target) -> Option<(CustodyState, u64)> {
    Store::new(host.root.join("metadata.jsonl"))
        .load_session(SESSION)
        .expect("store")
        .and_then(|record| record.custody)
        .map(|custody| (custody.state, custody.epoch))
}

fn codes(result: &SessionMoveResult) -> Vec<&str> {
    result
        .blockers
        .iter()
        .map(|blocker| blocker.code.as_str())
        .collect()
}

/// The step the outgoing move `move_id` ends at.
async fn ended(source: &Target, move_id: &str) -> MoveStep {
    wait_until("the move to end", || async {
        let record = record_of(source, move_id);
        assert_eq!(record.role, MoveRole::Source);
        matches!(record.step, MoveStep::Away | MoveStep::RolledBack).then_some(record.step)
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ended_session_moves_to_the_other_host_and_starts_there() {
    let source = Target::new("drive-source");
    let target = Target::new("drive-target");
    let stop = CancellationToken::new();
    let (host_id, port) = serve(&target, &stop).await;
    with_session(&source).await;
    let driver = driver(&source, &host_id, port);

    // A running agent that is not idle is left alone.
    let planned = driver
        .move_session(session(), &host_id, true)
        .await
        .expect("plan");
    assert_eq!(codes(&planned), ["session_not_idle"]);
    let refused = driver
        .move_session(session(), &host_id, false)
        .await
        .expect_err("refused");
    assert_eq!(refused.code, "move_blocked");
    assert_eq!(custody(&source), Some((CustodyState::Owner, 1)));

    source.registry.stop(&session()).await.expect("stop");
    let planned = driver
        .move_session(session(), &host_id, true)
        .await
        .expect("plan");
    assert_eq!(codes(&planned), [] as [&str; 0]);
    assert_eq!(planned.move_id, None);
    assert_eq!(custody(&source), Some((CustodyState::Owner, 1)));

    let moved = driver
        .move_session(session(), &host_id, false)
        .await
        .expect("move");
    let move_id = moved.move_id.expect("a move");
    assert_eq!(ended(&source, &move_id).await, MoveStep::Away);
    assert_eq!(custody(&source), Some((CustodyState::Away, 2)));
    assert_eq!(custody(&target), Some((CustodyState::Owner, 2)));
    assert_eq!(started(&target, &move_id).await, MoveStep::Running);

    let binding = Store::new(target.root.join("metadata.jsonl"))
        .find_worktree_for_session(SESSION)
        .expect("store")
        .expect("a worktree on the target");
    for file in ["committed.txt", "untracked.txt"] {
        assert!(binding.path.join(file).is_file(), "{file}");
    }
    let resumed = wait_for_file_contains(&target.root.join("resumed"), REFERENCE).await;
    assert_eq!(resumed.lines().count(), 1, "{resumed}");
    target.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

/// A target that cannot take what arrived: the source owns the session again,
/// and the target learns that the move is over.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_the_target_cannot_stage_returns_the_session_to_the_source() {
    let source = Target::new("drive-refused-source");
    let target = Target::new("drive-refused-target");
    let stop = CancellationToken::new();
    let (host_id, port) = serve(&target, &stop).await;
    with_session(&source).await;
    source.registry.stop(&session()).await.expect("stop");
    // The target already holds a conversation of this id.
    let held = target.root.join("relocated-home/sessions/elsewhere");
    fs::create_dir_all(&held).expect("conversation folder");
    fs::write(held.join(format!("{REFERENCE}.jsonl")), "{}\n").expect("conversation");
    let driver = driver(&source, &host_id, port);

    let moved = driver
        .move_session(session(), &host_id, false)
        .await
        .expect("move");
    let move_id = moved.move_id.expect("a move");
    assert_eq!(ended(&source, &move_id).await, MoveStep::RolledBack);
    assert_eq!(custody(&source), Some((CustodyState::Owner, 1)));
    assert_eq!(custody(&target), None);
    assert!(record_of(&source, &move_id).sent.is_some());

    let settler = Settler::new(
        source.registry.clone(),
        PeerLinks::new(overlays("peer-b", IpAddr::V4(Ipv4Addr::LOCALHOST), port)),
        SOURCE.to_owned(),
    );
    wait_until("the target to hear of the rollback", || async {
        Box::pin(settler.pass()).await;
        record_of(&source, &move_id).peer_acknowledged.then_some(())
    })
    .await;
    assert_eq!(
        record_of(&target, &move_id).outcome,
        Some(MoveOutcome::Revoked)
    );
    stop.cancel();
}
