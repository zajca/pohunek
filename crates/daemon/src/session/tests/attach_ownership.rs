//! Attach ownership: in-place claims and the displaced-owner chain they settle.
//!
//! A submodule of the `session` test module, so the registry, attach and
//! ownership helpers of the tests stay reachable through `super`.

// Rust guideline compliant 2026-12-14

use super::*;

/// A claim promotes an already redeemed viewer in place: the claimer keeps its
/// stream and its place in `clients`, the previous owner stays a connected
/// client as a demoted viewer, and the displaced-owner chain stays empty
/// because the new owner is a redeemed stream. (#2911)
#[tokio::test]
async fn a_claim_promotes_an_attached_viewer_and_demotes_the_previous_owner() {
    let registry = SessionRegistry::new(SessionRegistryConfig {
        shell_command: ShellCommand::new("/bin/sh", ["-c", "sleep 30"]),
        ..SessionRegistryConfig::default()
    });
    let created = registry.create(params()).await.expect("create session");
    let owner = {
        let mut params = attach_params(&created.id);
        params.client_label = Some("cli-owner".to_owned());
        let token = registry.attach(&params).await.expect("owner token");
        registry
            .redeem_attach(&token.stream_id)
            .await
            .expect("redeem owner")
    };
    let viewer = {
        let mut params = attach_params(&created.id);
        params.ownership = Some(protocol::AttachOwnership::Viewer);
        params.client_label = Some("cli-viewer".to_owned());
        let token = registry.attach(&params).await.expect("viewer token");
        registry
            .redeem_attach(&token.stream_id)
            .await
            .expect("redeem viewer")
    };
    assert!(
        !registry.is_attach_owner(&created.id, &viewer.stream_id),
        "the viewer starts without the role"
    );
    let owner_watch = owner.owner_watch.clone();

    assert!(
        registry.claim_stream_ownership(&viewer.stream_id).await,
        "an attached stream can claim the role"
    );
    assert!(
        registry.is_attach_owner(&created.id, &viewer.stream_id),
        "the claimer owns the session after the claim"
    );
    assert!(
        !registry.is_attach_owner(&created.id, &owner.stream_id),
        "the displaced owner is demoted instead of disconnected"
    );
    assert_eq!(
        owner_watch.borrow().as_deref(),
        Some(viewer.stream_id.as_str()),
        "the claim publishes the new owner to the attach bridges"
    );
    assert_eq!(
        displaced_owner_count(&registry, &created.id),
        0,
        "a redeemed claimer leaves no displaced-owner chain behind"
    );

    let ownership = registry
        .inspect(&created.id)
        .await
        .expect("inspect")
        .attach_ownership
        .expect("ownership view");
    let owner_view = ownership.owner.as_ref().expect("owner entry");
    assert_eq!(
        owner_view.client_label.as_deref(),
        Some("cli-viewer"),
        "the view names the claimer as the owner"
    );
    assert!(owner_view.connected, "the claimer is a live client");
    assert_eq!(ownership.clients.len(), 2, "{ownership:?}");
    let demoted = ownership
        .clients
        .iter()
        .find(|client| client.client_label.as_deref() == Some("cli-owner"))
        .expect("the previous owner stays in the client list");
    assert!(!demoted.owner, "the previous owner is a viewer now");
    assert!(demoted.connected, "its stream is untouched by the claim");
    assert_eq!(
        demoted.stream_id.as_deref(),
        Some(owner.stream_id.as_str()),
        "the demoted client keeps its own stream"
    );

    // Claiming again as the owner is a no-op that still reports the role.
    assert!(
        registry.claim_stream_ownership(&viewer.stream_id).await,
        "the owner's repeated claim answers the same"
    );
    assert!(registry.is_attach_owner(&created.id, &viewer.stream_id));
    assert_eq!(displaced_owner_count(&registry, &created.id), 0);

    registry.finish_attach(&viewer.stream_id, None).await;
    registry.finish_attach(&owner.stream_id, None).await;
    registry.stop(&created.id).await.expect("stop session");
}

