//! A source move left without an answer is settled with the target's daemon,
//! over a loopback stream.

// Rust guideline compliant 2026-06-26

use std::net::{IpAddr, Ipv4Addr};

use overlay::{ConfiguredTransport, OverlayRegistry, OverlayTransport};
use protocol::{CustodyState, HostRef, MoveStep};
use tokio_util::sync::CancellationToken;

use super::native_recovery::Rig;
use super::*;
use crate::session::{SourceMoveRequest, SourceProgress};
use crate::session_move::peer::PeerLinks;
use crate::session_move::settle::Settler;
use crate::session_move::tests::{peer, Host, ScriptedOverlay};
use crate::store::{MoveOutcome, MoveRecord, MoveRequester, MoveRole, Store};

/// The id the source names in its calls; the target lists it behind `peer-a`,
/// the peer its overlay reports for the caller.
const SOURCE: &str = "h-a";

fn target_ref() -> HostRef {
    HostRef {
        host_id: "h-b".to_owned(),
        overlay: "netbird".to_owned(),
        peer_id: "peer-b".to_owned(),
        label: "box".to_owned(),
    }
}

/// A source whose commit of `m-1` may have been sent.
async fn releasing(tag: &str) -> Rig {
    let rig = Rig::new(tag, true).await;
    let snapshot = rig.report("fixture-settled-conversation").await;
    rig.settle(&snapshot).await;
    rig.registry
        .begin_source_move(SourceMoveRequest {
            move_id: "01JSETT1E00000000000000001".to_owned(),
            session_id: rig.session.id.clone(),
            peer: target_ref(),
            requested_by: MoveRequester::Owner,
            awaits_approval: false,
            request: None,
        })
        .await
        .expect("begin the move");
    for step in [
        MoveStep::Fenced,
        MoveStep::Stopping,
        MoveStep::Captured,
        MoveStep::Staged,
        MoveStep::Releasing,
    ] {
        rig.registry
            .advance_source_move(
                "01JSETT1E00000000000000001",
                step,
                SourceProgress::default(),
            )
            .await
            .expect("advance the move");
        if step == MoveStep::Stopping {
            rig.finish().await;
        }
    }
    rig
}

/// The source's view of the target's overlay address.
fn links_to(port: u16) -> PeerLinks {
    let overlay = Arc::new(ScriptedOverlay::listing(vec![peer(
        Some("peer-b"),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    )]));
    let transport: Arc<dyn OverlayTransport> = overlay;
    PeerLinks::new(
        OverlayRegistry::new(vec![
            ConfiguredTransport::new(transport, port).expect("configured overlay")
        ])
        .expect("registry"),
    )
}

/// The record a target holds after it committed `m-1`.
fn committed(session_id: &SessionId) -> MoveRecord {
    MoveRecord {
        schema_version: crate::store::STORE_SCHEMA_VERSION,
        move_id: "01JSETT1E00000000000000001".to_owned(),
        session_id: session_id.0.clone(),
        role: MoveRole::Target,
        epoch_from: 0,
        epoch_to: 1,
        peer: HostRef {
            host_id: SOURCE.to_owned(),
            overlay: "netbird".to_owned(),
            peer_id: "peer-a".to_owned(),
            label: "laptop".to_owned(),
        },
        step: MoveStep::Running,
        manifest_digest: None,
        reason: None,
        requested_by: MoveRequester::Owner,
        outcome: Some(MoveOutcome::Committed),
        restart_on_rollback: false,
        interrupted: false,
        request: None,
        sent: None,
        notice_epoch: None,
        notice_owner: None,
        created_at: "2026-12-22T00:00:00Z".to_owned(),
        updated_at: "2026-12-22T00:00:00Z".to_owned(),
        peer_acknowledged: false,
        archived: false,
        post_create: None,
        forgotten: false,
        peer_newer_work: false,
        checkpoint_id: None,
    }
}

fn custody(rig: &Rig) -> (CustodyState, u64) {
    let custody = rig.durable_record().custody.expect("custody");
    (custody.state, custody.epoch)
}

/// The target's daemon, serving the source on a loopback port.
async fn serve(target: &Host, stop: &CancellationToken) -> u16 {
    target.write_list(&format!(
        "[[receive]]\nhost_id = \"{SOURCE}\"\npeer = \"netbird:peer-a\"\n"
    ));
    crate::api::serve_loopback(target.remote.clone(), stop)
        .await
        .port()
}

