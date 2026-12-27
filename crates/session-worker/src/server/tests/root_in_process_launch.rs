//! Launch claims of an in-process reporter under `identity-prompt-v1`.
//!
//! The scenarios drive the worker's real hook handler against a real PTY and a
//! real journal file, with the launch rule the worker freezes for that schema.
//! Expected outcomes come from the rule's contract, not from the handler's own
//! output: only the PTY root may establish the launch identity, only while it
//! has the generation the worker started, and only when the kernel peer of the
//! report is the root itself.

use pohunek_platform::process::{
    HostInspector, ProcessIdentity as OsProcessIdentity, ProcessInspector, StartIdentity,
};
use pohunek_worker_protocol::{hook_schema, ControlCode, ControlWriter, InspectSnapshot};

use super::{
    base_environment, controller_connection, environment_fixture, environment_initialize, expiry,
    launch_claim_fixture, launch_claim_fixture_running, subject_peer, BarrierDirectory,
};
use crate::identity::PeerContext;
use crate::journal::LaunchIdentity;
use crate::server::{
    inspect_snapshot, launch_reports_prompt_acceptance, serve_identity_hook, LaunchRule, Server,
};
use crate::PtyOwner;

/// Sequence of the first launch report. Far below any real monotonic reading,
/// which the worker clamps stored values to.
const FIRST_SEQUENCE: u64 = 100;

/// The native reference a launch report establishes.
const REFERENCE: &str = "native-1";

/// A running worker whose session uses `identity-prompt-v1` and the launch rule
/// the worker freezes for it.
async fn fixture(script: &str) -> (Server, PtyOwner, BarrierDirectory) {
    let (server, pty, directory) = launch_claim_fixture_running(script).await;
    let mut state = server.shared.state.lock().await;
    state.hook_schema = hook_schema("identity-prompt-v1");
    state.launch_agent_base = Some("pi".to_owned());
    drop(state);
    server
        .shared
        .launch_rule
        .set(LaunchRule::RootInProcess)
        .expect("the launch rule is frozen once");
    (server, pty, directory)
}

async fn stop(server: &Server, pty: &PtyOwner) {
    pty.stop(
        "test-cleanup",
        server.shared.config.stop_grace,
        server.shared.config.kill_reap_deadline,
    )
    .await
    .expect("stop the PTY");
}

fn start_identity(pty: &PtyOwner) -> u64 {
    pty.identity()
        .start_identity
        .parse()
        .expect("decimal start identity")
}

/// One identity report of the fixture's root, without its start identity.
fn report(pty: &PtyOwner, sequence: u64, reference: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "identity_report", "runtime_id": "runtime-claim", "provider": "pi",
        "pid": pty.identity().pid,
        "sequence": sequence,
        "expires_at": expiry(),
        "reference_kind": "id", "native_reference": reference,
    })
}

/// [`report`] carrying the root's own kernel start identity explicitly.
fn report_with_identity(pty: &PtyOwner, sequence: u64, reference: &str) -> serde_json::Value {
    let mut claim = report(pty, sequence, reference);
    claim["start_identity"] = serde_json::json!(start_identity(pty));
    claim
}

/// A PTY root that forks its long-lived child only after a delay.
///
/// The Linux start identity has the granularity of a clock tick, so a child the
/// root forks immediately shares the root's generation. The delay makes a
/// descendant of another generation available, which is what the omitted-start
/// scenario needs to stay deterministic.
const ROOT_WITH_LATER_CHILD: &str = "sleep 0.2; sleep 600 & wait";

/// The PTY root's first live descendant, as a peer of its own.
///
/// A descendant inherits the worker socket path, so it can file a report; the
/// rule has to refuse it although it names the root.
async fn descendant_peer(pty: &PtyOwner) -> PeerContext {
    let inspector = HostInspector::new();
    let root = OsProcessIdentity {
        pid: pty.identity().pid,
        start_identity: StartIdentity::new(start_identity(pty)),
    };
    let child = pohunek_test_support::wait::wait_until("the root to start a child", || async {
        inspector
            .descendant_identities(root)
            .ok()
            .and_then(|children| children.into_iter().next())
    })
    .await;
    PeerContext::for_test(child)
}

