//! Menu termination through the attach loop: stop, remove, and the settlement
//! of a task whose stream closed while it ran.
//!
//! A submodule of the `attach` test module, so every helper of the attach tests
//! stays reachable through `super`.

// Rust guideline compliant 2026-12-14

use super::*;

#[tokio::test]
async fn successful_remove_ends_the_attach_as_removed() {
    let mut menu_task = Some(placeholder_menu_task(
        FIRST_MENU_GENERATION,
        MenuTaskAction::Remove,
    ));
    let mut menu_state = Some(MenuState::open_root());
    let target: Target = "host-a/s-42".parse().expect("target");

    let end = handle_menu_task_result(
        Some(MenuTaskResult {
            generation: FIRST_MENU_GENERATION,
            action: MenuTaskAction::Remove,
            outcome: Ok(removed_outcome()),
        }),
        &target,
        &mut menu_task,
        &mut menu_state,
        &mut None,
        &mut None,
        &mut Vec::new(),
    )
    .await
    .expect("handle task result");

    assert_eq!(
        end,
        Some(AttachStreamEnd::SessionRemoved {
            worktrees_failed: 2
        })
    );
}

#[tokio::test]
async fn failed_remove_is_shown_in_the_dialog_and_keeps_the_attach() {
    let mut menu_task = Some(placeholder_menu_task(
        FIRST_MENU_GENERATION,
        MenuTaskAction::Remove,
    ));
    let mut menu_state = Some(MenuState::Busy {
        label: "Terminating and deleting session".to_owned(),
    });
    let target: Target = "host-a/s-42".parse().expect("target");

    let end = handle_menu_task_result(
        Some(MenuTaskResult {
            generation: FIRST_MENU_GENERATION,
            action: MenuTaskAction::Remove,
            outcome: Err("unconfirmed cleanup".to_owned()),
        }),
        &target,
        &mut menu_task,
        &mut menu_state,
        &mut None,
        &mut None,
        &mut Vec::new(),
    )
    .await
    .expect("handle task result");

    assert_eq!(end, None);
    assert_eq!(
        menu_state,
        Some(MenuState::Result {
            message: "Error: unconfirmed cleanup".to_owned()
        })
    );
}

#[tokio::test]
async fn stream_close_during_remove_settles_to_removed_instead_of_reconnecting() {
    let mut menu = MenuRuntime::new(true);
    menu.task = Some(MenuTask {
        generation: FIRST_MENU_GENERATION,
        action: MenuTaskAction::Remove,
        handle: tokio::spawn(async { Ok(removed_outcome()) }),
    });
    let target: Target = "host-a/s-42".parse().expect("target");

    let end = settle_stream_close(
        AttachStreamEnd::StreamClosed,
        &target,
        &mut menu,
        &mut None,
        &mut None,
        &mut Vec::new(),
    )
    .await
    .expect("settle");

    assert_eq!(
        end,
        AttachStreamEnd::SessionRemoved {
            worktrees_failed: 2
        }
    );
}

#[tokio::test]
async fn stream_close_during_a_failed_remove_reports_the_failure() {
    let mut menu = MenuRuntime::new(true);
    menu.task = Some(MenuTask {
        generation: FIRST_MENU_GENERATION,
        action: MenuTaskAction::Remove,
        handle: tokio::spawn(async { Err("cleanup unconfirmed".to_owned()) }),
    });
    let target: Target = "host-a/s-42".parse().expect("target");

    let err = settle_stream_close(
        AttachStreamEnd::StreamClosed,
        &target,
        &mut menu,
        &mut None,
        &mut None,
        &mut Vec::new(),
    )
    .await
    .expect_err("a failed termination must not look like an ordinary close");

    let text = err.to_string();
    assert!(
        text.contains("remove failed") && text.contains("cleanup unconfirmed"),
        "{text}"
    );
    assert!(menu.task.is_none());
}

#[tokio::test]
async fn stream_close_without_a_terminating_task_stays_a_stream_loss() {
    let mut menu = MenuRuntime::new(true);
    let target: Target = "host-a/s-42".parse().expect("target");

    let end = settle_stream_close(
        AttachStreamEnd::StreamClosed,
        &target,
        &mut menu,
        &mut None,
        &mut None,
        &mut Vec::new(),
    )
    .await
    .expect("settle");

    assert_eq!(end, AttachStreamEnd::StreamClosed);
}