/// A claim names a live attach stream, so an unknown id and a token that never
/// redeemed own nothing and change nothing: both answer `is_owner: false`.
/// (#2911)
#[tokio::test]
async fn a_claim_for_a_stream_that_is_not_attached_owns_nothing() {
    let registry = SessionRegistry::new(SessionRegistryConfig {
        shell_command: ShellCommand::new("/bin/sh", ["-c", "sleep 30"]),
        ..SessionRegistryConfig::default()
    });
    let created = registry.create(params()).await.expect("create session");
    let owner = {
        let mut params = attach_params(&created.id);
        params.client_label = Some("cli-owner".to_owned());
        let token = registry.attach(&params).await.expect("owner token");
        registry
            .redeem_attach(&token.stream_id)
            .await
            .expect("redeem owner")
    };
    let pending = registry
        .attach(&attach_params(&created.id))
        .await
        .expect("viewer token");

    assert!(
        !registry.claim_stream_ownership("a-claim-probe").await,
        "an unknown stream owns nothing"
    );
    assert!(
        !registry.claim_stream_ownership(&pending.stream_id).await,
        "a token that has not redeemed cannot claim"
    );
    assert!(
        registry.is_attach_owner(&created.id, &owner.stream_id),
        "a refused claim leaves the owner in place"
    );
    assert!(
        !registry.is_attach_owner(&created.id, &pending.stream_id),
        "the refused token keeps the role its mint decided"
    );

    registry.finish_attach(&owner.stream_id, None).await;
    registry.stop(&created.id).await.expect("stop session");
}

/// A claim takes the role from an unredeemed `take` and clears the chain below
/// it, so the released take cannot hand the role back to the owner it
/// displaced. The claimer is redeemed, and entries below a redeemed owner are
/// unreachable, exactly as they are after a redeemed `take`. (#2911, #2661)
#[tokio::test]
async fn a_claim_over_an_unredeemed_take_clears_the_chain_it_would_restore() {
    const ATTACH_TTL: Duration = Duration::from_secs(10);
    let registry = SessionRegistry::new(SessionRegistryConfig {
        shell_command: ShellCommand::new("/bin/sh", ["-c", "sleep 30"]),
        attach_token_ttl: ATTACH_TTL,
        // timing-allowed: #2661 the token TTL is the release being forced
        attach_owner_grace: Duration::from_secs(60),
        ..SessionRegistryConfig::default()
    });
    let created = registry.create(params()).await.expect("create session");
    let lasting_owner = {
        let mut params = attach_params(&created.id);
        params.client_label = Some("cli-lasting-owner".to_owned());
        let token = registry.attach(&params).await.expect("owner token");
        registry
            .redeem_attach(&token.stream_id)
            .await
            .expect("redeem owner")
    };
    let viewer = {
        let mut params = attach_params(&created.id);
        params.ownership = Some(protocol::AttachOwnership::Viewer);
        params.client_label = Some("cli-viewer".to_owned());
        let token = registry.attach(&params).await.expect("viewer token");
        registry
            .redeem_attach(&token.stream_id)
            .await
            .expect("redeem viewer")
    };
    // The mint alone takes the role; the token is never redeemed, so only its
    // expiry releases the claim.
    let _pending_take = {
        let mut params = attach_params(&created.id);
        params.ownership = Some(protocol::AttachOwnership::Take);
        params.client_label = Some("cli-pending-take".to_owned());
        registry.attach(&params).await.expect("take token")
    };
    assert_eq!(
        displaced_owner_count(&registry, &created.id),
        1,
        "the pending take displaced the lasting owner"
    );

    assert!(
        registry.claim_stream_ownership(&viewer.stream_id).await,
        "the viewer takes the role from the pending take"
    );
    assert!(
        registry.is_attach_owner(&created.id, &viewer.stream_id),
        "the claimer owns the session"
    );
    assert_eq!(
        displaced_owner_count(&registry, &created.id),
        0,
        "the chain below a redeemed claimer is dropped"
    );

    // The take never connects, so its token expires. Its release must not
    // revive the lasting owner: the claimer already owns the session.
    let inhibitor = AutoAdvanceInhibitor::new();
    tokio::time::pause();
    tokio::time::advance(ATTACH_TTL + TIMER_TICK).await;
    prune_expired_attach_tokens(&registry).await;
    assert!(
        registry.is_attach_owner(&created.id, &viewer.stream_id),
        "the released take does not hand the role back"
    );
    assert!(
        !registry.is_attach_owner(&created.id, &lasting_owner.stream_id),
        "the owner the take displaced is a viewer now"
    );
    assert_eq!(displaced_owner_count(&registry, &created.id), 0);

    inhibitor.release().await;
    tokio::time::resume();
    registry.finish_attach(&viewer.stream_id, None).await;
    registry.finish_attach(&lasting_owner.stream_id, None).await;
    registry.stop(&created.id).await.expect("stop session");
}

