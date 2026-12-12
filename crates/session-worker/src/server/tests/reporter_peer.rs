//! Identity reports whose reporter exits or disconnects while the report
//! is still being served.
//!
//! The worker verifies the reporting process when it processes the report,
//! so a reporter that exits first loses the report; a live reporter whose
//! connection closed before the reply still has it applied exactly once.
//! The daemon assets wait for the answer instead of letting the reporter
//! exit; these scenarios pin the worker side of that boundary.

use pohunek_platform::process::ProcessInspector;
use pohunek_worker_protocol::EventKind;

use super::{decided, launch_claim_fixture, launch_report, subject_peer, EventCapture};

/// A peer identity with a live process recheck, standing in for the
/// reported process itself.
fn live_subject_peer(pty: &crate::PtyOwner) -> crate::identity::PeerContext {
    crate::identity::PeerContext::for_test_live(pohunek_platform::process::ProcessIdentity {
        pid: pty.identity().pid,
        start_identity: pohunek_platform::process::StartIdentity::new(
            pty.identity().start_identity.parse::<u64>().unwrap(),
        ),
    })
}

/// Serves one identity report behind a held state lock, like the
/// closed-connection scenario above: the serving future cannot complete
/// until the lock is released, which the caller proves before acting.
fn locked_identity_report<'a, W>(
    server: &'a crate::server::Server,
    writer: &'a mut crate::server::ControlWriter<W>,
    claim: serde_json::Value,
    peer: &'a crate::identity::PeerContext,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), crate::server::WorkerError>> + 'a>>
where
    W: tokio::io::AsyncWrite + Unpin + Send,
{
    Box::pin(crate::server::serve_identity_hook_with_probe(
        std::sync::Arc::clone(&server.shared),
        writer,
        claim,
        peer,
        |_| decided(Ok(true)),
    ))
}

