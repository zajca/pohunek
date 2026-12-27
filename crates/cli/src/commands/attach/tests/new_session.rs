//! The attach menu's `New session` action: request shape and dedicated timeout
//! budget.
//!
//! A submodule of the `attach` test module, so every helper of the attach tests
//! stays reachable through `super`.

// Rust guideline compliant 2026-12-26

use super::*;

#[test]
fn menu_new_session_request_reuses_source_worktree_and_agent() {
    let target: Target = "host-a/s-42".parse().expect("target");
    let source: SessionInfo = serde_json::from_value(json!({
        "id": "s-42",
        "external": false,
        "agent": "claude",
        "agent_base": "claude",
        "cwd": "/work/tree",
        "pid": 4242,
        "cols": 120,
        "rows": 39,
        "state": "running",
        "state_source": "process",
        "created_at": "2026-07-07T00:00:00Z",
        "updated_at": "2026-07-07T00:00:00Z"
    }))
    .expect("session info");

    let request = build_menu_new_session_request(&target, &source, 100, 30).expect("request");

    assert_request(
        &request,
        method::SESSION_NEW,
        json!({
            "agent": "claude",
            "cwd": "/work/tree",
            "cols": 100,
            "rows": 30
        }),
    );
}

#[tokio::test(start_paused = true)]
async fn menu_new_session_waits_on_a_dedicated_budget() {
    use pohunek_test_support::time::AutoAdvanceInhibitor;

    let source = json!({
        "id": "s-42",
        "external": false,
        "agent": "claude",
        "agent_base": "claude",
        "cwd": "/work/tree",
        "pid": 4242,
        "cols": 120,
        "rows": 39,
        "state": "running",
        "state_source": "process",
        "created_at": "2026-07-07T00:00:00Z",
        "updated_at": "2026-07-07T00:00:00Z"
    });
    let created = source.clone();
    let inhibitor = AutoAdvanceInhibitor::new();
    let mut daemon =
        crate::test_daemon::HeldDaemon::start_answering(created, method::SESSION_INSPECT, source);
    let control = AttachControlContext {
        host: PinnedHost::local(),
        paths: daemon.paths.clone(),
        target: "local/s-42".parse().expect("target"),
    };
    let task = spawn_menu_task(
        FIRST_MENU_GENERATION,
        MenuTaskAction::NewSession,
        &control,
        MenuTaskArgs::NewSession {
            cols: 100,
            rows: 30,
        },
    );

    let received = daemon.request().await;
    assert_eq!(received.request.method(), method::SESSION_NEW);
    assert!(
        !received.on_shared_connection,
        "session.new must not use the shared 5 s connection"
    );
    tokio::time::advance(SLOW_MENU_ACTION).await;
    daemon.release();

    let outcome = task.handle.await.expect("menu task");
    assert_eq!(
        outcome,
        Ok(MenuOutcome::NewSession {
            id: "s-42".to_owned(),
            notice: None,
        })
    );
    inhibitor.release().await;
}