/// The PTY root's first live descendant that has a generation of its own.
///
/// [`descendant_peer`] may return a child forked in the root's own clock tick,
/// which then shares the root's kernel start identity. A scenario that needs the
/// peer's generation to differ from the root's waits for one the root started
/// later, so the report it files cannot be refused by a coincidence of the
/// generation it carries.
async fn descendant_peer_of_another_generation(pty: &PtyOwner) -> PeerContext {
    let inspector = HostInspector::new();
    let root = OsProcessIdentity {
        pid: pty.identity().pid,
        start_identity: StartIdentity::new(start_identity(pty)),
    };
    let child =
        pohunek_test_support::wait::wait_until("a descendant of another generation", || async {
            inspector
                .descendant_identities(root)
                .ok()
                .and_then(|children| {
                    children
                        .into_iter()
                        .find(|child| child.start_identity != root.start_identity)
                })
        })
        .await;
    PeerContext::for_test(child)
}

/// Sends one claim as `peer` through the worker's real hook handler.
async fn send(server: &Server, peer: &PeerContext, claim: serde_json::Value) -> serde_json::Value {
    let mut bytes = Vec::new();
    serve_identity_hook(
        std::sync::Arc::clone(&server.shared),
        &mut ControlWriter::new(&mut bytes),
        claim,
        peer,
    )
    .await
    .expect("hook answers");
    serde_json::from_slice(&bytes).expect("hook response")
}

async fn launch_identity(server: &Server) -> Option<LaunchIdentity> {
    server
        .shared
        .state
        .lock()
        .await
        .journal
        .launch_identity
        .clone()
}

async fn snapshot(server: &Server) -> InspectSnapshot {
    let state = server.shared.state.lock().await;
    inspect_snapshot(&server.shared, &state)
        .await
        .expect("inspect the worker")
}

#[tokio::test]
async fn a_root_report_of_the_pi_schema_establishes_the_launch_identity() {
    let (server, pty, _directory) = fixture("read -r line").await;

    let response = send(
        &server,
        &subject_peer(&pty),
        report_with_identity(&pty, FIRST_SEQUENCE, REFERENCE),
    )
    .await;

    assert_eq!(response["ok"], serde_json::json!(true));
    assert_eq!(
        response["launch_identity_status"],
        serde_json::json!("accepted")
    );
    let launch = launch_identity(&server).await.expect("launch identity");
    assert_eq!(launch.provider, "pi");
    assert_eq!(launch.native_reference, REFERENCE);
    assert_eq!(launch.process.pid, pty.identity().pid);
    assert_eq!(
        launch.process.start_identity,
        start_identity(&pty).to_string()
    );
    stop(&server, &pty).await;
}

#[tokio::test]
async fn a_descendant_naming_the_root_is_refused() {
    let (capture, _subscriber) = super::capture_warnings();
    let (server, pty, _directory) = fixture("sleep 600 & wait").await;
    let peer = descendant_peer(&pty).await;
    assert_ne!(peer.identity().pid, pty.identity().pid, "a real child");

    let response = send(
        &server,
        &peer,
        report_with_identity(&pty, FIRST_SEQUENCE, REFERENCE),
    )
    .await;

    assert_eq!(response["ok"], serde_json::json!(false));
    assert_eq!(
        response["launch_identity_status"],
        serde_json::json!("not_applicable")
    );
    assert!(
        launch_identity(&server).await.is_none(),
        "a descendant never speaks for the root"
    );
    let logged = String::from_utf8_lossy(&capture.0.lock().expect("event capture")).into_owned();
    assert!(
        logged.contains("launch.reason=\"not_root_peer\""),
        "{logged}"
    );
    assert!(
        logged.contains("launch.rule=\"root_in_process\""),
        "{logged}"
    );
    stop(&server, &pty).await;
}

