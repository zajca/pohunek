//! `handover.prepare` and `handover.prepare_complete` on a target: a capture
//! arrives ahead of any move and changes nothing a person sees.

// Rust guideline compliant 2026-12-23

use std::fs;
use std::path::Path;

use tokio_util::sync::CancellationToken;

use super::move_drive::{
    driver, ended, idle, owner, private, running, sandboxed, serve, with_session,
};
use super::move_import::{
    capture, capture_again, commit, send, session, source_host, stage, Checkpoint, REFERENCE,
    SESSION,
};
use super::move_preflight::{Target, JSON_TRUST};
use crate::checkpoint::sha256_hex;
use crate::session::{OwnerClaim, TurnActivity, TurnOwner};
use crate::session_move::prepare::Preparer;
use crate::store::{CheckpointRecord, MoveRole, Store};
use protocol::{HandoverPrepareCompleteParams, HandoverPrepareParams};

const FIRST: &str = "01CHECKPOINT0000000000001";
const SECOND: &str = "01CHECKPOINT0000000000002";

fn params(checkpoint_id: &str, part: &str, content: &[u8], epoch: u64) -> HandoverPrepareParams {
    HandoverPrepareParams {
        checkpoint_id: checkpoint_id.to_owned(),
        session_id: session(),
        source_host_id: source_host().host_id,
        epoch,
        part: part.to_owned(),
        size: content.len() as u64,
        sha256: sha256_hex(content),
        restart: false,
    }
}

/// Sends one part the way a peer connection does.
async fn send_part(
    target: &Target,
    checkpoint_id: &str,
    part: &str,
    content: &[u8],
) -> Result<(), String> {
    let registry = &target.registry;
    let opened = registry
        .open_prepared_part(&params(checkpoint_id, part, content, 1), source_host())
        .await
        .map_err(|error| error.code)?;
    let Some(stream_id) = opened.stream_id else {
        return Ok(());
    };
    let root = registry.move_root().expect("a move root");
    let pending = registry.take_move_stream(&stream_id).expect("pending");
    let mut stream = registry
        .begin_move_stream(pending.clone(), root.clone())
        .await
        .map_err(|error| error.code)?;
    stream.writer.write(content).expect("write");
    stream.writer.finish().expect("verified");
    drop(stream.slot);
    registry
        .finish_move_part(&pending, root)
        .await
        .map_err(|error| error.code)
}

async fn send_prepared(target: &Target, checkpoint_id: &str, checkpoint: &Checkpoint) {
    send_part(target, checkpoint_id, "manifest", &checkpoint.manifest)
        .await
        .expect("manifest");
    for (part, content) in &checkpoint.parts {
        send_part(target, checkpoint_id, part, content)
            .await
            .expect("part");
    }
}

async fn complete(
    target: &Target,
    checkpoint_id: &str,
    checkpoint: &Checkpoint,
) -> Result<String, String> {
    target
        .registry
        .complete_preparation(
            HandoverPrepareCompleteParams {
                checkpoint_id: checkpoint_id.to_owned(),
                session_id: session(),
                source_host_id: source_host().host_id,
                manifest_digest: checkpoint.digest.clone(),
            },
            source_host(),
        )
        .await
        .map(|result| result.prepared_commit)
        .map_err(|error| error.code)
}

fn record(target: &Target) -> Option<CheckpointRecord> {
    Store::new(target.root.join("metadata.jsonl"))
        .load_checkpoints()
        .expect("checkpoints")
        .into_iter()
        .find(|record| record.session_id == SESSION && record.role == MoveRole::Target)
}

fn holds(target: &Target, commit: &str) -> bool {
    pohunek_test_support::git::command()
        .arg("-C")
        .arg(&target.repo)
        .args(["rev-list", "--objects", "--quiet", commit])
        .output()
        .expect("git runs")
        .status
        .success()
}

fn refs(target: &Target) -> String {
    let out = pohunek_test_support::git::command()
        .arg("-C")
        .arg(&target.repo)
        .args(["for-each-ref"])
        .output()
        .expect("git runs");
    String::from_utf8(out.stdout).expect("utf-8")
}