#[tokio::test]
async fn a_releasing_move_waits_for_the_target_and_follows_its_answer() {
    // No answer: nothing but the target's word ends a releasing move.
    let rig = releasing("settle-silent").await;
    // A target that hangs up on every connection, so no call is answered.
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind");
    let silent = listener.local_addr().expect("address").port();
    let hangs_up = tokio::spawn(async move {
        while let Ok((connection, _peer)) = listener.accept().await {
            drop(connection);
        }
    });
    let settler = Settler::new(rig.registry.clone(), links_to(silent), SOURCE.to_owned());
    assert!(settler.pass().await, "the answer is still owed");
    assert_eq!(custody(&rig), (CustodyState::Releasing, 1));
    hangs_up.abort();

    // A target that never committed revokes the move: the source owns again.
    let stop = CancellationToken::new();
    let target = Host::new();
    let port = serve(&target, &stop).await;
    let settler = Settler::new(rig.registry.clone(), links_to(port), SOURCE.to_owned());
    assert!(!settler.pass().await);
    assert_eq!(custody(&rig), (CustodyState::Owner, 0));
    let recorded = Store::new(target.config.path().join("metadata.jsonl"))
        .load_move("01JSETT1E00000000000000001")
        .expect("target moves")
        .expect("the revocation is recorded");
    assert_eq!(recorded.outcome, Some(MoveOutcome::Revoked));
    assert!(!settler.pass().await, "nothing is asked again");

    // A target that committed keeps the session.
    let rig = releasing("settle-committed").await;
    let target = Host::new();
    Store::new(target.config.path().join("metadata.jsonl"))
        .record_move(&committed(&rig.session.id))
        .expect("the target committed");
    let port = serve(&target, &stop).await;
    let settler = Settler::new(rig.registry.clone(), links_to(port), SOURCE.to_owned());
    assert!(!settler.pass().await);
    assert_eq!(custody(&rig), (CustodyState::Away, 1));
    // Each end learns that the other knows of the commit.
    for (end, path) in [
        ("source", rig.store_path()),
        ("target", target.config.path().join("metadata.jsonl")),
    ] {
        let recorded = Store::new(path)
            .load_move("01JSETT1E00000000000000001")
            .expect("moves")
            .expect("the move");
        assert!(recorded.peer_acknowledged, "{end}");
    }
    assert!(!settler.pass().await, "nothing is asked again");
    stop.cancel();
}

/// A move this host took in, of the session `session_id`, committed and long
/// settled.
fn settled(move_id: &str, session_id: &str) -> MoveRecord {
    let mut record = committed(&SessionId(session_id.to_owned()));
    record.move_id = move_id.to_owned();
    "2026-01-01T00:00:00Z".clone_into(&mut record.updated_at);
    record
}

fn revoked(move_id: &str, session_id: &str) -> MoveRecord {
    let mut record = settled(move_id, session_id);
    record.step = MoveStep::Revoked;
    record.outcome = Some(MoveOutcome::Revoked);
    record
}

fn recorded(store: &Store) -> Vec<String> {
    let mut ids: Vec<String> = store
        .load_moves()
        .expect("moves")
        .into_iter()
        .map(|record| record.move_id)
        .collect();
    ids.sort();
    ids
}

#[tokio::test]
async fn an_old_move_is_forgotten_only_once_no_host_will_ask_about_it() {
    let rig = releasing("forget").await;
    let target = Host::new();
    Store::new(target.config.path().join("metadata.jsonl"))
        .record_move(&committed(&rig.session.id))
        .expect("the target committed");
    let stop = CancellationToken::new();
    let port = serve(&target, &stop).await;
    let settler = Settler::new(rig.registry.clone(), links_to(port), SOURCE.to_owned());
    assert!(!settler.pass().await);
    stop.cancel();

    let store = Store::new(rig.store_path());
    // The move custody names, acknowledged and long past.
    let mut named = store
        .load_move("01JSETT1E00000000000000001")
        .expect("moves")
        .expect("the move");
    "2026-01-01T00:00:00Z".clone_into(&mut named.updated_at);
    store.record_move(&named).expect("back-dated");
    let mut unheard = settled("01JSETT1E00000000000000014", "s-gone");
    unheard.peer_acknowledged = false;
    let mut heard = settled("01JSETT1E00000000000000010", "s-gone");
    heard.peer_acknowledged = true;
    let mut starting = heard.clone();
    starting.move_id = "01JSETT1E00000000000000013".to_owned();
    starting.step = MoveStep::Starting;
    let mut noticed = revoked("01JSETT1E00000000000000011", "s-gone");
    noticed.notice_epoch = Some(3);
    let mut young = revoked("01JSETT1E00000000000000015", "s-gone");
    young.updated_at = timestamp_now();
    for record in [
        &unheard,
        &heard,
        &starting,
        &noticed,
        &young,
        &revoked("01JSETT1E00000000000000012", "s-gone"),
    ] {
        store.record_move(record).expect("recorded");
    }

    rig.registry.prune_move_records().await;
    assert_eq!(
        recorded(&store),
        [
            "01JSETT1E00000000000000001",
            "01JSETT1E00000000000000011",
            "01JSETT1E00000000000000013",
            "01JSETT1E00000000000000014",
            "01JSETT1E00000000000000015"
        ]
    );
    // Over the count, only what answers alike without its record goes early.
    store
        .prune_moves(|_| false, 1, &std::collections::BTreeSet::new())
        .expect("pruned");
    assert_eq!(
        recorded(&store),
        [
            "01JSETT1E00000000000000001",
            "01JSETT1E00000000000000011",
            "01JSETT1E00000000000000013",
            "01JSETT1E00000000000000014"
        ]
    );
}