#[tokio::test]
async fn an_identity_report_from_a_reporter_that_exited_under_the_lock_is_refused_peer_exited() {
    let (server, pty, _directory) = launch_claim_fixture().await;
    let before = server.shared.state.lock().await.journal.clone();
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

    // A short-lived child takes the place of the reporter process: its
    // identity is captured while it lives, and it exits while the state
    // lock that delays the report is held.
    let mut reporter = std::process::Command::new("/bin/sleep")
        .arg("60")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn the reporter stand-in");
    let inspector = pohunek_platform::process::HostInspector::new();
    let identity =
        pohunek_test_support::wait::guard("the identity of the reporter stand-in", async {
            loop {
                if let Ok(Some(identity)) = inspector.identity(reporter.id()) {
                    if inspector.is_running(identity).unwrap_or(false) {
                        break identity;
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
    let peer = crate::identity::PeerContext::for_test_live(identity);

    let held = server.shared.state.lock().await;
    let mut bytes = Vec::new();
    let mut writer = crate::server::ControlWriter::new(&mut bytes);
    let mut serving = locked_identity_report(
        &server,
        &mut writer,
        launch_report(&pty, 1, "ref-exited-reporter"),
        &peer,
    );
    // The report waits on the held lock; prove it once, then again
    // immediately before the reporter exits, so the refusal cannot be
    // mistaken for a lock race.
    tokio::select! {
        biased;
        _ = &mut serving => panic!("the report cannot be served while the state lock is held"),
        () = std::future::ready(()) => {}
    }
    // Polling the serving future again right before the kill must still
    // pend on the held lock; the guard binding itself is the proof that
    // nothing released it in between.
    let _still_held = &held;
    tokio::select! {
        biased;
        _ = &mut serving => panic!("the report is still blocked on the held state lock"),
        () = std::future::ready(()) => {}
    }
    reporter.kill().expect("kill the reporter stand-in");
    // `wait` reaps the child; a blocking reap inside an async test is the
    // same pattern `a_zombie_peer_is_not_live` guards against.
    let status = reporter.wait().expect("reap the reporter stand-in");
    assert!(!status.success(), "the stand-in was killed: {status:?}");
    drop(held);
    serving.await.expect("hook answers a refused claim");
    drop(guard);

    let response: serde_json::Value = serde_json::from_slice(&bytes).expect("decode hook response");
    assert_eq!(response["ok"], serde_json::Value::Bool(false));
    let logged = String::from_utf8_lossy(&capture.0.lock().expect("event capture")).into_owned();
    assert_eq!(
        logged.matches("identity.reason=\"peer_exited\"").count(),
        1,
        "the refusal names the exited peer: {logged}"
    );
    assert_eq!(
        server.shared.state.lock().await.journal,
        before,
        "nothing is journaled for an exited reporter"
    );
    pty.stop(
        "test-cleanup",
        server.shared.config.stop_grace,
        server.shared.config.kill_reap_deadline,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn an_identity_report_is_applied_once_when_its_live_reporter_closed_its_connection() {
    let (server, pty, _directory) = launch_claim_fixture().await;
    let mut events = server.shared.events.subscribe();
    // The peer rechecks the process and names the live PTY process
    // itself, so `peer_vouches_for` passes for the right reason while
    // the connection is closed before the reply.
    let peer = live_subject_peer(&pty);
    let held = server.shared.state.lock().await;
    let (reporter_end, mut worker_end) = tokio::io::duplex(1);
    let mut writer = crate::server::ControlWriter::new(&mut worker_end);
    let mut serving = locked_identity_report(
        &server,
        &mut writer,
        launch_report(&pty, 1, "ref-live-reporter"),
        &peer,
    );
    tokio::select! {
        biased;
        _ = &mut serving => panic!("the report cannot be served while the state lock is held"),
        () = std::future::ready(()) => {}
    }
    drop(reporter_end);
    drop(held);
    let reply = serving.await;
    assert!(reply.is_err(), "the reply to a closed connection fails");

    let committed = server.shared.journal.load().expect("journal on disk");
    assert_eq!(
        committed
            .active_identity
            .expect("the report is journaled")
            .native_reference
            .as_deref(),
        Some("ref-live-reporter")
    );
    assert_eq!(
        committed
            .launch_identity
            .expect("the launch claim is journaled")
            .native_reference,
        "ref-live-reporter"
    );
    assert!(matches!(
        events.try_recv().expect("the change is announced").kind,
        EventKind::IdentityChanged { .. }
    ));
    pty.stop(
        "test-cleanup",
        server.shared.config.stop_grace,
        server.shared.config.kill_reap_deadline,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn an_identity_report_is_applied_and_journaled_when_its_reporter_closed_its_connection_while_alive(
) {
    let (server, pty, _directory) = launch_claim_fixture().await;
    let mut events = server.shared.events.subscribe();
    let capture = EventCapture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer({
            let capture = capture.clone();
            move || capture.clone()
        })
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);

    // A durable write in flight under the state lock delays the report
    // while the reporter closes its end but stays alive. `subject_peer`
    // does not recheck the process; the exited/live cases are pinned in
    // `reporter_peer`.
    let held = server.shared.state.lock().await;
    let (reporter_end, mut worker_end) = tokio::io::duplex(1);
    let mut writer = crate::server::ControlWriter::new(&mut worker_end);
    let peer = subject_peer(&pty);
    let mut serving = std::pin::pin!(crate::server::serve_identity_hook_with_probe(
        std::sync::Arc::clone(&server.shared),
        &mut writer,
        launch_report(&pty, 1, "ref-late-reply"),
        &peer,
        |_| decided(Ok(true)),
    ));
    tokio::select! {
        biased;
        _ = &mut serving => panic!("the report cannot be served while the state lock is held"),
        () = std::future::ready(()) => {}
    }
    drop(reporter_end);
    drop(held);
    let reply = serving.await;
    assert!(reply.is_err(), "the reply to a closed connection fails");
    drop(guard);

    let state_identity = server
        .shared
        .state
        .lock()
        .await
        .journal
        .active_identity
        .as_ref()
        .and_then(|active| active.native_reference.clone());
    assert_eq!(state_identity.as_deref(), Some("ref-late-reply"));
    let committed = server.shared.journal.load().expect("journal on disk");
    assert_eq!(
        committed
            .active_identity
            .expect("the report is journaled")
            .native_reference
            .as_deref(),
        Some("ref-late-reply")
    );
    assert_eq!(
        committed
            .launch_identity
            .expect("the launch claim is journaled")
            .native_reference,
        "ref-late-reply"
    );
    assert!(matches!(
        events.try_recv().expect("the change is announced").kind,
        EventKind::IdentityChanged { .. }
    ));
    let logged = String::from_utf8_lossy(&capture.0.lock().expect("event capture")).into_owned();
    assert!(logged.contains("identity.accepted=true"), "{logged}");
    assert!(logged.contains("identity.delivered=false"), "{logged}");
    pty.stop(
        "test-cleanup",
        server.shared.config.stop_grace,
        server.shared.config.kill_reap_deadline,
    )
    .await
    .unwrap();
}
