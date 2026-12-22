//! Custody and the source steps of a move, over a real worker and store.

// Rust guideline compliant 2026-06-26

use super::native_recovery::Rig;
use super::*;
use crate::session::{ClaimEffect, SourceMoveRequest, SourceProgress};
use crate::store::{DesiredState, MoveOutcome, MoveRequester};
use protocol::{
    CustodyState, HostRef, MoveStep, SessionAdoptParams, SessionInputParams, SessionTakeBackParams,
    SupersedeEffect,
};

const NATIVE_ID: &str = "fixture-custody-conversation";

fn host(name: &str) -> HostRef {
    HostRef {
        host_id: format!("h-{name}"),
        overlay: "netbird".to_owned(),
        peer_id: format!("peer-{name}"),
        label: name.to_owned(),
    }
}

/// A running, resumable session.
async fn resumable(tag: &str) -> Rig {
    let rig = Rig::new(tag, true).await;
    let snapshot = rig.report(NATIVE_ID).await;
    rig.settle(&snapshot).await;
    rig
}

/// Drives a move of the rig's session to `target` as the source driver will:
/// every step is durable before the action it names.
async fn drive(rig: &Rig, move_id: &str, target: MoveStep) {
    let registry = &rig.registry;
    registry
        .begin_source_move(SourceMoveRequest {
            move_id: move_id.to_owned(),
            session_id: rig.session.id.clone(),
            peer: host("b"),
            requested_by: MoveRequester::Owner,
            awaits_approval: false,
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
        if target == MoveStep::Waiting {
            return;
        }
        let progress = SourceProgress {
            restart_on_rollback: (step == MoveStep::Stopping).then_some(true),
            ..SourceProgress::default()
        };
        registry
            .advance_source_move(move_id, step, progress)
            .await
            .expect("advance the move");
        if step == target {
            return;
        }
        if step == MoveStep::Stopping {
            rig.finish().await;
        }
    }
    if target == MoveStep::Away {
        registry
            .resolve_source_move(move_id, MoveOutcome::Committed)
            .await
            .expect("the target committed");
    }
}

fn custody(rig: &Rig) -> (CustodyState, u64) {
    let custody = rig
        .durable_record()
        .custody
        .expect("the record carries custody");
    (custody.state, custody.epoch)
}

fn code<T: std::fmt::Debug>(result: Result<T, protocol::ProtocolError>) -> String {
    result.expect_err("the call is refused").code
}

/// Asserts every path that starts, feeds, attaches, re-links or tree-removes
/// the session is refused with `expected`, and that nothing was launched.
async fn assert_fenced(rig: &Rig, expected: &str) {
    let registry = &rig.registry;
    let id = rig.session.id.clone();
    let launches = fs::read_to_string(&rig.launches).expect("launch marker");

    assert_eq!(code(registry.resume(&id).await), expected, "resume");
    assert_eq!(
        code(
            registry
                .input(SessionInputParams {
                    session_id: id.clone(),
                    text: "hello".to_owned(),
                    wait: None,
                })
                .await
        ),
        expected,
        "input"
    );
    assert_eq!(
        code(
            registry
                .input(SessionInputParams {
                    session_id: id.clone(),
                    text: "hello".to_owned(),
                    wait: Some(protocol::SessionInputWait {
                        until: None,
                        timeout_ms: None,
                        allow_prompt_accepted: None,
                    }),
                })
                .await
        ),
        expected,
        "waited input"
    );
    assert_eq!(
        code(
            registry
                .attach(&SessionAttachParams {
                    session_id: id.clone(),
                    initial_dimensions: None,
                    origin_session_id: None,
                    origin_daemon_id: None,
                    origin_worker_id: None,
                    ownership: None,
                    client_label: None,
                    stream_format: None,
                    resume: None,
                })
                .await
        ),
        expected,
        "attach"
    );
    assert!(!registry.is_attach_owner(&id, "any-stream"), "attach input");
    let other = registry.create(params()).await.expect("another session");
    assert_eq!(
        code(
            registry
                .adopt(&SessionAdoptParams {
                    session_id: id.clone(),
                    new_parent: other.id.clone(),
                })
                .await
        ),
        expected,
        "adopt"
    );
    assert_eq!(
        code(
            crate::session::remove_tree::remove_tree(
                registry,
                &protocol::SessionRemoveTreeParams {
                    session_id: id.clone(),
                    accept_unconfirmed_cleanup: false,
                },
            )
            .await
        ),
        expected,
        "remove_tree"
    );
    registry.remove(&other.id).await.expect("remove the helper");
    assert_eq!(
        fs::read_to_string(&rig.launches).expect("launch marker"),
        launches,
        "nothing was launched"
    );
}

#[tokio::test]
async fn releasing_and_away_refuse_every_path_and_remove_follows_rule_eight() {
    let rig = resumable("custody-refusals").await;
    drive(&rig, "m-1", MoveStep::Releasing).await;
    assert_eq!(custody(&rig), (CustodyState::Releasing, 1));
    assert_fenced(&rig, "session_moving").await;
    assert_eq!(
        code(rig.registry.remove(&rig.session.id).await),
        "session_moving"
    );

    rig.registry
        .resolve_source_move("m-1", MoveOutcome::Committed)
        .await
        .expect("the target committed");
    assert_eq!(custody(&rig), (CustodyState::Away, 1));
    assert_fenced(&rig, "session_moved").await;
    let shown = rig
        .registry
        .inspect(&rig.session.id)
        .await
        .expect("inspect")
        .custody
        .expect("custody is published");
    assert_eq!(shown.peer, Some(host("b")));
    assert_eq!(shown.move_step, Some(MoveStep::Away));

    rig.registry
        .remove(&rig.session.id)
        .await
        .expect("away removes local files");
    let moves = crate::store::Store::new(rig.store_path())
        .load_moves()
        .expect("moves");
    assert_eq!(moves.len(), 1, "the move record outlives the session");
    assert_eq!(moves[0].outcome, Some(MoveOutcome::Committed));
}

#[tokio::test]
async fn take_back_raises_the_epoch_and_every_later_record_keeps_it() {
    let mut rig = resumable("custody-take-back").await;
    drive(&rig, "m-1", MoveStep::Away).await;
    let id = rig.session.id.clone();
    assert_eq!(
        code(
            rig.registry
                .take_back(&SessionTakeBackParams {
                    session_id: id.clone(),
                    confirm: false,
                })
                .await
        ),
        "session_take_back_refused"
    );
    let taken = rig
        .registry
        .take_back(&SessionTakeBackParams {
            session_id: id.clone(),
            confirm: true,
        })
        .await
        .expect("take the session back");
    assert_eq!(taken.session.custody.map(|custody| custody.epoch), Some(2));
    assert_eq!(custody(&rig), (CustodyState::Owner, 2));
    let notice = crate::store::Store::new(rig.store_path())
        .load_move("m-1")
        .expect("moves")
        .expect("the move record");
    assert_eq!(notice.step, MoveStep::TakenBack);
    assert_eq!(notice.notice_epoch, Some(2));
    assert!(!notice.peer_acknowledged);

    // Every builder of the record: the relaunch, the stop, a restart that
    // rebuilds the entry, and the owner edits.
    rig.registry.resume(&id).await.expect("resume here");
    let shown = rig.registry.inspect(&id).await.expect("inspect").custody;
    assert_eq!(shown.map(|custody| custody.epoch), Some(2), "the entry");
    assert_eq!(custody(&rig), (CustodyState::Owner, 2), "relaunch");
    rig.restart().await;
    assert_eq!(custody(&rig), (CustodyState::Owner, 2), "adoption");
    rig.registry
        .rename(&id, Some("renamed".to_owned()))
        .await
        .expect("rename");
    rig.registry
        .set_metadata(
            &id,
            BTreeMap::from([("k".to_owned(), Some("v".to_owned()))]),
        )
        .await
        .expect("metadata");
    assert_eq!(custody(&rig), (CustodyState::Owner, 2), "owner edits");
    rig.finish().await;
    assert_eq!(custody(&rig), (CustodyState::Owner, 2), "stop");
    let entry_record = {
        let sessions = rig.registry.inner.sessions.read().await;
        SessionRegistry::session_record(&id, &sessions[&id], DesiredState::Stopped, None)
    };
    assert_eq!(entry_record.custody, rig.durable_record().custody);
    assert_eq!(entry_record.info.custody, None, "the view is never stored");

    // A claim at the same epoch by another owner stops nothing.
    rig.registry.resume(&id).await.expect("resume again");
    let launches = rig.launch_count();
    assert_eq!(
        rig.registry
            .apply_owner_claim(&id, 2, host("c"))
            .await
            .expect("claim"),
        ClaimEffect::Conflict
    );
    assert_eq!(custody(&rig), (CustodyState::Conflict, 2));
    let running = rig.registry.inspect(&id).await.expect("inspect");
    assert_eq!(running.state, SessionState::Running, "nothing was stopped");
    assert_eq!(rig.launch_count(), launches);

    // A higher epoch stops the copy and keeps it.
    assert_eq!(
        rig.registry
            .apply_owner_claim(&id, 3, host("c"))
            .await
            .expect("claim"),
        ClaimEffect::Superseded
    );
    assert_eq!(custody(&rig), (CustodyState::Superseded, 3));
    let stopped = rig.registry.inspect(&id).await.expect("inspect");
    assert!(stopped.state.is_terminal(), "{:?}", stopped.state);
    assert_fenced(&rig, "session_moved").await;
    rig.remove().await;
}

#[tokio::test]
async fn only_the_host_of_a_recorded_move_can_supersede_a_session() {
    let rig = resumable("custody-supersede").await;
    let id = rig.session.id.clone();
    drive(&rig, "m-1", MoveStep::Away).await;

    assert_eq!(
        code(
            rig.registry
                .supersede_from_peer(&id, "m-1", 7, host("c"))
                .await
        ),
        "move_peer_not_allowed"
    );
    assert_eq!(custody(&rig), (CustodyState::Away, 1));

    assert_eq!(
        rig.registry
            .supersede_from_peer(&id, "m-1", 2, host("b"))
            .await
            .expect("the recorded host took the session back"),
        SupersedeEffect::Superseded
    );
    assert_eq!(custody(&rig), (CustodyState::Superseded, 2));
    rig.remove().await;
}

#[tokio::test]
async fn a_supersede_notice_is_answered_only_once_it_is_durable() {
    let rig = resumable("custody-supersede-durable").await;
    let id = rig.session.id.clone();
    drive(&rig, "m-1", MoveStep::Away).await;
    rig.registry
        .take_back(&SessionTakeBackParams {
            session_id: id.clone(),
            confirm: true,
        })
        .await
        .expect("take the session back");
    rig.registry.resume(&id).await.expect("run it here");

    rig.registry
        .inner
        .store
        .as_ref()
        .expect("store")
        .fail_parent_sync_after_renames(2);
    assert_eq!(
        code(
            rig.registry
                .supersede_from_peer(&id, "m-1", 3, host("b"))
                .await
        ),
        "session_store_failed"
    );
    let stopped = rig.registry.inspect(&id).await.expect("inspect");
    assert!(stopped.state.is_terminal(), "{:?}", stopped.state);

    assert_eq!(
        rig.registry
            .supersede_from_peer(&id, "m-1", 3, host("b"))
            .await
            .expect("the repeated notice"),
        SupersedeEffect::Superseded
    );
    assert_eq!(custody(&rig), (CustodyState::Superseded, 3));
    rig.remove().await;
}

#[tokio::test]
async fn a_restart_ends_each_persisted_source_step_as_the_table_says() {
    for (step, expected, resumed) in [
        (MoveStep::Waiting, None, false),
        (MoveStep::Fenced, Some((CustodyState::Owner, 0)), false),
        (MoveStep::Stopping, Some((CustodyState::Owner, 0)), true),
        (MoveStep::Captured, Some((CustodyState::Owner, 0)), true),
        (MoveStep::Staged, Some((CustodyState::Owner, 0)), true),
        (
            MoveStep::Releasing,
            Some((CustodyState::Releasing, 1)),
            false,
        ),
        (MoveStep::Away, Some((CustodyState::Away, 1)), false),
    ] {
        let mut rig = resumable(&format!("custody-restart-{step:?}")).await;
        drive(&rig, "m-1", step).await;
        let launches = rig.launch_count();
        rig.restart().await;
        rig.registry.settle_transactions().await;

        let seen = rig
            .durable_record()
            .custody
            .map(|custody| (custody.state, custody.epoch));
        assert_eq!(seen, expected, "{step:?}");
        if resumed {
            rig.wait_for_launches(launches + 1).await;
        } else {
            assert_eq!(rig.launch_count(), launches, "{step:?}: no new launch");
        }
        let running = !rig
            .registry
            .inspect(&rig.session.id)
            .await
            .expect("inspect")
            .state
            .is_terminal();
        let runs = matches!(step, MoveStep::Waiting | MoveStep::Fenced) || resumed;
        assert_eq!(running, runs, "{step:?}");
        rig.remove_any().await;
    }
}

#[tokio::test]
async fn a_releasing_session_with_a_live_worker_is_stopped_at_startup() {
    let mut rig = resumable("custody-live-releasing").await;
    // The driver releases only an ended session; a record that says releasing
    // while a worker lives still ends with no agent.
    let custody_record = crate::store::Custody {
        epoch: 1,
        state: CustodyState::Releasing,
        move_id: None,
        peer: Some(host("b")),
        since: "2026-12-22T00:00:00Z".to_owned(),
    };
    crate::store::Store::new(rig.store_path())
        .replace_custody(&rig.session.id.0, &custody_record)
        .expect("write the releasing record");
    rig.restart().await;
    rig.registry.settle_transactions().await;
    let info = rig
        .registry
        .inspect(&rig.session.id)
        .await
        .expect("inspect");
    assert!(info.state.is_terminal(), "{:?}", info.state);
    assert_eq!(custody(&rig), (CustodyState::Releasing, 1));
    assert_eq!(
        code(rig.registry.resume(&rig.session.id).await),
        "session_moving"
    );
    rig.remove_any().await;
}

#[tokio::test]
async fn a_revoked_commit_returns_the_session_and_an_unknown_state_loads_nothing() {
    let mut rig = resumable("custody-revoked").await;
    drive(&rig, "m-1", MoveStep::Releasing).await;
    let launches = rig.launch_count();
    rig.registry
        .resolve_source_move("m-1", MoveOutcome::Revoked)
        .await
        .expect("the target revoked");
    assert_eq!(custody(&rig), (CustodyState::Owner, 0));
    rig.wait_for_launches(launches + 1).await;
    assert_eq!(
        code(
            rig.registry
                .resolve_source_move("m-1", MoveOutcome::Committed)
                .await
        ),
        "move_state_invalid",
        "a settled move takes no second answer"
    );
    rig.finish().await;

    let path = rig.store_path();
    let stored = fs::read_to_string(&path).expect("read the store");
    // Only the custody holds `owner`: no lifecycle or runtime state has it.
    let known = r#""state":"owner""#;
    assert_eq!(stored.matches(known).count(), 1, "{stored}");
    let newer = stored.replace(known, r#""state":"a_newer_state""#);
    fs::write(&path, &newer).expect("rewrite the store");
    rig.restart().await;
    assert_eq!(
        code(rig.registry.resume(&rig.session.id).await),
        "session_not_found"
    );
    assert!(
        fs::read_to_string(&path)
            .expect("read the store")
            .contains("a_newer_state"),
        "the line stays in the file"
    );
}

#[tokio::test]
async fn a_move_overtaken_by_a_higher_claim_writes_neither_custody_nor_agent() {
    let rig = resumable("custody-overtaken").await;
    drive(&rig, "m-1", MoveStep::Releasing).await;
    let launches = rig.launch_count();
    rig.registry
        .apply_owner_claim(&rig.session.id, 3, host("c"))
        .await
        .expect("claim");
    rig.registry
        .resolve_source_move("m-1", MoveOutcome::Revoked)
        .await
        .expect("a late answer ends the move");
    assert_eq!(custody(&rig), (CustodyState::Superseded, 3));
    assert_eq!(rig.launch_count(), launches, "nothing was resumed");
    rig.remove_any().await;
}

#[tokio::test]
async fn a_step_that_may_not_be_on_disk_is_refused_and_a_live_agent_is_not_captured() {
    let rig = resumable("custody-not-durable").await;
    drive(&rig, "m-1", MoveStep::Stopping).await;
    assert_eq!(
        code(
            rig.registry
                .advance_source_move("m-1", MoveStep::Captured, SourceProgress::default())
                .await
        ),
        "move_state_invalid",
        "the agent still runs"
    );
    rig.finish().await;
    for step in [MoveStep::Captured, MoveStep::Staged] {
        rig.registry
            .advance_source_move("m-1", step, SourceProgress::default())
            .await
            .expect("advance");
    }
    rig.registry
        .inner
        .store
        .as_ref()
        .expect("store")
        .fail_parent_sync_after_renames(2);
    assert_eq!(
        code(
            rig.registry
                .advance_source_move("m-1", MoveStep::Releasing, SourceProgress::default())
                .await
        ),
        "session_store_failed",
        "the caller must not send the commit"
    );
    assert_eq!(
        code(rig.registry.resume(&rig.session.id).await),
        "session_moving"
    );
    rig.remove_any().await;
}