/// Drops every object nothing keeps.
fn collect(target: &Target) {
    for args in [
        &["gc", "--prune=now", "--quiet"][..],
        &["repack", "-a", "-d", "-q"],
    ] {
        let status = pohunek_test_support::git::command()
            .arg("-C")
            .arg(&target.repo)
            .args(args)
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?}");
    }
}

#[tokio::test]
async fn a_capture_sent_ahead_is_kept_and_shows_nowhere_and_a_newer_one_replaces_it() {
    let target = Target::new("prepared");
    let root = target.root.join("prepared");
    let before = refs(&target);
    let first = capture(&target, FIRST, 1);
    send_prepared(&target, FIRST, &first).await;

    let pending = record(&target).expect("recorded before it is whole");
    assert!(pending.complete.is_none());
    assert_eq!(
        pending.pending.map(|slot| slot.checkpoint_id).as_deref(),
        Some(FIRST)
    );
    let kept = complete(&target, FIRST, &first).await.expect("complete");
    // Asked again, the answer is the same.
    assert_eq!(complete(&target, FIRST, &first).await, Ok(kept.clone()));

    let held = record(&target).expect("record");
    assert!(held.pending.is_none());
    assert_eq!(
        held.complete.and_then(|slot| slot.prepared_commit).as_ref(),
        Some(&kept)
    );
    collect(&target);
    assert!(holds(&target, &kept));
    assert_eq!(refs(&target), before);
    target
        .registry
        .inspect(&session())
        .await
        .expect_err("no session appears");
    assert!(!root.join(FIRST).join("bundle").exists());
    assert!(root.join(FIRST).join("conversation-0").exists());

    let second = capture(&target, SECOND, 1);
    send_prepared(&target, SECOND, &second).await;
    let newer = complete(&target, SECOND, &second).await.expect("complete");

    collect(&target);
    assert!(holds(&target, &newer));
    assert!(!holds(&target, &kept), "the replaced one is still kept");
    assert!(!root.join(FIRST).exists());

    assert_eq!(
        target
            .registry
            .drop_preparation(&session(), &source_host())
            .await
            .map_err(|error| error.code),
        Ok(true)
    );
    collect(&target);
    assert!(!holds(&target, &newer));
    assert!(!root.join(SECOND).exists());
    assert_eq!(record(&target), None);
}

#[tokio::test]
async fn a_preparation_is_refused_by_a_host_that_has_the_session() {
    let target = Target::new("prepared-refused");
    let moved = capture(&target, "01MOVE000000000000000001", 0);
    send(&target, "01MOVE000000000000000001", &moved).await;
    let first = capture(&target, FIRST, 1);

    // While the session is arriving.
    assert_eq!(
        send_part(&target, FIRST, "manifest", &first.manifest).await,
        Err("prepare_refused".to_owned())
    );
    stage(&target, "01MOVE000000000000000001", &moved.digest)
        .await
        .expect("stage");
    commit(&target, "01MOVE000000000000000001", &moved.digest)
        .await
        .expect("commit");

    // Once it is here.
    assert_eq!(
        send_part(&target, FIRST, "manifest", &first.manifest).await,
        Err("prepare_refused".to_owned())
    );
    assert_eq!(record(&target), None);
}

#[tokio::test]
async fn a_part_of_a_replaced_preparation_is_not_taken() {
    let target = Target::new("prepared-replaced");
    let first = capture(&target, FIRST, 1);
    send_part(&target, FIRST, "manifest", &first.manifest)
        .await
        .expect("manifest");
    let second = capture(&target, SECOND, 1);
    send_part(&target, SECOND, "manifest", &second.manifest)
        .await
        .expect("manifest");

    let (part, content) = &first.parts[0];
    assert_eq!(
        send_part(&target, FIRST, part, content).await,
        Err("prepare_superseded".to_owned())
    );
    assert_eq!(
        complete(&target, FIRST, &first).await,
        Err("prepare_superseded".to_owned())
    );
    assert!(!target.root.join("prepared").join(FIRST).exists());
}

