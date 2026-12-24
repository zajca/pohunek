//! `session.take_over`: a target starts a session from what its owner sent
//! ahead, and the two hosts settle who owns it once they meet again.

// Rust guideline compliant 2026-12-23

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pohunek_test_support::wait::{guard, wait_until};
use protocol::{
    CustodyState, MoveSituation, MoveStep, SessionState, SessionTakeOverParams,
    SessionTakeOverResult,
};
use tokio_util::sync::CancellationToken;

use super::move_drive::{
    driver, ended, idle, owner, private, running, serve, serve_as, with_session,
};
use super::move_import::{record_of, session, started, SESSION};
use super::move_preflight::{Target, JSON_TRUST};
use crate::session::{Owed, UnconfirmedCleanup};
use crate::session_move::drive::Halt;
use crate::session_move::peer::PeerLinks;
use crate::session_move::prepare::{Meanwhile, Preparer};
use crate::session_move::settle::Settler;
use crate::session_move::take_over::take_over;
use crate::store::{CheckpointRecord, MoveRecord, MoveRole, Store};

/// A source that sent its idle session ahead to a served target.
struct Pair {
    source: Target,
    target: Target,
    preparer: Preparer,
    target_id: String,
    /// Where the source reaches the target.
    port: u16,
    stop: CancellationToken,
}

fn quick(tag: &str) -> Target {
    Target::configured(tag, JSON_TRUST, |config| {
        config.move_limits.turn_settle = Duration::ZERO;
        config.move_limits.take_over_probes = 2;
        config.move_limits.retry_initial = Duration::from_millis(1);
    })
}

/// Has `source` send its session ahead to the served host `target_id`.
fn prepare_for(source: &Target, target_id: &str) {
    private(
        &source.root.join("move.toml"),
        &format!(
            "[[send]]\nhost_id = \"{target_id}\"\npeer = \"netbird:peer-b\"\n\
             projects = [\"github.com/acme/app\"]\nprepare = [\"github.com/acme/app\"]\n"
        ),
    );
}

async fn prepared(tag: &str) -> Pair {
    let stop = CancellationToken::new();
    let source = quick(&format!("{tag}-source"));
    let target = quick(&format!("{tag}-target"));
    let (target_id, port) = serve(&target, &stop).await;
    with_session(&source).await;
    idle(&source).await;
    let peers = driver(&source, &target_id, port).peers;
    prepare_for(&source, &target_id);
    let mut preparer = Preparer::new(
        source.registry.clone(),
        peers,
        "h-a".to_owned(),
        &source.root,
    );
    preparer.pass().await;
    assert!(checkpoint(&target, MoveRole::Target).is_some(), "received");
    Pair {
        source,
        target,
        preparer,
        target_id,
        port,
        stop,
    }
}

/// Peers as a host sees them when nothing lists the one it looks for.
fn silent() -> PeerLinks {
    PeerLinks::new(super::move_drive::overlays(
        "nobody",
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        1,
    ))
}

/// Peers through which the target reaches the source at `port`.
fn towards_source(port: u16) -> PeerLinks {
    PeerLinks::new(super::move_drive::overlays(
        "peer-a",
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        port,
    ))
}

async fn take(
    pair: &Pair,
    peers: &PeerLinks,
    confirm: bool,
) -> Result<SessionTakeOverResult, String> {
    take_over(
        &pair.target.registry,
        peers,
        &SessionTakeOverParams {
            session_id: session(),
            confirm,
        },
        &pair.target_id,
    )
    .await
    .map_err(|error| error.msg)
}

fn checkpoint(host: &Target, role: MoveRole) -> Option<CheckpointRecord> {
    Store::new(host.root.join("metadata.jsonl"))
        .load_checkpoints()
        .expect("checkpoints")
        .into_iter()
        .find(|record| record.role == role)
}

/// The take-over `host` recorded that did not end revoked.
fn take_over_record(host: &Target) -> MoveRecord {
    Store::new(host.root.join("metadata.jsonl"))
        .load_moves()
        .expect("moves")
        .into_iter()
        .find(|record| {
            record.checkpoint_id.is_some()
                && record.outcome == Some(crate::store::MoveOutcome::Committed)
        })
        .expect("a take-over")
}

fn custody(host: &Target) -> Option<(CustodyState, u64)> {
    Store::new(host.root.join("metadata.jsonl"))
        .load_session(SESSION)
        .expect("store")
        .and_then(|record| record.custody)
        .map(|custody| (custody.state, custody.epoch))
}

pub(super) async fn worktree(host: &Target) -> PathBuf {
    host.registry
        .inspect(&session())
        .await
        .expect("session")
        .cwd
}

/// Delivers what the target owes the source, now served at `port`.
async fn tell_the_source(pair: &Pair, port: u16) {
    let settler = Settler::new(
        pair.target.registry.clone(),
        towards_source(port),
        pair.target_id.clone(),
    );
    wait_until("the source to hear of the take-over", || async {
        Box::pin(settler.pass()).await;
        pair.target
            .registry
            .pending_notices()
            .await
            .expect("notices")
            .is_empty()
            .then_some(())
    })
    .await;
}

/// Delivers what the source owes the target.
async fn tell_the_target(pair: &Pair) {
    let (_, port) = serve_as(&pair.target, "peer-a", &pair.stop).await;
    let settler = Settler::new(
        pair.source.registry.clone(),
        PeerLinks::new(super::move_drive::overlays(
            "peer-b",
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            port,
        )),
        "h-a".to_owned(),
    );
    wait_until("the target to hear of the removal", || async {
        Box::pin(settler.pass()).await;
        pair.source
            .registry
            .pending_notices()
            .await
            .expect("notices")
            .iter()
            // The fixture session once moved here from a third host that is gone.
            .all(|notice| notice.peer.host_id != pair.target_id)
            .then_some(())
    })
    .await;
}

