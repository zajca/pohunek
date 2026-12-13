//! Identity reports whose reporter exits or disconnects while the report
//! is still being served.
//!
//! The worker attests the reporting process once it has read the report,
//! before it waits for session state. A reporter that exits during the lock
//! wait therefore keeps its report; only an exit before the read, or a peer
//! that never vouched for the reported process, refuses it. The attestation
//! binds the reported process by pid and start identity, so the exit of the
//! reported process itself during the wait is still refused under the lock.

use pohunek_platform::process::{
    HostInspector, ProcessIdentity as OsProcessIdentity, ProcessInspector, StartIdentity,
};
use pohunek_worker_protocol::EventKind;

use super::{
    decided, expiry, launch_claim_fixture, launch_claim_fixture_running, launch_report,
    subject_peer, EventCapture,
};

const DESCENDANT_SCRIPT: &str = "sleep 600 & wait";

/// A peer identity with a live process recheck, standing in for the
/// reported process itself.
fn live_subject_peer(pty: &crate::PtyOwner) -> crate::identity::PeerContext {
    crate::identity::PeerContext::for_test_live(OsProcessIdentity {
        pid: pty.identity().pid,
        start_identity: StartIdentity::new(pty.identity().start_identity.parse::<u64>().unwrap()),
    })
}

/// The PTY root's first live descendant identity, and the pid to signal to
/// end that descendant.
async fn descendant_identity(pty: &crate::PtyOwner) -> OsProcessIdentity {
    let inspector = HostInspector::new();
    let root = OsProcessIdentity {
        pid: pty.identity().pid,
        start_identity: StartIdentity::new(pty.identity().start_identity.parse::<u64>().unwrap()),
    };
    pohunek_test_support::wait::wait_until("the root to start a descendant", || async {
        inspector
            .descendant_identities(root)
            .ok()
            .and_then(|children| children.into_iter().next())
    })
    .await
}

/// Kills the process named by `subject` and waits until it is gone for the
/// validator: its pid no longer resolves, or resolves to a different start.
///
/// Not-running is not enough. A zombie still reports its original start and
/// its parent, so `validate_hook_process` (start match plus ancestry walk)
/// still accepts it until the parent reaps it; on Darwin a process inside
/// `exit` is likewise not running yet still resolves. The poll uses the same
/// `HostInspector::identity` the validator reads through `process_start`, so
/// the wait ends exactly when the under-lock check must refuse. Ancestry
/// cannot outlive the identity: once the pid is gone the walk fails too.
async fn kill_until_gone(subject: OsProcessIdentity) {
    kill_process(subject.pid);
    wait_gone(subject).await;
}

fn kill_process(pid: u32) {
    let _ = rustix::process::kill_process(
        rustix::process::Pid::from_raw(i32::try_from(pid).expect("pid fits in i32"))
            .expect("pid is positive"),
        rustix::process::Signal::KILL,
    );
}

/// Waits until `subject` no longer resolves to its original start.
async fn wait_gone(subject: OsProcessIdentity) {
    let inspector = HostInspector::new();
    pohunek_test_support::wait::wait_until("the subject to be gone", || async {
        match inspector.identity(subject.pid) {
            Ok(Some(identity)) if identity.start_identity == subject.start_identity => None,
            _ => Some(()),
        }
    })
    .await;
}

/// Serves one hook claim behind a held state lock, like the
/// closed-connection scenario above: the serving future cannot complete
/// until the lock is released, which the caller proves before acting.
fn locked_hook_report<'a, W>(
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

/// Proves the serving future pends on the held lock in one poll.
async fn assert_pending_on_lock(
    serving: &mut std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), crate::server::WorkerError>> + '_>,
    >,
) {
    tokio::select! {
        biased;
        _ = serving => panic!("the report cannot be served while the state lock is held"),
        () = std::future::ready(()) => {}
    }
}

/// Runs `serving` under a hang guard and returns its response bytes.
async fn complete_under_guard(
    serving: std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), crate::server::WorkerError>> + '_>,
    >,
) {
    pohunek_test_support::wait::guard("the hook report to complete", serving)
        .await
        .expect("hook answers");
}