#[tokio::test]
async fn a_linked_capture_keeps_its_chain_until_a_full_one_replaces_it() {
    let target = Target::new("prepared-chain");
    let first = capture(&target, FIRST, 1);
    send_prepared(&target, FIRST, &first).await;
    let base = complete(&target, FIRST, &first).await.expect("complete");
    let linked = capture_again(&target, FIRST, SECOND, &base);
    send_prepared(&target, SECOND, &linked).await;
    let tip = complete(&target, SECOND, &linked).await.expect("complete");

    collect(&target);
    assert!(holds(&target, &base) && holds(&target, &tip));
    let kept = record(&target).and_then(|record| record.complete);
    assert_eq!(
        kept.map(|slot| slot.kept),
        Some(vec![SECOND.to_owned(), FIRST.to_owned()])
    );

    let full = capture(&target, "01CHECKPOINT0000000000003", 1);
    send_prepared(&target, "01CHECKPOINT0000000000003", &full).await;
    complete(&target, "01CHECKPOINT0000000000003", &full)
        .await
        .expect("complete");

    collect(&target);
    assert!(!holds(&target, &base) && !holds(&target, &tip));
    let kept = record(&target).and_then(|record| record.complete);
    assert_eq!(
        kept.map(|slot| slot.kept),
        Some(vec!["01CHECKPOINT0000000000003".to_owned()])
    );
}

/// A newer manifest and the completion of the older one wait for the same
/// session at once: both are answered.
#[tokio::test]
async fn a_newer_preparation_and_the_completion_of_the_older_one_do_not_block_each_other() {
    let target = std::sync::Arc::new(Target::new("prepared-race"));
    let first = std::sync::Arc::new(capture(&target, FIRST, 1));
    send_prepared(&target, FIRST, &first).await;
    let second = capture(&target, SECOND, 1);

    let held = target.registry.lock_lifecycle(&session()).await;
    let (registry, manifest) = (target.registry.clone(), second.manifest.clone());
    let opened = tokio::spawn(async move {
        registry
            .open_prepared_part(&params(SECOND, "manifest", &manifest, 1), source_host())
            .await
            .map(drop)
            .map_err(|error| error.code)
    });
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    let (other, older) = (
        std::sync::Arc::clone(&target),
        std::sync::Arc::clone(&first),
    );
    let completed = tokio::spawn(async move { complete(&other, FIRST, &older).await });
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    drop(held);

    assert_eq!(opened.await.expect("task"), Ok(()));
    assert_eq!(
        completed.await.expect("task"),
        Err("prepare_superseded".to_owned())
    );
}

/// Says the agent of `host` is in a turn.
async fn busy(host: &Target) {
    host.registry
        .inner
        .sessions
        .write()
        .await
        .get_mut(&session())
        .expect("a session")
        .info
        .activity = Some(protocol::AgentActivity::Working);
}

/// A source with an idle session, a target that serves it, and a `send` entry
/// that prepares its repository when `prepare` says so.
async fn paired(
    tag: &str,
    prepare: bool,
    stop: &CancellationToken,
) -> (Target, Target, Preparer, String, u16) {
    let source = Target::configured(&format!("{tag}-source"), JSON_TRUST, |config| {
        config.move_limits.turn_settle = std::time::Duration::ZERO;
    });
    let target = Target::new(&format!("{tag}-target"));
    let (target_id, port) = serve(&target, stop).await;
    with_session(&source).await;
    idle(&source).await;
    let peers = driver(&source, &target_id, port).peers;
    if prepare {
        private(
            &source.root.join("move.toml"),
            &format!(
                "[[send]]\nhost_id = \"{target_id}\"\npeer = \"netbird:peer-b\"\n\
                 projects = [\"github.com/acme/app\"]\nprepare = [\"github.com/acme/app\"]\n"
            ),
        );
    }
    let preparer = Preparer::new(
        source.registry.clone(),
        peers,
        "h-a".to_owned(),
        &source.root,
    );
    (source, target, preparer, target_id, port)
}

