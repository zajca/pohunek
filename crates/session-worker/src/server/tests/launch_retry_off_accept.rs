//! A launch-claim retry in progress does not stop the accept loop.
//!
//! The gate holds the retry inside its verification, with the state lock
//! taken, exactly as a slow verification does in production. A real client then
//! connects to the worker socket: the accept loop must take the connection while
//! the gate is still held. The client side of a socket cannot distinguish a taken
//! connection from the listen backlog, so the scenario observes the accept where
//! it happens (the `accepted_count` hook) and then reads the `Negotiate`
//! answer once the gate opens and the retry releases the state lock the handler
//! waits for. On the inline retry the accept loop is parked in the retry: the
//! connection is never taken and the guard expires.

use std::sync::atomic::Ordering;
use std::time::Duration;

use pohunek_worker_protocol::{
    ControlMessage, DaemonId, EventKind, RequestKind, ResponseKind, CURRENT_VERSION,
};

use super::{
    decided, launch_claim_fixture, launch_claim_fixture_with, launch_report, send_hook,
    subject_peer, EventCapture,
};
use crate::server::{ControlReader, ControlRequest, ControlWriter, LaunchRetryGate, RequestId};

/// Retry interval for the off-accept scenarios: one real millisecond. The
/// gate, not the clock, holds a retry in progress; the interval only makes
/// ticks arrive while the gate is held.
const RETRY_INTERVAL: Duration = Duration::from_millis(1);

/// Seeds one pending claim that the accept loop's retry verifies, through the
/// hook handler with a transient observation error.
async fn seed_pending_claim(server: &crate::server::Server, pty: &crate::PtyOwner) {
    let mut bytes = Vec::new();
    crate::server::serve_identity_hook_with_probe(
        std::sync::Arc::clone(&server.shared),
        &mut ControlWriter::new(&mut bytes),
        launch_report(pty, 1, "original"),
        &subject_peer(pty),
        |_| {
            decided(Err(crate::WorkerError::Protocol(
                "transient observation error".into(),
            )))
        },
    )
    .await
    .unwrap();
}

/// Installs the gate that holds the next retry inside its verification.
fn install_gate(
    shared: &std::sync::Arc<crate::server::Shared>,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (proceed_tx, proceed_rx) = tokio::sync::oneshot::channel();
    *shared
        .launch_retry_gate
        .lock()
        .expect("launch retry gate lock") = Some(LaunchRetryGate {
        reached: reached_tx,
        proceed: proceed_rx,
        fail_after_gate: false,
    });
    (reached_rx, proceed_tx)
}

/// Installs the gate whose verification fails after the gate, so the claim
/// stays pending and the next retry verifies it again (and can be held at
/// its own gate).
fn install_failing_gate(
    shared: &std::sync::Arc<crate::server::Shared>,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (proceed_tx, proceed_rx) = tokio::sync::oneshot::channel();
    *shared
        .launch_retry_gate
        .lock()
        .expect("launch retry gate lock") = Some(LaunchRetryGate {
        reached: reached_tx,
        proceed: proceed_rx,
        fail_after_gate: true,
    });
    (reached_rx, proceed_tx)
}

/// Captures tracing events at WARN and above on this thread.
fn capture_warnings() -> (EventCapture, tracing::subscriber::DefaultGuard) {
    let capture = EventCapture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer({
            let capture = capture.clone();
            move || capture.clone()
        })
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    (capture, guard)
}

fn logged(capture: &EventCapture) -> String {
    String::from_utf8_lossy(&capture.0.lock().expect("event capture")).into_owned()
}

