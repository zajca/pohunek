//! `post-create` of a moved session: run on the target for a worktree the move
//! made, before the agent starts, and by the rules of a normal create.

// Rust guideline compliant 2026-06-26

use protocol::MoveStep;
use tokio_util::sync::CancellationToken;

use super::move_drive::{driver, ended, owner, serve, session, with_session};
use super::move_import::{
    capture_with, commit, record_of, send, stage, started, REFERENCE, SESSION,
};
use super::move_preflight::Target;
use super::*;
use crate::store::{PostCreate, Store};

/// How often the host hook of `host` ran.
fn prepared(host: &Target) -> usize {
    fs::read_to_string(host.root.join("prepared")).map_or(0, |runs| runs.lines().count())
}

fn launched(host: &Target) -> usize {
    fs::read_to_string(host.root.join("resumed")).map_or(0, |runs| runs.lines().count())
}

/// Moves the ended session of `source` to `target` and returns the move.
pub(super) async fn move_over(
    source: &Target,
    target: &Target,
    stop: &CancellationToken,
) -> String {
    let (target_id, port) = serve(target, stop).await;
    with_session(source).await;
    source.registry.stop(&session()).await.expect("stop");
    let moved = driver(source, &target_id, port)
        .move_session(session(), &target_id, false, owner(false, false))
        .await
        .expect("move")
        .move_id
        .expect("a move");
    assert_eq!(ended(source, &moved).await, MoveStep::Away);
    moved
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_worktree_runs_post_create_before_the_agent_starts() {
    let source = Target::new("hook-new-source");
    let target = Target::with_host_post_create("hook-new-target", false);
    let stop = CancellationToken::new();
    let moved = move_over(&source, &target, &stop).await;
    assert_eq!(started(&target, &moved).await, MoveStep::Running);

    assert_eq!(prepared(&target), 1);
    assert_eq!(
        record_of(&target, &moved).post_create,
        Some(PostCreate::Done)
    );
    wait_for_file_contains(&target.root.join("resumed"), REFERENCE).await;
    target.registry.stop(&session()).await.expect("stop");
    // A resume later runs no hook again.
    target.registry.resume(&session()).await.expect("resume");
    assert_eq!(prepared(&target), 1);
    target.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_kept_worktree_is_not_prepared_again() {
    let source = Target::with_host_post_create("hook-kept-source", false);
    let target = Target::new("hook-kept-target");
    let stop = CancellationToken::new();
    let outward = move_over(&source, &target, &stop).await;
    // Once for the worktree the earlier move made here.
    assert_eq!(prepared(&source), 1);
    assert_eq!(started(&target, &outward).await, MoveStep::Running);
    target.registry.stop(&session()).await.expect("stop");

    let (source_id, source_port) = serve(&source, &stop).await;
    let target_id = "h-b".to_owned();
    source.admit(&target_id);
    let mut homeward = driver(&target, &source_id, source_port);
    homeward.host_id = target_id;
    let back = homeward
        .move_session(session(), &source_id, false, owner(false, false))
        .await
        .expect("move back")
        .move_id
        .expect("a move");
    assert_eq!(ended(&target, &back).await, MoveStep::Away);
    assert_eq!(started(&source, &back).await, MoveStep::Running);
    assert_eq!(prepared(&source), 1, "the kept worktree was prepared again");
    assert_eq!(record_of(&source, &back).post_create, None);
    source.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

/// The hook a moved session still owes does not run where a sandbox is now
/// required: it would run on the host.
#[tokio::test(flavor = "multi_thread")]
async fn an_owed_post_create_does_not_run_where_a_sandbox_is_now_required() {
    let source = Target::new("hook-sandbox-source");
    let target = Target::with_host_post_create("hook-sandbox-target", true);
    fs::write(target.root.join("fail"), "").expect("make the hook fail");
    let stop = CancellationToken::new();
    let moved = move_over(&source, &target, &stop).await;
    assert_eq!(started(&target, &moved).await, MoveStep::StartFailed);
    fs::remove_file(target.root.join("fail")).expect("mend the hook");
    super::move_preflight::require_sandbox(&target.repo);

    let refused = target
        .registry
        .resume(&session())
        .await
        .expect_err("nothing of it runs on the host");

    assert_eq!(refused.code, "sandbox_required", "{refused:?}");
    assert_eq!(prepared(&target), 1, "the hook did not run again");
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_required_post_create_that_fails_holds_the_agent_until_a_resume_runs_it() {
    let source = Target::new("hook-fail-source");
    let target = Target::with_host_post_create("hook-fail-target", true);
    fs::write(target.root.join("fail"), "").expect("make the hook fail");
    let stop = CancellationToken::new();
    let moved = move_over(&source, &target, &stop).await;

    assert_eq!(started(&target, &moved).await, MoveStep::StartFailed);
    let record = record_of(&target, &moved);
    assert_eq!(record.reason.as_deref(), Some("hook_required_failed"));
    assert_eq!(record.post_create, Some(PostCreate::Failed));
    assert_eq!(launched(&target), 0);
    let custody = Store::new(target.root.join("metadata.jsonl"))
        .load_session(SESSION)
        .expect("store")
        .and_then(|record| record.custody)
        .expect("custody");
    assert_eq!(custody.state, protocol::CustodyState::Owner);

    fs::remove_file(target.root.join("fail")).expect("mend the hook");
    target.registry.resume(&session()).await.expect("resume");
    assert_eq!(prepared(&target), 2);
    assert_eq!(started(&target, &moved).await, MoveStep::Running);
    let record = record_of(&target, &moved);
    assert_eq!(record.post_create, Some(PostCreate::Done));
    wait_for_file_contains(&target.root.join("resumed"), REFERENCE).await;
    // The first start that runs tells the agent, however late it comes.
    wait_for_file_contains(&target.root.join("typed"), "post-create hooks").await;
    target.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repository_post_create_the_target_has_not_allowed_does_not_run() {
    let target = Target::new("hook-off");
    let checkpoint = capture_with(
        &target,
        "move-0001",
        0,
        |worktree| {
            let hooks = worktree.join(".pohunek/hooks");
            fs::create_dir_all(&hooks).expect("hooks dir");
            write_executable(&hooks.join("post-create"), "#!/bin/sh\ntouch ran-here\n");
        },
        |_| {},
    );
    send(&target, "move-0001", &checkpoint).await;
    stage(&target, "move-0001", &checkpoint.digest)
        .await
        .expect("stage");
    commit(&target, "move-0001", &checkpoint.digest)
        .await
        .expect("commit");

    assert_eq!(started(&target, "move-0001").await, MoveStep::Running);
    let binding = Store::new(target.root.join("metadata.jsonl"))
        .find_worktree_for_session(SESSION)
        .expect("store")
        .expect("binding");
    assert!(binding.path.join(".pohunek/hooks/post-create").is_file());
    assert!(!binding.path.join("ran-here").exists(), "the script ran");
    wait_for_file_contains(&target.root.join("resumed"), REFERENCE).await;
    target.registry.stop(&session()).await.expect("stop");
}