#[tokio::test]
async fn a_report_of_another_start_identity_than_the_roots_is_refused() {
    let (capture, _subscriber) = super::capture_warnings();
    let (server, pty, _directory) = fixture("read -r line").await;
    let mut claim = report_with_identity(&pty, FIRST_SEQUENCE, REFERENCE);
    claim["start_identity"] = serde_json::json!(start_identity(&pty) + 1);

    let response = send(&server, &subject_peer(&pty), claim).await;

    assert_eq!(response["ok"], serde_json::json!(false));
    assert!(
        launch_identity(&server).await.is_none(),
        "the root no longer has the generation the report claims"
    );
    // The refusal happens at the reported-process check, which compares the
    // claimed generation with the live start of the pid the report names, so
    // the claim never reaches the rule's own generation recheck.
    let logged = String::from_utf8_lossy(&capture.0.lock().expect("event capture")).into_owned();
    assert!(
        logged.contains("identity.reason=\"reported_process_invalid\""),
        "{logged}"
    );
    stop(&server, &pty).await;
}

#[tokio::test]
async fn a_report_naming_another_process_than_its_peer_is_refused() {
    let (capture, _subscriber) = super::capture_warnings();
    let (server, pty, _directory) = fixture("sleep 600 & wait").await;
    let child = descendant_peer(&pty).await.identity();
    let mut claim = report(&pty, FIRST_SEQUENCE, REFERENCE);
    claim["pid"] = serde_json::json!(child.pid);
    claim["start_identity"] = serde_json::json!(child.start_identity.get());

    let response = send(&server, &subject_peer(&pty), claim).await;

    assert_eq!(response["ok"], serde_json::json!(false));
    assert!(
        launch_identity(&server).await.is_none(),
        "the root cannot report for the process it started"
    );
    // The root is not a descendant of the process it names, so the peer cannot
    // vouch for it and the report is refused before any process inspection.
    let logged = String::from_utf8_lossy(&capture.0.lock().expect("event capture")).into_owned();
    assert!(
        logged.contains("identity.reason=\"peer_outside_subject\""),
        "{logged}"
    );
    stop(&server, &pty).await;
}

/// A report that omits the start identity takes the kernel peer's, which is the
/// generation of the peer and not of the process the report names. The
/// reported-process check compares the filled value with the named pid's live
/// start, so a descendant naming the root is refused there.
#[tokio::test]
async fn a_report_without_a_start_identity_naming_another_process_is_refused() {
    let (capture, _subscriber) = super::capture_warnings();
    let (server, pty, _directory) = fixture(ROOT_WITH_LATER_CHILD).await;
    let peer = descendant_peer_of_another_generation(&pty).await;

    let response = send(&server, &peer, report(&pty, FIRST_SEQUENCE, REFERENCE)).await;

    assert_eq!(response["ok"], serde_json::json!(false));
    assert!(
        launch_identity(&server).await.is_none(),
        "the peer's generation is not the root's"
    );
    let logged = String::from_utf8_lossy(&capture.0.lock().expect("event capture")).into_owned();
    assert!(
        logged.contains("identity.reason=\"reported_process_invalid\""),
        "{logged}"
    );
    stop(&server, &pty).await;
}

#[tokio::test]
async fn a_report_without_a_start_identity_takes_the_peers_under_the_root_rule() {
    let (server, pty, _directory) = fixture("read -r line").await;

    let response = send(
        &server,
        &subject_peer(&pty),
        report(&pty, FIRST_SEQUENCE, REFERENCE),
    )
    .await;

    assert_eq!(response["ok"], serde_json::json!(true));
    assert_eq!(
        response["launch_identity_status"],
        serde_json::json!("accepted")
    );
    let launch = launch_identity(&server).await.expect("launch identity");
    assert_eq!(
        launch.process.start_identity,
        start_identity(&pty).to_string()
    );
    stop(&server, &pty).await;
}

#[tokio::test]
async fn a_report_without_a_start_identity_is_refused_under_another_rule() {
    let (capture, _subscriber) = super::capture_warnings();
    let (server, pty, _directory) = launch_claim_fixture().await;
    let mut claim = report(&pty, FIRST_SEQUENCE, REFERENCE);
    claim["provider"] = serde_json::json!("claude");

    let response = send(&server, &subject_peer(&pty), claim).await;

    assert_eq!(response["ok"], serde_json::json!(false));
    assert!(
        launch_identity(&server).await.is_none(),
        "only the root rule fills the field from the kernel peer"
    );
    let logged = String::from_utf8_lossy(&capture.0.lock().expect("event capture")).into_owned();
    assert!(
        logged.contains("identity.reason=\"start_identity_missing\""),
        "{logged}"
    );
    stop(&server, &pty).await;
}