fn held(host: &Target, role: MoveRole) -> Option<crate::store::CheckpointSlot> {
    Store::new(host.root.join("metadata.jsonl"))
        .load_checkpoints()
        .expect("checkpoints")
        .into_iter()
        .find(|record| record.role == role)
        .and_then(|record| {
            assert!(record.pending.is_none(), "a capture is left on its way");
            record.complete
        })
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_session_is_sent_ahead_once_and_a_later_turn_sends_what_changed() {
    let stop = CancellationToken::new();
    let (source, target, mut preparer, ..) = paired("turn-end", true, &stop).await;

    preparer.pass().await;

    let first = held(&source, MoveRole::Source).expect("prepared");
    let there = held(&target, MoveRole::Target).expect("received");
    assert_eq!(first.checkpoint_id, there.checkpoint_id);
    assert_eq!(first.prepared_commit, there.prepared_commit);
    let commit = first.prepared_commit.clone().expect("a commit");
    collect(&source);
    collect(&target);
    assert!(holds(&source, &commit) && holds(&target, &commit));
    target
        .registry
        .inspect(&session())
        .await
        .expect_err("no session appears there");
    assert!(!source
        .root
        .join("prepared")
        .join(&first.checkpoint_id)
        .exists());

    let shown = source
        .registry
        .inspect(&session())
        .await
        .expect("session")
        .preparation
        .expect("shown to the person");
    assert_eq!(shown.peer.peer_id, "peer-b");
    assert_eq!(
        shown.prepared_at.as_deref(),
        Some(first.captured_at.as_str())
    );
    assert_eq!(shown.paused, None);

    // The same idle period owes nothing more.
    preparer.pass().await;
    assert_eq!(held(&source, MoveRole::Source), Some(first.clone()));

    // A turn ran in between, so the session is looked at again.
    let worktree = source
        .registry
        .inspect(&session())
        .await
        .expect("session")
        .cwd;
    fs::write(Path::new(&worktree).join("later.txt"), "a later turn\n").expect("write");
    busy(&source).await;
    preparer.pass().await;
    idle(&source).await;
    preparer.pass().await;

    let second = held(&source, MoveRole::Source).expect("prepared");
    assert_ne!(second.checkpoint_id, first.checkpoint_id);
    assert_eq!(
        second.kept,
        vec![second.checkpoint_id.clone(), first.checkpoint_id.clone()],
        "the later capture builds on the first"
    );
    // A whole turn between two looks counts too.
    source.registry.turn_events().note_activity(
        &session(),
        TurnActivity {
            owner: TurnOwner { entry: 1, agent: 1 },
            previous: Some(protocol::AgentActivity::Idle),
            next: protocol::AgentActivity::Working,
            metadata: &std::collections::BTreeMap::new(),
            detector_observed: false,
            error: None,
        },
    );
    fs::write(Path::new(&worktree).join("later.txt"), "a third turn\n").expect("write");
    preparer.pass().await;
    let third = held(&source, MoveRole::Source).expect("prepared");
    assert_ne!(third.checkpoint_id, second.checkpoint_id);
    // Only what the target may still hold is traced.
    assert_eq!(traced(&source), vec![third.checkpoint_id.clone()]);

    source.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

/// The parents of the work tree commit the move `move_id` brought to `host`,
/// which no ref names once it is imported.
fn parents_of_arrived(host: &Target, move_id: &str) -> String {
    let git = |args: &[&str]| {
        let out = pohunek_test_support::git::command()
            .arg("-C")
            .arg(&host.repo)
            .args(args)
            .output()
            .expect("git runs");
        String::from_utf8(out.stdout).expect("utf-8")
    };
    let message = format!("pohunek move: work tree {move_id}");
    git(&["fsck", "--unreachable", "--no-reflogs"])
        .lines()
        .filter_map(|line| line.strip_prefix("unreachable commit "))
        .find(|commit| git(&["log", "--format=%s", "-n1", commit]).trim() == message)
        .map(|commit| git(&["log", "--format=%P", "-n1", commit]))
        .expect("the arrived commit")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_builds_on_what_was_sent_ahead_and_both_hosts_release_it() {
    let stop = CancellationToken::new();
    let (source, target, mut preparer, target_id, port) = paired("moved", true, &stop).await;
    preparer.pass().await;
    let sent = held(&source, MoveRole::Source)
        .and_then(|slot| slot.prepared_commit)
        .expect("prepared");
    let worktree = source
        .registry
        .inspect(&session())
        .await
        .expect("session")
        .cwd;
    fs::write(Path::new(&worktree).join("later.txt"), "after it\n").expect("write");

    let driving = driver(&source, &target_id, port);
    let moved = driving
        .move_session(session(), &target_id, false, owner(false, false))
        .await
        .expect("move")
        .move_id
        .expect("a move");
    driving.sessions.wait_for_driver(&moved).await;

    assert_eq!(ended(&source, &moved).await, protocol::MoveStep::Away);
    assert!(
        parents_of_arrived(&target, &moved).contains(&sent),
        "the capture of the move builds on the one sent ahead"
    );
    let arrived = target
        .registry
        .inspect(&session())
        .await
        .expect("session")
        .cwd;
    assert_eq!(
        fs::read_to_string(Path::new(&arrived).join("later.txt")).expect("arrived"),
        "after it\n"
    );
    assert_eq!(held(&target, MoveRole::Target), None);
    preparer.pass().await;
    assert_eq!(held(&source, MoveRole::Source), None);
    collect(&source);
    assert!(!holds(&source, &sent), "the source still keeps it");

    target.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_sent_ahead_unless_the_entry_prepares_the_repository() {
    let stop = CancellationToken::new();
    let (source, target, mut preparer, ..) = paired("unprepared", false, &stop).await;

    preparer.pass().await;

    assert_eq!(held(&source, MoveRole::Source), None);
    assert_eq!(held(&target, MoveRole::Target), None);
    source.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

/// What runs in a sandbox stays on its host, also ahead of any move.
#[tokio::test(flavor = "multi_thread")]
async fn a_sandboxed_session_is_not_sent_ahead() {
    let stop = CancellationToken::new();
    let (source, target, mut preparer, ..) = paired("sandboxed", true, &stop).await;
    sandboxed(&source).await;

    preparer.pass().await;

    assert_eq!(held(&source, MoveRole::Source), None);
    assert_eq!(held(&target, MoveRole::Target), None);
    assert!(running(&source).await, "the agent goes on");
    source.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

/// A session that never moved has no epoch yet, and a host that gave a session
/// away takes it from the owner at that epoch.
#[tokio::test]
async fn a_first_preparation_and_one_from_the_next_owner_are_taken() {
    let target = Target::new("prepared-epochs");
    let fresh = capture(&target, FIRST, 0);
    assert_eq!(
        target
            .registry
            .open_prepared_part(
                &params(FIRST, "manifest", &fresh.manifest, 0),
                source_host()
            )
            .await
            .map(drop)
            .map_err(|error| error.code),
        Ok(())
    );

    let moved = capture(&target, "01MOVE000000000000000001", 0);
    send(&target, "01MOVE000000000000000001", &moved).await;
    stage(&target, "01MOVE000000000000000001", &moved.digest)
        .await
        .expect("stage");
    commit(&target, "01MOVE000000000000000001", &moved.digest)
        .await
        .expect("commit");
    target
        .registry
        .inner
        .sessions
        .write()
        .await
        .get_mut(&session())
        .expect("a session")
        .custody
        .as_mut()
        .expect("custody")
        .state = protocol::CustodyState::Away;

    let back = capture(&target, SECOND, 1);
    send_part(&target, SECOND, "manifest", &back.manifest)
        .await
        .expect("the next owner is at the same epoch");
}

/// Switching preparation off drops what both hosts hold of it.
#[tokio::test(flavor = "multi_thread")]
async fn switching_preparation_off_drops_what_both_hosts_hold() {
    let stop = CancellationToken::new();
    let (source, target, mut preparer, target_id, _port) = paired("opted-out", true, &stop).await;
    preparer.pass().await;
    assert!(held(&target, MoveRole::Target).is_some());

    private(
        &source.root.join("move.toml"),
        &format!(
            "[[send]]\nhost_id = \"{target_id}\"\npeer = \"netbird:peer-b\"\n\
             projects = [\"github.com/acme/app\"]\n"
        ),
    );
    preparer.pass().await;

    assert_eq!(held(&target, MoveRole::Target), None);
    assert_eq!(held(&source, MoveRole::Source), None);
    source.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_target_drops_what_grew_too_old_and_what_no_record_names() {
    let stop = CancellationToken::new();
    let (source, target, mut preparer, ..) = paired("expired", true, &stop).await;
    preparer.pass().await;
    let slot = held(&target, MoveRole::Target).expect("received");
    let commit = slot.prepared_commit.expect("a commit");
    let left = target
        .root
        .join("prepared")
        .join("01LEFTBEHIND000000000000");
    fs::create_dir_all(&left).expect("a directory a crash left");
    let store = Store::new(target.root.join("metadata.jsonl"));
    let mut record = store.load_checkpoints().expect("checkpoints").remove(0);
    record.updated_at = "2000-01-01T00:00:00Z".to_owned();
    let _ = store.record_checkpoint(&record).expect("aged");
    // Another session's record, whose repository is gone.
    "s-01SESSION00000000000000002".clone_into(&mut record.session_id);
    if let Some(slot) = record.complete.as_mut() {
        "01CHECKPOINTGONE00000000".clone_into(&mut slot.checkpoint_id);
        slot.kept_in = Some("/nonexistent/repository".to_owned());
    }
    let _ = store.record_checkpoint(&record).expect("a second");

    target
        .registry
        .release_obsolete_preparations()
        .await
        .expect("tidy");

    assert_eq!(store.load_checkpoints().expect("checkpoints"), Vec::new());
    assert!(!left.exists());
    collect(&target);
    assert!(!holds(&target, &commit));
    source.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

/// A target at its limit takes nothing more, and the source says why it waits.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_target_pauses_the_preparation() {
    let stop = CancellationToken::new();
    let source = Target::configured("limit-source", JSON_TRUST, |config| {
        config.move_limits.turn_settle = std::time::Duration::ZERO;
    });
    let target = Target::configured("limit-target", JSON_TRUST, |config| {
        config.move_limits.max_prepared_bytes = 1;
    });
    let (target_id, port) = serve(&target, &stop).await;
    with_session(&source).await;
    idle(&source).await;
    let peers = driver(&source, &target_id, port).peers;
    private(
        &source.root.join("move.toml"),
        &format!(
            "[[send]]\nhost_id = \"{target_id}\"\npeer = \"netbird:peer-b\"\n\
             projects = [\"github.com/acme/app\"]\nprepare = [\"github.com/acme/app\"]\n"
        ),
    );
    let mut preparer = Preparer::new(
        source.registry.clone(),
        peers,
        "h-a".to_owned(),
        &source.root,
    );

    preparer.pass().await;

    let record = Store::new(source.root.join("metadata.jsonl"))
        .load_checkpoints()
        .expect("checkpoints")
        .remove(0);
    assert_eq!(record.paused.as_deref(), Some("limit"));
    let shown = source
        .registry
        .inspect(&session())
        .await
        .expect("session")
        .preparation
        .expect("shown to the person");
    assert_eq!(
        (shown.prepared_at, shown.paused.as_deref()),
        (None, Some("limit"))
    );
    assert_eq!((record.pending, record.complete), (None, None));
    assert_eq!(
        record.sent,
        Vec::new(),
        "nothing the target was asked to keep"
    );
    assert_eq!(held(&target, MoveRole::Target), None);
    source.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

/// The checkpoints `host` traces as sent.
fn traced(host: &Target) -> Vec<String> {
    Store::new(host.root.join("metadata.jsonl"))
        .load_checkpoints()
        .expect("checkpoints")
        .into_iter()
        .filter(|record| record.role == MoveRole::Source)
        .flat_map(|record| record.sent)
        .map(|sent| sent.checkpoint_id)
        .collect()
}

/// A target that does not answer may still hold the capture, so the source
/// keeps the trace of it for as long as it has the session.
#[tokio::test(flavor = "multi_thread")]
async fn a_silent_target_leaves_a_trace_that_lasts_as_long_as_the_session() {
    let stop = CancellationToken::new();
    let serving = CancellationToken::new();
    let (source, _target, mut preparer, target_id, _port) = paired("silent", true, &serving).await;
    preparer.pass().await;
    let slot = held(&source, MoveRole::Source).expect("prepared");
    let commit = slot.prepared_commit.clone().expect("a commit");
    serving.cancel();
    private(
        &source.root.join("move.toml"),
        &format!(
            "[[send]]\nhost_id = \"{target_id}\"\npeer = \"netbird:peer-b\"\n\
             projects = [\"github.com/acme/app\"]\n"
        ),
    );

    preparer.pass().await;
    assert_eq!(held(&source, MoveRole::Source), Some(slot.clone()));

    let store = Store::new(source.root.join("metadata.jsonl"));
    let mut record = store.load_checkpoints().expect("checkpoints").remove(0);
    record.updated_at = "2000-01-01T00:00:00Z".to_owned();
    let _ = store.record_checkpoint(&record).expect("aged");
    preparer.pass().await;

    assert_eq!(held(&source, MoveRole::Source), None);
    assert_eq!(traced(&source), vec![slot.checkpoint_id.clone()]);
    collect(&source);
    assert!(!holds(&source, &commit), "the expired capture stays kept");
    let shown = source.registry.inspect(&session()).await.expect("session");
    assert_eq!(shown.preparation, None);

    source.registry.stop(&session()).await.expect("stop");
    source.registry.remove(&session()).await.expect("remove");
    preparer.pass().await;
    assert_eq!(traced(&source), Vec::<String>::new());
    stop.cancel();
}

/// The host `source` traces its capture to, and the checkpoint.
fn sent_to(source: &Target) -> (protocol::HostRef, String) {
    let record = Store::new(source.root.join("metadata.jsonl"))
        .load_checkpoints()
        .expect("checkpoints")
        .remove(0);
    (record.peer.clone(), record.sent[0].checkpoint_id.clone())
}

/// The epoch a take-over of what `source` sent starts at: one above the
/// capture.
fn taken_epoch(source: &Target) -> u64 {
    Store::new(source.root.join("metadata.jsonl"))
        .load_checkpoints()
        .expect("checkpoints")
        .remove(0)
        .complete
        .expect("a capture")
        .epoch
        + 1
}

/// The claim `peer` makes on `source` after it started from `checkpoint_id`.
async fn claim(
    source: &Target,
    peer: &protocol::HostRef,
    checkpoint_id: &str,
    epoch: u64,
) -> Result<protocol::SupersedeEffect, String> {
    source
        .registry
        .supersede_from_peer(
            &session(),
            "01TAKEOVER000000000000001",
            OwnerClaim {
                epoch,
                owner: peer.clone(),
            },
            peer.clone(),
            "h-a",
            Some(checkpoint_id),
        )
        .await
        .map(|answer| answer.effect)
        .map_err(|error| error.code)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_take_over_of_a_sent_capture_supersedes_the_copy_and_keeps_what_it_holds() {
    let stop = CancellationToken::new();
    let (source, _target, mut preparer, ..) = paired("claimed", true, &stop).await;
    preparer.pass().await;
    let (peer, checkpoint_id) = sent_to(&source);
    let epoch = taken_epoch(&source);
    let worktree = source
        .registry
        .inspect(&session())
        .await
        .expect("session")
        .cwd;
    let later = Path::new(&worktree).join("later.txt");
    fs::write(&later, "after the capture\n").expect("write");

    // Only the traced host, and only for a capture it was sent.
    assert_eq!(
        claim(&source, &peer, "01NEVERSENT00000000000001", epoch).await,
        Err("move_peer_not_allowed".to_owned())
    );
    let mut other = peer.clone();
    other.host_id = "h-other".to_owned();
    assert_eq!(
        claim(&source, &other, &checkpoint_id, epoch).await,
        Err("move_peer_not_allowed".to_owned())
    );

    assert_eq!(
        claim(&source, &peer, &checkpoint_id, epoch).await,
        Ok(protocol::SupersedeEffect::Superseded)
    );
    // Told again, the claim changes nothing.
    claim(&source, &peer, &checkpoint_id, epoch)
        .await
        .expect("repeated");

    let superseded = source.registry.inspect(&session()).await.expect("session");
    let custody = superseded.custody.expect("custody");
    assert_eq!(custody.state, protocol::CustodyState::Superseded);
    assert_eq!(custody.epoch, epoch);
    assert_eq!(custody.move_step, Some(protocol::MoveStep::NeedsAttention));
    assert_eq!(
        custody.reason.as_deref(),
        Some(protocol::MOVE_NEWER_WORK_HERE)
    );
    assert_ne!(superseded.state, protocol::SessionState::Running);
    assert_eq!(
        fs::read_to_string(&later).expect("kept"),
        "after the capture\n"
    );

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
        .expect("take back")
        .session;
    let custody = taken.custody.expect("custody");
    assert_eq!(custody.state, protocol::CustodyState::Owner);
    assert_eq!(custody.epoch, epoch + 1);
    let owed = source.registry.pending_notices().await.expect("notices");
    // The host that took it over is owed the word, with the others it knows.
    assert!(owed.iter().any(|notice| notice.peer == peer), "{owed:?}");
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_take_over_of_an_unchanged_session_asks_for_nobody() {
    let stop = CancellationToken::new();
    let (source, _target, mut preparer, ..) = paired("unchanged", true, &stop).await;
    preparer.pass().await;
    let (peer, checkpoint_id) = sent_to(&source);
    let epoch = taken_epoch(&source);

    assert_eq!(
        claim(&source, &peer, &checkpoint_id, epoch).await,
        Ok(protocol::SupersedeEffect::Superseded)
    );

    let custody = source
        .registry
        .inspect(&session())
        .await
        .expect("session")
        .custody
        .expect("custody");
    assert_eq!(custody.move_step, Some(protocol::MoveStep::Away));
    assert_eq!(custody.reason, None);
    stop.cancel();
}

/// Only what a conversation gained travels again.
#[tokio::test]
async fn a_later_capture_sends_only_what_the_conversation_gained() {
    let target = Target::new("prepared-conversation");
    let first = capture(&target, FIRST, 1);
    send_prepared(&target, FIRST, &first).await;
    let base = complete(&target, FIRST, &first).await.expect("complete");
    let held = &first.parts[1].1;
    let conversation = target.root.join(format!(
        "source-{FIRST}/config-home/sessions/anywhere/{REFERENCE}.jsonl"
    ));
    let mut grown = fs::read(&conversation).expect("conversation");
    grown.extend_from_slice(b"{\"turn\":2}\n");
    fs::write(&conversation, &grown).expect("grow");

    let second = capture_again(&target, FIRST, SECOND, &base);
    send_part(&target, SECOND, "manifest", &second.manifest)
        .await
        .expect("manifest");
    let (part, content) = &second.parts[1];
    let opened = target
        .registry
        .open_prepared_part(&params(SECOND, part, content, 1), source_host())
        .await
        .expect("open");

    assert_eq!(part, "conversation-0");
    assert_eq!(opened.received, held.len() as u64);
}