#[tokio::test]
async fn menu_task_result_from_abandoned_generation_resolves_reopened_busy() {
    let old_generation = FIRST_MENU_GENERATION;
    let mut menu_task = Some(placeholder_menu_task(
        old_generation,
        MenuTaskAction::NewSession,
    ));
    let mut menu_state = Some(MenuState::Busy {
        label: "Starting session".to_owned(),
    });
    let mut modal = None;
    let mut terminal = None;
    let mut stdout = Vec::new();
    let target: Target = "host-a/s-42".parse().expect("target");

    let end = handle_menu_task_result(
        Some(MenuTaskResult {
            generation: old_generation,
            action: MenuTaskAction::NewSession,
            outcome: Ok(MenuOutcome::NewSession {
                id: "s-created".to_owned(),
                notice: None,
            }),
        }),
        &target,
        &mut menu_task,
        &mut menu_state,
        &mut modal,
        &mut terminal,
        &mut stdout,
    )
    .await
    .expect("handle task result");

    assert_eq!(end, None);
    assert_eq!(
        menu_state,
        Some(MenuState::Result {
            message: "New session created: s-created".to_owned()
        })
    );
    assert!(
        menu_task.is_none(),
        "completed menu task must clear the slot"
    );
}

#[tokio::test]
async fn closed_menu_task_failure_keeps_modal_closed_and_clears_task() {
    let generation = FIRST_MENU_GENERATION;
    let mut menu_task = Some(placeholder_menu_task(generation, MenuTaskAction::Rename));
    let mut menu_state = Some(MenuState::Closed);
    let mut modal = None;
    let mut terminal = None;
    let mut stdout = Vec::new();
    let target: Target = "host-a/s-42".parse().expect("target");

    let end = handle_menu_task_result(
        Some(MenuTaskResult {
            generation,
            action: MenuTaskAction::Rename,
            outcome: Err("rename failed".to_owned()),
        }),
        &target,
        &mut menu_task,
        &mut menu_state,
        &mut modal,
        &mut terminal,
        &mut stdout,
    )
    .await
    .expect("handle task result");

    assert_eq!(end, None);
    assert_eq!(menu_state, Some(MenuState::Closed));
    assert!(
        menu_task.is_none(),
        "failed abandoned task must clear the slot"
    );
}

#[tokio::test]
async fn dismissed_termination_failure_is_shown_again_in_the_dialog() {
    for action in [MenuTaskAction::Kill, MenuTaskAction::Remove] {
        let mut menu_task = Some(placeholder_menu_task(FIRST_MENU_GENERATION, action));
        let mut menu_state = Some(MenuState::Closed);
        let target: Target = "host-a/s-42".parse().expect("target");

        let end = handle_menu_task_result(
            Some(MenuTaskResult {
                generation: FIRST_MENU_GENERATION,
                action,
                outcome: Err("refused".to_owned()),
            }),
            &target,
            &mut menu_task,
            &mut menu_state,
            &mut None,
            &mut None,
            &mut Vec::new(),
        )
        .await
        .expect("handle task result");

        assert_eq!(end, None);
        assert_eq!(
            menu_state,
            Some(MenuState::Result {
                message: "Error: refused".to_owned()
            }),
            "{action:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn stream_close_with_an_unanswered_remove_reports_the_unknown_outcome() {
    let mut menu = MenuRuntime::new(true);
    menu.task = Some(MenuTask {
        generation: FIRST_MENU_GENERATION,
        action: MenuTaskAction::Remove,
        handle: tokio::spawn(std::future::pending()),
    });
    let target: Target = "host-a/s-42".parse().expect("target");

    let err = settle_stream_close(
        AttachStreamEnd::StreamClosed,
        &target,
        &mut menu,
        &mut None,
        &mut None,
        &mut Vec::new(),
    )
    .await
    .expect_err("an unanswered remove must not look like an ordinary close");

    let text = err.to_string();
    assert!(
        text.contains("remove failed") && text.contains("no reply"),
        "{text}"
    );
    assert!(menu.task.is_none());
}

#[tokio::test]
async fn menu_task_result_surfaces_when_modal_is_open_but_not_busy() {
    let generation = FIRST_MENU_GENERATION;
    let mut menu_task = Some(placeholder_menu_task(generation, MenuTaskAction::Rename));
    let mut menu_state = Some(MenuState::open_root());
    let mut modal = None;
    let mut terminal = None;
    let mut stdout = Vec::new();
    let target: Target = "host-a/s-42".parse().expect("target");

    let end = handle_menu_task_result(
        Some(MenuTaskResult {
            generation,
            action: MenuTaskAction::Rename,
            outcome: Ok(MenuOutcome::Renamed {
                name: Some("renamed".to_owned()),
            }),
        }),
        &target,
        &mut menu_task,
        &mut menu_state,
        &mut modal,
        &mut terminal,
        &mut stdout,
    )
    .await
    .expect("handle task result");

    assert_eq!(end, None);
    assert_eq!(
        menu_state,
        Some(MenuState::Result {
            message: "Session renamed: renamed".to_owned()
        })
    );
    assert!(
        menu_task.is_none(),
        "completed menu task must clear the slot"
    );
}