#[tokio::test]
async fn the_root_report_makes_the_session_advertise_prompt_acceptance() {
    let (server, pty, _directory) = fixture("read -r line").await;
    assert!(
        launch_reports_prompt_acceptance(&server.shared).await,
        "the pi schema admits prompt acceptance for a pi session"
    );
    let response = send(
        &server,
        &subject_peer(&pty),
        report_with_identity(&pty, FIRST_SEQUENCE, REFERENCE),
    )
    .await;
    assert_eq!(response["ok"], serde_json::json!(true));

    let accepted = serde_json::json!({
        "type": "prompt_accepted", "runtime_id": "runtime-claim", "provider": "pi",
        "pid": pty.identity().pid, "sequence": FIRST_SEQUENCE + 1,
        "expires_at": expiry(),
    });
    let response = send(&server, &subject_peer(&pty), accepted).await;

    assert_eq!(response["ok"], serde_json::json!(true));
    assert_eq!(
        snapshot(&server).await.prompt_accepted_sequence,
        Some(FIRST_SEQUENCE + 1)
    );
    stop(&server, &pty).await;
}

/// One prompt-acceptance report of the fixture's root, as the hook sends it.
///
/// `with_identity` adds the root's own kernel start identity, which is the shape
/// that reached the launch-reporter comparison before the rule also bound this
/// report to the root's kernel peer.
fn accepted(pty: &PtyOwner, sequence: u64, with_identity: bool) -> serde_json::Value {
    let mut claim = serde_json::json!({
        "type": "prompt_accepted", "runtime_id": "runtime-claim", "provider": "pi",
        "pid": pty.identity().pid, "sequence": sequence,
        "expires_at": expiry(),
    });
    if with_identity {
        claim["start_identity"] = serde_json::json!(start_identity(pty));
    }
    claim
}

/// A prompt acceptance is delivery evidence for `session input`, so a
/// descendant may never report it for the root: it passes the reported-process
/// check and the launch-reporter comparison when it names the root with the
/// root's own generation, and only the rule's kernel-peer binding refuses it.
/// The root's own report of the same event still applies.
#[tokio::test]
async fn a_descendant_naming_the_root_cannot_report_prompt_acceptance() {
    let (capture, _subscriber) = super::capture_warnings();
    let (server, pty, _directory) = fixture("sleep 600 & wait").await;
    let peer = descendant_peer(&pty).await;
    assert_ne!(peer.identity().pid, pty.identity().pid, "a real child");
    let established = send(
        &server,
        &subject_peer(&pty),
        report_with_identity(&pty, FIRST_SEQUENCE, REFERENCE),
    )
    .await;
    assert_eq!(established["ok"], serde_json::json!(true));

    let forged = send(&server, &peer, accepted(&pty, FIRST_SEQUENCE + 1, true)).await;

    assert_eq!(forged["ok"], serde_json::json!(false));
    assert!(
        snapshot(&server).await.prompt_accepted_sequence.is_none(),
        "a descendant never supplies delivery evidence for the root"
    );
    let logged = String::from_utf8_lossy(&capture.0.lock().expect("event capture")).into_owned();
    assert!(
        logged.contains("launch.reason=\"not_root_peer\""),
        "{logged}"
    );
    assert!(
        logged.contains("launch.rule=\"root_in_process\""),
        "{logged}"
    );

    let own = send(
        &server,
        &subject_peer(&pty),
        accepted(&pty, FIRST_SEQUENCE + 2, false),
    )
    .await;

    assert_eq!(own["ok"], serde_json::json!(true));
    assert_eq!(
        snapshot(&server).await.prompt_accepted_sequence,
        Some(FIRST_SEQUENCE + 2),
        "the root's own acceptance still applies"
    );
    stop(&server, &pty).await;
}