/// An explicit owner drives the session: the first `auto` attach owns it, a
/// later `auto` attach is a viewer, and `take` reassigns ownership. The inspect
/// view lists the owner and every attached client. (#2533)
#[tokio::test]
async fn attach_ownership_first_auto_wins_and_take_reassigns() {
    let registry = SessionRegistry::new(SessionRegistryConfig {
        shell_command: ShellCommand::new("/bin/sh", ["-c", "sleep 30"]),
        ..SessionRegistryConfig::default()
    });
    let created = registry.create(params()).await.expect("create session");

    let owner = registry
        .attach(&attach_params(&created.id))
        .await
        .expect("owner attach token");
    assert_eq!(owner.is_owner, Some(true), "the first auto attach owns");
    let redeemed_owner = registry
        .redeem_attach(&owner.stream_id)
        .await
        .expect("redeem owner");
    assert!(redeemed_owner.is_owner);

    let viewer = registry
        .attach(&attach_params(&created.id))
        .await
        .expect("viewer token");
    assert_eq!(
        viewer.is_owner,
        Some(false),
        "a later auto attach is a viewer"
    );
    let explicit_viewer = {
        let mut params = attach_params(&created.id);
        params.ownership = Some(protocol::AttachOwnership::Viewer);
        registry
            .attach(&params)
            .await
            .expect("explicit viewer token")
    };
    assert_eq!(explicit_viewer.is_owner, Some(false));

    let info = registry.inspect(&created.id).await.expect("inspect");
    let ownership = info.attach_ownership.expect("ownership view");
    assert!(
        ownership.owner.is_some(),
        "the inspect view names the current owner"
    );
    assert_eq!(
        ownership.clients.len(),
        1,
        "only redeemed streams are listed as connected; minted-but-unredeemed tokens are not (#2533 review LOW)"
    );
    assert_eq!(
        ownership
            .clients
            .iter()
            .filter(|client| client.owner)
            .count(),
        1,
        "exactly one client is the owner"
    );
    // Once the viewer tokens redeem, they join the client list.
    registry
        .redeem_attach(&viewer.stream_id)
        .await
        .expect("redeem viewer");
    registry
        .redeem_attach(&explicit_viewer.stream_id)
        .await
        .expect("redeem explicit viewer");
    let info = registry.inspect(&created.id).await.expect("inspect");
    assert_eq!(
        info.attach_ownership.expect("ownership view").clients.len(),
        3,
        "every redeemed client is listed"
    );

    let take = {
        let mut params = attach_params(&created.id);
        params.ownership = Some(protocol::AttachOwnership::Take);
        registry.attach(&params).await.expect("take token")
    };
    assert_eq!(take.is_owner, Some(true), "take always claims");
    assert!(
        !registry.is_attach_owner(&created.id, &owner.stream_id),
        "the replaced owner loses ownership"
    );
    assert!(registry.is_attach_owner(&created.id, &take.stream_id));

    registry
        .finish_attach(&redeemed_owner.stream_id, None)
        .await;
    registry.finish_attach(&take.stream_id, None).await;
    let stopped = registry.stop(&created.id).await.expect("stop session");
    assert!(stopped.stopped);
}