#[tokio::test]
async fn a_retry_in_progress_still_accepts_and_answers_a_new_connection() {
    Box::pin(pohunek_test_support::wait::guard(
        "accept loop answers while a launch retry is in progress",
        async {
            // A retry interval of one millisecond: the accept loop ticks
            // the retry without the test sleeping; the gate, not the
            // clock, holds the verification.
            let mut config = crate::WorkerConfig::new();
            config.launch_claim_retry_interval = RETRY_INTERVAL;
            let (server, pty, _directory) =
                launch_claim_fixture_with("read -r line", config).await;
            seed_pending_claim(&server, &pty).await;
            let pending_retries = {
                let state = server.shared.state.lock().await;
                state
                    .journal
                    .pending_launch_claims
                    .iter()
                    .map(|claim| claim.retry_pending)
                    .collect::<Vec<_>>()
            };
            assert_eq!(pending_retries, [true]);
            let shared = std::sync::Arc::clone(&server.shared);
            let (reached_rx, proceed_tx) = install_gate(&shared);
            let socket_path = server.socket_path().to_path_buf();
            let serving = tokio::spawn(async move { server.serve().await });
            // The retry is now in progress, held at the gate with the
            // state lock taken.
            reached_rx.await.expect("retry reaches the gate");
            // A new connection arrives while the retry is gated. The
            // accept loop must take it before the gate opens; its
            // `Negotiate` handler then waits for the state lock the retry
            // holds, as every state-reading request does today.
            let stream = tokio::net::UnixStream::connect(&socket_path)
                .await
                .expect("connect to the worker socket");
            let (read_half, write_half) = tokio::io::split(stream);
            let mut writer = ControlWriter::new(write_half);
            writer
                .write(&ControlMessage::Request(ControlRequest {
                    request_id: RequestId::new("retry-negotiate").expect("request id"),
                    kind: RequestKind::Negotiate {
                        daemon_instance_id: DaemonId::new("daemon-retry").expect("daemon id"),
                        minimum_version: CURRENT_VERSION,
                        maximum_version: CURRENT_VERSION,
                    },
                }))
                .await
                .expect("write negotiate");
            writer.flush().await.expect("flush negotiate");
            // The connection must be taken before the gate opens: with
            // the retry inline the accept loop is parked in the retry and
            // never polls `accept`, so the count stays at zero and the
            // guard expires.
            pohunek_test_support::wait::wait_until(
                "the gated retry's server to accept the new connection",
                || async {
                    (shared.accepted_count.load(Ordering::Relaxed) > 0).then_some(())
                },
            )
            .await;
            // Release the retry; it verifies against the live fixture
            // process, persists, and frees the state lock the negotiate
            // handler waits for. No second retry runs over the same
            // claims meanwhile (the accept loop held the tick).
            proceed_tx.send(()).expect("release the retry gate");
            let mut reader = ControlReader::new(read_half);
            let response = reader
                .read::<ControlMessage>()
                .await
                .expect("decode negotiate response")
                .expect("negotiate connection stays live");
            assert!(
                matches!(response, ControlMessage::Response(ref r) if matches!(r.kind, ResponseKind::Negotiated { .. })),
                "the accepted connection must be answered once the retry releases the lock: {response:?}"
            );
            drop(reader);
            drop(writer);
            shared.shutdown.cancel();
            serving.await.expect("serve task").expect("serve ends cleanly");
            pty.stop(
                "test-cleanup",
                shared.config.stop_grace,
                shared.config.kill_reap_deadline,
            )
            .await
            .unwrap();
        },
    ))
    .await;
}
#[tokio::test]
async fn a_panicking_retry_still_allows_the_next_retry() {
    Box::pin(pohunek_test_support::wait::guard(
        "a panicking retry still allows the next retry",
        async {
            let mut config = crate::WorkerConfig::new();
            config.launch_claim_retry_interval = RETRY_INTERVAL;
            let (server, pty, _directory) = launch_claim_fixture_with("read -r line", config).await;
            seed_pending_claim(&server, &pty).await;
            let shared = std::sync::Arc::clone(&server.shared);
            let (capture, guard) = capture_warnings();
            // The first retry the accept loop spawns panics inside its
            // verification; the hook is taken once, later retries verify
            // the claim again. The scenario observes the accept loop
            // spawning that later retry (a second verification starts),
            // which needs the panicking retry's completion signal to
            // clear the loop's running flag.
            shared.launch_retry_panic.store(true, Ordering::SeqCst);
            let serving = tokio::spawn(async move { server.serve().await });
            pohunek_test_support::wait::wait_until(
                "a retry after the panicking one to verify again",
                || async {
                    (shared.launch_retry_verify_count.load(Ordering::SeqCst) >= 2).then_some(())
                },
            )
            .await;
            let output = logged(&capture);
            assert!(
                output.contains("launch identity retry task panicked")
                    && output.contains(r#"error.type="retry_panicked""#),
                "the panicking retry is logged: {output}"
            );
            drop(guard);

            shared.shutdown.cancel();
            serving
                .await
                .expect("serve task")
                .expect("serve ends cleanly");
            pty.stop(
                "test-cleanup",
                shared.config.stop_grace,
                shared.config.kill_reap_deadline,
            )
            .await
            .unwrap();
        },
    ))
    .await;
}

#[tokio::test]
async fn deferred_launch_ack_owns_durable_original_claim_and_retry_commits_before_event() {
    let (server, pty, _directory) = launch_claim_fixture().await;
    let mut bytes = Vec::new();
    crate::server::serve_identity_hook_with_probe(
        std::sync::Arc::clone(&server.shared),
        &mut ControlWriter::new(&mut bytes),
        launch_report(&pty, 1, "original"),
        &subject_peer(&pty),
        |_| {
            decided(Err(crate::WorkerError::Protocol(
                "transient observation error".into(),
            )))
        },
    )
    .await
    .unwrap();
    let response: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        response,
        serde_json::json!({"ok": true, "launch_identity_accepted": false, "launch_identity_status": "pending"})
    );
    let owned = server.shared.journal.load().unwrap();
    assert_eq!(
        owned.pending_launch_claims[0].identity.native_reference,
        "original"
    );
    assert!(owned.launch_identity.is_none());

    bytes.clear();
    crate::server::serve_identity_hook_with_probe(
        std::sync::Arc::clone(&server.shared),
        &mut ControlWriter::new(&mut bytes),
        launch_report(&pty, 2, "continuation"),
        &subject_peer(&pty),
        |_| panic!("later report cannot replace pending claim"),
    )
    .await
    .unwrap();
    let response: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(response["launch_identity_status"], "rejected");
    let mut events = server.shared.events.subscribe();
    crate::server::retry_launch_claims(&server.shared, |claim| {
        assert_eq!(claim.identity.native_reference, "original");
        decided(Ok(true))
    })
    .await
    .unwrap();
    assert!(matches!(
        events.try_recv().unwrap().kind,
        EventKind::IdentityChanged { .. }
    ));
    let committed = server.shared.journal.load().unwrap();
    assert_eq!(
        committed.launch_identity.unwrap().native_reference,
        "original"
    );
    assert_eq!(
        committed
            .active_identity
            .unwrap()
            .native_reference
            .as_deref(),
        Some("continuation")
    );
    assert!(committed.pending_launch_claims.is_empty());
    pty.stop(
        "test-cleanup",
        server.shared.config.stop_grace,
        server.shared.config.kill_reap_deadline,
    )
    .await
    .unwrap();
    drop(server);
}