/// Ends the agent the take-over started.
async fn stop_taken(pair: &Pair) {
    let record = take_over_record(&pair.target);
    started(&pair.target, &record.move_id).await;
    pair.target
        .registry
        .stop(&session())
        .await
        .expect("stop the taken session");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_take_over_is_planned_and_refused_while_the_source_answers() {
    let pair = prepared("answers").await;
    let (_, port) = serve_as(&pair.source, "peer-b", &pair.stop).await;

    let refused = take(&pair, &towards_source(port), true)
        .await
        .expect_err("the source is there");
    assert!(refused.contains("reason=source_answers"), "{refused}");

    let plan = take(&pair, &silent(), false).await.expect("plan");
    let held = checkpoint(&pair.target, MoveRole::Target)
        .and_then(|record| record.complete)
        .expect("received");
    assert_eq!(plan.captured_at, held.captured_at);
    assert_eq!(plan.peer.peer_id, "peer-a");
    assert_eq!(plan.session, None);
    assert_eq!(custody(&pair.target), None, "a plan changes nothing");
    let offered = pair
        .target
        .registry
        .prepared_sessions()
        .await
        .expect("offered");
    assert_eq!(offered.len(), 1, "{offered:?}");
    assert_eq!(offered[0].session_id, session());
    assert_eq!(offered[0].captured_at, plan.captured_at);
    assert_eq!(offered[0].name, plan.name);
    assert_eq!(offered[0].peer.peer_id, "peer-a");
    assert_eq!(
        pair.source.registry.prepared_sessions().await.expect("own"),
        Vec::new(),
        "the owner offers nothing"
    );

    pair.source.registry.stop(&session()).await.expect("stop");
    pair.stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_source_that_returns_is_superseded_and_keeps_its_newer_work() {
    let mut pair = prepared("returns").await;
    let left = worktree(&pair.source).await;
    fs::write(left.join("later.txt"), "after the capture\n").expect("write");

    let taken = take(&pair, &silent(), true).await.expect("take over");
    let here = taken.session.expect("a session");
    let custody_here = here.custody.expect("custody");
    assert_eq!(
        (custody_here.state, custody_here.epoch),
        (CustodyState::Owner, 2)
    );
    assert!(!Path::new(&here.cwd).join("later.txt").exists());
    assert_eq!(checkpoint(&pair.target, MoveRole::Target), None);
    assert!(
        !newer_work_shown(&pair.target).await,
        "nothing is known yet"
    );
    assert_eq!(
        pair.target
            .registry
            .prepared_sessions()
            .await
            .expect("offered"),
        Vec::new()
    );

    // The source lets go of what it had prepared and restarts before the word
    // reaches it; the trace of what it sent outlives both.
    let peer = checkpoint(&pair.source, MoveRole::Source)
        .expect("prepared")
        .peer;
    pair.source
        .registry
        .release_sent_preparation(&session(), &peer)
        .await
        .expect("release");
    pair.source.restart().await;
    let (_, port) = serve_as(&pair.source, "peer-b", &pair.stop).await;
    tell_the_source(&pair, port).await;

    let old = pair
        .source
        .registry
        .inspect(&session())
        .await
        .expect("session");
    let returned_custody = old.custody.expect("custody");
    assert_eq!(returned_custody.state, CustodyState::Superseded);
    assert_eq!(
        returned_custody.reason.as_deref(),
        Some(protocol::MOVE_NEWER_WORK_HERE)
    );
    assert_ne!(old.state, SessionState::Running);
    assert_eq!(
        fs::read_to_string(left.join("later.txt")).expect("kept"),
        "after the capture\n"
    );

    pair.source.restart().await;
    assert_eq!(custody(&pair.source), Some((CustodyState::Superseded, 2)));
    assert!(left.join("later.txt").exists());
    assert!(newer_work_shown(&pair.target).await, "the new host says it");
    assert_eq!(
        (situation(&pair.source).await, situation(&pair.target).await),
        (
            Some(MoveSituation::NewerWorkHere),
            Some(MoveSituation::NewerWorkOnPeer)
        )
    );
    stop_taken(&pair).await;
    pair.target.restart().await;
    assert!(newer_work_shown(&pair.target).await, "and keeps saying it");

    // Dropping the newer copy settles it on both hosts.
    let refused = pair
        .source
        .registry
        .remove(&session())
        .await
        .expect_err("only this copy has the newer work");
    assert_eq!(refused.code, "session_remove_newer_work", "{}", refused.msg);
    // The command that deletes names the id, which cannot move on to another
    // session, and a program reads the other host from the details.
    let advice = refused.recover.clone().unwrap_or_default();
    assert!(
        advice.contains(&format!("pohunek session rm {} --yes", session().0)),
        "{advice}"
    );
    assert!(refused
        .details
        .as_ref()
        .is_some_and(|details| details.owner_host.is_some()));
    assert!(
        refused.msg.ends_with("less than a minute ago"),
        "{}",
        refused.msg
    );
    assert_eq!(custody(&pair.source), Some((CustodyState::Superseded, 2)));
    assert!(left.join("later.txt").exists(), "nothing was touched");

    pair.source
        .registry
        .remove_with_consent(&session(), UnconfirmedCleanup::Refuse, true)
        .await
        .expect("remove the superseded copy");
    tell_the_target(&pair).await;
    assert!(!newer_work_shown(&pair.target).await, "the work is gone");
    pair.target.restart().await;
    assert!(!newer_work_shown(&pair.target).await);
    pair.stop.cancel();
}

/// What `host` says a person is to be told about the session.
async fn situation(host: &Target) -> Option<MoveSituation> {
    host.registry
        .inspect(&session())
        .await
        .expect("session")
        .custody
        .and_then(|custody| custody.situation)
}

/// Whether the target's list says the other host has newer work.
async fn newer_work_shown(host: &Target) -> bool {
    host.registry
        .list()
        .await
        .into_iter()
        .find(|listed| listed.id == session())
        .and_then(|listed| listed.custody)
        .expect("a session with custody")
        .newer_work_on_peer
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_claim_of_a_take_over_is_answered_as_the_first_one_was() {
    for newer in [false, true] {
        let pair = prepared(if newer { "repeat-newer" } else { "repeat-same" }).await;
        if newer {
            let left = worktree(&pair.source).await;
            fs::write(left.join("later.txt"), "after the capture\n").expect("write");
        }
        take(&pair, &silent(), true).await.expect("take over");
        let notice = pair
            .target
            .registry
            .pending_notices()
            .await
            .expect("notices")
            .pop()
            .expect("the source is owed the claim");
        let caller = checkpoint(&pair.source, MoveRole::Source)
            .expect("prepared")
            .peer;

        // The source applies the claim and its answer never arrives.
        let first = pair
            .source
            .registry
            .supersede_from_peer(
                &notice.session_id,
                &notice.move_id,
                notice.claim.clone(),
                caller,
                "h-a",
                notice.checkpoint_id.as_deref(),
            )
            .await
            .expect("claimed");
        assert_eq!(first.newer_work, newer);

        let (_, port) = serve_as(&pair.source, "peer-b", &pair.stop).await;
        tell_the_source(&pair, port).await;
        assert_eq!(newer_work_shown(&pair.target).await, newer);

        stop_taken(&pair).await;
        pair.stop.cancel();
    }
}

/// What the owner set on this host since the capture arrived holds for a
/// take-over too.
#[tokio::test(flavor = "multi_thread")]
async fn a_take_over_into_a_project_that_requires_a_sandbox_is_refused() {
    let pair = prepared("take-sandbox").await;
    super::move_preflight::require_sandbox(&pair.target.repo);

    let refused = take(&pair, &silent(), true)
        .await
        .expect_err("the session would run on the host");

    assert!(refused.contains("sandbox_required"), "{refused}");
    assert_eq!(custody(&pair.target), None, "nothing was taken over");
    pair.stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_take_over_that_fails_can_be_tried_again_from_the_same_checkpoint() {
    let pair = prepared("retried").await;
    let held = checkpoint(&pair.target, MoveRole::Target)
        .and_then(|record| record.complete)
        .expect("received");
    let part = pair
        .target
        .root
        .join("prepared")
        .join(&held.checkpoint_id)
        .join("conversation-0");
    let aside = pair.target.root.join("aside");
    fs::rename(&part, &aside).expect("lose a part");

    take(&pair, &silent(), true)
        .await
        .expect_err("a part is missing");
    assert_eq!(custody(&pair.target), None);
    assert_eq!(
        checkpoint(&pair.target, MoveRole::Target).and_then(|record| record.complete),
        Some(held)
    );

    fs::rename(&aside, &part).expect("put it back");
    take(&pair, &silent(), true).await.expect("take over");
    assert_eq!(custody(&pair.target), Some((CustodyState::Owner, 2)));

    stop_taken(&pair).await;
    pair.source.registry.stop(&session()).await.expect("stop");
    pair.stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_drop_asked_after_a_take_over_is_answered_with_it() {
    let mut pair = prepared("dropped").await;
    take(&pair, &silent(), true).await.expect("take over");
    assert_eq!(custody(&pair.source), Some((CustodyState::Owner, 1)));

    // The source switches preparation off and asks the target to drop it.
    private(
        &pair.source.root.join("move.toml"),
        &format!(
            "[[send]]\nhost_id = \"{}\"\npeer = \"netbird:peer-b\"\n\
             projects = [\"github.com/acme/app\"]\n",
            pair.target_id
        ),
    );
    pair.preparer.pass().await;

    assert_eq!(custody(&pair.source), Some((CustodyState::Superseded, 2)));
    let trace = checkpoint(&pair.source, MoveRole::Source).expect("kept until confirmed");
    assert_eq!(trace.sent.len(), 1);
    stop_taken(&pair).await;
    pair.stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_drop_and_a_take_over_cannot_both_succeed() {
    let pair = prepared("raced").await;
    let peer = checkpoint(&pair.target, MoveRole::Target)
        .expect("received")
        .peer;

    let id = session();
    let (taken, dropped) = {
        let peers = silent();
        tokio::join!(
            take(&pair, &peers, true),
            pair.target.registry.answer_prepare_drop(&id, &peer)
        )
    };

    let confirmed = matches!(dropped, Ok((true, None)));
    assert_ne!(
        confirmed,
        taken.is_ok(),
        "take-over {taken:?}, drop {dropped:?}"
    );
    if taken.is_ok() {
        stop_taken(&pair).await;
    }
    pair.source.registry.stop(&session()).await.expect("stop");
    pair.stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_source_that_moved_elsewhere_meanwhile_is_in_conflict_until_taken_back() {
    let pair = prepared("moved-on").await;
    let third = quick("moved-on-third");
    let (third_id, third_port) = serve(&third, &pair.stop).await;
    let driving = driver(&pair.source, &third_id, third_port);
    let moved = driving
        .move_session(session(), &third_id, false, owner(false, false))
        .await
        .expect("move")
        .move_id
        .expect("a move");
    driving.sessions.wait_for_driver(&moved).await;
    assert_eq!(ended(&pair.source, &moved).await, protocol::MoveStep::Away);
    assert_eq!(started(&third, &moved).await, protocol::MoveStep::Running);

    take(&pair, &silent(), true).await.expect("take over");
    // Its agent starts before the source is heard of again, as it does when a
    // host really was away.
    started(&pair.target, &take_over_record(&pair.target).move_id).await;
    let (_, port) = serve_as(&pair.source, "peer-b", &pair.stop).await;
    tell_the_source(&pair, port).await;

    assert_eq!(custody(&pair.source), Some((CustodyState::Conflict, 2)));
    assert_eq!(custody(&pair.target), Some((CustodyState::Conflict, 2)));

    // Two hosts claim it: neither copy is deleted without that said.
    let refused = pair
        .target
        .registry
        .remove_with_consent(&session(), UnconfirmedCleanup::Refuse, false)
        .await
        .expect_err("the copy may hold the newer work");
    assert_eq!(refused.code, "session_remove_newer_work");

    pair.source
        .registry
        .take_back(
            &protocol::SessionTakeBackParams {
                session_id: session(),
                confirm: true,
            },
            "h-a",
        )
        .await
        .expect("take back");
    assert_eq!(custody(&pair.source), Some((CustodyState::Owner, 3)));
    let owed = pair
        .source
        .registry
        .pending_notices()
        .await
        .expect("notices");
    for host in [&pair.target_id, &third_id] {
        assert!(
            owed.iter().any(|notice| &notice.peer.host_id == host),
            "{owed:?}"
        );
    }
    stop_taken(&pair).await;
    third.registry.stop(&session()).await.expect("stop");
    idle(&pair.target).await;
    pair.stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_claim_that_arrives_before_the_taken_session_starts_is_answered_at_once() {
    let pair = prepared("claimed-first").await;
    let third = quick("claimed-first-third");
    let (third_id, third_port) = serve(&third, &pair.stop).await;
    let driving = driver(&pair.source, &third_id, third_port);
    let moved = driving
        .move_session(session(), &third_id, false, owner(false, false))
        .await
        .expect("move")
        .move_id
        .expect("a move");
    driving.sessions.wait_for_driver(&moved).await;
    assert_eq!(started(&third, &moved).await, protocol::MoveStep::Running);
    let (_, port) = serve_as(&pair.source, "peer-b", &pair.stop).await;

    let gate = pair.target.registry.hold_next_moved_start(&session());
    let peers = silent();
    let (taken, ()) = tokio::join!(take(&pair, &peers, true), async {
        guard("the take-over to be stored", gate.entered.notified()).await;
        tell_the_source(&pair, port).await;
        gate.release.notify_one();
    });

    let refused = taken.expect_err("two hosts claim it");
    assert!(refused.contains("was not started"), "{refused}");
    let shown = pair
        .target
        .registry
        .inspect(&session())
        .await
        .expect("listed here");
    assert_ne!(shown.state, SessionState::Running);
    let custody = shown.custody.expect("custody");
    assert_eq!(custody.state, CustodyState::Conflict);
    assert_eq!(custody.move_step, Some(protocol::MoveStep::StartFailed));
    assert_eq!(
        custody.reason.as_deref(),
        Some(protocol::MOVE_CLAIMED_ELSEWHERE)
    );
    // The source passed the session on, so the claimant is the third host.
    let claimant = custody.peer.expect("the claimant is named");
    assert_eq!(claimant.host_id, third_id);
    assert!(
        refused.contains(&format!("host {} claims it too", claimant.label)),
        "{refused}"
    );

    pair.target
        .registry
        .take_back(
            &protocol::SessionTakeBackParams {
                session_id: session(),
                confirm: true,
            },
            &pair.target_id,
        )
        .await
        .expect("take back");
    let resumed = pair
        .target
        .registry
        .resume(&session())
        .await
        .expect("the session starts once it is taken back");
    let custody = resumed.custody;
    assert!(
        custody.as_ref().is_none_or(|custody| {
            custody.state == CustodyState::Owner
                && custody.reason.as_deref() != Some(protocol::MOVE_CLAIMED_ELSEWHERE)
        }),
        "{custody:?}"
    );

    pair.target
        .registry
        .stop(&session())
        .await
        .expect("stop the taken session");
    third.registry.stop(&session()).await.expect("stop");
    pair.stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removal_after_a_take_back_leaves_the_claim_as_the_take_back_made_it() {
    let pair = prepared("back-then-removed").await;
    let left = worktree(&pair.source).await;
    fs::write(left.join("later.txt"), "after the capture\n").expect("write");
    take(&pair, &silent(), true).await.expect("take over");
    let (_, port) = serve_as(&pair.source, "peer-b", &pair.stop).await;
    tell_the_source(&pair, port).await;
    assert_eq!(custody(&pair.source), Some((CustodyState::Superseded, 2)));

    // The other host is not told before the session is removed here.
    pair.source
        .registry
        .take_back(
            &protocol::SessionTakeBackParams {
                session_id: session(),
                confirm: true,
            },
            "h-a",
        )
        .await
        .expect("take back");
    let owed = owed_to(&pair.source, &pair.target_id).await;
    pair.source
        .registry
        .remove(&session())
        .await
        .expect("remove");

    assert_eq!(owed_to(&pair.source, &pair.target_id).await, owed);
    assert_eq!(owed.len(), 1, "{owed:?}");
    assert_eq!(owed[0].claim.epoch, 3);
    assert!(!owed[0].newer_work_dropped);
    stop_taken(&pair).await;
    pair.stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn removing_the_taken_copy_after_a_take_back_ends_the_note_at_the_owner() {
    let pair = prepared("back-removed-there").await;
    let left = worktree(&pair.source).await;
    fs::write(left.join("later.txt"), "after the capture\n").expect("write");
    take(&pair, &silent(), true).await.expect("take over");
    let (_, port) = serve_as(&pair.source, "peer-b", &pair.stop).await;
    tell_the_source(&pair, port).await;
    stop_taken(&pair).await;
    pair.source
        .registry
        .take_back(
            &protocol::SessionTakeBackParams {
                session_id: session(),
                confirm: true,
            },
            "h-a",
        )
        .await
        .expect("take back");
    tell_the_target(&pair).await;
    assert!(
        newer_work_shown(&pair.source).await,
        "the copy there ran after the take-over"
    );

    pair.target
        .registry
        .remove_with_consent(&session(), UnconfirmedCleanup::Refuse, true)
        .await
        .expect("remove the copy and its work");
    tell_the_source(&pair, port).await;

    assert!(!newer_work_shown(&pair.source).await, "that work is gone");
    pair.stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dismissed_note_of_newer_work_returns_with_newer_work_again() {
    let mut pair = prepared("dismissed").await;
    let left = worktree(&pair.source).await;
    fs::write(left.join("later.txt"), "after the capture\n").expect("write");
    take(&pair, &silent(), true).await.expect("take over");
    let notice = pair
        .target
        .registry
        .pending_notices()
        .await
        .expect("notices")
        .pop()
        .expect("the source is owed the claim");
    let (_, port) = serve_as(&pair.source, "peer-b", &pair.stop).await;
    tell_the_source(&pair, port).await;
    assert!(newer_work_shown(&pair.target).await);

    let kept = pair
        .target
        .registry
        .keep_here(&session())
        .await
        .expect("keep");
    assert!(!kept.session.custody.expect("custody").newer_work_on_peer);
    pair.target.restart().await;
    assert!(!newer_work_shown(&pair.target).await, "it stays dismissed");
    assert!(left.join("later.txt").exists(), "nothing was deleted");

    // The source says it again.
    pair.target
        .registry
        .apply_notice_answer(&notice, notice.claim.clone(), true, &pair.target_id)
        .await
        .expect("apply");
    assert!(newer_work_shown(&pair.target).await);
    pair.stop.cancel();
}

/// What `host` still has to tell the host `peer`.
async fn owed_to(host: &Target, peer: &str) -> Vec<crate::session::custody::PendingNotice> {
    host.registry
        .pending_notices()
        .await
        .expect("notices")
        .into_iter()
        .filter(|notice| notice.peer.host_id == peer)
        .collect()
}

/// Starts a move of the pair's session and ends the source's daemon at `halt`.
async fn dies_moving(pair: &Pair, halt: Halt) -> String {
    let mut dying = driver(&pair.source, &pair.target_id, pair.port);
    dying.halt = Some(halt);
    let moved = dying
        .move_session(session(), &pair.target_id, false, owner(false, false))
        .await
        .expect("move")
        .move_id
        .expect("a move");
    let reached = match halt {
        Halt::Captured | Halt::Uploaded => MoveStep::Captured,
        Halt::Staged => MoveStep::Staged,
        _ => MoveStep::Releasing,
    };
    wait_until("the driver to reach its halt", || async {
        (record_of(&pair.source, &moved).step == reached).then_some(())
    })
    .await;
    dying.sessions.wait_for_driver(&moved).await;
    moved
}

/// The source's daemon comes back and settles what it left open.
async fn source_returns(pair: &mut Pair) {
    pair.source.restart().await;
    let settler = Settler::new(
        pair.source.registry.clone(),
        PeerLinks::new(super::move_drive::overlays(
            "peer-b",
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            pair.port,
        )),
        "h-a".to_owned(),
    );
    wait_until("the source to know how its move ended", || async {
        // A third host of the fixture session is gone and stays owed a word.
        Box::pin(settler.pass()).await;
        pair.source
            .registry
            .unsettled_source_moves()
            .await
            .expect("moves")
            .iter()
            .all(|unsettled| unsettled.owed != Owed::Outcome)
            .then_some(())
    })
    .await;
}

/// Nothing about its moves is left open on the source.
async fn nothing_left_to_settle(pair: &Pair) {
    let settler = Settler::new(
        pair.source.registry.clone(),
        PeerLinks::new(super::move_drive::overlays(
            "peer-b",
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            pair.port,
        )),
        "h-a".to_owned(),
    );
    wait_until("nothing to be left open", || async {
        Box::pin(settler.pass()).await;
        pair.source
            .registry
            .unsettled_source_moves()
            .await
            .expect("moves")
            .is_empty()
            .then_some(())
    })
    .await;
}

/// The target daemon comes back and serves its peers again.
async fn target_restarts(pair: &mut Pair) {
    pair.target.restart().await;
    pair.port = serve(&pair.target, &pair.stop).await.1;
}

/// The source comes back and hears of the take-over, in either order.
async fn both_meet_again(pair: &mut Pair, claim_first: bool) {
    if !claim_first {
        source_returns(pair).await;
    }
    let (_, back) = serve_as(&pair.source, "peer-b", &pair.stop).await;
    tell_the_source(pair, back).await;
    if claim_first {
        source_returns(pair).await;
    }
    nothing_left_to_settle(pair).await;
}

/// A move that the target staged completely and that was never committed holds
/// the newest state: the take-over starts from it, and the source that returns
/// ends without a second running copy.
#[tokio::test(flavor = "multi_thread")]
async fn a_take_over_starts_from_a_move_that_is_staged_completely() {
    for (halt, claim_first) in [
        (Halt::Releasing, true),
        (Halt::Releasing, false),
        (Halt::Staged, true),
        (Halt::Staged, false),
    ] {
        let case = format!("{halt:?}-{claim_first}");
        let mut pair = prepared(&format!("staged-{case}")).await;
        let captured = take(&pair, &silent(), false).await.expect("plan");
        let left = worktree(&pair.source).await;
        fs::write(left.join("later.txt"), "after the capture\n").expect("write");
        let moved = dies_moving(&pair, halt).await;

        // The owner that answers finishes its own move.
        let (_, port) = serve_as(&pair.source, "peer-b", &pair.stop).await;
        let refused = take(&pair, &towards_source(port), true)
            .await
            .expect_err("the source is there");
        assert!(refused.contains("reason=move_running"), "{case}: {refused}");

        let plan = take(&pair, &silent(), false).await.expect("plan");
        assert!(plan.captured_at > captured.captured_at, "{case}: {plan:?}");
        let taken = take(&pair, &silent(), true).await.expect("take over");
        let here = taken.session.expect("a session");
        assert!(Path::new(&here.cwd).join("later.txt").exists(), "{case}");
        assert_eq!(
            custody(&pair.target),
            Some((CustodyState::Owner, 2)),
            "{case}"
        );
        started(&pair.target, &moved).await;

        both_meet_again(&mut pair, claim_first).await;

        // A source that had asked to commit hears that it did; one that had
        // not rolls its move back and is then told of the take-over.
        let gone = if halt == Halt::Releasing {
            CustodyState::Away
        } else {
            CustodyState::Superseded
        };
        wait_until("one owner", || async {
            (custody(&pair.source) == Some((gone, 2)) && !running(&pair.source).await).then_some(())
        })
        .await;
        assert_eq!(
            custody(&pair.target),
            Some((CustodyState::Owner, 2)),
            "{case}"
        );
        pair.target.registry.stop(&session()).await.expect("stop");
        pair.stop.cancel();
    }
}

/// A move whose content is not staged completely is ended, and the take-over
/// starts from what was sent ahead.
#[tokio::test(flavor = "multi_thread")]
async fn a_take_over_ends_a_move_that_is_not_staged_and_uses_the_capture() {
    for claim_first in [true, false] {
        let mut pair = prepared(&format!("unstaged-{claim_first}")).await;
        let left = worktree(&pair.source).await;
        fs::write(left.join("later.txt"), "after the capture\n").expect("write");
        let moved = dies_moving(&pair, Halt::Uploaded).await;

        let taken = take(&pair, &silent(), true).await.expect("take over");
        let here = taken.session.expect("a session");
        assert!(!Path::new(&here.cwd).join("later.txt").exists());
        assert_eq!(custody(&pair.target), Some((CustodyState::Owner, 2)));
        assert_eq!(
            record_of(&pair.target, &moved).outcome,
            Some(crate::store::MoveOutcome::Revoked)
        );
        // The target daemon that restarts keeps what it decided.
        stop_taken(&pair).await;
        target_restarts(&mut pair).await;

        both_meet_again(&mut pair, claim_first).await;

        wait_until("one owner", || async {
            (custody(&pair.source) == Some((CustodyState::Superseded, 2))
                && !running(&pair.source).await)
                .then_some(())
        })
        .await;
        assert_eq!(custody(&pair.target), Some((CustodyState::Owner, 2)));
        assert!(worktree(&pair.source).await.join("later.txt").exists());
        pair.stop.cancel();
    }
}

/// The target revoked the move and the source never heard it: the source still
/// waits to have committed when it hears of the take-over.
#[tokio::test(flavor = "multi_thread")]
async fn a_take_over_while_the_source_is_releasing_leaves_one_owner() {
    for claim_first in [true, false] {
        let mut pair = prepared(&format!("releasing-{claim_first}")).await;
        let moved = dies_moving(&pair, Halt::Releasing).await;
        let record = record_of(&pair.target, &moved);
        let answered = pair
            .target
            .registry
            .resolve_incoming_move(&session(), &moved, record.epoch_to, record.peer)
            .await
            .expect("revoked");
        assert_eq!(answered, Some(protocol::HandoverOutcome::Revoked));
        pair.target
            .registry
            .discard_incoming(&moved)
            .await
            .expect("discarded");
        target_restarts(&mut pair).await;

        take(&pair, &silent(), true).await.expect("take over");
        assert_eq!(custody(&pair.target), Some((CustodyState::Owner, 2)));

        both_meet_again(&mut pair, claim_first).await;

        wait_until("one owner", || async {
            (custody(&pair.source) == Some((CustodyState::Superseded, 2))
                && !running(&pair.source).await)
                .then_some(())
        })
        .await;
        assert_eq!(custody(&pair.target), Some((CustodyState::Owner, 2)));
        assert!(
            pair.source
                .registry
                .pending_notices()
                .await
                .expect("notices")
                .iter()
                .all(|notice| notice.peer.host_id != pair.target_id),
            "nothing is left to say"
        );
        stop_taken(&pair).await;
        pair.stop.cancel();
    }
}

/// The source after a take-over it has heard of: its copy is superseded.
async fn superseded(tag: &str) -> Pair {
    let pair = prepared(tag).await;
    take(&pair, &silent(), true).await.expect("take over");
    stop_taken(&pair).await;
    let (_, back) = serve_as(&pair.source, "peer-b", &pair.stop).await;
    tell_the_source(&pair, back).await;
    assert_eq!(custody(&pair.source), Some((CustodyState::Superseded, 2)));
    pair
}

/// Moves the taken session from the target back to the source.
async fn moves_home(pair: &Pair, halt: Option<Halt>) -> String {
    // The served source reports an id of its own, which the send list names.
    let (source_id, port) = serve_as(&pair.source, "peer-b", &pair.stop).await;
    private(
        &pair.source.root.join("move.toml"),
        &format!(
            "[[receive]]\nhost_id = \"{}\"\npeer = \"netbird:peer-b\"\n",
            pair.target_id
        ),
    );
    let mut home = driver(&pair.target, &source_id, port);
    private(
        &pair.target.root.join("move.toml"),
        &format!(
            "[[send]]\nhost_id = \"{source_id}\"\npeer = \"netbird:peer-a\"\n\
             projects = [\"github.com/acme/app\"]\n"
        ),
    );
    home.peers = towards_source(port);
    home.host_id.clone_from(&pair.target_id);
    home.halt = halt;
    resume_taken(pair).await;
    idle(&pair.target).await;
    let moved = home
        .move_session(session(), &source_id, false, owner(false, false))
        .await
        .expect("move home")
        .move_id
        .expect("a move");
    home.sessions.wait_for_driver(&moved).await;
    moved
}

async fn resume_taken(pair: &Pair) {
    pair.target
        .registry
        .resume(&session())
        .await
        .expect("resume the taken session");
}

/// The conversations `host` put away, below directories named `prefix`.
fn put_away_on(host: &Target, prefix: &str) -> usize {
    fs::read_dir(host.root.join("moves"))
        .expect("move data")
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(prefix))
        .filter(|entry| fs::read_dir(entry.path()).is_ok_and(|held| held.count() > 0))
        .count()
}

/// The session returns to a host whose copy was superseded: that copy's
/// conversation is put away, and kept without an end when it may hold newer
/// work.
#[tokio::test(flavor = "multi_thread")]
async fn a_superseded_copy_receives_the_session_again() {
    for newer in [false, true] {
        let pair = prepared(if newer { "home-newer" } else { "home" }).await;
        if newer {
            let left = worktree(&pair.source).await;
            fs::write(left.join("later.txt"), "after the capture\n").expect("write");
        }
        take(&pair, &silent(), true).await.expect("take over");
        stop_taken(&pair).await;
        let (_, back) = serve_as(&pair.source, "peer-b", &pair.stop).await;
        tell_the_source(&pair, back).await;

        let left = worktree(&pair.source).await;

        let moved = moves_home(&pair, None).await;

        assert_eq!(ended(&pair.target, &moved).await, MoveStep::Away, "{newer}");
        assert_eq!(custody(&pair.source), Some((CustodyState::Owner, 3)));
        let prefix = if newer { "kept-" } else { "archive-" };
        assert_eq!(put_away_on(&pair.source, prefix), 1, "{newer}");
        started(&pair.source, &moved).await;
        pair.source.registry.stop(&session()).await.expect("stop");
        if newer {
            pair.source
                .registry
                .remove_with_consent(&session(), UnconfirmedCleanup::Accept, false)
                .await
                .expect("removed");
            assert!(
                left.join("later.txt").exists(),
                "the newer work is not removed unasked"
            );
        }
        pair.stop.cancel();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removed_superseded_copy_frees_the_way_back() {
    let pair = superseded("removed").await;
    pair.source
        .registry
        .remove_with_consent(&session(), UnconfirmedCleanup::Refuse, false)
        .await
        .expect("remove the superseded copy");
    assert_eq!(put_away_on(&pair.source, "archive-"), 1);

    let moved = moves_home(&pair, None).await;

    assert_eq!(ended(&pair.target, &moved).await, MoveStep::Away);
    assert_eq!(custody(&pair.source), Some((CustodyState::Owner, 3)));
    started(&pair.source, &moved).await;
    pair.source.registry.stop(&session()).await.expect("stop");
    pair.stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_take_back_of_a_copy_that_is_being_replaced_restores_its_conversation() {
    let pair = superseded("replaced").await;
    let moved = moves_home(&pair, Some(Halt::Staged)).await;
    wait_until("the move to be staged here", || async {
        (record_of(&pair.source, &moved).step == MoveStep::Staged).then_some(())
    })
    .await;
    assert_eq!(put_away_on(&pair.source, "archive-"), 1);

    pair.source
        .registry
        .take_back(
            &protocol::SessionTakeBackParams {
                session_id: session(),
                confirm: true,
            },
            "h-a",
        )
        .await
        .expect("take back");

    assert_eq!(put_away_on(&pair.source, "archive-"), 0, "put back");
    assert_eq!(
        record_of(&pair.source, &moved).outcome,
        Some(crate::store::MoveOutcome::Revoked)
    );
    pair.source
        .registry
        .resume(&session())
        .await
        .expect("the copy resumes its own conversation");
    pair.source.registry.stop(&session()).await.expect("stop");
    pair.stop.cancel();
}

/// A take-back claims the session without having seen what was done on the
/// other host since: that copy is not deleted unasked.
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_superseded_by_a_take_back_is_removed_only_on_request() {
    let source = quick("kept-work-source");
    let target = quick("kept-work-target");
    let stop = CancellationToken::new();
    let (target_id, port) = serve(&target, &stop).await;
    with_session(&source).await;
    idle(&source).await;
    let driving = driver(&source, &target_id, port);
    let moved = driving
        .move_session(session(), &target_id, false, owner(false, false))
        .await
        .expect("move")
        .move_id
        .expect("a move");
    driving.sessions.wait_for_driver(&moved).await;
    assert_eq!(ended(&source, &moved).await, MoveStep::Away);
    started(&target, &moved).await;
    let there = worktree(&target).await;
    fs::write(there.join("there.txt"), "done on the other host\n").expect("write");

    source
        .registry
        .take_back(
            &protocol::SessionTakeBackParams {
                session_id: session(),
                confirm: true,
            },
            "h-a",
        )
        .await
        .expect("take back");
    let settler = Settler::new(
        source.registry.clone(),
        PeerLinks::new(super::move_drive::overlays(
            "peer-b",
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            port,
        )),
        "h-a".to_owned(),
    );
    wait_until("the other host to hear of the take-back", || async {
        Box::pin(settler.pass()).await;
        (custody(&target) == Some((CustodyState::Superseded, 3))).then_some(())
    })
    .await;

    assert_eq!(situation(&target).await, Some(MoveSituation::NewerWorkHere));
    let refused = target
        .registry
        .remove_with_consent(&session(), UnconfirmedCleanup::Refuse, false)
        .await
        .expect_err("the only copy of that work");
    assert_eq!(refused.code, "session_remove_newer_work");
    assert!(there.join("there.txt").exists());
    wait_until("the owner to hear that work may be left there", || async {
        Box::pin(settler.pass()).await;
        newer_work_shown(&source).await.then_some(())
    })
    .await;
    let project = target
        .registry
        .projects()
        .expect("projects")
        .list(&[])
        .expect("list")
        .remove(0);
    let pruned = target
        .registry
        .remove_project(&project.id, true)
        .await
        .expect("prune");
    assert_eq!(pruned.newer_work_worktrees, [SESSION], "{pruned:?}");
    assert!(!pruned.removed, "{pruned:?}");
    assert!(there.join("there.txt").exists());

    let refused = target
        .registry
        .remove_worktree(&there)
        .await
        .expect_err("the worktree holds the only copy");
    assert_eq!(refused.code, "session_remove_newer_work");
    assert!(there.join("there.txt").exists());
    target
        .registry
        .remove_with_consent(&session(), UnconfirmedCleanup::Refuse, true)
        .await
        .expect("removed on request");
    stop.cancel();
}

/// An agent asks for its own move and the session is removed before anyone
/// carries it: nothing stays open, and the settlement rests.
#[tokio::test(flavor = "multi_thread")]
async fn a_removed_session_leaves_no_requested_move_behind() {
    let source = quick("removed-request-source");
    let target = quick("removed-request-target");
    let stop = CancellationToken::new();
    let (target_id, port) = serve(&target, &stop).await;
    with_session(&source).await;
    idle(&source).await;
    // Nobody answers a question for a session that asks for itself.
    target.trust_main_checkout();
    let driving = driver(&source, &target_id, port);
    let asked = crate::session_move::drive::Asked {
        requester: crate::store::MoveRequester::Session,
        ..owner(false, false)
    };
    let moved = driving
        .move_session(session(), &target_id, false, asked)
        .await
        .expect("asked")
        .move_id
        .expect("a move");

    source
        .registry
        .remove_with_consent(&session(), UnconfirmedCleanup::Accept, false)
        .await
        .expect("removed");

    let record = record_of(&source, &moved);
    assert_eq!(record.step, MoveStep::RolledBack, "{record:?}");
    assert_eq!(record.outcome, Some(crate::store::MoveOutcome::Revoked));
    assert!(source
        .registry
        .pending_requests()
        .await
        .expect("requests")
        .is_empty());
    stop.cancel();
}

/// Peers through which the source reaches the served target.
fn towards_target(pair_port: u16) -> PeerLinks {
    PeerLinks::new(super::move_drive::overlays(
        "peer-b",
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        pair_port,
    ))
}

/// A move whose rollback never got to the disk ends without a restart.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_no_driver_carries_is_rolled_back_by_the_settlement() {
    let pair = prepared("stranded").await;
    let moved = dies_moving(&pair, Halt::Captured).await;
    assert_eq!(
        custody(&pair.source).map(|held| held.0),
        Some(CustodyState::Fenced)
    );

    let settler = Settler::new(
        pair.source.registry.clone(),
        towards_target(pair.port),
        "h-a".to_owned(),
    );
    Box::pin(settler.pass()).await;

    assert_eq!(record_of(&pair.source, &moved).step, MoveStep::RolledBack);
    assert_eq!(
        custody(&pair.source).map(|held| held.0),
        Some(CustodyState::Owner)
    );
    wait_until("the agent to run", || async {
        running(&pair.source).await.then_some(())
    })
    .await;
    pair.source.registry.stop(&session()).await.expect("stop");
    pair.stop.cancel();
}

/// A move taken back while its commit was out has no answer, and does not
/// stand in the way of the next one.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_taken_back_from_releasing_can_move_again() {
    let mut pair = prepared("again").await;
    dies_moving(&pair, Halt::Releasing).await;
    pair.source.restart().await;
    pair.source
        .registry
        .take_back(
            &protocol::SessionTakeBackParams {
                session_id: session(),
                confirm: true,
            },
            "h-a",
        )
        .await
        .expect("take back");

    assert!(!pair.source.registry.has_outgoing_move(&session()).await);
    pair.stop.cancel();
}

/// The owner is not told of a take-over whose copy was removed again, and
/// keeps the session.
#[tokio::test(flavor = "multi_thread")]
async fn a_take_over_removed_before_the_source_heard_leaves_the_source_alone() {
    let pair = prepared("withdrawn").await;
    take(&pair, &silent(), true).await.expect("take over");
    stop_taken(&pair).await;
    pair.target
        .registry
        .remove_with_consent(&session(), UnconfirmedCleanup::Accept, false)
        .await
        .expect("removed");

    assert!(
        pair.target
            .registry
            .pending_notices()
            .await
            .expect("notices")
            .iter()
            .all(|notice| notice.peer.peer_id != "peer-a"),
        "nothing is left to say to the source"
    );
    pair.stop.cancel();
}

/// A host that only asked about a move this one never received cannot claim
/// the session.
#[tokio::test(flavor = "multi_thread")]
async fn a_revocation_of_an_unknown_move_admits_no_claim() {
    let host = quick("unknown-move");
    with_session(&host).await;
    idle(&host).await;
    let stranger = protocol::HostRef {
        host_id: "h-stranger".to_owned(),
        overlay: "netbird".to_owned(),
        peer_id: "peer-stranger".to_owned(),
        label: "stranger".to_owned(),
    };
    let unknown = ulid::Ulid::new().to_string();
    host.registry
        .resolve_incoming_move(&session(), &unknown, 5, stranger.clone())
        .await
        .expect("revoked");

    let refused = host
        .registry
        .supersede_from_peer(
            &session(),
            &unknown,
            crate::session::OwnerClaim {
                epoch: 9,
                owner: stranger.clone(),
            },
            stranger,
            "h-a",
            None,
        )
        .await
        .expect_err("no move connects the two");

    assert_eq!(refused.code, "move_peer_not_allowed");
    host.registry.stop(&session()).await.expect("stop");
}

/// Input the agent has not shown to work on makes its idle stale.
#[tokio::test(flavor = "multi_thread")]
async fn a_prompt_just_accepted_keeps_the_session_from_leaving() {
    let host = Target::configured("unanswered", JSON_TRUST, |config| {
        config.move_limits.turn_settle = Duration::from_secs(5);
    });
    with_session(&host).await;
    idle(&host).await;
    // The note of the move that brought it here was typed a moment ago.
    wait_until("the session to be idle", || async {
        host.registry
            .busy_blockers(&session(), false)
            .await
            .is_empty()
            .then_some(())
    })
    .await;

    host.registry.note_input(&session());

    let blockers = host.registry.busy_blockers(&session(), false).await;
    assert_eq!(blockers[0].code, "session_not_idle", "{blockers:?}");
    host.registry.stop(&session()).await.expect("stop");
}

/// While a move runs, neither a sweep nor a worktree removal touches the
/// session's files.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_move_keeps_the_worktree_from_every_removal() {
    for halt in [Halt::Captured, Halt::Releasing] {
        let pair = prepared(&format!("held-{halt:?}")).await;
        let checkout = worktree(&pair.source).await;
        dies_moving(&pair, halt).await;

        assert!(!super::move_drive::sweep_selects(&pair.source).await);
        let refused = pair
            .source
            .registry
            .remove_worktree(&checkout)
            .await
            .expect_err("the move needs it");
        assert_eq!(
            refused.code,
            protocol::ProtocolError::worktree_in_use().code,
            "{halt:?}"
        );
        let project = pair
            .source
            .registry
            .projects()
            .expect("projects")
            .list(&[])
            .expect("list")
            .remove(0);
        let pruned = pair
            .source
            .registry
            .remove_project(&project.id, true)
            .await
            .expect("prune");
        assert!(!pruned.removed, "{halt:?}: {pruned:?}");
        assert!(checkout.exists(), "{halt:?}");
        pair.stop.cancel();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_take_over_is_refused_and_a_superseded_copy_is_not_swept() {
    let pair = superseded("twice").await;

    let refused = take(&pair, &silent(), true).await.expect_err("taken");

    assert!(refused.contains("reason=owned_here"), "{refused}");
    assert!(!super::move_drive::sweep_selects(&pair.source).await);
    pair.stop.cancel();
}

/// A turn that begins while a capture is taken, and a move that takes the
/// session while it is sent, leave the target with nothing half done.
#[tokio::test(flavor = "multi_thread")]
async fn an_overtaken_capture_is_not_kept() {
    for meanwhile in [Meanwhile::Prompt, Meanwhile::Move] {
        let stop = CancellationToken::new();
        let source = quick(&format!("overtaken-{meanwhile:?}-source"));
        let target = quick(&format!("overtaken-{meanwhile:?}-target"));
        let (target_id, port) = serve(&target, &stop).await;
        with_session(&source).await;
        idle(&source).await;
        let peers = driver(&source, &target_id, port).peers;
        prepare_for(&source, &target_id);
        let mut preparer = Preparer::new(
            source.registry.clone(),
            peers,
            "h-a".to_owned(),
            &source.root,
        );
        preparer.meanwhile = Some(meanwhile);

        preparer.pass().await;

        assert!(
            checkpoint(&target, MoveRole::Target).is_none_or(|record| record.complete.is_none()),
            "{meanwhile:?}"
        );
        source.registry.stop(&session()).await.expect("stop");
        stop.cancel();
    }
}

/// The owner's socket of `host`, whose overlay lists nobody it looks for.
fn owner_socket(host: &Target) -> crate::api::DaemonState {
    crate::api::DaemonState::new(
        crate::api::HealthInfo::new("test"),
        host.registry.clone(),
        std::sync::Arc::new(crate::governance::HostGovernanceService::open_test()),
        super::move_drive::overlays(
            "nobody",
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            1,
        ),
        crate::api::OverlaySource::Default,
    )
}

async fn request(
    state: &crate::api::DaemonState,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let request = protocol::Request::new("r-1", method, params).expect("request");
    crate::api::handle_request(&request, state)
        .await
        .into_result()
        .map_err(|error| format!("{}: {}", error.code, error.msg))
}

/// The host that takes a session over has never had it: the request reaches it
/// all the same.
#[tokio::test(flavor = "multi_thread")]
async fn the_api_takes_over_a_session_this_host_never_had() {
    let pair = prepared("by-request").await;
    let target = owner_socket(&pair.target);

    let taken = request(
        &target,
        protocol::method::SESSION_TAKE_OVER,
        serde_json::json!({"session_id": SESSION, "confirm": true}),
    )
    .await
    .expect("taken over");

    assert_eq!(taken["session"]["id"], SESSION, "{taken}");
    stop_taken(&pair).await;

    let remote = owner_socket(&pair.source).with_transport(crate::api::ControlTransport::Remote);
    let refused = request(
        &remote,
        protocol::method::SESSION_TAKE_BACK,
        serde_json::json!({"session_id": SESSION, "confirm": true}),
    )
    .await
    .expect_err("remote");
    assert!(
        refused.starts_with("session_take_back_local_only"),
        "{refused}"
    );
    pair.stop.cancel();
}

/// A request that comes from the processes of the session asks, and waits for
/// the owner.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_asks_through_the_api_waits_for_approval() {
    use crate::procwatch::ProcessInspector as _;

    let source = quick("asks-source");
    let target = quick("asks-target");
    let stop = CancellationToken::new();
    let (target_id, port) = serve(&target, &stop).await;
    with_session(&source).await;
    idle(&source).await;
    // Nobody answers a question for a session that asks.
    target.trust_main_checkout();
    let driving = driver(&source, &target_id, port);
    // The target admits the source under the id its daemon reports.
    let governance = std::sync::Arc::new(crate::governance::HostGovernanceService::open_test());
    let source_id = governance.host_id().expect("host id").to_string();
    private(
        &target.root.join("move.toml"),
        &format!("[[receive]]\nhost_id = \"{source_id}\"\npeer = \"netbird:peer-a\"\n"),
    );
    let mut state = crate::api::DaemonState::new(
        crate::api::HealthInfo::new("test"),
        source.registry.clone(),
        governance,
        super::move_drive::overlays(
            "peer-b",
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            port,
        ),
        crate::api::OverlaySource::Default,
    )
    .with_move_config_dir(driving.config_dir.to_path_buf());
    let identity = crate::procwatch::HostInspector::new()
        .identity(std::process::id())
        .expect("read this process's identity")
        .expect("this process is live");
    state.control_peer = Some(std::sync::Arc::new(crate::session::ControlPeer::for_test(
        identity,
    )));
    state
        .rights_class
        .set(crate::session::rights::CallerClass::Session(session()))
        .expect("a fresh state has no class");

    let answered = request(
        &state,
        protocol::method::SESSION_MOVE,
        serde_json::json!({"session_id": SESSION, "to": target_id}),
    )
    .await
    .expect("asked");

    assert_eq!(answered["awaits"], "approval", "{answered}");
    assert_eq!(answered["own_session"], true, "{answered}");
    source.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

/// A move on its way back uses the worktree and the record that are here.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_is_arriving_is_not_removed() {
    let pair = superseded("arriving").await;
    let checkout = worktree(&pair.source).await;
    let moved = moves_home(&pair, Some(Halt::Staged)).await;
    wait_until("the move to be staged here", || async {
        (record_of(&pair.source, &moved).step == MoveStep::Staged).then_some(())
    })
    .await;

    let refused = pair
        .source
        .registry
        .remove_with_consent(&session(), UnconfirmedCleanup::Accept, true)
        .await
        .expect_err("the move needs what is here");

    assert_eq!(refused.code, "session_moving");
    assert!(checkout.exists());
    pair.stop.cancel();
}

/// A third host of its own, served to the pair.
async fn third_host(pair: &Pair, tag: &str) -> (Target, String, u16) {
    let third = quick(tag);
    let (third_id, third_port) = serve(&third, &pair.stop).await;
    (third, third_id, third_port)
}

async fn move_to(from: &Target, to: &str, port: u16) -> String {
    let driving = driver(from, to, port);
    let moved = driving
        .move_session(session(), to, false, owner(false, false))
        .await
        .expect("move")
        .move_id
        .expect("a move");
    driving.sessions.wait_for_driver(&moved).await;
    moved
}

fn owes(notices: &[crate::session::PendingNotice], host: &str) -> bool {
    notices.iter().any(|notice| notice.peer.host_id == host)
}

/// The source knows the host it passed the session on to, also once its own
/// copy is removed, and passes the claim of a take-over on.
#[tokio::test(flavor = "multi_thread")]
async fn a_claim_reaches_the_host_the_source_moved_to_after_the_source_removed_it() {
    let pair = prepared("passed-on").await;
    let (third, third_id, third_port) = third_host(&pair, "passed-on-third").await;
    let moved = move_to(&pair.source, &third_id, third_port).await;
    assert_eq!(ended(&pair.source, &moved).await, MoveStep::Away);
    started(&third, &moved).await;
    pair.source
        .registry
        .remove_with_consent(&session(), UnconfirmedCleanup::Accept, false)
        .await
        .expect("removed");

    take(&pair, &silent(), true).await.expect("take over");
    // Its agent starts before the source is heard of again.
    started(&pair.target, &take_over_record(&pair.target).move_id).await;
    let (_, back) = serve_as(&pair.source, "peer-b", &pair.stop).await;
    tell_the_source(&pair, back).await;

    let owed = pair
        .source
        .registry
        .pending_notices()
        .await
        .expect("notices");
    assert!(owes(&owed, &third_id), "{owed:?}");
    pair.target
        .registry
        .stop(&session())
        .await
        .expect("stop the taken session");
    third.registry.stop(&session()).await.expect("stop");
    pair.stop.cancel();
}

/// A take-over whose session moved on is not withdrawn when the copy it left
/// behind is removed: the old owner still hears of it.
#[tokio::test(flavor = "multi_thread")]
async fn removing_the_copy_a_taken_session_moved_on_from_keeps_the_word_to_the_source() {
    let pair = prepared("moved-further").await;
    take(&pair, &silent(), true).await.expect("take over");
    started(&pair.target, &take_over_record(&pair.target).move_id).await;
    let (third, third_id, third_port) = third_host(&pair, "moved-further-third").await;
    idle(&pair.target).await;
    let moved = move_to(&pair.target, &third_id, third_port).await;
    assert_eq!(ended(&pair.target, &moved).await, MoveStep::Away);
    started(&third, &moved).await;

    pair.target
        .registry
        .remove_with_consent(&session(), UnconfirmedCleanup::Accept, false)
        .await
        .expect("removed");

    let owed = pair
        .target
        .registry
        .pending_notices()
        .await
        .expect("notices");
    assert!(
        owed.iter().any(|notice| notice.peer.peer_id == "peer-a"),
        "{owed:?}"
    );
    third.registry.stop(&session()).await.expect("stop");
    pair.stop.cancel();
}

/// The host a withdrawn take-over left alone can receive its session.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_moves_to_a_host_whose_take_over_was_withdrawn() {
    let pair = prepared("withdrawn-then-moved").await;
    take(&pair, &silent(), true).await.expect("take over");
    stop_taken(&pair).await;
    pair.target
        .registry
        .remove_with_consent(&session(), UnconfirmedCleanup::Accept, false)
        .await
        .expect("removed");

    let moved = move_to(&pair.source, &pair.target_id, pair.port).await;

    assert_eq!(ended(&pair.source, &moved).await, MoveStep::Away);
    started(&pair.target, &moved).await;
    pair.target.registry.stop(&session()).await.expect("stop");
    pair.stop.cancel();
}

/// The word that the other host has newer work outlives a later move that did
/// not happen.
#[tokio::test(flavor = "multi_thread")]
async fn the_note_of_newer_work_survives_a_later_move_that_is_rolled_back() {
    let mut pair = prepared("note-kept").await;
    let left = worktree(&pair.source).await;
    fs::write(left.join("later.txt"), "after the capture\n").expect("write");
    take(&pair, &silent(), true).await.expect("take over");
    started(&pair.target, &take_over_record(&pair.target).move_id).await;
    let (_, back) = serve_as(&pair.source, "peer-b", &pair.stop).await;
    tell_the_source(&pair, back).await;
    assert!(newer_work_shown(&pair.target).await);

    let (_third, third_id, third_port) = third_host(&pair, "note-kept-third").await;
    idle(&pair.target).await;
    let mut driving = driver(&pair.target, &third_id, third_port);
    driving.halt = Some(Halt::Captured);
    let moved = driving
        .move_session(session(), &third_id, false, owner(false, false))
        .await
        .expect("move")
        .move_id
        .expect("a move");
    driving.sessions.wait_for_driver(&moved).await;
    Box::pin(
        Settler::new(
            pair.target.registry.clone(),
            towards_target(third_port),
            pair.target_id.clone(),
        )
        .pass(),
    )
    .await;
    wait_until("the move to be rolled back", || async {
        (record_of(&pair.target, &moved).step == MoveStep::RolledBack).then_some(())
    })
    .await;

    assert!(newer_work_shown(&pair.target).await);
    wait_until("the agent to run", || async {
        running(&pair.target).await.then_some(())
    })
    .await;
    pair.target.registry.stop(&session()).await.expect("stop");
    pair.port = 0;
    pair.stop.cancel();
}

/// An agent that works and asks for its own move hears what will not pass with
/// its turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_working_agent_is_told_what_waiting_does_not_solve() {
    let source = quick("own-reason");
    with_session(&source).await;
    let checkout = worktree(&source).await;
    super::git_in(&checkout, &["checkout", "-q", "--detach"]);
    wait_until("the session to run", || async {
        running(&source).await.then_some(())
    })
    .await;
    source.registry.prompt_arrives(&session()).await;

    let Err(found) = source.registry.departure(&session(), false).await else {
        panic!("a detached head does not move");
    };

    assert!(
        found
            .iter()
            .any(|finding| finding.code != "session_not_idle"),
        "{found:?}"
    );
    source.registry.stop(&session()).await.expect("stop");
}

/// A take-back writes what it changed also when a later, revoked move with the
/// same host carries the notice, and a removed copy's archive still expires.
#[tokio::test(flavor = "multi_thread")]
async fn a_later_revoked_move_hides_neither_an_expired_archive_nor_its_end() {
    for removed in [false, true] {
        let source = quick(&format!("expired-{removed}-source"));
        let target = quick(&format!("expired-{removed}-target"));
        let stop = CancellationToken::new();
        let (target_id, port) = serve(&target, &stop).await;
        with_session(&source).await;
        source.registry.stop(&session()).await.expect("stop");
        let moved = move_to(&source, &target_id, port).await;
        assert_eq!(ended(&source, &moved).await, MoveStep::Away);
        wait_until("the conversation to be archived", || async {
            record_of(&source, &moved).archived.then_some(())
        })
        .await;
        started(&target, &moved).await;
        target.registry.stop(&session()).await.expect("stop");
        let peer = record_of(&source, &moved).peer;
        source
            .registry
            .resolve_incoming_move(&session(), &ulid::Ulid::new().to_string(), 9, peer)
            .await
            .expect("revoked");
        if removed {
            source
                .registry
                .remove_with_consent(&session(), UnconfirmedCleanup::Accept, false)
                .await
                .expect("removed");
        }
        let store = Store::new(source.root.join("metadata.jsonl"));
        let mut record = record_of(&source, &moved);
        "2026-01-01T00:00:00Z".clone_into(&mut record.updated_at);
        let _ = store.record_move(&record).expect("back-dated");
        let archive = source.root.join("moves").join(format!("archive-{moved}"));
        source.registry.expire_archives().await;
        assert!(!archive.exists(), "{removed}: an old archive goes");

        if !removed {
            let taken = source
                .registry
                .take_back(
                    &protocol::SessionTakeBackParams {
                        session_id: session(),
                        confirm: true,
                    },
                    "h-a",
                )
                .await
                .expect("taken back");
            assert_eq!(
                taken.session.custody.and_then(|custody| custody.reason),
                Some(protocol::MOVE_CONVERSATION_EXPIRED.to_owned())
            );
            assert_eq!(record_of(&source, &moved).step, MoveStep::TakenBack);
        }
        stop.cancel();
    }
}

/// A taken copy removed before the owner heard of the take-over withdraws it:
/// the owner keeps the session, however far its own move had come.
#[tokio::test(flavor = "multi_thread")]
async fn a_removed_take_over_of_a_staged_move_leaves_the_owner_its_session() {
    for halt in [Halt::Releasing, Halt::Staged] {
        let mut pair = prepared(&format!("withdrawn-{halt:?}")).await;
        let moved = dies_moving(&pair, halt).await;
        take(&pair, &silent(), true).await.expect("take over");
        started(&pair.target, &moved).await;
        pair.target.registry.stop(&session()).await.expect("stop");
        pair.target
            .registry
            .remove_with_consent(&session(), UnconfirmedCleanup::Refuse, false)
            .await
            .expect("remove the taken copy");

        source_returns(&mut pair).await;

        assert_eq!(
            custody(&pair.source),
            Some((CustodyState::Owner, 1)),
            "{halt:?}"
        );
        pair.stop.cancel();
    }
}

/// A staged move waits for days; what the owner set here meanwhile holds.
#[tokio::test(flavor = "multi_thread")]
async fn a_staged_move_is_not_taken_over_where_a_sandbox_is_now_required() {
    let pair = prepared("staged-sandbox").await;
    dies_moving(&pair, Halt::Staged).await;
    super::move_preflight::require_sandbox(&pair.target.repo);

    let refused = take(&pair, &silent(), true)
        .await
        .expect_err("the session would run on the host");

    assert!(refused.contains("sandbox_required"), "{refused}");
    assert_eq!(custody(&pair.target), None, "nothing was taken over");
    pair.stop.cancel();
}

/// The worktree a move is arriving in stays until the move is settled.
#[tokio::test(flavor = "multi_thread")]
async fn the_worktree_a_move_is_arriving_in_is_not_removed() {
    let pair = prepared("arriving-worktree").await;
    let kept = worktree(&pair.source).await;
    let project = pair
        .source
        .registry
        .inspect(&session())
        .await
        .expect("session")
        .project_id
        .expect("a project");
    let away = driver(&pair.source, &pair.target_id, pair.port)
        .move_session(session(), &pair.target_id, false, owner(false, false))
        .await
        .expect("move")
        .move_id
        .expect("a move");
    assert_eq!(ended(&pair.source, &away).await, MoveStep::Away);
    started(&pair.target, &away).await;
    pair.target.registry.stop(&session()).await.expect("stop");
    let back = moves_home(&pair, Some(Halt::Staged)).await;
    wait_until("the move to be staged here", || async {
        (record_of(&pair.source, &back).step == MoveStep::Staged).then_some(())
    })
    .await;

    let refused = pair
        .source
        .registry
        .remove_worktree(&kept)
        .await
        .expect_err("a move is arriving in it");
    assert_eq!(refused.code, "session_moving");
    pair.source
        .registry
        .remove_project(&project, true)
        .await
        .expect("prune");

    assert!(kept.exists(), "the worktree stays");
    pair.stop.cancel();
}