/// Ownership map entries are pruned when their last client releases and when
/// the session is removed, so the map does not grow with attached sessions.
/// (#2536 R28, review LOW)
#[tokio::test]
async fn attach_ownership_entries_are_pruned() {
    let registry = SessionRegistry::new(SessionRegistryConfig {
        shell_command: ShellCommand::new("/bin/sh", ["-c", "sleep 30"]),
        // timing-allowed: #2536 the lapse-then-prune path is the behaviour proven
        attach_owner_grace: Duration::ZERO,
        ..SessionRegistryConfig::default()
    });
    let created = registry.create(params()).await.expect("create session");
    let owner = registry
        .attach(&attach_params(&created.id))
        .await
        .expect("owner token");
    let redeemed = registry
        .redeem_attach(&owner.stream_id)
        .await
        .expect("redeem owner");
    assert!(
        registry
            .inner
            .attach_ownership
            .lock()
            .expect("ownership mutex")
            .contains_key(&created.id),
        "an attached session has an ownership entry"
    );
    registry.finish_attach(&redeemed.stream_id, None).await;
    // The owner is still reserved at release; the timer (or the next ownership
    // read) lapses it (zero grace) and prunes the now-empty entry.
    let _ = registry.inspect(&created.id).await;
    assert!(
        !registry
            .inner
            .attach_ownership
            .lock()
            .expect("ownership mutex")
            .contains_key(&created.id),
        "the entry is pruned once its last client released and the owner lapsed"
    );

    // A removed session drops its entry entirely.
    let created2 = registry.create(params()).await.expect("create session");
    let owner2 = registry
        .attach(&attach_params(&created2.id))
        .await
        .expect("owner token");
    let redeemed2 = registry
        .redeem_attach(&owner2.stream_id)
        .await
        .expect("redeem owner");
    registry.remove(&created2.id).await.expect("remove session");
    assert!(
        !registry
            .inner
            .attach_ownership
            .lock()
            .expect("ownership mutex")
            .contains_key(&created2.id),
        "the entry is dropped on session removal"
    );
    drop(redeemed2);
    registry.stop(&created.id).await.expect("stop session");
}

/// Awaits the next `attach_ownership` event of `session_id` and returns the
/// ownership view it carries.
async fn next_ownership_event(
    events: &mut tokio::sync::broadcast::Receiver<Arc<Event>>,
    session_id: &SessionId,
) -> protocol::SessionAttachOwnership {
    guard("an attach_ownership event", async {
        loop {
            let event = events
                .recv()
                .await
                .expect("the event receiver keeps up with the registry");
            if event.event() != protocol::event::ATTACH_OWNERSHIP {
                continue;
            }
            let payload: protocol::AttachOwnershipEvent =
                serde_json::from_value(event.payload().clone()).expect("ownership payload");
            if payload.session_id == *session_id {
                return payload.ownership;
            }
        }
    })
    .await
}

/// Waits for the ownership view that makes `stream_id` the owner, if one is on
/// its way: the release of the previous owner and the lapse of its grace each
/// publish a view, so the promotion is the event that names the new owner.
async fn next_ownership_event_owned_by(
    events: &mut tokio::sync::broadcast::Receiver<Arc<Event>>,
    session_id: &SessionId,
    stream_id: &str,
) -> protocol::SessionAttachOwnership {
    guard("the promotion to be announced", async {
        loop {
            let ownership = next_ownership_event(events, session_id).await;
            if ownership.clients.iter().any(|client| {
                client.stream_id.as_deref() == Some(stream_id) && client.owner && client.connected
            }) {
                return ownership;
            }
        }
    })
    .await
}

