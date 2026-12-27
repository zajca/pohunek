//! `session.move` between two hosts that can take a session, over loopback: the
//! source drives, the target stages and takes over.

// Rust guideline compliant 2026-06-26

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use overlay::{ConfiguredTransport, OverlayRegistry, OverlayTransport};
use protocol::{
    CustodyState, MoveAwaits, MoveSituation, MoveStep, NotificationListParams, SessionMoveResult,
};
use tokio_util::sync::CancellationToken;

use super::move_import::{
    capture, cleared, commit, record_of, send, stage, started, REFERENCE, SESSION,
};
use super::move_preflight::Target;
use super::*;
use crate::api::{ControlTransport, OverlaySource};
use crate::governance::HostGovernanceService;
use crate::notifications::{MoveNoticeSink, NotificationService};
use crate::session_move::drive::{Asked, Driver, Halt};
use crate::session_move::peer::PeerLinks;
use crate::session_move::settle::Settler;
use crate::session_move::tests::{peer, ScriptedOverlay, CALLER};
use crate::store::{MoveOutcome, MoveRequester, MoveRole, Store};

const SOURCE: &str = "h-a";

/// What the owner asks of a move.
mod content_plan;

pub(super) fn owner(end_background: bool, unattended: bool) -> Asked {
    Asked {
        end_background,
        unattended,
        requester: MoveRequester::Owner,
    }
}

pub(super) fn session() -> SessionId {
    SessionId(SESSION.to_owned())
}

pub(super) fn private(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::write(path, text).expect("write");
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).expect("private file");
}

pub(super) fn overlays(peer_id: &str, address: IpAddr, port: u16) -> OverlayRegistry {
    let transport: Arc<dyn OverlayTransport> =
        Arc::new(ScriptedOverlay::listing(vec![peer(Some(peer_id), address)]));
    OverlayRegistry::new(vec![
        ConfiguredTransport::new(transport, port).expect("configured overlay")
    ])
    .expect("registry")
}

/// Serves `target` to the source, which its overlay lists as `peer-a`.
pub(super) async fn serve(target: &Target, stop: &CancellationToken) -> (String, u16) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(&target.root, fs::Permissions::from_mode(0o700)).expect("private root");
    private(
        &target.root.join("move.toml"),
        &format!("[[receive]]\nhost_id = \"{SOURCE}\"\npeer = \"netbird:peer-a\"\n"),
    );
    serve_as(target, "peer-a", stop).await
}

/// Serves `host` to a caller its overlay lists as `caller`, leaving its
/// `move.toml` as it is.
pub(super) async fn serve_as(
    host: &Target,
    caller: &str,
    stop: &CancellationToken,
) -> (String, u16) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(&host.root, fs::Permissions::from_mode(0o700)).expect("private root");
    let governance = Arc::new(HostGovernanceService::open_test());
    let host_id = governance.host_id().expect("host id").to_string();
    let state = DaemonState::new(
        HealthInfo::new("test"),
        host.registry.clone(),
        governance,
        overlays(caller, CALLER, 18_722),
        OverlaySource::Default,
    )
    .with_move_config_dir(host.root.clone())
    .with_transport(ControlTransport::Remote)
    .with_remote_peer(SocketAddr::new(CALLER, 40_000));
    let address = crate::api::serve_loopback(state, stop).await;
    (host_id, address.port())
}

/// The driver of `source`, whose `send` list names `host_id` as `peer-b`.
pub(super) fn driver(source: &Target, host_id: &str, port: u16) -> Driver {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(&source.root, fs::Permissions::from_mode(0o700)).expect("private root");
    private(
        &source.root.join("move.toml"),
        &format!(
            "[[send]]\nhost_id = \"{host_id}\"\npeer = \"netbird:peer-b\"\n\
             projects = [\"github.com/acme/app\"]\n"
        ),
    );
    Driver {
        sessions: source.registry.clone(),
        peers: PeerLinks::new(overlays("peer-b", IpAddr::V4(Ipv4Addr::LOCALHOST), port)),
        host_id: SOURCE.to_owned(),
        config_dir: source.root.clone().into(),
        halt: None,
    }
}

/// Gives `source` a running session in a worktree of its own, with a
/// conversation: one an earlier move brought to it.
pub(super) async fn with_session(source: &Target) {
    let checkpoint = capture(source, "move-0000", 0);
    send(source, "move-0000", &checkpoint).await;
    stage(source, "move-0000", &checkpoint.digest)
        .await
        .expect("stage");
    commit(source, "move-0000", &checkpoint.digest)
        .await
        .expect("commit");
    assert_eq!(started(source, "move-0000").await, MoveStep::Running);
}

fn custody(host: &Target) -> Option<(CustodyState, u64)> {
    Store::new(host.root.join("metadata.jsonl"))
        .load_session(SESSION)
        .expect("store")
        .and_then(|record| record.custody)
        .map(|custody| (custody.state, custody.epoch))
}

fn codes(result: &SessionMoveResult) -> Vec<&str> {
    result
        .blockers
        .iter()
        .map(|blocker| blocker.code.as_str())
        .collect()
}

