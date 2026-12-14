//! The attach menu's `Take ownership`: the capability pre-check and the claim
//! request it guards.
//!
//! A submodule of the `attach` test module, so every helper of the attach tests
//! stays reachable through `super`.

// Rust guideline compliant 2026-12-14

use super::*;

/// Capabilities of a fixture daemon, as `host.inspect` reports them: the
/// fields without a serde default are the required minimum.
fn claim_capabilities(claim_supported: bool) -> serde_json::Value {
    json!({
        "daemon_version": "fixture",
        "protocol_version": protocol::PROTOCOL_VERSION.get(),
        "supported_agents": ["shell"],
        "runtimes": [],
        "git_available": true,
        "worktree_supported": true,
        "terminal_read_supported": true,
        "output_read_supported": true,
        "session_wait_supported": true,
        "session_claim_ownership_supported": claim_supported
    })
}

/// The menu checks `session.claim_ownership` before it sends the method, so
/// a daemon that predates the method answers the dialog with a typed
/// refusal instead of an unknown-method error. (#2911, review LOW)
#[tokio::test]
async fn a_claim_naming_an_unsupported_daemon_reports_the_refusal() {
    let mut daemon = crate::test_daemon::HeldDaemon::start_answering_inspect(
        json!({}),
        claim_capabilities(false),
    );
    let control = AttachControlContext {
        host: PinnedHost::local(),
        paths: daemon.paths.clone(),
        target: "local/s-42".parse().expect("target"),
    };
    let task = spawn_menu_task(
        FIRST_MENU_GENERATION,
        MenuTaskAction::ClaimOwnership,
        &control,
        MenuTaskArgs::ClaimOwnership {
            stream_id: "a-1".to_owned(),
        },
    );

    assert_eq!(
        task.handle.await.expect("menu task"),
        Err(CLAIM_UNSUPPORTED.to_owned())
    );
    daemon.release();
}

/// A daemon that reports the capability receives the claim itself.
#[tokio::test]
async fn a_claim_checks_the_capability_before_it_sends_the_claim() {
    let mut daemon = crate::test_daemon::HeldDaemon::start_answering_inspect(
        json!({"is_owner": true}),
        claim_capabilities(true),
    );
    let control = AttachControlContext {
        host: PinnedHost::local(),
        paths: daemon.paths.clone(),
        target: "local/s-42".parse().expect("target"),
    };
    let task = spawn_menu_task(
        FIRST_MENU_GENERATION,
        MenuTaskAction::ClaimOwnership,
        &control,
        MenuTaskArgs::ClaimOwnership {
            stream_id: "a-1".to_owned(),
        },
    );

    let received = daemon.request().await;
    assert_eq!(received.request.method(), method::SESSION_CLAIM_OWNERSHIP);
    assert_eq!(received.request.params()["stream_id"], "a-1");
    daemon.release();
    assert_eq!(
        task.handle.await.expect("menu task"),
        Ok(MenuOutcome::ClaimedOwnership { is_owner: true })
    );
}