/// A worker of an older build is handed a schema id it does not know. It
/// refuses the initialize, so it never holds a schema, and every hook it is
/// then given is refused: the closed registry is the fail-closed boundary.
#[tokio::test]
async fn a_worker_that_does_not_know_a_schema_id_refuses_the_initialize_and_every_hook() {
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let server = environment_fixture(directory.path(), "abcd2345")
        .await
        .expect("bind worker");
    let mut unknown = environment_initialize(base_environment(&[("PATH", "/usr/bin:/bin")]), &[]);
    unknown.hook_schema = Some("identity-prompt-v2".to_owned());
    let (connection, lease_id) = controller_connection(&server);

    let error = crate::server::initialize_request(&server.shared, &connection, &lease_id, unknown)
        .await
        .expect_err("an unknown schema id is refused");

    assert_eq!(error.code, ControlCode::InvalidRequest);
    let own = HostInspector::new()
        .identity(std::process::id())
        .expect("inspect the test process")
        .expect("the test process is live");
    let peer = PeerContext::for_test(own);
    let claim = serde_json::json!({
        "type": "identity_report", "runtime_id": "runtime-claim", "provider": "pi",
        "pid": own.pid, "start_identity": own.start_identity.get(), "sequence": 1,
        "expires_at": expiry(), "reference_kind": "id", "native_reference": REFERENCE,
    });

    let response = send(&server, &peer, claim).await;

    assert_eq!(response["ok"], serde_json::json!(false));
    let state = server.shared.state.lock().await;
    assert!(state.hook_schema.is_none());
    assert_eq!(state.phase, crate::server::WireRuntimePhase::Uninitialized);
    assert!(state.journal.launch_identity.is_none());
}

#[tokio::test]
async fn a_sandboxed_launch_freezes_root_in_process_and_keeps_hook_launch_identity() {
    let (server, pty, _directory) = launch_claim_fixture_running("read -r line").await;
    let schema = hook_schema("identity-subagent-v1");
    let mut initialize =
        environment_initialize(base_environment(&[("PATH", "/usr/bin:/bin")]), &[]);
    initialize.hook_schema = Some("identity-subagent-v1".to_owned());
    initialize.sandbox = Some(pohunek_worker_protocol::SandboxLaunch {
        instance: "sb-launch-id-test".to_owned(),
        supervisor: std::path::PathBuf::from("/bin/true"),
        arguments: Vec::new(),
    });
    let rule = crate::server::launch_rule(&server.shared, schema, &initialize);
    assert!(
        matches!(rule, LaunchRule::RootInProcess),
        "sandboxed NamedForProvider schema must freeze RootInProcess, got {rule:?}"
    );
    let frozen_schema = hook_schema("identity-v1");
    let frozen_rule = crate::server::launch_rule(&server.shared, frozen_schema, &initialize);
    assert!(
        matches!(frozen_rule, LaunchRule::RootInProcess),
        "sandboxed FrozenRootEntrypoint schema must freeze RootInProcess, got {frozen_rule:?}"
    );

    server
        .shared
        .sandboxed
        .store(true, std::sync::atomic::Ordering::Release);
    let mut state = server.shared.state.lock().await;
    state.hook_schema = schema;
    state.launch_agent_base = Some("claude".to_owned());
    drop(state);
    server
        .shared
        .launch_rule
        .set(rule)
        .expect("the launch rule is frozen once");

    let mut claim = serde_json::json!({
        "type": "identity_report",
        "runtime_id": "runtime-claim",
        "provider": "claude",
        "pid": 1,
        "start_identity": 1,
        "sequence": FIRST_SEQUENCE,
        "expires_at": expiry(),
        "reference_kind": "id",
        "native_reference": "11111111-1111-4111-8111-111111111111",
    });
    crate::server::sandbox::attest_channel(&server.shared, &mut claim).await;
    let response = send(&server, &subject_peer(&pty), claim).await;
    assert_eq!(response["ok"], serde_json::json!(true), "{response}");
    assert_eq!(
        response["launch_identity_status"],
        serde_json::json!("accepted"),
        "{response}"
    );
    let snap = snapshot(&server).await;
    assert_eq!(
        snap.launch_identity
            .as_ref()
            .map(|id| id.native_reference.as_str()),
        Some("11111111-1111-4111-8111-111111111111")
    );
    assert_eq!(
        snap.native_reference
            .as_ref()
            .map(|id| id.native_reference.as_str()),
        Some("11111111-1111-4111-8111-111111111111")
    );
    stop(&server, &pty).await;
}
