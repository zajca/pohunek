//! The TypeScript SDK derives its lifecycle response budgets from the same
//! step bound and sweep passes as this client; a shared fixture fails either
//! side when the two drift apart.

use std::path::PathBuf;

use pohunek_client::protocol as client_protocol;
use pohunek_client::{
    LIFECYCLE_STEP_BOUND_MS, RESUME_SWEEP_PASSES, SANDBOX_TAKE_REQUEST_BUDGET_MS,
    SESSION_MOVE_REQUEST_BUDGET_MS, SESSION_NEW_REQUEST_BUDGET_MS,
    SESSION_REMOVE_REQUEST_BUDGET_MS, SESSION_REMOVE_TREE_REQUEST_BUDGET_MS,
    SESSION_RESUME_REQUEST_BUDGET_MS, SESSION_STOP_REQUEST_BUDGET_MS,
    SESSION_TAKE_BACK_REQUEST_BUDGET_MS, SESSION_TAKE_OVER_REQUEST_BUDGET_MS,
    WORKTREE_HOOK_TIMEOUT_MS,
};
use serde_json::{json, Value};

fn fixture_path() -> PathBuf {
    pohunek_test_support::workspace_root().join("sdk/ts/sdk/test/fixtures/lifecycle-budgets.json")
}

#[test]
fn the_typescript_sdk_fixture_matches_the_client_budgets() {
    let expected = json!({
        "lifecycle_step_bound_ms": LIFECYCLE_STEP_BOUND_MS,
        "resume_sweep_passes": RESUME_SWEEP_PASSES,
        "sandbox_take_request_budget_ms": SANDBOX_TAKE_REQUEST_BUDGET_MS,
        "session_new_request_budget_ms": SESSION_NEW_REQUEST_BUDGET_MS,
        "session_resume_request_budget_ms": SESSION_RESUME_REQUEST_BUDGET_MS,
        "session_stop_request_budget_ms": SESSION_STOP_REQUEST_BUDGET_MS,
        "worktree_hook_timeout_ms": WORKTREE_HOOK_TIMEOUT_MS,
        "session_remove_request_budget_ms": SESSION_REMOVE_REQUEST_BUDGET_MS,
        "session_take_over_request_budget_ms": SESSION_TAKE_OVER_REQUEST_BUDGET_MS,
        "session_move_request_budget_ms": SESSION_MOVE_REQUEST_BUDGET_MS,
        "session_take_back_request_budget_ms": SESSION_TAKE_BACK_REQUEST_BUDGET_MS,
        "session_remove_tree_request_budget_ms": SESSION_REMOVE_TREE_REQUEST_BUDGET_MS,
    });
    // A removal waits for the stop it performs and for four hook runs (the
    // pre-remove and post-remove events, each with a host and a repository
    // layer), so a longer hook timeout lengthens the budget.
    assert_eq!(
        SESSION_REMOVE_REQUEST_BUDGET_MS,
        SESSION_STOP_REQUEST_BUDGET_MS + 4 * WORKTREE_HOOK_TIMEOUT_MS
    );
    // A cascade runs the per-remove lifecycle once per tree node, root
    // included, so the budget scales with the tree cap.
    assert_eq!(
        SESSION_REMOVE_TREE_REQUEST_BUDGET_MS,
        u32::try_from(client_protocol::MAX_SESSION_REMOVE_TREE_SESSIONS)
            .expect("the tree cap fits u32")
            * SESSION_REMOVE_REQUEST_BUDGET_MS
    );
    let path = fixture_path();
    let stored = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "read {}: {error}; it must contain:\n{}",
            path.display(),
            serde_json::to_string_pretty(&expected).expect("serialize the expected fixture")
        )
    });
    let stored: Value = serde_json::from_str(&stored).expect("the fixture is JSON");
    assert_eq!(
        stored,
        expected,
        "update {} to:\n{}",
        path.display(),
        serde_json::to_string_pretty(&expected).expect("serialize the expected fixture")
    );
}