/// The step the outgoing move `move_id` ends at.
pub(super) async fn ended(source: &Target, move_id: &str) -> MoveStep {
    wait_until("the move to end", || async {
        let record = record_of(source, move_id);
        assert_eq!(record.role, MoveRole::Source);
        matches!(record.step, MoveStep::Away | MoveStep::RolledBack).then_some(record.step)
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ended_session_moves_to_the_other_host_and_starts_there() {
    // Its agent shows nothing, so it is running and never idle.
    let source = Target::holding_its_screen("drive-source", Duration::from_millis(300));
    let target = Target::new("drive-target");
    let stop = CancellationToken::new();
    let (host_id, port) = serve(&target, &stop).await;
    with_session(&source).await;
    let driver = driver(&source, &host_id, port);

    // A running agent that is not idle is left alone.
    let planned = driver
        .move_session(session(), &host_id, true, owner(false, false))
        .await
        .expect("plan");
    assert_eq!(codes(&planned), ["session_not_idle"]);
    let refused = driver
        .move_session(session(), &host_id, false, owner(false, false))
        .await
        .expect_err("refused");
    assert_eq!(refused.code, "move_blocked");
    assert_eq!(custody(&source), Some((CustodyState::Owner, 1)));

    source.registry.stop(&session()).await.expect("stop");
    let planned = driver
        .move_session(session(), &host_id, true, owner(false, false))
        .await
        .expect("plan");
    assert_eq!(codes(&planned), [] as [&str; 0]);
    assert_eq!(planned.move_id, None);
    assert_eq!(custody(&source), Some((CustodyState::Owner, 1)));

    let moved = driver
        .move_session(session(), &host_id, false, owner(false, false))
        .await
        .expect("move");
    let move_id = moved.move_id.expect("a move");
    assert_eq!(ended(&source, &move_id).await, MoveStep::Away);
    assert_eq!(custody(&source), Some((CustodyState::Away, 2)));
    assert_eq!(custody(&target), Some((CustodyState::Owner, 2)));
    assert_eq!(started(&target, &move_id).await, MoveStep::Running);

    let binding = Store::new(target.root.join("metadata.jsonl"))
        .find_worktree_for_session(SESSION)
        .expect("store")
        .expect("a worktree on the target");
    for file in ["committed.txt", "untracked.txt"] {
        assert!(binding.path.join(file).is_file(), "{file}");
    }
    let resumed = wait_for_file_contains(&target.root.join("resumed"), REFERENCE).await;
    assert_eq!(resumed.lines().count(), 1, "{resumed}");
    target.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

/// A target that cannot take what arrived: the source owns the session again,
/// and the target learns that the move is over.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_the_target_cannot_stage_returns_the_session_to_the_source() {
    let source = Target::new("drive-refused-source");
    let target = Target::new("drive-refused-target");
    let stop = CancellationToken::new();
    let (host_id, port) = serve(&target, &stop).await;
    with_session(&source).await;
    source.registry.stop(&session()).await.expect("stop");
    // The target already holds a conversation of this id.
    let held = target.root.join("relocated-home/sessions/elsewhere");
    fs::create_dir_all(&held).expect("conversation folder");
    fs::write(held.join(format!("{REFERENCE}.jsonl")), "{}\n").expect("conversation");
    let driver = driver(&source, &host_id, port);

    let moved = driver
        .move_session(session(), &host_id, false, owner(false, false))
        .await
        .expect("move");
    let move_id = moved.move_id.expect("a move");
    assert_eq!(ended(&source, &move_id).await, MoveStep::RolledBack);
    assert_eq!(custody(&source), Some((CustodyState::Owner, 1)));
    assert_eq!(custody(&target), None);
    assert!(record_of(&source, &move_id).sent.is_some());

    let settler = Settler::new(
        source.registry.clone(),
        PeerLinks::new(overlays("peer-b", IpAddr::V4(Ipv4Addr::LOCALHOST), port)),
        SOURCE.to_owned(),
    );
    wait_until("the target to hear of the rollback", || async {
        Box::pin(settler.pass()).await;
        record_of(&source, &move_id).peer_acknowledged.then_some(())
    })
    .await;
    assert_eq!(
        record_of(&target, &move_id).outcome,
        Some(MoveOutcome::Revoked)
    );
    stop.cancel();
}

/// The conversation files of the session in `host`'s runtime store.
fn live_conversations(host: &Target) -> usize {
    fn walk(at: &Path, name: &str) -> usize {
        let Ok(entries) = fs::read_dir(at) else {
            return 0;
        };
        entries
            .map(|entry| entry.expect("entry").path())
            .map(|path| {
                if path.is_dir() {
                    walk(&path, name)
                } else {
                    usize::from(path.file_name().is_some_and(|file| file == name))
                }
            })
            .sum()
    }
    walk(
        &host.root.join("relocated-home"),
        &format!("{REFERENCE}.jsonl"),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sent_conversation_leaves_the_store_and_returns_with_the_session() {
    let source = Target::new("drive-back-source");
    let target = Target::new("drive-back-target");
    let stop = CancellationToken::new();
    let (target_id, target_port) = serve(&target, &stop).await;
    with_session(&source).await;
    source.registry.stop(&session()).await.expect("stop");
    let outward = driver(&source, &target_id, target_port)
        .move_session(session(), &target_id, false, owner(false, false))
        .await
        .expect("move")
        .move_id
        .expect("a move");
    assert_eq!(ended(&source, &outward).await, MoveStep::Away);
    wait_until("the conversation to be archived", || async {
        record_of(&source, &outward).archived.then_some(())
    })
    .await;
    assert_eq!(live_conversations(&source), 0);
    assert_eq!(started(&target, &outward).await, MoveStep::Running);
    target.registry.stop(&session()).await.expect("stop");

    // And back: the source takes the session at the next epoch.
    let (source_id, source_port) = serve(&source, &stop).await;
    private(
        &source.root.join("move.toml"),
        &format!("[[receive]]\nhost_id = \"{target_id}\"\npeer = \"netbird:peer-a\"\n"),
    );
    let mut homeward = driver(&target, &source_id, source_port);
    homeward.host_id.clone_from(&target_id);
    let back = homeward
        .move_session(session(), &source_id, false, owner(false, false))
        .await
        .expect("move back")
        .move_id
        .expect("a move");
    assert_eq!(ended(&target, &back).await, MoveStep::Away);
    assert_eq!(custody(&source), Some((CustodyState::Owner, 3)));
    assert_eq!(started(&source, &back).await, MoveStep::Running);
    assert_eq!(live_conversations(&source), 1);
    // The first move still reads `away`: it no longer describes this copy.
    source
        .registry
        .archive_sent_conversation(&outward)
        .await
        .expect("nothing to archive");
    assert_eq!(live_conversations(&source), 1);
    source.registry.stop(&session()).await.expect("stop");
    // Removed here after it came back, it did not move to the other host.
    source.registry.remove(&session()).await.expect("removed");
    assert_eq!(asked_about(&source).await.code, "session_not_found");
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_archived_conversation_expires_and_a_take_back_says_so() {
    let source = Target::new("drive-expired-source");
    let target = Target::new("drive-expired-target");
    let stop = CancellationToken::new();
    let (target_id, port) = serve(&target, &stop).await;
    with_session(&source).await;
    source.registry.stop(&session()).await.expect("stop");
    let moved = driver(&source, &target_id, port)
        .move_session(session(), &target_id, false, owner(false, false))
        .await
        .expect("move")
        .move_id
        .expect("a move");
    assert_eq!(ended(&source, &moved).await, MoveStep::Away);
    wait_until("the conversation to be archived", || async {
        record_of(&source, &moved).archived.then_some(())
    })
    .await;
    assert_eq!(started(&target, &moved).await, MoveStep::Running);
    target.registry.stop(&session()).await.expect("stop");
    let archive = source.root.join("moves").join(format!("archive-{moved}"));

    source.registry.expire_archives().await;
    assert!(archive.exists(), "a young archive stays");
    let store = Store::new(source.root.join("metadata.jsonl"));
    let mut record = record_of(&source, &moved);
    "2026-01-01T00:00:00Z".clone_into(&mut record.updated_at);
    store.record_move(&record).expect("back-dated");
    source.registry.expire_archives().await;
    assert!(!archive.exists(), "an old archive goes");

    let taken = source
        .registry
        .take_back(
            &protocol::SessionTakeBackParams {
                session_id: session(),
                confirm: true,
            },
            SOURCE,
        )
        .await
        .expect("taken back");
    assert_eq!(
        taken.session.custody.and_then(|custody| custody.reason),
        Some(protocol::MOVE_CONVERSATION_EXPIRED.to_owned())
    );
    assert_eq!(live_conversations(&source), 0);
    stop.cancel();
}

/// Whether a sweep run a year from now would remove the session.
pub(super) async fn sweep_selects(host: &Target) -> bool {
    let later = time::OffsetDateTime::now_utc() + time::Duration::days(365);
    let swept = host
        .registry
        .sweep_retention_at(
            &protocol::SessionRetentionParams {
                dry_run: true,
                ..protocol::SessionRetentionParams::default()
            },
            None,
            later,
        )
        .await
        .expect("a sweep");
    swept
        .sessions
        .iter()
        .any(|candidate| candidate.session_id == session())
}

/// What `host` answers its owner about the session.
async fn asked_about(host: &Target) -> protocol::ProtocolError {
    let state = DaemonState::new(
        HealthInfo::new("test"),
        host.registry.clone(),
        Arc::new(HostGovernanceService::open_test()),
        overlays("peer-b", CALLER, 18_722),
        OverlaySource::Default,
    );
    let request = protocol::Request::new(
        "1",
        protocol::method::SESSION_INSPECT,
        serde_json::json!(SESSION),
    )
    .expect("a request");
    let answered = crate::api::handle_request(&request, &state).await;
    answered.into_result().expect_err("not here")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_departed_session_is_swept_only_when_settled_and_still_redirects() {
    let source = Target::new("drive-swept-source");
    let target = Target::new("drive-swept-target");
    let stop = CancellationToken::new();
    let (target_id, port) = serve(&target, &stop).await;
    with_session(&source).await;
    source.registry.stop(&session()).await.expect("stop");
    let driving = driver(&source, &target_id, port);
    let moved = driving
        .move_session(session(), &target_id, false, owner(false, false))
        .await
        .expect("move")
        .move_id
        .expect("a move");
    assert_eq!(ended(&source, &moved).await, MoveStep::Away);
    wait_until("the conversation to be archived", || async {
        record_of(&source, &moved).archived.then_some(())
    })
    .await;
    source.registry.wait_for_driver(&moved).await;
    assert_eq!(started(&target, &moved).await, MoveStep::Running);
    target.registry.stop(&session()).await.expect("stop");

    // The target has not heard that the commit was recorded.
    assert!(!sweep_selects(&source).await, "an unsettled move");
    let settler = Settler::new(
        source.registry.clone(),
        driving.peers.clone(),
        SOURCE.to_owned(),
    );
    wait_until("the receipt to arrive", || async {
        (!Box::pin(settler.pass()).await).then_some(())
    })
    .await;
    assert!(
        !sweep_selects(&source).await,
        "the conversation is still here"
    );
    let store = Store::new(source.root.join("metadata.jsonl"));
    let back_date = || {
        let mut record = record_of(&source, &moved);
        "2026-01-01T00:00:00Z".clone_into(&mut record.updated_at);
        store.record_move(&record).expect("back-dated");
    };
    back_date();
    source.registry.expire_archives().await;
    assert!(sweep_selects(&source).await, "settled and expired");

    source.registry.remove(&session()).await.expect("removed");
    let redirect = asked_about(&source).await;
    assert_eq!(redirect.code, "session_moved");
    assert_eq!(
        redirect
            .details
            .and_then(|details| details.owner_host)
            .map(|host| host.label),
        Some("laptop".to_owned())
    );

    // Past its age the record keeps only that the session left.
    source.registry.prune_move_records().await;
    assert!(record_of(&source, &moved).forgotten);
    let gone = asked_about(&source).await;
    assert_eq!(gone.code, "session_moved");
    assert!(gone.to_string().contains("no longer known here"), "{gone}");
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn taking_a_session_back_restores_its_conversation() {
    let source = Target::new("drive-take-source");
    let target = Target::new("drive-take-target");
    let stop = CancellationToken::new();
    let (target_id, port) = serve(&target, &stop).await;
    with_session(&source).await;
    source.registry.stop(&session()).await.expect("stop");
    let moved = driver(&source, &target_id, port)
        .move_session(session(), &target_id, false, owner(false, false))
        .await
        .expect("move")
        .move_id
        .expect("a move");
    assert_eq!(ended(&source, &moved).await, MoveStep::Away);
    wait_until("the conversation to be archived", || async {
        record_of(&source, &moved).archived.then_some(())
    })
    .await;
    assert_eq!(started(&target, &moved).await, MoveStep::Running);
    target.registry.stop(&session()).await.expect("stop");
    stop.cancel();

    source
        .registry
        .take_back(
            &protocol::SessionTakeBackParams {
                session_id: session(),
                confirm: true,
            },
            SOURCE,
        )
        .await
        .expect("taken back");
    assert_eq!(live_conversations(&source), 1);
    assert!(!record_of(&source, &moved).archived);
    assert_eq!(custody(&source), Some((CustodyState::Owner, 3)));
    // What the take-back emptied expires like any archive.
    let archive = source.root.join("moves").join(format!("archive-{moved}"));
    let mut record = record_of(&source, &moved);
    "2026-01-01T00:00:00Z".clone_into(&mut record.updated_at);
    Store::new(source.root.join("metadata.jsonl"))
        .record_move(&record)
        .expect("back-dated");
    source.registry.expire_archives().await;
    assert!(!archive.exists(), "the emptied archive goes");
    assert_eq!(live_conversations(&source), 1);
}

/// Says the running agent of `host` waits for input, as its detector would.
pub(super) async fn idle(host: &Target) {
    host.registry
        .inner
        .sessions
        .write()
        .await
        .get_mut(&session())
        .expect("a session")
        .info
        .activity = Some(protocol::AgentActivity::Idle);
}

/// Records that the session of `host` runs in a sandbox.
pub(super) async fn sandboxed(host: &Target) {
    host.registry
        .inner
        .sessions
        .write()
        .await
        .get_mut(&session())
        .expect("the session")
        .info
        .sandbox = Some(Box::new(protocol::SessionSandbox {
        provider: protocol::SandboxProvider::Firecracker,
        kind: protocol::SandboxKind::Vm,
        network: protocol::SandboxNetwork::Public,
        attestation: protocol::SandboxAttestation::Channel,
        login: None,
        login_use: None,
        image: "0".repeat(64),
        base_commit: "0".repeat(40),
        branch: "sandbox/test".to_owned(),
        result: None,
        fully_exported: false,
        only_memory_left: false,
        taken: None,
        refused: Vec::new(),
    }));
}

/// Says the agent of `host` left the shell command `label` running.
async fn left_running(host: &Target, label: &str) {
    let background = serde_json::from_value(serde_json::json!({
        "revision": "1",
        "observed_at_ms": 1,
        "items": [{ "id": "task-1", "kind": "shell", "status": "running", "label": label,
                   "first_seen_ms": 1, "last_seen_ms": 1 }],
    }))
    .expect("background work");
    host.registry
        .inner
        .sessions
        .write()
        .await
        .get_mut(&session())
        .expect("a session")
        .info
        .background = Some(background);
}

fn launches(host: &Target) -> usize {
    fs::read_to_string(host.root.join("resumed")).map_or(0, |runs| runs.lines().count())
}

pub(super) async fn running(host: &Target) -> bool {
    !host
        .registry
        .inspect(&session())
        .await
        .expect("inspect")
        .state
        .is_terminal()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_live_idle_agent_is_stopped_and_starts_on_the_target() {
    let source = Target::new("drive-live-source");
    let target = Target::new("drive-live-target");
    let stop = CancellationToken::new();
    let (target_id, port) = serve(&target, &stop).await;
    with_session(&source).await;
    wait_for_file_contains(&source.root.join("resumed"), REFERENCE).await;
    idle(&source).await;
    left_running(&source, "npm run dev").await;

    // Work left running is named, and only the request to end it moves.
    let refused = driver(&source, &target_id, port)
        .move_session(session(), &target_id, true, owner(false, false))
        .await
        .expect("a plan");
    assert_eq!(codes(&refused), ["background_work"]);
    assert!(refused.blockers[0].detail.contains("npm run dev"));
    assert!(running(&source).await, "a plan stops nothing");

    let moved = driver(&source, &target_id, port)
        .move_session(session(), &target_id, false, owner(true, false))
        .await
        .expect("move")
        .move_id
        .expect("a move");
    assert_eq!(ended(&source, &moved).await, MoveStep::Away);
    assert!(!running(&source).await, "the source agent still runs");
    // The answered commit still owes the target the word that it arrived,
    // which the settlement carries once the driver let go.
    source.registry.wait_for_driver(&moved).await;
    assert!(!record_of(&target, &moved).peer_acknowledged);
    let settler = Settler::new(
        source.registry.clone(),
        PeerLinks::new(overlays("peer-b", IpAddr::V4(Ipv4Addr::LOCALHOST), port)),
        SOURCE.to_owned(),
    );
    wait_until("the receipt to arrive", || async {
        (!Box::pin(settler.pass()).await).then_some(())
    })
    .await;
    assert!(record_of(&target, &moved).peer_acknowledged);
    assert_eq!(started(&target, &moved).await, MoveStep::Running);
    wait_for_file_contains(&target.root.join("resumed"), REFERENCE).await;
    assert!(running(&target).await);
    target.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_move_of_a_live_agent_resumes_it_once() {
    let source = Target::new("drive-resume-source");
    let target = Target::new("drive-resume-target");
    let stop = CancellationToken::new();
    let (target_id, port) = serve(&target, &stop).await;
    with_session(&source).await;
    wait_for_file_contains(&source.root.join("resumed"), REFERENCE).await;
    // The target cannot take the conversation, so the stage fails.
    let held = target.root.join("relocated-home/sessions/elsewhere");
    fs::create_dir_all(&held).expect("conversation folder");
    fs::write(held.join(format!("{REFERENCE}.jsonl")), "{}\n").expect("conversation");
    idle(&source).await;

    let moved = driver(&source, &target_id, port)
        .move_session(session(), &target_id, false, owner(false, false))
        .await
        .expect("move")
        .move_id
        .expect("a move");
    assert_eq!(ended(&source, &moved).await, MoveStep::RolledBack);
    wait_until("the agent to run again", || async {
        (launches(&source) == 2 && running(&source).await).then_some(())
    })
    .await;
    assert_eq!(custody(&source), Some((CustodyState::Owner, 1)));
    assert!(!record_of(&source, &moved).restart_on_rollback);
    wait_for_file_contains(&source.root.join("typed"), "did not move this session to").await;
    source.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

/// Ends the source's daemon at `halt` of a move of a live agent, starts the
/// next one and lets it settle. Never two running agents, never none that can
/// run.
async fn a_source_that_dies_at(halt: Halt, tag: &str) {
    let mut source = Target::new(&format!("kill-{tag}-source"));
    let target = Target::new(&format!("kill-{tag}-target"));
    let stop = CancellationToken::new();
    let (target_id, port) = serve(&target, &stop).await;
    with_session(&source).await;
    wait_for_file_contains(&source.root.join("resumed"), REFERENCE).await;
    idle(&source).await;
    let mut dying = driver(&source, &target_id, port);
    dying.halt = Some(halt);
    let moved = dying
        .move_session(session(), &target_id, false, owner(false, false))
        .await
        .expect("move")
        .move_id
        .expect("a move");
    let reached = match halt {
        Halt::Fenced => MoveStep::Fenced,
        Halt::Stopping | Halt::Stopped => MoveStep::Stopping,
        Halt::Captured | Halt::Uploaded | Halt::Sent => MoveStep::Captured,
        Halt::Staged => MoveStep::Staged,
        Halt::Releasing | Halt::Committed => MoveStep::Releasing,
        Halt::PromptAtFence => unreachable!("a prompt does not end the daemon"),
    };
    wait_until("the driver to reach its halt", || async {
        (record_of(&source, &moved).step == reached).then_some(())
    })
    .await;
    dying.sessions.wait_for_driver(&moved).await;

    source.restart().await;
    let settler = Settler::new(
        source.registry.clone(),
        PeerLinks::new(overlays("peer-b", IpAddr::V4(Ipv4Addr::LOCALHOST), port)),
        SOURCE.to_owned(),
    );
    wait_until("the move to settle", || async {
        (!Box::pin(settler.pass()).await).then_some(())
    })
    .await;

    let committed = halt == Halt::Committed;
    if committed {
        assert_eq!(custody(&source), Some((CustodyState::Away, 2)), "{halt:?}");
        assert_eq!(custody(&target), Some((CustodyState::Owner, 2)), "{halt:?}");
        assert_eq!(started(&target, &moved).await, MoveStep::Running);
        assert!(!running(&source).await, "{halt:?}: two agents");
        wait_until("the conversation to be archived", || async {
            record_of(&source, &moved).archived.then_some(())
        })
        .await;
        target.registry.stop(&session()).await.expect("stop");
    } else {
        // A releasing move the target never heard a commit of is revoked.
        assert_eq!(
            custody(&source).map(|held| held.0),
            Some(CustodyState::Owner),
            "{halt:?}"
        );
        assert_eq!(custody(&target), None, "{halt:?}");
        assert_eq!(record_of(&source, &moved).step, MoveStep::RolledBack);
        // The agent the move stopped, or never stopped, runs here again.
        wait_until("the agent to run", || async {
            running(&source).await.then_some(())
        })
        .await;
        assert!(launches(&source) <= 2, "{halt:?}: {}", launches(&source));
        cleared(&source.root.join("moves").join(&moved)).await;
        source.registry.stop(&session()).await.expect("stop");
    }
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_source_that_dies_before_the_stop_keeps_its_agent() {
    a_source_that_dies_at(Halt::Fenced, "fenced").await;
    a_source_that_dies_at(Halt::Stopping, "stopping").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_source_that_dies_before_anything_left_resumes_its_agent() {
    a_source_that_dies_at(Halt::Stopped, "stopped").await;
    a_source_that_dies_at(Halt::Captured, "captured").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_source_that_dies_after_sending_takes_the_session_back_from_the_target() {
    a_source_that_dies_at(Halt::Sent, "sent").await;
    a_source_that_dies_at(Halt::Staged, "staged").await;
    a_source_that_dies_at(Halt::Releasing, "releasing").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_source_that_dies_after_the_target_committed_stays_away() {
    a_source_that_dies_at(Halt::Committed, "committed").await;
}

/// What the network loses of a commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lost {
    /// The request never reaches the target.
    Request,
    /// The target commits and its answer never arrives.
    Answer,
}

/// Relays the source's connections to `target`, losing `lost` of the commit.
async fn lossy(target: u16, lost: Lost, stop: &CancellationToken) -> u16 {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpListener, TcpStream};

    const COMMIT: &[u8] = b"\"handover.commit\"";
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind");
    let port = listener.local_addr().expect("address").port();
    let stop = stop.clone();
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                () = stop.cancelled() => break,
                accepted = listener.accept() => accepted,
            };
            let Ok((source, _address)) = accepted else {
                break;
            };
            let Ok(target) = TcpStream::connect((Ipv4Addr::LOCALHOST, target)).await else {
                continue;
            };
            let (mut from_source, mut to_source) = source.into_split();
            let (mut from_target, mut to_target) = target.into_split();
            let asked = Arc::new(AtomicBool::new(false));
            let asking = Arc::clone(&asked);
            tokio::spawn(async move {
                let mut bytes = vec![0; 64 * 1024];
                while let Ok(read @ 1..) = from_source.read(&mut bytes).await {
                    if bytes[..read]
                        .windows(COMMIT.len())
                        .any(|part| part == COMMIT)
                    {
                        asking.store(true, Ordering::SeqCst);
                        if lost == Lost::Request {
                            break;
                        }
                    }
                    if to_target.write_all(&bytes[..read]).await.is_err() {
                        break;
                    }
                }
            });
            tokio::spawn(async move {
                let mut bytes = vec![0; 64 * 1024];
                while let Ok(read @ 1..) = from_target.read(&mut bytes).await {
                    if asked.load(Ordering::SeqCst)
                        || to_source.write_all(&bytes[..read]).await.is_err()
                    {
                        break;
                    }
                }
            });
        }
    });
    port
}

/// Asserts that no commit a move captured on `source` is in a history
/// `git log --all` shows or in what `git push --mirror` sends.
fn unpublished(source: &Target) {
    let clone = source.root.join("clone");
    // The capture is in the repository, held by nothing.
    let captured: Vec<String> = git_in(&clone, &["fsck", "--unreachable", "--no-reflogs"])
        .lines()
        .filter_map(|line| line.strip_prefix("unreachable commit "))
        .filter(|commit| git_in(&clone, &["cat-file", "commit", commit]).contains("pohunek move:"))
        .map(str::to_owned)
        .collect();
    assert!(!captured.is_empty(), "no captured commit to look for");
    let mirror = source.root.join("mirror.git");
    let named = mirror.to_str().expect("utf-8");
    git_in(&clone, &["init", "-q", "--bare", named]);
    git_in(&clone, &["push", "-q", "--mirror", named]);
    let shown = git_in(&clone, &["log", "--all", "--format=%H"]);
    let sent = git_in(
        &mirror,
        &["cat-file", "--batch-all-objects", "--batch-check"],
    );
    for commit in captured {
        assert!(!shown.contains(&commit), "the log shows the capture");
        assert!(!sent.contains(&commit), "the mirror received the capture");
    }
}

/// The output of git with `arguments` in `repository`.
fn git_in(repository: &std::path::Path, arguments: &[&str]) -> String {
    let done = pohunek_test_support::git::command()
        .arg("-C")
        .arg(repository)
        .args(arguments)
        .output()
        .expect("run git");
    assert!(done.status.success(), "git {arguments:?} failed");
    String::from_utf8(done.stdout).expect("utf-8 output")
}

/// Moves a live agent over a network that loses `lost` of the commit, and lets
/// the source ask what became of it.
async fn a_commit_that_loses(lost: Lost, tag: &str) {
    let source = Target::new(&format!("lost-{tag}-source"));
    let target = Target::new(&format!("lost-{tag}-target"));
    let stop = CancellationToken::new();
    let (target_id, port) = serve(&target, &stop).await;
    with_session(&source).await;
    wait_for_file_contains(&source.root.join("resumed"), REFERENCE).await;
    idle(&source).await;
    let lossy_port = lossy(port, lost, &stop).await;

    let driving = driver(&source, &target_id, lossy_port);
    let moved = driving
        .move_session(session(), &target_id, false, owner(false, false))
        .await
        .expect("move")
        .move_id
        .expect("a move");
    driving.sessions.wait_for_driver(&moved).await;
    // Without an answer nobody runs the session here, and it says why.
    assert_eq!(record_of(&source, &moved).step, MoveStep::Releasing);
    assert_eq!(
        record_of(&source, &moved).reason.as_deref(),
        Some(protocol::MOVE_COMMIT_UNANSWERED)
    );
    assert!(!running(&source).await, "{lost:?}: runs while unsettled");
    // Waiting, the captured files are in no ref: nothing shows or publishes them.
    unpublished(&source);

    let settler = Settler::new(
        source.registry.clone(),
        PeerLinks::new(overlays("peer-b", IpAddr::V4(Ipv4Addr::LOCALHOST), port)),
        SOURCE.to_owned(),
    );
    wait_until("the move to settle", || async {
        (!Box::pin(settler.pass()).await).then_some(())
    })
    .await;

    match lost {
        Lost::Answer => {
            assert_eq!(ended(&source, &moved).await, MoveStep::Away);
            assert_eq!(started(&target, &moved).await, MoveStep::Running);
            wait_for_file_contains(&target.root.join("resumed"), REFERENCE).await;
            assert!(running(&target).await);
            assert!(!running(&source).await, "two agents");
            assert_eq!(launches(&source), 1);
            assert_eq!(launches(&target), 1);
            assert!(record_of(&source, &moved).peer_acknowledged);
            assert!(record_of(&target, &moved).peer_acknowledged);
            target.registry.stop(&session()).await.expect("stop");
        }
        Lost::Request => {
            assert_eq!(ended(&source, &moved).await, MoveStep::RolledBack);
            wait_until("the agent to run again", || async {
                (launches(&source) == 2 && running(&source).await).then_some(())
            })
            .await;
            assert_eq!(custody(&target), None);
            assert_eq!(launches(&target), 0);
            source.registry.stop(&session()).await.expect("stop");
        }
    }
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_answer_to_commit_leaves_the_session_on_the_target_alone() {
    a_commit_that_loses(Lost::Answer, "answer").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_that_never_arrives_returns_the_session_to_the_source_alone() {
    a_commit_that_loses(Lost::Request, "request").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_target_is_named_as_its_overlay_names_it() {
    let source = Target::new("drive-named-source");
    let target = Target::new("drive-named-target");
    let stop = CancellationToken::new();
    let (target_id, port) = serve(&target, &stop).await;
    with_session(&source).await;
    wait_for_file_contains(&source.root.join("resumed"), REFERENCE).await;
    idle(&source).await;
    let driving = driver(&source, &target_id, port);
    for name in ["Laptop", "peer-b", target_id.as_str()] {
        let planned = driving
            .move_session(session(), name, true, owner(false, false))
            .await
            .expect("a plan");
        assert!(
            planned.blockers.is_empty(),
            "{name}: {:?}",
            planned.blockers
        );
    }
    // An unlisted host is a finding of the plan, with the repository the
    // list would need, and an error of the move.
    let unlisted = driving
        .move_session(session(), "desktop", true, owner(false, false))
        .await
        .expect("a plan");
    assert_eq!(codes(&unlisted), ["target_not_allowed"]);
    assert!(!unlisted.blockers[0].detail.contains('<'), "{unlisted:?}");
    assert_eq!(unlisted.repository.as_deref(), Some("github.com/acme/app"));
    let refused = driving
        .move_session(session(), "desktop", false, owner(false, false))
        .await
        .expect_err("no such target");
    assert_eq!(refused.code, "move_peer_not_allowed");
    // The target that does not list this host says so, and only that waits.
    fs::write(target.root.join("move.toml"), "").expect("an empty list");
    let unwelcome = driving
        .move_session(session(), &target_id, true, owner(false, false))
        .await
        .expect("a plan");
    assert_eq!(codes(&unwelcome), ["source_not_allowed"]);
    assert!(!unwelcome.blockers[0].detail.contains('<'), "{unwelcome:?}");
    source.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_is_taken_back_while_its_handover_is_unanswered() {
    let source = Target::new("drive-unanswered-source");
    let target = Target::new("drive-unanswered-target");
    let stop = CancellationToken::new();
    let (target_id, port) = serve(&target, &stop).await;
    with_session(&source).await;
    wait_for_file_contains(&source.root.join("resumed"), REFERENCE).await;
    idle(&source).await;
    let lossy_port = lossy(port, Lost::Request, &stop).await;
    let driving = driver(&source, &target_id, lossy_port);
    let moved = driving
        .move_session(session(), &target_id, false, owner(false, false))
        .await
        .expect("move")
        .move_id
        .expect("a move");
    driving.sessions.wait_for_driver(&moved).await;
    assert_eq!(record_of(&source, &moved).step, MoveStep::Releasing);

    // The target is gone: the person takes the session back.
    source
        .registry
        .take_back(
            &protocol::SessionTakeBackParams {
                session_id: session(),
                confirm: true,
            },
            SOURCE,
        )
        .await
        .expect("taken back");
    assert_eq!(
        custody(&source).map(|held| held.0),
        Some(CustodyState::Owner)
    );
    assert_eq!(record_of(&source, &moved).step, MoveStep::TakenBack);
    stop.cancel();
}

/// The agent of `host` is in a turn, as its detector would say.
async fn working(host: &Target) {
    host.registry
        .inner
        .sessions
        .write()
        .await
        .get_mut(&session())
        .expect("a session")
        .info
        .activity = Some(protocol::AgentActivity::Working);
}

/// What a session asks of its own move.
fn own() -> Asked {
    Asked {
        end_background: false,
        unattended: true,
        requester: MoveRequester::Session,
    }
}

/// A running session in its turn on a source that lists the target with
/// `policy`, and a target that can take it.
async fn asking(tag: &str, policy: &str, stop: &CancellationToken) -> (Target, Target, Driver) {
    let source = Target::new(&format!("{tag}-source"));
    let target = Target::new(&format!("{tag}-target"));
    target.trust_main_checkout();
    let (target_id, port) = serve(&target, stop).await;
    with_session(&source).await;
    wait_for_file_contains(&source.root.join("resumed"), REFERENCE).await;
    working(&source).await;
    let driving = driver(&source, &target_id, port);
    let list = fs::read_to_string(source.root.join("move.toml")).expect("move.toml");
    private(
        &source.root.join("move.toml"),
        &format!("{list}session_may_move = \"{policy}\"\n"),
    );
    (source, target, driving)
}

fn settler_of(source: &Target, driving: &Driver) -> Settler {
    Settler::new(
        source.registry.clone(),
        driving.peers.clone(),
        SOURCE.to_owned(),
    )
    .with_config_dir(&source.root)
}

/// The step `session.inspect` shows of the move of `host`'s session.
async fn shown_step(host: &Target) -> Option<MoveStep> {
    host.registry
        .inspect(&session())
        .await
        .expect("inspect")
        .custody
        .and_then(|custody| custody.move_step)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_asks_moves_only_once_the_owner_approved() {
    let stop = CancellationToken::new();
    let (source, target, driving) = asking("ask", "ask", &stop).await;
    let to = driving
        .move_session(session(), "Laptop", true, own())
        .await
        .expect("a plan");
    assert!(to.own_session && to.blockers.is_empty(), "{to:?}");

    let asked = driving
        .move_session(session(), "Laptop", false, own())
        .await
        .expect("asked");
    assert_eq!(asked.awaits, Some(MoveAwaits::Approval));
    let moved = asked.move_id.expect("a move");
    assert_eq!(shown_step(&source).await, Some(MoveStep::Requested));
    let again = driving
        .move_session(session(), "Laptop", false, own())
        .await
        .expect("asked again");
    assert_eq!(again.move_id.as_deref(), Some(moved.as_str()));

    // Nothing happens before the approval, however idle the agent is.
    idle(&source).await;
    let settler = settler_of(&source, &driving);
    settler.pass().await;
    assert_eq!(record_of(&source, &moved).step, MoveStep::Requested);
    assert!(running(&source).await);

    working(&source).await;
    let approved = driving
        .move_session(session(), "Laptop", false, owner(false, false))
        .await
        .expect("approved");
    assert_eq!(approved.awaits, Some(MoveAwaits::TurnEnd));
    settler.pass().await;
    assert_eq!(record_of(&source, &moved).step, MoveStep::Waiting);

    idle(&source).await;
    assert_eq!(ended(&source, &moved).await, MoveStep::Away);
    assert_eq!(started(&target, &moved).await, MoveStep::Running);
    assert!(!running(&source).await);
    target.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_allowed_request_waits_for_the_turn_across_a_restart() {
    let stop = CancellationToken::new();
    let (mut source, target, driving) = asking("allow", "allow", &stop).await;
    let asked = driving
        .move_session(session(), "Laptop", false, own())
        .await
        .expect("asked");
    assert_eq!(asked.awaits, Some(MoveAwaits::TurnEnd));
    let moved = asked.move_id.expect("a move");

    // The next daemon waits on, and the agent is still in its turn.
    source.restart().await;
    working(&source).await;
    assert_eq!(record_of(&source, &moved).step, MoveStep::Waiting);
    assert_eq!(shown_step(&source).await, Some(MoveStep::Waiting));
    let settler = settler_of(&source, &driving_from(&source, &driving));
    settler.pass().await;
    assert_eq!(record_of(&source, &moved).step, MoveStep::Waiting);

    idle(&source).await;
    assert_eq!(ended(&source, &moved).await, MoveStep::Away);
    assert_eq!(started(&target, &moved).await, MoveStep::Running);
    let told = wait_for_file_contains(&target.root.join("typed"), "have arrived").await;
    assert!(told.contains("You asked for this move"), "{told}");
    target.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

/// `driving` over the registry of a restarted `source`.
fn driving_from(source: &Target, driving: &Driver) -> Driver {
    let mut next = driving.clone();
    next.sessions = source.registry.clone();
    next
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_is_refused_or_withdrawn_without_touching_the_session() {
    let stop = CancellationToken::new();
    let (source, target, driving) = asking("refused", "allow", &stop).await;
    let unlisted = driving
        .move_session(session(), "desktop", false, own())
        .await
        .expect_err("unlisted");
    assert_eq!(unlisted.code, "move_peer_not_allowed");
    // Nobody would answer the trust question of the target's agent.
    fs::remove_file(target.root.join("relocated-home/trust.json")).expect("untrusted");
    let untrusted = driving
        .move_session(session(), "Laptop", true, own())
        .await
        .expect("a plan");
    assert!(
        codes(&untrusted)
            .iter()
            .any(|code| code.starts_with("folder_trust")),
        "{untrusted:?}"
    );
    let refused = driving
        .move_session(session(), "Laptop", false, own())
        .await
        .expect_err("untrusted");
    assert_eq!(refused.code, "move_blocked");

    target.trust_main_checkout();
    let moved = driving
        .move_session(session(), "Laptop", false, own())
        .await
        .expect("asked")
        .move_id
        .expect("a move");
    let cancelled = source
        .registry
        .cancel_move(&session())
        .await
        .expect("withdrawn");
    assert_eq!(cancelled, moved);
    assert_eq!(record_of(&source, &moved).step, MoveStep::RolledBack);
    assert_eq!(shown_step(&source).await, None);
    assert_eq!(custody(&source), Some((CustodyState::Owner, 1)));
    let gone = source
        .registry
        .cancel_move(&session())
        .await
        .expect_err("nothing waits");
    assert_eq!(gone.code, "move_not_cancellable");
    assert!(running(&source).await, "the session was touched");
    source.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

impl SessionRegistry {
    /// The agent of `id` is in a turn again, as its detector would say.
    pub(crate) async fn prompt_arrives(&self, id: &SessionId) {
        if let Some(entry) = self.inner.sessions.write().await.get_mut(id) {
            entry.info.activity = Some(protocol::AgentActivity::Working);
        }
    }
}

/// The move of `host`'s session that waits for the end of a turn.
async fn waiting_move(host: &Target) -> String {
    host.registry
        .load_moves()
        .await
        .expect("the move records")
        .into_iter()
        .find(|record| record.step == MoveStep::Waiting)
        .expect("a waiting move")
        .move_id
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prompt_before_the_fence_keeps_the_request_waiting() {
    let stop = CancellationToken::new();
    let (source, target, driving) = asking("prompted", "allow", &stop).await;
    let first = driving
        .move_session(session(), "Laptop", false, own())
        .await
        .expect("asked")
        .move_id
        .expect("a move");

    idle(&source).await;
    let mut prompted = driving.clone();
    prompted.halt = Some(Halt::PromptAtFence);
    Box::pin(prompted.carry_waiting(&first)).await;
    let rolled = record_of(&source, &first);
    assert_eq!(rolled.step, MoveStep::RolledBack);
    assert_eq!(rolled.reason.as_deref(), Some("session_not_idle"));
    assert!(running(&source).await, "the agent was stopped");
    assert_eq!(launches(&source), 1);
    assert_eq!(shown_step(&source).await, Some(MoveStep::Waiting));

    let second = waiting_move(&source).await;
    assert_ne!(second, first);
    idle(&source).await;
    Box::pin(driving.carry_waiting(&second)).await;
    assert_eq!(ended(&source, &second).await, MoveStep::Away);
    assert_eq!(started(&target, &second).await, MoveStep::Running);
    target.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_nobody_answers_expires_and_leaves_the_session() {
    let stop = CancellationToken::new();
    let (source, _target, driving) = asking("expired", "ask", &stop).await;
    let moved = driving
        .move_session(session(), "Laptop", false, own())
        .await
        .expect("asked")
        .move_id
        .expect("a move");
    let mut record = record_of(&source, &moved);
    record.request.as_mut().expect("a request").deadline_at =
        Some("2000-01-01T00:00:00Z".to_owned());
    source
        .registry
        .commit_move_step(None, &record)
        .await
        .expect("an old request");

    settler_of(&source, &driving).pass().await;
    let expired = record_of(&source, &moved);
    assert_eq!(expired.step, MoveStep::RolledBack);
    assert_eq!(expired.reason.as_deref(), Some("request_expired"));
    assert_eq!(shown_step(&source).await, None);
    assert_eq!(custody(&source), Some((CustodyState::Owner, 1)));
    assert!(running(&source).await, "the session was touched");
    source.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

/// The agent hears once where it is now and what the move ended, under names
/// that cannot break the line it is typed as.
#[tokio::test(flavor = "multi_thread")]
async fn the_agent_of_a_moved_session_is_told_once_what_the_move_did() {
    let source = Target::new("note-source");
    let target = Target::new("note-target");
    let stop = CancellationToken::new();
    let (target_id, port) = serve(&target, &stop).await;
    with_session(&source).await;
    wait_for_file_contains(&source.root.join("resumed"), REFERENCE).await;
    idle(&source).await;
    left_running(&source, "dev\u{1b}server").await;

    let moved = driver(&source, &target_id, port)
        .move_session(session(), &target_id, false, owner(true, false))
        .await
        .expect("move")
        .move_id
        .expect("a move");
    assert_eq!(ended(&source, &moved).await, MoveStep::Away);
    assert_eq!(started(&target, &moved).await, MoveStep::Running);
    let told = wait_for_file_contains(&target.root.join("typed"), "their instruction").await;
    assert!(
        told.contains("Pohunek moved this session from host"),
        "{told}"
    );
    assert!(told.contains("shell command `dev server`"), "{told}");
    assert!(!told.contains("have arrived"), "{told}");

    let cwd = target
        .registry
        .inspect(&session())
        .await
        .expect("inspect")
        .cwd;
    wait_until("the note to be paid", || async {
        target
            .registry
            .owed_move_note(&session(), &cwd)
            .await
            .is_none()
            .then_some(())
    })
    .await;
    target.registry.stop(&session()).await.expect("stop");
    target.registry.resume(&session()).await.expect("resume");
    assert_eq!(target.registry.owed_move_note(&session(), &cwd).await, None);
    target.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

/// A plan or move of the session's own request that ends its background work.
fn own_ending_background() -> Asked {
    Asked {
        end_background: true,
        ..own()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_ends_work_says_so_until_it_is_approved() {
    let stop = CancellationToken::new();
    let (source, _target, driving) = asking("ends", "ask", &stop).await;
    let notifications =
        NotificationService::open(&source.root.join("notices")).expect("notifications");
    source
        .registry
        .bind_move_notice_sink(MoveNoticeSink::new(notifications.clone()));
    left_running(&source, "npm run dev").await;
    driving
        .move_session(session(), "Laptop", false, own_ending_background())
        .await
        .expect("asked");

    let asked = source
        .registry
        .inspect(&session())
        .await
        .expect("inspect")
        .custody
        .expect("a request");
    assert_eq!(asked.situation, Some(MoveSituation::AwaitingApproval));
    let noticed = notifications
        .list(NotificationListParams::default())
        .expect("notices");
    let body = serde_json::to_string(&noticed).expect("json");
    assert!(
        body.contains("The move ends shell command `npm run dev`"),
        "{body}"
    );
    let planned = driving
        .move_session(session(), "Laptop", true, owner(false, false))
        .await
        .expect("what approving ends");
    assert_eq!(
        planned
            .warnings
            .iter()
            .map(|warning| warning.code.as_str())
            .collect::<Vec<_>>(),
        ["background_work_ends"]
    );
    let waiting = driving
        .move_session(session(), "desktop", true, owner(false, false))
        .await
        .expect_err("one request at a time");
    let pending = asked.peer.as_ref().expect("the target of the request");
    let withdraw = format!(
        "`pohunek session move {} {} --cancel`",
        pending.label,
        session().0
    );
    assert!(waiting.msg.contains(&withdraw), "{}", waiting.msg);

    driving
        .move_session(session(), "Laptop", false, owner(false, false))
        .await
        .expect("approved");
    let approved = source
        .registry
        .inspect(&session())
        .await
        .expect("inspect")
        .custody
        .expect("a request");
    assert_eq!(approved.situation, Some(MoveSituation::MovesAfterTurn));
    source.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_target_without_a_name_is_labelled_with_what_reaches_it() {
    let stop = CancellationToken::new();
    let source = Target::new("unnamed-source");
    let target = Target::new("unnamed-target");
    target.trust_main_checkout();
    let (target_id, port) = serve(&target, &stop).await;
    with_session(&source).await;
    wait_for_file_contains(&source.root.join("resumed"), REFERENCE).await;
    working(&source).await;
    let mut driving = driver(&source, &target_id, port);
    let mut unnamed = peer(Some("peer-b"), IpAddr::V4(Ipv4Addr::LOCALHOST));
    unnamed.display_name = None;
    let overlay: Arc<dyn OverlayTransport> = Arc::new(ScriptedOverlay::listing(vec![unnamed]));
    driving.peers = PeerLinks::new(
        OverlayRegistry::new(vec![
            ConfiguredTransport::new(overlay, port).expect("configured overlay")
        ])
        .expect("registry"),
    );

    driving
        .move_session(session(), &target_id, false, own())
        .await
        .expect("asked");

    let label = source
        .registry
        .inspect(&session())
        .await
        .expect("inspect")
        .custody
        .and_then(|custody| custody.peer)
        .map(|peer| peer.label);
    // `--host` takes the overlay's peer id and not the daemon's id.
    assert_eq!(label.as_deref(), Some("peer-b"));
    source.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_for_an_ambiguous_target_is_refused_rather_than_called_unlisted() {
    let stop = CancellationToken::new();
    let (source, _target, driving) = asking("twice", "ask", &stop).await;
    let list = fs::read_to_string(source.root.join("move.toml")).expect("move.toml");
    let host_id = list.split('"').nth(1).expect("the host id").to_owned();
    private(
        &source.root.join("move.toml"),
        &format!(
            "{list}[[send]]\nhost_id = \"{host_id}\"\npeer = \"netbird:peer-c\"\n\
             projects = []\n"
        ),
    );

    let refused = driving
        .move_session(session(), &host_id, true, owner(false, false))
        .await
        .expect_err("two targets of one id");

    assert!(refused.msg.contains("reason=ambiguous"), "{}", refused.msg);
    source.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

/// The send list names the repositories that may move to a host.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_the_list_does_not_name_does_not_move() {
    let source = Target::new("guard-project-source");
    let target = Target::new("guard-project-target");
    let stop = CancellationToken::new();
    let (target_id, port) = serve(&target, &stop).await;
    with_session(&source).await;
    idle(&source).await;
    let driving = driver(&source, &target_id, port);
    private(
        &source.root.join("move.toml"),
        &format!(
            "[[send]]\nhost_id = \"{target_id}\"\npeer = \"netbird:peer-b\"\n\
             projects = [\"github.com/acme/other\"]\n"
        ),
    );

    let planned = driving
        .move_session(session(), &target_id, true, owner(false, false))
        .await
        .expect("plan");

    assert!(
        codes(&planned).contains(&"project_not_allowed"),
        "{planned:?}"
    );
    source.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

/// A session with a live child, or a live parent, stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_with_a_live_relative_does_not_leave() {
    let source = Target::new("guard-relatives");
    with_session(&source).await;
    idle(&source).await;
    for code in ["live_child", "live_parent"] {
        let other = source
            .registry
            .create(params())
            .await
            .expect("another session");
        let (child, parent) = if code == "live_child" {
            (other.id.clone(), session())
        } else {
            (session(), other.id.clone())
        };
        source
            .registry
            .adopt(&protocol::SessionAdoptParams {
                session_id: child,
                new_parent: parent,
            })
            .await
            .expect("adopt");
        let found = source.registry.busy_blockers(&session(), false).await;
        assert!(
            found.iter().any(|finding| finding.code == code),
            "{code}: {found:?}"
        );
        source
            .registry
            .stop(&other.id)
            .await
            .expect("stop the relative");
    }
    source.registry.stop(&session()).await.expect("stop");
}

/// A session moves with a worktree of its own and a conversation the agent
/// reported; without either it is refused and its agent goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_in_the_project_checkout_does_not_leave() {
    a_started_session_does_not_leave("guard-checkout", None, "not_a_worktree_session").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_with_no_reported_conversation_does_not_leave() {
    a_started_session_does_not_leave("guard-silent", Some("topic"), "missing_conversation").await;
}

/// Starts an agent in the project checkout of a source, or on a worktree of
/// `branch`, and asserts that both the plan and the move name `code`.
async fn a_started_session_does_not_leave(tag: &str, branch: Option<&str>, code: &str) {
    let source = Target::new(&format!("{tag}-source"));
    let target = Target::new(&format!("{tag}-target"));
    target.trust_main_checkout();
    let stop = CancellationToken::new();
    let (target_id, port) = serve(&target, &stop).await;
    fs::write(source.root.join("stays"), "").expect("keep the agent up");
    let started = source
        .registry
        .create(SessionNewParams {
            agent: "codex".to_owned(),
            cwd: branch.is_none().then(|| source.repo.clone()),
            repo: branch.map(|_| source.repo.clone()),
            branch: branch.map(str::to_owned),
            ..params()
        })
        .await
        .expect("start an agent");
    source
        .registry
        .inner
        .sessions
        .write()
        .await
        .get_mut(&started.id)
        .expect("the session")
        .info
        .activity = Some(protocol::AgentActivity::Idle);
    let driving = driver(&source, &target_id, port);

    let planned = driving
        .move_session(started.id.clone(), &target_id, true, owner(false, false))
        .await
        .expect("plan");
    let refused = driving
        .move_session(started.id.clone(), &target_id, false, owner(false, false))
        .await
        .expect_err("nothing to carry");

    assert_eq!(codes(&planned), [code], "{planned:?}");
    assert_eq!(refused.code, "move_blocked");
    let kept = source.registry.inspect(&started.id).await.expect("inspect");
    assert!(!kept.state.is_terminal(), "the agent was not stopped");
    source.registry.stop(&started.id).await.expect("stop");
    stop.cancel();
}

/// A sandboxed session stays: what runs in a sandbox never starts on a host.
#[tokio::test(flavor = "multi_thread")]
async fn a_sandboxed_session_does_not_leave() {
    let source = Target::new("guard-sandbox-source");
    let target = Target::new("guard-sandbox-target");
    target.trust_main_checkout();
    let stop = CancellationToken::new();
    let (target_id, port) = serve(&target, &stop).await;
    with_session(&source).await;
    idle(&source).await;
    let driving = driver(&source, &target_id, port);
    sandboxed(&source).await;

    let planned = driving
        .move_session(session(), &target_id, true, owner(false, false))
        .await
        .expect("plan");
    let refused = driving
        .move_session(session(), &target_id, false, owner(false, false))
        .await
        .expect_err("a sandboxed session");

    assert_eq!(codes(&planned), ["sandboxed_session"], "{planned:?}");
    assert_eq!(refused.code, "move_blocked");
    assert!(running(&source).await, "the agent was not stopped");
    source.registry.stop(&session()).await.expect("stop");
    stop.cancel();
}

/// A policy that arrives with the worktree counts too: the move is rolled back
/// and the session stays with its owner.
#[tokio::test(flavor = "multi_thread")]
async fn a_worktree_that_brings_a_sandbox_requirement_is_not_taken() {
    let source = Target::new("guard-policy-source");
    let target = Target::new("guard-policy-target");
    target.trust_main_checkout();
    let stop = CancellationToken::new();
    let (target_id, port) = serve(&target, &stop).await;
    with_session(&source).await;
    idle(&source).await;
    let policy = super::move_take_over::worktree(&source)
        .await
        .join(".pohunek");
    fs::create_dir_all(&policy).expect("policy dir");
    fs::write(policy.join("sandbox.toml"), "required = true\\n").expect("policy");
    let driving = driver(&source, &target_id, port);

    let moved = driving
        .move_session(session(), &target_id, false, owner(false, false))
        .await
        .expect("move");
    let move_id = moved.move_id.expect("a move");

    assert_eq!(ended(&source, &move_id).await, MoveStep::RolledBack);
    assert_eq!(custody(&source), Some((CustodyState::Owner, 1)));
    assert_eq!(custody(&target), None);
    let reason = record_of(&source, &move_id).reason.unwrap_or_default();
    assert_eq!(reason, "move_blocked");
    stop.cancel();
}