/// Captures warning events on this thread's current-thread runtime.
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

async fn stop(server: &crate::server::Server, pty: &crate::PtyOwner) {
    pty.stop(
        "test-cleanup",
        server.shared.config.stop_grace,
        server.shared.config.kill_reap_deadline,
    )
    .await
    .unwrap();
}

/// R1: a PTY-descendant reporter exits while the worker holds the state
/// lock; its report naming the PTY root is still applied.
#[tokio::test]
async fn a_descendant_reporters_report_is_applied_when_it_exits_under_the_lock() {
    let (server, pty, _directory) = launch_claim_fixture_running(DESCENDANT_SCRIPT).await;
    let descendant = descendant_identity(&pty).await;
    let peer = crate::identity::PeerContext::for_test_live(descendant);
    let (capture, guard) = capture_warnings();

    let held = server.shared.state.lock().await;
    let mut bytes = Vec::new();
    let mut writer = crate::server::ControlWriter::new(&mut bytes);
    let mut serving = locked_hook_report(
        &server,
        &mut writer,
        launch_report(&pty, 1, "ref-descendant-exited"),
        &peer,
    );
    assert_pending_on_lock(&mut serving).await;
    // The reporter is the descendant itself; killing it is enough because
    // the proof was taken before the lock and is never re-read live.
    kill_process(descendant.pid);
    wait_gone(descendant).await;
    drop(held);
    complete_under_guard(serving).await;
    drop(guard);

    let response: serde_json::Value = serde_json::from_slice(&bytes).expect("decode hook response");
    assert_eq!(response["ok"], serde_json::Value::Bool(true), "{response}");
    assert_eq!(
        logged(&capture).matches("peer_exited").count(),
        0,
        "no peer_exited refusal: {}",
        logged(&capture)
    );
    let committed = server.shared.journal.load().expect("journal on disk");
    assert_eq!(
        committed
            .active_identity
            .expect("the report is journaled")
            .native_reference
            .as_deref(),
        Some("ref-descendant-exited")
    );
    stop(&server, &pty).await;
}

