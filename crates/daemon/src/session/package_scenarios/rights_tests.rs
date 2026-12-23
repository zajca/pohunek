//! Where the rights classifier places a caller across a session's launch and
//! a daemon restart, and which rights a restored session holds.
//!
//! A session's worker is the ancestor of every process of the session, so the
//! daemon records it before the worker forks the PTY child, on a launch and on
//! a resume alike. A restart adopts the live worker and takes its identity from
//! it. The restore paths that leave a session without a worker (a
//! reconnecting, refused or unreachable runtime) are in the reconcile
//! scenarios.

// Rust guideline compliant 2026-11-16

use protocol::SessionId;

use super::test_fixture::{Fixture, Package, RUNTIME};
use crate::procwatch::{HostInspector, ProcessIdentity, ProcessInspector as _};
use crate::session::rights::CallerClass;
use crate::session::tests::{params, temp_dir, temp_store_path};
use crate::session::ControlPeer;

const PROFILE: &str = "rights-worker";

fn profile_text(spawn_profiles: &str) -> String {
    format!(
        "base = \"shell\"\nprogram = \"/bin/sh\"\nargs = [\"-c\", \"exec sleep 600\"]\n\n\
         [rights]\nspawn_profiles = {spawn_profiles}\n"
    )
}

/// The processes the worker `pid` forked, read from the kernel; empty where
/// the process table does not list them.
fn children_of(pid: u32) -> Vec<ProcessIdentity> {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    let inspector = HostInspector::new();
    tasks
        .flatten()
        .filter_map(|task| std::fs::read_to_string(task.path().join("children")).ok())
        .flat_map(|children| {
            children
                .split_whitespace()
                .filter_map(|child| child.parse::<u32>().ok())
                .collect::<Vec<_>>()
        })
        .filter_map(|child| inspector.identity(child).ok().flatten())
        .collect()
}

/// Asserts the worker and every process it forked are placed in `id`.
async fn assert_worker_tree_is_placed(fixture: &Fixture, id: &SessionId, worker: ProcessIdentity) {
    let (class, keep) = fixture
        .registry
        .classify_caller(&ControlPeer::for_test(worker))
        .await;
    assert_eq!(class, CallerClass::Session(id.clone()));
    assert!(keep);
    if cfg!(target_os = "linux") {
        let children = children_of(worker.pid);
        assert!(
            !children.is_empty(),
            "the worker forked the PTY child before the launch commit"
        );
        for child in children {
            let (class, _keep) = fixture
                .registry
                .classify_caller(&ControlPeer::for_test(child))
                .await;
            assert_eq!(
                class,
                CallerClass::Session(id.clone()),
                "a process below the worker is never the owner"
            );
        }
    }
}

async fn create(fixture: &Fixture) -> SessionId {
    fixture
        .registry
        .create(protocol::SessionNewParams {
            agent: PROFILE.to_owned(),
            cwd: Some(temp_dir("rights-cwd")),
            ..params()
        })
        .await
        .expect("a session of the rights profile")
        .id
}

/// The roots a live entry holds.
async fn roots_of(
    fixture: &Fixture,
    id: &SessionId,
) -> (Option<ProcessIdentity>, Option<ProcessIdentity>) {
    let sessions = fixture.registry.inner.sessions.write().await;
    let entry = sessions.get(id).expect("the session is held");
    (entry.root_process, entry.worker_root)
}

