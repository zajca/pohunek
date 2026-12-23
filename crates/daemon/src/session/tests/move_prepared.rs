//! `handover.prepare` and `handover.prepare_complete` on a target: a capture
//! arrives ahead of any move and changes nothing a person sees.

// Rust guideline compliant 2026-12-23

use super::move_import::{
    capture, capture_again, commit, send, session, source_host, stage, Checkpoint, SESSION,
};
use super::move_preflight::Target;
use crate::checkpoint::sha256_hex;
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