#[tokio::test]
async fn a_repeated_identical_launch_report_is_accepted_without_a_new_claim() {
    let (server, pty, _directory) = launch_claim_fixture().await;
    assert!(send_hook(&server, &pty, launch_report(&pty, 1, "same")).await);
    let accepted = server
        .shared
        .state
        .lock()
        .await
        .journal
        .launch_identity
        .clone();
    assert!(send_hook(&server, &pty, launch_report(&pty, 2, "same")).await);
    let state = server.shared.state.lock().await;
    assert_eq!(state.journal.launch_identity, accepted);
    assert!(state.journal.pending_launch_claims.is_empty());
    drop(state);
    pty.stop(
        "test-cleanup",
        server.shared.config.stop_grace,
        server.shared.config.kill_reap_deadline,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_tick_during_a_retry_starts_no_second_retry() {
    Box::pin(pohunek_test_support::wait::guard(
        "a tick during a retry starts no second retry",
        async {
            let mut config = crate::WorkerConfig::new();
            config.launch_claim_retry_interval = RETRY_INTERVAL;
            let (server, pty, _directory) = launch_claim_fixture_with("read -r line", config).await;
            seed_pending_claim(&server, &pty).await;
            let shared = std::sync::Arc::clone(&server.shared);
            let (reached_rx, proceed_tx) = install_failing_gate(&shared);
            let socket_path = server.socket_path().to_path_buf();
            let serving = tokio::spawn(async move { server.serve().await });
            // The first retry is spawned and reaches the gate; it holds the
            // state lock inside its verification.
            reached_rx.await.expect("retry reaches the gate");
            assert_eq!(shared.launch_retry_spawn_count.load(Ordering::SeqCst), 1);
            // The retry is gated, so ticks keep landing (the interval is
            // one millisecond of real time) and the accept loop keeps
            // running. Taking a new connection proves the loop is polling
            // through those ticks, and the spawn count must stay at one:
            // a tick during a retry is held, not queued behind the lock.
            let stream = tokio::net::UnixStream::connect(&socket_path)
                .await
                .expect("connect to the worker socket");
            let (read_half, write_half) = tokio::io::split(stream);
            let mut writer = ControlWriter::new(write_half);
            writer
                .write(&ControlMessage::Request(ControlRequest {
                    request_id: RequestId::new("tick-negotiate").expect("request id"),
                    kind: RequestKind::Negotiate {
                        daemon_instance_id: DaemonId::new("daemon-tick").expect("daemon id"),
                        minimum_version: CURRENT_VERSION,
                        maximum_version: CURRENT_VERSION,
                    },
                }))
                .await
                .expect("write negotiate");
            writer.flush().await.expect("flush negotiate");
            pohunek_test_support::wait::wait_until(
                "the accept loop to take the connection while the retry is gated",
                || async { (shared.accepted_count.load(Ordering::Relaxed) > 0).then_some(()) },
            )
            .await;
            assert_eq!(shared.launch_retry_spawn_count.load(Ordering::SeqCst), 1);
            assert_eq!(shared.launch_retry_verify_count.load(Ordering::SeqCst), 1);
            drop(read_half);
            drop(writer);
            // Releasing the gate ends the first retry with a verification
            // error, so the claim stays pending; its completion signal
            // clears the running flag and a held tick then starts the next
            // retry, which reaches the second gate and holds there.
            let (released_rx, release_tx) = install_failing_gate(&shared);
            proceed_tx.send(()).expect("release the first retry");
            released_rx.await.expect("next retry reaches the gate");
            assert_eq!(shared.launch_retry_spawn_count.load(Ordering::SeqCst), 2);
            release_tx.send(()).expect("release the second retry");
            shared.shutdown.cancel();
            serving
                .await
                .expect("serve task")
                .expect("serve ends cleanly");
            pty.stop(
                "test-cleanup",
                shared.config.stop_grace,
                shared.config.kill_reap_deadline,
            )
            .await
            .unwrap();
        },
    ))
    .await;
}

#[tokio::test]
async fn a_retry_in_progress_at_shutdown_ends_with_the_server() {
    Box::pin(pohunek_test_support::wait::guard(
        "a retry in progress at shutdown ends with the server",
        async {
            let mut config = crate::WorkerConfig::new();
            config.launch_claim_retry_interval = RETRY_INTERVAL;
            config.launch_retry_drain_timeout = Duration::from_millis(10);
            let (server, pty, _directory) = launch_claim_fixture_with("read -r line", config).await;
            seed_pending_claim(&server, &pty).await;
            let shared = std::sync::Arc::clone(&server.shared);
            let (capture, guard) = capture_warnings();
            let handle = server.handle();
            // The failing gate holds the retry inside its verification, with
            // the state lock taken and no blocking-pool work behind it. The
            // drain budget is real time here: the gated verification never
            // finishes, so the budget always expires.
            let (reached_rx, proceed_tx) = install_failing_gate(&shared);
            let serving = tokio::spawn(async move { server.serve().await });
            reached_rx.await.expect("retry reaches the gate");
            assert_eq!(shared.launch_retry_spawn_count.load(Ordering::SeqCst), 1);
            // Shutdown starts while the retry is still gated. When the drain
            // budget expires, `serve` returns and logs the overdue retry;
            // `terminate` then ends the held verification, so it can never
            // complete or persist after stop.
            shared.shutdown.cancel();
            serving
                .await
                .expect("serve task")
                .expect("serve returns at shutdown");
            let output = logged(&capture);
            assert!(
                output.contains("launch identity retry outlived the shutdown drain")
                    && output.contains(r#"error.type="drain_timeout""#),
                "an overdue drain is logged: {output}"
            );
            drop(guard);
            // `terminate` cancels the tracked retry task; the gated verify
            // future is dropped with it and the journal still holds the
            // pending claim.
            handle.terminate().await;
            assert!(proceed_tx.is_closed(), "the gated verify future is dropped");
            let state = shared.state.lock().await;
            assert_eq!(state.journal.pending_launch_claims.len(), 1);
            assert!(state.journal.pending_launch_claims[0].retry_pending);
            assert!(state.journal.launch_identity.is_none());
            drop(state);
            pty.stop(
                "test-cleanup",
                shared.config.stop_grace,
                shared.config.kill_reap_deadline,
            )
            .await
            .unwrap();
        },
    ))
    .await;
}

#[tokio::test]
async fn a_failed_retry_persist_is_logged_and_the_next_retry_still_runs() {
    Box::pin(pohunek_test_support::wait::guard(
        "a failed retry persist is logged and the next retry still runs",
        async {
            let mut config = crate::WorkerConfig::new();
            config.launch_claim_retry_interval = RETRY_INTERVAL;
            let (server, pty, _directory) = launch_claim_fixture_with("read -r line", config).await;
            seed_pending_claim(&server, &pty).await;
            let shared = std::sync::Arc::clone(&server.shared);
            let (capture, guard) = capture_warnings();
            // The first retry that persists fails its persist; the error is
            // logged and the claim stays pending for the next tick.
            shared
                .launch_retry_persist_fail
                .store(true, Ordering::SeqCst);
            let serving = tokio::spawn(async move { server.serve().await });
            pohunek_test_support::wait::wait_until(
                "the failed retry persist to be logged",
                || async {
                    logged(&capture)
                        .contains("launch identity retry commit failed")
                        .then_some(())
                },
            )
            .await;
            let output = logged(&capture);
            assert!(
                output.contains(r#"error.type="journal""#),
                "the failure is the journal persist error: {output}"
            );
            drop(guard);
            // A later tick retries the same claim and persists normally.
            pohunek_test_support::wait::wait_until(
                "a later retry to verify the claim again",
                || async {
                    (shared.launch_retry_verify_count.load(Ordering::SeqCst) >= 2).then_some(())
                },
            )
            .await;
            shared.shutdown.cancel();
            serving
                .await
                .expect("serve task")
                .expect("serve ends cleanly");
            pty.stop(
                "test-cleanup",
                shared.config.stop_grace,
                shared.config.kill_reap_deadline,
            )
            .await
            .unwrap();
        },
    ))
    .await;
}