/// A live child of the test process: outside the PTY subject's subtree.
async fn foreign_child_peer() -> (std::process::Child, crate::identity::PeerContext) {
    let child = std::process::Command::new("/bin/sleep")
        .arg("60")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn the foreign peer stand-in");
    let inspector = HostInspector::new();
    let identity = pohunek_test_support::wait::guard("the identity of the foreign peer", async {
        loop {
            if let Ok(Some(identity)) = inspector.identity(child.id()) {
                if inspector.is_running(identity).unwrap_or(false) {
                    break identity;
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    (child, crate::identity::PeerContext::for_test_live(identity))
}

/// Asserts a report from `peer` is refused before the held lock, with
/// `reason`, and journals nothing. The lock stays held, so completion proves
/// the refusal happens before the worker waits on it.
async fn assert_refused_before_lock(
    server: &crate::server::Server,
    claim: serde_json::Value,
    peer: &crate::identity::PeerContext,
    operation: &str,
    reason: &str,
) {
    let (capture, guard) = capture_warnings();
    let held = server.shared.state.lock().await;
    let before = held.journal.clone();
    let mut bytes = Vec::new();
    let mut writer = crate::server::ControlWriter::new(&mut bytes);
    let serving = locked_hook_report(server, &mut writer, claim, peer);
    complete_under_guard(serving).await;
    drop(guard);
    drop(held);

    let response: serde_json::Value = serde_json::from_slice(&bytes).expect("decode hook response");
    assert_eq!(response["ok"], serde_json::Value::Bool(false), "{response}");
    let text = logged(&capture);
    assert_eq!(
        text.matches(&format!("identity.reason=\"{reason}\""))
            .count(),
        1,
        "the refusal names {reason} for {operation}: {text}"
    );
    assert_eq!(
        server.shared.state.lock().await.journal,
        before,
        "nothing is journaled for a refused {operation}"
    );
}

/// N1: a foreign live peer is refused before the lock.
#[tokio::test]
async fn a_report_from_a_foreign_peer_is_refused_before_the_lock() {
    let (server, pty, _directory) = launch_claim_fixture().await;
    let (mut foreign, peer) = foreign_child_peer().await;
    assert_refused_before_lock(
        &server,
        launch_report(&pty, 1, "ref-foreign"),
        &peer,
        "identity_report",
        "peer_outside_subject",
    )
    .await;
    foreign.kill().expect("kill the foreign peer stand-in");
    let _ = foreign.wait();
    stop(&server, &pty).await;
}

/// N2: a peer whose pid now names another process is refused before the lock.
#[tokio::test]
async fn a_report_from_a_replaced_peer_is_refused_before_the_lock() {
    let (server, pty, _directory) = launch_claim_fixture_running(DESCENDANT_SCRIPT).await;
    let descendant = descendant_identity(&pty).await;
    let peer = crate::identity::PeerContext::for_test_live(OsProcessIdentity {
        pid: descendant.pid,
        start_identity: StartIdentity::new(u64::MAX),
    });
    assert_refused_before_lock(
        &server,
        launch_report(&pty, 1, "ref-replaced-peer"),
        &peer,
        "identity_report",
        "peer_exited",
    )
    .await;
    stop(&server, &pty).await;
}

/// N3: the reported process itself is replaced during the lock wait.
#[tokio::test]
async fn a_report_whose_subject_is_replaced_under_the_lock_is_refused() {
    let (server, pty, _directory) = launch_claim_fixture_running(DESCENDANT_SCRIPT).await;
    let descendant = descendant_identity(&pty).await;
    let peer = crate::identity::PeerContext::for_test_live(descendant);
    let claim = serde_json::json!({
        "type": "identity_report", "runtime_id": "runtime-claim", "provider": "claude",
        "pid": descendant.pid,
        "start_identity": descendant.start_identity.get(),
        "sequence": 1,
        "expires_at": expiry(),
        "reference_kind": "id", "native_reference": "ref-subject",
    });

    // Positive control: without the kill the same report is accepted.
    {
        let mut bytes = Vec::new();
        let mut writer = crate::server::ControlWriter::new(&mut bytes);
        crate::server::serve_identity_hook_with_probe(
            std::sync::Arc::clone(&server.shared),
            &mut writer,
            claim.clone(),
            &peer,
            |_| decided(Ok(true)),
        )
        .await
        .expect("hook answers");
        let response: serde_json::Value =
            serde_json::from_slice(&bytes).expect("decode hook response");
        assert_eq!(response["ok"], serde_json::Value::Bool(true), "{response}");
    };

    let (capture, guard) = capture_warnings();
    let held = server.shared.state.lock().await;
    let before = held.journal.clone();
    let mut bytes = Vec::new();
    let mut writer = crate::server::ControlWriter::new(&mut bytes);
    // The second report carries the next sequence, so the under-lock check
    // reaches the subject validation instead of stopping at sequence_stale.
    let mut claim2 = claim.clone();
    claim2["sequence"] = serde_json::json!(2);
    let mut serving = locked_hook_report(&server, &mut writer, claim2, &peer);
    assert_pending_on_lock(&mut serving).await;
    kill_until_gone(descendant).await;
    drop(held);
    complete_under_guard(serving).await;
    drop(guard);

    let response: serde_json::Value = serde_json::from_slice(&bytes).expect("decode hook response");
    assert_eq!(response["ok"], serde_json::Value::Bool(false), "{response}");
    assert_eq!(
        logged(&capture)
            .matches("identity.reason=\"reported_process_invalid\"")
            .count(),
        1,
        "the under-lock check refuses the replaced subject: {}",
        logged(&capture)
    );
    assert_eq!(
        server.shared.state.lock().await.journal,
        before,
        "the refused report journals nothing new"
    );
    stop(&server, &pty).await;
}

/// M2: a live reporter that closes its connection during the lock wait
/// keeps its report, on both operating systems. On Linux the old code
/// already kept it (its reverify tolerates a closed client), so this row
/// is red on old code on macOS only; the Linux leg pins the new behaviour.
#[tokio::test]
async fn a_live_reporter_that_closed_its_connection_under_the_lock_keeps_its_report() {
    let (server, pty, _directory) = launch_claim_fixture_running(DESCENDANT_SCRIPT).await;
    let descendant = descendant_identity(&pty).await;
    let (peer, client) = crate::identity::PeerContext::for_test_live_with_client(descendant);
    let held = server.shared.state.lock().await;
    let mut bytes = Vec::new();
    let mut writer = crate::server::ControlWriter::new(&mut bytes);
    let mut serving = locked_hook_report(
        &server,
        &mut writer,
        launch_report(&pty, 1, "ref-closed-client"),
        &peer,
    );
    assert_pending_on_lock(&mut serving).await;
    drop(client);
    drop(held);
    complete_under_guard(serving).await;

    let response: serde_json::Value = serde_json::from_slice(&bytes).expect("decode hook response");
    assert_eq!(response["ok"], serde_json::Value::Bool(true), "{response}");
    let committed = server.shared.journal.load().expect("journal on disk");
    assert_eq!(
        committed
            .active_identity
            .expect("the report is journaled")
            .native_reference
            .as_deref(),
        Some("ref-closed-client")
    );
    stop(&server, &pty).await;
}

/// A1-A3: every non-identity arm attests its peer before the lock.
#[tokio::test]
async fn non_identity_arms_refuse_a_foreign_peer_before_the_lock() {
    let (server, pty, _directory) = launch_claim_fixture().await;
    let (mut foreign, peer) = foreign_child_peer().await;
    let root_pid = pty.identity().pid;
    let root_start: u64 = pty.identity().start_identity.parse().unwrap();
    let cases: Vec<(&str, serde_json::Value)> = vec![
        (
            "prompt_accepted",
            serde_json::json!({
                "type": "prompt_accepted", "runtime_id": "runtime-claim", "provider": "claude",
                "pid": root_pid, "start_identity": root_start,
                "sequence": 100, "expires_at": expiry(),
            }),
        ),
        (
            "subagent_start",
            serde_json::json!({
                "type": "subagent_start", "runtime_id": "runtime-claim", "provider": "codex",
                "pid": root_pid, "start_identity": root_start,
                "sequence": 100, "subagent_id": "child-100",
                "parent_id": null, "agent_type": null,
            }),
        ),
        (
            "notification_create",
            serde_json::json!({
                "type": "notification_create", "runtime_id": "runtime-claim", "provider": "codex",
                "pid": root_pid, "start_identity": root_start,
                "sequence": 100, "params": {},
            }),
        ),
    ];
    for (operation, claim) in cases {
        assert_refused_before_lock(&server, claim, &peer, operation, "peer_outside_subject").await;
    }
    foreign.kill().expect("kill the foreign peer stand-in");
    let _ = foreign.wait();
    stop(&server, &pty).await;
}

#[tokio::test]
async fn an_identity_report_is_applied_once_when_its_live_reporter_closed_its_connection() {
    let (server, pty, _directory) = launch_claim_fixture().await;
    let mut events = server.shared.events.subscribe();
    // The peer rechecks the process and names the live PTY process
    // itself, so it vouches for the report while the connection is closed
    // before the reply.
    let peer = live_subject_peer(&pty);
    let held = server.shared.state.lock().await;
    let (reporter_end, mut worker_end) = tokio::io::duplex(1);
    let mut writer = crate::server::ControlWriter::new(&mut worker_end);
    let mut serving = locked_hook_report(
        &server,
        &mut writer,
        launch_report(&pty, 1, "ref-live-reporter"),
        &peer,
    );
    assert_pending_on_lock(&mut serving).await;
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
    stop(&server, &pty).await;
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
    // does not recheck the process.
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
    let text = logged(&capture);
    assert!(text.contains("identity.accepted=true"), "{text}");
    assert!(text.contains("identity.delivered=false"), "{text}");
    stop(&server, &pty).await;
}