#[tokio::test]
async fn a_process_below_a_launching_worker_is_placed_in_its_session() {
    let fixture = Fixture::new("rights-launch-window");
    fixture.write_profile(PROFILE, &profile_text("[]"));
    let gate = fixture.registry.hold_next_launch_commit();
    let creating = tokio::spawn({
        let registry = fixture.registry.clone();
        async move {
            registry
                .create(protocol::SessionNewParams {
                    agent: PROFILE.to_owned(),
                    cwd: Some(temp_dir("rights-cwd")),
                    ..params()
                })
                .await
        }
    });
    tokio::time::timeout(
        pohunek_test_support::wait::HANG_GUARD,
        gate.entered.notified(),
    )
    .await
    .expect("the launch parks before its entry is installed");

    let launches = fixture.registry.launching_for_test();
    let [launching] = launches.as_slice() else {
        panic!("one launch is in flight: {launches:?}");
    };
    let worker = fixture
        .registry
        .launch_worker_for_test(launching)
        .expect("the launch recorded its worker before the PTY child ran");
    assert_worker_tree_is_placed(&fixture, launching, worker).await;

    gate.release.notify_one();
    let created = creating
        .await
        .expect("create task joins")
        .expect("the launch completes");
    let (root, worker_root) = roots_of(&fixture, &created.id).await;
    assert!(root.is_some(), "the PTY root is recorded");
    assert_eq!(worker_root, Some(worker));
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

#[tokio::test]
async fn a_restored_session_keeps_its_launch_rights_and_a_verified_root() {
    let store_path = temp_store_path("rights-restore");
    let fixture = Fixture::with_store("rights-restore", store_path);
    fixture.write_profile(PROFILE, &profile_text("[\"narrow\"]"));
    let id = create(&fixture).await;
    let launched = fixture
        .registry
        .session_profile_rights(&id)
        .await
        .expect("the session is held");
    assert_eq!(launched.spawn_profiles, Some(vec!["narrow".to_owned()]));

    // The owner widens the profile while the daemon is down.
    fixture.write_profile(PROFILE, &profile_text("[\"narrow\", \"wide\"]"));
    let restarted = fixture.reopen_with_workers().await;
    restarted
        .registry
        .reconcile_workers()
        .await
        .expect("startup reconciliation");

    let restored = restarted
        .registry
        .session_profile_rights(&id)
        .await
        .expect("the restarted daemon adopts the session");
    assert_eq!(
        restored.spawn_profiles,
        Some(vec!["narrow".to_owned()]),
        "a restart never widens a session's launch rights"
    );
    let (root, worker_root) = roots_of(&restarted, &id).await;
    let root = root.expect("the adopted session has a PTY root");
    assert!(
        worker_root.is_some(),
        "the adopted session has a worker root"
    );
    let (class, _keep) = restarted
        .registry
        .classify_caller(&ControlPeer::for_test(root))
        .await;
    assert!(
        matches!(class, CallerClass::Session(ref held) | CallerClass::OwnerShell(ref held) if *held == id),
        "the verified root places its own tree: {class:?}"
    );

    // Removing the record drops the rights with it.
    restarted
        .registry
        .stop(&id)
        .await
        .expect("stop the adopted session");
    restarted
        .registry
        .remove(&id)
        .await
        .expect("remove the session");
    assert!(restarted
        .registry
        .session_profile_rights(&id)
        .await
        .is_none());
}

#[tokio::test]
async fn a_process_below_a_resumed_worker_is_placed_in_its_session() {
    let (fixture, _package, dir, mut gate, _store) =
        super::tests::session_fixture("rights-resume-window").await;
    let created = fixture
        .registry
        .create(super::tests::new_params(&dir))
        .await
        .expect("create");
    std::io::Write::write_all(&mut gate, b"go\n").expect("release the exit gate");
    fixture
        .registry
        .wait_for_exit(&created.id, pohunek_test_support::wait::HANG_GUARD)
        .await
        .expect("the session exits");

    let hold = fixture.registry.hold_next_launch_commit();
    let resuming = tokio::spawn({
        let registry = fixture.registry.clone();
        let id = created.id.clone();
        async move { registry.resume(&id).await }
    });
    tokio::time::timeout(
        pohunek_test_support::wait::HANG_GUARD,
        hold.entered.notified(),
    )
    .await
    .expect("the resume parks before its entry is installed");

    // The entry of the ended runtime is still registered; the new worker is
    // placed through the launch reservation.
    let worker = fixture
        .registry
        .launch_worker_for_test(&created.id)
        .expect("the relaunch recorded its worker");
    assert_worker_tree_is_placed(&fixture, &created.id, worker).await;

    hold.release.notify_one();
    resuming
        .await
        .expect("resume task joins")
        .expect("the resume completes");
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// Rewrites the stored record of `id` as a daemon before launch rights and
/// worker identities were recorded wrote it.
fn strip_recorded_rights(store: &std::path::Path, id: &SessionId) {
    let store = crate::store::Store::new(store.to_path_buf());
    let mut record = store
        .load_sessions()
        .expect("load the sessions")
        .into_iter()
        .find(|record| record.session_id == id.0)
        .expect("the session is stored");
    record.launch_rights = None;
    record.worker_process = None;
    store
        .record_session(&record)
        .expect("rewrite the session record");
}

fn stored_launch_rights(
    store: &std::path::Path,
    id: &SessionId,
) -> Option<crate::store::LaunchRights> {
    crate::store::Store::new(store.to_path_buf())
        .load_sessions()
        .expect("load the sessions")
        .into_iter()
        .find(|record| record.session_id == id.0)
        .expect("the session is stored")
        .launch_rights
}

#[tokio::test]
async fn a_session_recorded_before_launch_rights_takes_the_file_once_and_never_widens() {
    let store_path = temp_store_path("rights-pre-record");
    let fixture = Fixture::with_store("rights-pre-record", store_path.clone());
    fixture.write_profile(PROFILE, &profile_text("[\"narrow\"]"));
    let id = create(&fixture).await;
    strip_recorded_rights(&store_path, &id);
    assert!(stored_launch_rights(&store_path, &id).is_none());

    let restarted = fixture.reopen_with_workers().await;
    restarted
        .registry
        .reconcile_workers()
        .await
        .expect("startup reconciliation");
    let first = restarted
        .registry
        .session_profile_rights(&id)
        .await
        .expect("the restarted daemon adopts the session");
    assert_eq!(
        first.spawn_profiles,
        Some(vec!["narrow".to_owned()]),
        "the first use takes the profile file as it reads"
    );
    assert_eq!(
        stored_launch_rights(&store_path, &id).map(|held| held.spawn_profiles),
        Some(Some(vec!["narrow".to_owned()])),
        "the first-use snapshot is stored at once"
    );

    // A profile widened afterwards never widens the session, not even across
    // another restart.
    restarted.write_profile(PROFILE, &profile_text("[\"narrow\", \"wide\"]"));
    let again = restarted.reopen_with_workers().await;
    again
        .registry
        .reconcile_workers()
        .await
        .expect("startup reconciliation");
    let held = again
        .registry
        .session_profile_rights(&id)
        .await
        .expect("the session is adopted again");
    assert_eq!(held.spawn_profiles, Some(vec!["narrow".to_owned()]));

    again.registry.stop(&id).await.expect("stop the session");
}

/// The first-use snapshot adds only the rights field to the durable record, so
/// a stop intent committed meanwhile, and anything else the record holds that
/// the in-memory entry does not, stays.
#[tokio::test]
async fn the_first_use_snapshot_writes_only_the_rights_and_keeps_a_committed_stop_intent() {
    let store_path = temp_store_path("rights-first-use-keeps-intent");
    let fixture = Fixture::with_store("rights-first-use-keeps-intent", store_path.clone());
    fixture.write_profile(PROFILE, &profile_text("[\"narrow\"]"));
    let id = create(&fixture).await;
    strip_recorded_rights(&store_path, &id);

    let restarted = fixture.reopen_with_workers().await;
    restarted
        .registry
        .reconcile_workers()
        .await
        .expect("startup reconciliation");

    // A stop commits its durable intent after the daemon adopted the session
    // and before the first rights lookup.
    let store = crate::store::Store::new(store_path.clone());
    let mut record = store
        .load_sessions()
        .expect("load the sessions")
        .into_iter()
        .find(|record| record.session_id == id.0)
        .expect("the session is stored");
    record.desired_state = crate::store::DesiredState::Stopped;
    "2099-01-01T00:00:00Z".clone_into(&mut record.info.updated_at);
    store.record_session(&record).expect("commit the intent");

    restarted
        .registry
        .session_profile_rights(&id)
        .await
        .expect("the session holds rights");

    let stored = store
        .load_sessions()
        .expect("load the sessions")
        .into_iter()
        .find(|record| record.session_id == id.0)
        .expect("the session is stored");
    assert_eq!(stored.desired_state, crate::store::DesiredState::Stopped);
    assert_eq!(stored.info.updated_at, "2099-01-01T00:00:00Z");
    assert_eq!(
        stored.launch_rights.map(|held| held.spawn_profiles),
        Some(Some(vec!["narrow".to_owned()])),
        "the snapshot is stored beside the intent"
    );

    restarted
        .registry
        .stop(&id)
        .await
        .expect("stop the session");
}

/// A whole-record write built before the rights existed cannot land after the
/// first-use write and erase the stored snapshot.
#[tokio::test]
async fn a_whole_record_write_built_before_the_first_use_snapshot_cannot_erase_it() {
    let store_path = temp_store_path("rights-first-use-vs-record-write");
    let fixture = Fixture::with_store("rights-first-use-vs-record-write", store_path.clone());
    fixture.write_profile(PROFILE, &profile_text("[\"narrow\"]"));
    let id = create(&fixture).await;
    strip_recorded_rights(&store_path, &id);

    let restarted = fixture.reopen_with_workers().await;
    restarted
        .registry
        .reconcile_workers()
        .await
        .expect("startup reconciliation");
    let gate = crate::session::tests::armed_entry_record_hold(&restarted.registry);
    let writer = {
        let registry = restarted.registry.clone();
        let id = id.clone();
        tokio::spawn(async move {
            registry
                .write_entry_record(&id, |entry| {
                    crate::session::SessionRegistry::session_record(
                        &id,
                        entry,
                        entry.desired_state,
                        None,
                    )
                })
                .await
        })
    };
    gate.entered.notified().await;

    let lookup = {
        let registry = restarted.registry.clone();
        let id = id.clone();
        tokio::spawn(async move { registry.session_profile_rights(&id).await })
    };
    // The lookup holds its rights in memory and waits for the parked writer
    // before it stores them; with no lock it would store them now.
    for _ in 0..50 {
        if stored_launch_rights(&store_path, &id).is_some() {
            break;
        }
        // timing-allowed: #2005 the bounded poll is the window for an unserialized write
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    gate.release.notify_one();
    writer
        .await
        .expect("writer task")
        .expect("the record write lands");
    lookup
        .await
        .expect("lookup task")
        .expect("the session holds rights");

    assert_eq!(
        stored_launch_rights(&store_path, &id).map(|held| held.spawn_profiles),
        Some(Some(vec!["narrow".to_owned()])),
        "the snapshot outlives the earlier whole-record write"
    );

    restarted
        .registry
        .stop(&id)
        .await
        .expect("stop the session");
}

/// Answers one request sent by the PTY root of the session `id`.
async fn call_from(
    fixture: &Fixture,
    id: &SessionId,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, protocol::ProtocolError> {
    let (root, _worker_root) = roots_of(fixture, id).await;
    let peer = ControlPeer::for_test(root.expect("the session has a PTY root"));
    let (class, _keep) = fixture.registry.classify_caller(&peer).await;
    assert_eq!(class, CallerClass::Session(id.clone()));
    let state = crate::api::DaemonState::new(
        crate::api::HealthInfo::new("test"),
        fixture.registry.clone(),
        std::sync::Arc::new(crate::governance::HostGovernanceService::open_test()),
        crate::test_support::overlay_registry(),
        crate::api::OverlaySource::Default,
    )
    .with_control_peer(Some(std::sync::Arc::new(peer)));
    let request = protocol::Request::new("rights", method, params).expect("valid request");
    crate::api::handle_request(&request, &state)
        .await
        .into_result()
}

async fn set_enabled(fixture: &Fixture, package: &Package, enabled: bool) {
    fixture
        .registry
        .packages()
        .package_set_enabled(protocol::PackageSetEnabledParams {
            digest: package.digest.clone(),
            enabled,
        })
        .await
        .expect("change the enabled state");
}

/// Asserts the rights gate lets `method` through: parameters no method accepts
/// end in the method's own error.
async fn assert_passes_the_gate(fixture: &Fixture, id: &SessionId, method: &str) {
    let answer = call_from(fixture, id, method, serde_json::json!(5)).await;
    let error = answer.expect_err("the parameters are not an object");
    assert_ne!(error.code, "session_right_denied", "{method}: {error:?}");
}

async fn assert_limited(fixture: &Fixture, id: &SessionId) {
    let answer = call_from(
        fixture,
        id,
        protocol::method::PROJECT_ADD,
        serde_json::json!(5),
    )
    .await;
    let error = answer.expect_err("refused");
    assert_eq!(error.code, "session_right_denied", "{error:?}");
    assert!(error.msg.contains("reason=profile_limited"), "{error:?}");
}

/// Asserts a session of a bare runtime keeps the host-mutating methods and may
/// spawn, and enables its disabled package again from inside itself.
async fn assert_bare_session_unlimited(fixture: &Fixture, id: &SessionId, package: &Package) {
    for method in [
        protocol::method::PROJECT_ADD,
        protocol::method::INTEGRATION_INSTALL,
    ] {
        assert_passes_the_gate(fixture, id, method).await;
    }
    let child = call_from(
        fixture,
        id,
        protocol::method::SESSION_NEW,
        serde_json::json!({ "agent": "shell", "cwd": temp_dir("rights-child"), "cols": 80, "rows": 24 }),
    )
    .await
    .expect("the session spawns");
    let child = child["session"]["id"]
        .as_str()
        .or_else(|| child["id"].as_str())
        .expect("a session id");
    fixture
        .registry
        .stop(&SessionId(child.to_owned()))
        .await
        .expect("stop the child");
    call_from(
        fixture,
        id,
        protocol::method::PACKAGE_SET_ENABLED,
        serde_json::json!({ "digest": package.digest, "enabled": true }),
    )
    .await
    .expect("the session enables the package again");
    // What a sandbox brought out is the owner's to judge, never a session's.
    for method in [
        protocol::method::SANDBOX_TAKE,
        protocol::method::SANDBOX_SETUP,
        protocol::method::SESSION_REMOVE_DISCARDING_WORK,
        protocol::method::PROJECT_SET_SANDBOX,
    ] {
        let answer = call_from(fixture, id, method, serde_json::json!(5)).await;
        let error = answer.expect_err("refused");
        assert_eq!(error.code, "session_right_denied", "{method}: {error:?}");
        assert!(
            error.msg.contains("reason=owner_only"),
            "{method}: {error:?}"
        );
    }
}

/// A bare runtime has no profile, so disabling its package, which blocks fresh
/// launches, limits no running session. The package stays installed while the
/// session holds it.
#[tokio::test]
async fn a_bare_runtime_session_is_not_limited_by_disabling_its_package() {
    let (fixture, package, dir, _gate, _store) =
        super::tests::session_fixture("rights-bare-disabled").await;
    let created = fixture
        .registry
        .create(super::tests::new_params(&dir))
        .await
        .expect("create");
    set_enabled(&fixture, &package, false).await;
    assert_eq!(
        fixture
            .registry
            .packages()
            .package_uninstall(protocol::PackageUninstallParams {
                digest: package.digest.clone(),
                remove_modified: false,
            })
            .await
            .expect_err("the running session holds the package"),
        protocol::PackageErrorKind::Referenced
    );

    assert_bare_session_unlimited(&fixture, &created.id, &package).await;
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// A resume of a bare runtime session while its package is disabled records no
/// limit, so none outlives the disabling.
#[tokio::test]
async fn a_bare_runtime_session_resumed_under_a_disabled_package_is_not_limited() {
    let (fixture, package, dir, mut gate, store_path) =
        super::tests::session_fixture("rights-bare-resumed").await;
    let created = fixture
        .registry
        .create(super::tests::new_params(&dir))
        .await
        .expect("create");
    std::io::Write::write_all(&mut gate, b"go\n").expect("release the exit gate");
    fixture
        .registry
        .wait_for_exit(&created.id, pohunek_test_support::wait::HANG_GUARD)
        .await
        .expect("the session exits");
    set_enabled(&fixture, &package, false).await;
    fixture
        .registry
        .resume(&created.id)
        .await
        .expect("a resume runs the pinned definition");
    assert_eq!(
        stored_launch_rights(&store_path, &created.id).map(|held| held.spawn_profiles),
        Some(None)
    );

    assert_bare_session_unlimited(&fixture, &created.id, &package).await;
    assert_eq!(
        fixture
            .registry
            .session_profile_rights(&created.id)
            .await
            .expect("the session is held")
            .spawn_profiles,
        None
    );
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// A live session of the fixture's bare runtime whose stored record holds an
/// empty spawn list, as a resume under a disabled package stored it in releases
/// up to v0.48.0, adopted by a restarted daemon. `checkout` says whether the
/// record keeps its launch checkout.
async fn adopted_with_a_stored_closed_list(
    tag: &str,
    checkout: bool,
) -> (Fixture, Package, std::fs::File, SessionId) {
    let (fixture, package, dir, gate, store_path) = super::tests::session_fixture(tag).await;
    let id = fixture
        .registry
        .create(super::tests::new_params(&dir))
        .await
        .expect("create")
        .id;
    let store = crate::store::Store::new(store_path);
    let mut record = store
        .load_sessions()
        .expect("load the sessions")
        .into_iter()
        .find(|record| record.session_id == id.0)
        .expect("the session is stored");
    record.launch_rights = Some(crate::store::LaunchRights {
        owner_equivalent: false,
        spawn_profiles: Some(Vec::new()),
    });
    let recovery = record.recovery.as_mut().expect("a recovery binding");
    assert!(recovery.profile_revision.is_none());
    assert!(recovery.launch_checkout.is_some());
    if !checkout {
        recovery.launch_checkout = None;
    }
    store.record_session(&record).expect("rewrite the record");

    let restarted = fixture.reopen_with_workers().await;
    restarted
        .registry
        .reconcile_workers()
        .await
        .expect("startup reconciliation");
    (restarted, package, gate, id)
}

/// The stored list of a bare launch limits nothing, whether the package is
/// served or not.
#[tokio::test]
async fn a_stored_closed_list_does_not_limit_an_adopted_bare_runtime_session() {
    let (fixture, package, _gate, id) =
        adopted_with_a_stored_closed_list("rights-stored-closed", true).await;
    set_enabled(&fixture, &package, false).await;
    assert_passes_the_gate(&fixture, &id, protocol::method::PROJECT_ADD).await;
    set_enabled(&fixture, &package, true).await;
    assert_passes_the_gate(&fixture, &id, protocol::method::PROJECT_ADD).await;
    assert_passes_the_gate(&fixture, &id, protocol::method::INTEGRATION_INSTALL).await;
    fixture.registry.stop(&id).await.expect("stop the session");
}

/// A record without a launch checkout does not prove a bare launch, so its
/// stored list holds.
#[tokio::test]
async fn a_stored_list_without_a_launch_checkout_keeps_its_limit() {
    let (fixture, _package, _gate, id) =
        adopted_with_a_stored_closed_list("rights-stored-no-checkout", false).await;
    assert_limited(&fixture, &id).await;
    fixture.registry.stop(&id).await.expect("stop the session");
}

/// A limiting profile file that appears under the runtime's name binds the bare
/// session, whatever its stored list says.
#[tokio::test]
async fn a_profile_file_under_the_runtime_name_still_limits_a_bare_runtime_session() {
    let (fixture, package, _gate, id) =
        adopted_with_a_stored_closed_list("rights-stored-shadowed", true).await;
    let text = package_profile_text(&package, std::path::Path::new("/bin/sh"));
    fixture.write_profile(RUNTIME, &format!("{text}\n[rights]\nspawn_profiles = []\n"));
    assert_limited(&fixture, &id).await;
    fixture.registry.stop(&id).await.expect("stop the session");
}

/// The text of a profile over the fixture package's runtime.
fn package_profile_text(package: &Package, script: &std::path::Path) -> String {
    format!(
        "base = \"{RUNTIME}\"\npackage = \"{}\"\ndigest = \"{}\"\nprogram = \"{}\"\nargs = []\n",
        super::test_fixture::PACKAGE,
        package.digest,
        script.display()
    )
}

/// A session of a profile that limits it stays limited once the file is gone.
#[tokio::test]
async fn a_limited_profile_session_stays_limited_after_its_file_is_deleted() {
    let (fixture, package, dir, _gate, _store) =
        super::tests::session_fixture("rights-deleted-limited").await;
    let text = package_profile_text(&package, &dir.join("pi-like"));
    let path = fixture.write_profile(PROFILE, &format!("{text}\n[rights]\nspawn_profiles = []\n"));
    let id = create(&fixture).await;
    std::fs::remove_file(path).expect("delete the profile");

    assert_limited(&fixture, &id).await;
    fixture.registry.stop(&id).await.expect("stop the session");
}

/// A profile named like its runtime is a profile, not a bare runtime: with its
/// file deleted and its package disabled, nothing says what it allows.
#[tokio::test]
async fn a_deleted_profile_named_like_its_runtime_closes_once_the_runtime_is_not_served() {
    let (fixture, package, dir, _gate, _store) =
        super::tests::session_fixture("rights-deleted-shadow").await;
    let path = fixture.write_profile(
        RUNTIME,
        &package_profile_text(&package, &dir.join("pi-like")),
    );
    let created = fixture
        .registry
        .create(super::tests::new_params(&dir))
        .await
        .expect("a session of the profile");
    std::fs::remove_file(path).expect("delete the profile");
    set_enabled(&fixture, &package, false).await;

    assert_limited(&fixture, &created.id).await;
    fixture
        .registry
        .stop(&created.id)
        .await
        .expect("stop the session");
}

/// Forgetting the record of a project forgets that it requires a sandbox, so
/// only the owner removes such a one.
#[tokio::test]
async fn a_session_cannot_forget_a_project_that_requires_a_sandbox() {
    let (fixture, _package, dir, _gate, _store) =
        super::tests::session_fixture("rights-required").await;
    let created = fixture
        .registry
        .create(super::tests::new_params(&dir))
        .await
        .expect("create");
    let repository = temp_dir("rights-required-repository");
    let initialized = pohunek_test_support::git::command()
        .args(["init", "-q"])
        .arg(&repository)
        .status()
        .expect("run git");
    assert!(initialized.success());
    let projects = fixture
        .registry
        .projects()
        .expect("the fixture has a store");
    let project = projects
        .add(
            &repository,
            None,
            None,
            &crate::runtime::SearchPath::process(),
        )
        .expect("add the project");
    projects
        .set_sandbox_required(&project.id, true)
        .expect("require a sandbox");

    for prune_worktrees in [false, true] {
        let params = serde_json::json!({
            "reference": project.id,
            "prune_worktrees": prune_worktrees,
        });
        let error = call_from(
            &fixture,
            &created.id,
            protocol::method::PROJECT_REMOVE,
            params,
        )
        .await
        .expect_err("refused");
        assert_eq!(error.code, "session_right_denied", "{error:?}");
        assert!(error.msg.contains("reason=owner_only"), "{error:?}");
    }
    projects.resolve(&project.id).expect("the record stays");
    fixture.registry.stop(&created.id).await.expect("stop");
}
