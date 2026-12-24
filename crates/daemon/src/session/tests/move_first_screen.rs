//! The start of a moved session ends with the first screen of its agent.

// Rust guideline compliant 2026-06-26

use std::time::Duration;

use protocol::MoveStep;
use tokio_util::sync::CancellationToken;

use super::move_drive::session;
use super::move_import::{record_of, started};
use super::move_post_create::move_over;
use super::move_preflight::Target;

/// Longer than any scenario runs: the screen ends the start, not the wait.
const UNHURRIED: Duration = Duration::from_secs(600);

/// Waits until the move reaches `step`.
async fn reaches(target: &Target, move_id: &str, step: MoveStep) {
    while record_of(target, move_id).step != step {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_moved_agent_that_asks_something_needs_attention_until_it_is_answered() {
    let source = Target::new("screen-ask-source");
    let target = Target::holding_its_screen("screen-ask-target", UNHURRIED);
    let stop = CancellationToken::new();
    let moved = move_over(&source, &target, &stop).await;
    reaches(&target, &moved, MoveStep::Starting).await;

    target.screen("ask").await;
    assert_eq!(started(&target, &moved).await, MoveStep::NeedsAttention);
    target.screen("ready").await;
    reaches(&target, &moved, MoveStep::Running).await;

    target.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_relaunch_after_an_unanswered_question_watches_its_own_screen() {
    let source = Target::new("screen-again-source");
    let target = Target::holding_its_screen("screen-again-target", UNHURRIED);
    let stop = CancellationToken::new();
    let moved = move_over(&source, &target, &stop).await;
    reaches(&target, &moved, MoveStep::Starting).await;
    target.screen("ask").await;
    assert_eq!(started(&target, &moved).await, MoveStep::NeedsAttention);
    target.registry.stop(&session()).await.expect("stop");
    assert_eq!(record_of(&target, &moved).step, MoveStep::NeedsAttention);

    target.registry.resume(&session()).await.expect("resume");
    reaches(&target, &moved, MoveStep::Starting).await;
    target.screen("ready").await;
    reaches(&target, &moved, MoveStep::Running).await;

    target.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_before_the_first_screen_is_not_a_failed_start() {
    let source = Target::new("screen-stop-source");
    let target = Target::holding_its_screen("screen-stop-target", UNHURRIED);
    let stop = CancellationToken::new();
    let moved = move_over(&source, &target, &stop).await;
    // Taken once the relaunched agent listens; it shows nothing for it.
    target.screen("wait").await;

    target.registry.stop(&session()).await.expect("stop");
    assert_eq!(started(&target, &moved).await, MoveStep::Running);
    assert_eq!(record_of(&target, &moved).reason, None);
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_moved_agent_that_ends_before_its_first_screen_did_not_start() {
    let source = Target::new("screen-exit-source");
    let target = Target::holding_its_screen("screen-exit-target", UNHURRIED);
    let stop = CancellationToken::new();
    let moved = move_over(&source, &target, &stop).await;
    reaches(&target, &moved, MoveStep::Starting).await;

    target.screen("exit").await;
    assert_eq!(started(&target, &moved).await, MoveStep::StartFailed);
    assert_eq!(
        record_of(&target, &moved).reason.as_deref(),
        Some("agent_exited")
    );
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_moved_agent_that_shows_nothing_counts_as_running_after_the_wait() {
    let source = Target::new("screen-silent-source");
    let target = Target::holding_its_screen("screen-silent-target", Duration::from_millis(300));
    let stop = CancellationToken::new();
    let moved = move_over(&source, &target, &stop).await;

    assert_eq!(started(&target, &moved).await, MoveStep::Running);
    // The wait ended the start: nothing was read off the silent terminal.
    let shown = target.registry.inspect(&session()).await.expect("inspect");
    assert_eq!(shown.activity, None);

    target.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}