/// Every ownership change reaches subscribers as one `attach_ownership` event:
/// the claim announces the claimer as the owner and the displaced owner as a
/// still-connected viewer, so a live header follows both roles without a
/// reconnect. (#2911, review finding `role-header-not-live`)
#[tokio::test]
async fn a_claim_announces_the_new_roles_to_subscribers() {
    let registry = SessionRegistry::new(SessionRegistryConfig {
        shell_command: ShellCommand::new("/bin/sh", ["-c", "sleep 30"]),
        ..SessionRegistryConfig::default()
    });
    let created = registry.create(params()).await.expect("create session");
    let owner = {
        let mut params = attach_params(&created.id);
        params.client_label = Some("cli-owner".to_owned());
        let token = registry.attach(&params).await.expect("owner token");
        registry
            .redeem_attach(&token.stream_id)
            .await
            .expect("redeem owner")
    };
    let viewer = {
        let mut params = attach_params(&created.id);
        params.ownership = Some(protocol::AttachOwnership::Viewer);
        params.client_label = Some("cli-viewer".to_owned());
        let token = registry.attach(&params).await.expect("viewer token");
        registry
            .redeem_attach(&token.stream_id)
            .await
            .expect("redeem viewer")
    };
    let mut events = registry.subscribe();

    assert!(
        registry.claim_stream_ownership(&viewer.stream_id).await,
        "the attached viewer claims the role"
    );
    let ownership = next_ownership_event(&mut events, &created.id).await;
    let claimer = ownership
        .clients
        .iter()
        .find(|client| client.stream_id.as_deref() == Some(viewer.stream_id.as_str()))
        .expect("the claimer stays listed");
    assert!(claimer.owner, "the event names the claimer as the owner");
    assert!(claimer.connected, "the claimer is still connected");
    let displaced = ownership
        .clients
        .iter()
        .find(|client| client.stream_id.as_deref() == Some(owner.stream_id.as_str()))
        .expect("the displaced owner stays listed");
    assert!(
        !displaced.owner,
        "the displaced owner reads as a viewer, its input dropped"
    );
    assert!(displaced.connected, "the claim does not end its stream");

    registry.finish_attach(&viewer.stream_id, None).await;
    registry.finish_attach(&owner.stream_id, None).await;
    registry.stop(&created.id).await.expect("stop session");
}

/// When a disconnected owner's grace lapses, the promotion of the remaining
/// client is published, so its header shows `owner` without reconnecting.
/// (#2911, review finding `role-header-not-live`)
#[tokio::test]
async fn a_grace_lapse_announces_the_promoted_viewer() {
    let registry = SessionRegistry::new(SessionRegistryConfig {
        shell_command: ShellCommand::new("/bin/sh", ["-c", "sleep 30"]),
        // timing-allowed: #2911 the lapse the timer publishes is the behaviour
        // under test, and a zero grace makes its deadline immediate
        attach_owner_grace: Duration::ZERO,
        ..SessionRegistryConfig::default()
    });
    let created = registry.create(params()).await.expect("create session");
    let owner = {
        let mut params = attach_params(&created.id);
        params.client_label = Some("cli-owner".to_owned());
        let token = registry.attach(&params).await.expect("owner token");
        registry
            .redeem_attach(&token.stream_id)
            .await
            .expect("redeem owner")
    };
    let viewer = {
        let mut params = attach_params(&created.id);
        params.client_label = Some("cli-viewer".to_owned());
        let token = registry.attach(&params).await.expect("viewer token");
        assert_eq!(
            token.is_owner,
            Some(false),
            "a second attach is a viewer while the owner holds the role"
        );
        registry
            .redeem_attach(&token.stream_id)
            .await
            .expect("redeem viewer")
    };
    let mut events = registry.subscribe();

    registry.finish_attach(&owner.stream_id, None).await;
    let ownership =
        next_ownership_event_owned_by(&mut events, &created.id, &viewer.stream_id).await;
    let promoted = ownership
        .clients
        .iter()
        .find(|client| client.stream_id.as_deref() == Some(viewer.stream_id.as_str()))
        .expect("the promoted client stays listed");
    assert!(promoted.owner, "the lapse promotes the connected client");
    assert!(promoted.connected, "the promotion needs no reconnect");

    registry.finish_attach(&viewer.stream_id, None).await;
    registry.stop(&created.id).await.expect("stop session");
}
