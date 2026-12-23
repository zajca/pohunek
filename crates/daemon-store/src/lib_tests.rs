//! Tests for the store in [`crate`] root: record shapes, bindings, and writes.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use protocol::{ProjectSource, RuntimeRef, RuntimeState};

use pohunek_native_session::NativeReferenceProvenance;

use crate::LaunchPin;

use crate::{
    NativeIdentityOrdering, ProjectRecord, ProjectResolution, ResumeBinding, RuntimeRecord,
    SessionRefKind, SessionTransaction, Store, StoreMutation, StoredInputRules, WorktreeBinding,
    WorktreeStatus,
};
use pohunek_native_session::{NativeArgs, NativeSessionLaunch};

/// Persisted runtime records keep the `runtime_id` key for the worker
/// instance, so records written by an earlier daemon build still load.
#[test]
fn persisted_worker_instance_ids_keep_the_runtime_id_key() {
    let runtime: RuntimeRecord = serde_json::from_value(serde_json::json!({
        "state": "live",
        "runtime_id": "instance-1",
    }))
    .expect("decode runtime record from the persisted key");
    assert_eq!(runtime.state, RuntimeState::Live);
    assert_eq!(runtime.worker_instance_id.as_deref(), Some("instance-1"));
    let encoded = serde_json::to_value(&runtime).expect("encode runtime record");
    assert_eq!(encoded["runtime_id"], "instance-1");
    assert!(encoded.get("worker_instance_id").is_none());

    let ordering = NativeIdentityOrdering {
        worker_instance_id: "instance-1".to_owned(),
        pid: 7,
        pid_start_identity: 9,
        sequence: Some(3),
        worker_sequence: None,
    };
    let encoded = serde_json::to_value(&ordering).expect("encode ordering");
    assert_eq!(encoded["runtime_id"], "instance-1");
    assert!(encoded.get("worker_instance_id").is_none());

    // An ordering key written by schema 3 has a public mark and no worker
    // mark; one that only saw a worker claim has no public mark at all.
    let schema3: NativeIdentityOrdering = serde_json::from_value(serde_json::json!({
        "runtime_id": "instance-1", "pid": 7, "pid_start_identity": 9, "sequence": 3
    }))
    .expect("decode a schema 3 ordering");
    assert_eq!((schema3.sequence, schema3.worker_sequence), (Some(3), None));
    let worker_only: NativeIdentityOrdering = serde_json::from_value(serde_json::json!({
        "runtime_id": "instance-1", "pid": 7, "pid_start_identity": 9, "worker_sequence": 5
    }))
    .expect("decode a worker-only ordering");
    assert_eq!(
        (worker_only.sequence, worker_only.worker_sequence),
        (None, Some(5))
    );
    assert!(serde_json::to_value(&worker_only)
        .expect("encode")
        .get("sequence")
        .is_none());

    let transaction: SessionTransaction = serde_json::from_value(serde_json::json!({
        "id": "t-1",
        "kind": "recover",
        "phase": "started",
        "previous_runtime_id": "instance-0",
    }))
    .expect("decode transaction from the persisted key");
    assert_eq!(
        transaction.previous_worker_instance_id.as_deref(),
        Some("instance-0")
    );
}

/// A stored session snapshot whose runtime object carries no worker
/// instance id still reports it, taken from the record's runtime.
#[test]
fn loaded_session_snapshots_mirror_the_runtime_record_worker_instance_id() {
    let path = temp_store_path("session-snapshot-mirror");
    let store = Store::new(path);
    let record: super::SessionRecord = serde_json::from_value(serde_json::json!({
        "schema_version": 1,
        "session_id": "s-1",
        "desired_state": "running",
        "info": {
            "id": "s-1",
            "capabilities": {"resume": false, "fork": false},
            "agent": "claude",
            "agent_base": "claude",
            "cwd": "/workspace",
            "pid": 1,
            "runtime": {"state": "live", "runtime_generation": "1", "worker_id": "w-1"},
            "cols": 80,
            "rows": 24,
            "state": "running",
            "state_source": "process",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z"
        },
        "runtime": {"state": "live", "worker_id": "w-1", "runtime_id": "instance-1"}
    }))
    .expect("decode session record");
    store.record_session(&record).expect("record session");

    let loaded = store.load_sessions().expect("load sessions");
    let runtime = loaded[0].info.runtime.as_ref().expect("snapshot runtime");
    assert_eq!(runtime.worker_instance_id.as_deref(), Some("instance-1"));
    assert_eq!(
        loaded[0].runtime.worker_instance_id.as_deref(),
        Some("instance-1")
    );
}

/// A terminal record and the binding of its ended run never coexist in
/// the store, whichever write stores the record.
#[test]
fn a_terminal_session_record_drops_its_resume_binding_in_one_write() {
    let session = |state: &str| -> super::SessionRecord {
        serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "session_id": "s-1",
            "desired_state": "running",
            "info": {
                "id": "s-1",
                "capabilities": {"resume": false, "fork": false},
                "agent": "claude",
                "agent_base": "claude",
                "cwd": "/workspace",
                "pid": 1,
                "runtime": {"state": "live", "runtime_generation": "1", "worker_id": "w-1"},
                "cols": 80,
                "rows": 24,
                "state": state,
                "state_source": "process",
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z"
            },
            "runtime": {"state": "live", "worker_id": "w-1", "runtime_id": "instance-1"}
        }))
        .expect("decode session record")
    };
    let store = Store::new(temp_store_path("terminal-drops-binding"));
    let running = session("running");
    store.record_session(&running).expect("record running");
    store
        .record_resume(&resume("s-1", "native-1"))
        .expect("record binding");
    assert_eq!(store.load_resume().expect("bindings").len(), 1);

    store
        .record_session(&running)
        .expect("rewrite while running");
    assert_eq!(
        store.load_resume().expect("bindings").len(),
        1,
        "a live session keeps its binding"
    );

    let done = session("done");
    let stored = store.load_sessions().expect("sessions").remove(0);
    assert!(
        matches!(
            store
                .record_session_if_current(&stored, &done)
                .expect("commit the exit"),
            super::SessionWriteOutcome::Applied
        ),
        "the conditional commit applies"
    );
    assert!(store.load_resume().expect("bindings").is_empty());

    store
        .record_resume(&resume("s-1", "native-1"))
        .expect("record a stale binding");
    let failed = session("failed");
    store.record_session(&failed).expect("record failed");
    assert!(store.load_resume().expect("bindings").is_empty());
}

fn launch(kind: SessionRefKind, resume: &[&str]) -> NativeSessionLaunch {
    NativeSessionLaunch::new(
        kind,
        NativeArgs::from_template(resume).expect("resume template"),
    )
}

fn temp_store_path(tag: &str) -> PathBuf {
    // The directory lives until the test's thread ends.
    pohunek_test_support::thread_scoped_tempdir(&format!("pohunek-store-{tag}-"))
        .join("metadata.jsonl")
}

fn write_private(path: &Path, bytes: impl AsRef<[u8]>) {
    fs::write(path, bytes).expect("write private fixture");
    fs::set_permissions(
        path,
        <fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o600),
    )
    .expect("make fixture file private");
}

fn resume(session_id: &str, native: &str) -> ResumeBinding {
    ResumeBinding {
        spawned_by: None,
        session_id: session_id.to_owned(),
        name: None,
        agent: "claude".to_owned(),
        agent_base: RuntimeRef::claude(),
        cwd: PathBuf::from("/workspace/project"),
        cols: 120,
        rows: 40,
        native_session_id: Some(native.to_owned()),
        native_session_path: None,
        project_id: None,
        is_linked_worktree: None,
        metadata: BTreeMap::new(),
        program: "claude".to_owned(),
        args: Vec::new(),
        input_rules: StoredInputRules {
            bracketed_paste: false,
            submit_delay_ms: 150,
            restricted: false,
            refuse_while_blocked: false,
        },
        native_launch: Some(launch(SessionRefKind::Id, &["--resume", "{reference}"])),
        launch_binding: LaunchPin::Unpinned,
        native_reference_provenance: NativeReferenceProvenance::default(),
        profile_revision: None,
        native_launch_unresolved: false,
        launch_checkout: None,
        context_pin: None,
        agent_options: std::collections::BTreeMap::new(),
        skip_repo_hooks: false,
    }
}

/// A binding to a package-provided runtime.
fn package_binding(runtime_id: &str) -> protocol::LaunchBinding {
    protocol::LaunchBinding {
        runtime_id: protocol::RuntimeId::parse(runtime_id).expect("runtime id"),
        provenance: protocol::BindingProvenance::Package {
            package: protocol::PackageIdentity {
                id: protocol::PackageId::parse("acme.runtime").expect("package id"),
                version: protocol::PackageVersion::parse("1.2.3").expect("version"),
            },
            package_digest: protocol::PackageDigest::parse(
                "sha256:2222222222222222222222222222222222222222222222222222222222222222",
            )
            .expect("digest"),
        },
    }
}

fn worktree(session_id: &str, slug: &str) -> WorktreeBinding {
    WorktreeBinding {
        session_id: session_id.to_owned(),
        repository: PathBuf::from("/workspace/project"),
        branch: format!("feat/{slug}"),
        base_branch: "main".to_owned(),
        branch_slug: slug.to_owned(),
        path: PathBuf::from(format!("/data/worktrees/{session_id}-project-{slug}")),
        agent: "claude".to_owned(),
        status: WorktreeStatus::Active,
        project_id: None,
        created_at: "2026-06-19T00:00:00Z".to_owned(),
        updated_at: "2026-06-19T00:00:00Z".to_owned(),
        skip_repo_hooks: false,
    }
}

fn project(common_dir: &str, repo_root: &str, custom_name: Option<&str>) -> ProjectRecord {
    ProjectRecord {
        git_common_dir: PathBuf::from(common_dir),
        repo_root: PathBuf::from(repo_root),
        custom_name: custom_name.map(str::to_owned),
        origin_url: Some("https://github.com/example/repo.git".to_owned()),
        default_base_branch: None,
        is_bare: false,
        source: ProjectSource::Auto,
        added_at: "2026-06-19T00:00:00Z".to_owned(),
        last_used_at: "2026-06-19T00:00:00Z".to_owned(),
        allowed_hooks: Vec::new(),
        declined_hooks: Vec::new(),
        hooks_takeover: false,
        sandbox_required: false,
    }
}

#[test]
fn load_missing_file_is_empty() {
    let store = Store::new(temp_store_path("missing"));
    assert!(store.load_resume().expect("load resume").is_empty());
    assert!(store.load_worktrees().expect("load worktrees").is_empty());
}

#[test]
fn resume_round_trips_and_upserts_by_session_id() {
    let store = Store::new(temp_store_path("resume-roundtrip"));
    store
        .record_resume(&resume("s-1", "native-1"))
        .expect("record 1");
    store
        .record_resume(&resume("s-2", "native-2"))
        .expect("record 2");
    store
        .record_resume(&resume("s-1", "native-1-updated"))
        .expect("re-record 1");

    let loaded = store.load_resume().expect("load");
    assert_eq!(loaded.len(), 2, "no duplicate session id: {loaded:?}");
    let s1 = loaded.iter().find(|b| b.session_id == "s-1").expect("s-1");
    assert_eq!(s1.native_session_id.as_deref(), Some("native-1-updated"));
}

#[test]
fn resume_line_with_an_invalid_launch_spec_is_dropped() {
    let store = Store::new(temp_store_path("resume-native-launch-corrupt"));
    let corrupt = concat!(
        r#"{"kind":"resume","schema_version":26,"session_id":"s-bad","agent":"claude","agent_base":"claude","#,
        r#""cwd":"/w","cols":80,"rows":24,"native_session_id":"n","#,
        r#""native_launch":{"reference_kind":"id","resume_args":[{"literal":"--resume"}]}}"#,
        "\n"
    );
    write_private(store.path(), corrupt);
    assert!(
        store.load_resume().expect("load").is_empty(),
        "a spec without a reference slot must not load as a binding"
    );
}

#[test]
fn resume_line_pairing_an_assignment_with_a_path_kind_is_dropped() {
    let store = Store::new(temp_store_path("resume-assigned-path-corrupt"));
    let corrupt = concat!(
        r#"{"kind":"resume","schema_version":26,"session_id":"s-bad","agent":"claude","agent_base":"claude","#,
        r#""cwd":"/w","cols":80,"rows":24,"native_session_id":"n","#,
        r#""native_launch":{"reference_kind":"path","resume_args":[{"literal":"--session"},"reference"],"#,
        r#""assigned":{"launch_args":[{"literal":"--session-id"},"reference"],"existence":{"check":"none"}}}}"#,
        "\n"
    );
    write_private(store.path(), corrupt);
    assert!(
        store.load_resume().expect("load").is_empty(),
        "an assignment on a path-kind spec must not load as a binding"
    );
}

#[test]
fn resume_line_with_legacy_mode_fields_migrates_to_a_native_launch() {
    let store = Store::new(temp_store_path("resume-legacy-fields"));
    let old = concat!(
        r#"{"kind":"resume","session_id":"s-old","agent":"claude","agent_base":"claude","#,
        r#""cwd":"/w","cols":80,"rows":24,"native_session_id":"n","program":"claude","#,
        r#""resume_mode":"flag","ref_kind":"id","resumable":true}"#,
        "\n"
    );
    write_private(store.path(), old);
    store.migrate_to_current().expect("migrate");
    let loaded = store.load_resume().expect("load");
    assert_eq!(loaded.len(), 1);
    let launch = loaded[0].native_launch.as_ref().expect("native launch");
    assert_eq!(
        launch
            .resume_argv(&pohunek_native_session::SessionRef::id("n").expect("id"))
            .expect("resume argv"),
        ["--resume", "n"]
    );
}

#[test]
fn resume_provenance_defaults_to_reported_and_roundtrips_when_assigned() {
    let store = Store::new(temp_store_path("resume-provenance"));
    let legacy = concat!(
        r#"{"kind":"resume","schema_version":7,"session_id":"s-legacy","agent":"claude","agent_base":"claude","#,
        r#""cwd":"/w","cols":80,"rows":24,"native_session_id":"n"}"#,
        "\n"
    );
    write_private(store.path(), legacy);
    store.migrate_to_current().expect("migrate schema-7 store");
    let loaded = store.load_resume().expect("load");
    assert_eq!(
        loaded[0].native_reference_provenance,
        NativeReferenceProvenance::Reported
    );
    assert!(!serde_json::to_string(&loaded[0])
        .expect("encode")
        .contains("native_reference_provenance"));

    let mut assigned = resume("s-assigned", "assigned-ref");
    assigned.native_reference_provenance = NativeReferenceProvenance::Assigned;
    store.record_resume(&assigned).expect("record");
    let loaded = store.load_resume().expect("load");
    let stored = loaded
        .iter()
        .find(|binding| binding.session_id == "s-assigned")
        .expect("stored");
    assert_eq!(stored, &assigned);
    assert_eq!(
        stored.native_reference_provenance,
        NativeReferenceProvenance::Assigned
    );
}

const REVISION_HEX: &str = "89abcdef0123456789abcdef0123456789abcdef0123456789abcdef01234567";

#[test]
fn profile_revision_is_absent_by_default_and_round_trips_as_hex() {
    let store = Store::new(temp_store_path("resume-profile-revision"));
    let legacy = concat!(
        r#"{"kind":"resume","schema_version":7,"session_id":"s-legacy","agent":"claude","agent_base":"claude","#,
        r#""cwd":"/w","cols":80,"rows":24,"native_session_id":"n"}"#,
        "\n"
    );
    write_private(store.path(), legacy);
    store.migrate_to_current().expect("migrate schema-7 store");
    let loaded = store.load_resume().expect("load");
    assert_eq!(loaded[0].profile_revision, None);
    assert!(!serde_json::to_string(&loaded[0])
        .expect("encode")
        .contains("profile_revision"));

    let mut frozen = resume("s-frozen", "frozen-ref");
    frozen.profile_revision = Some(crate::ProfileRevision::parse(REVISION_HEX).expect("revision"));
    store.record_resume(&frozen).expect("record");
    let stored = store
        .load_resume()
        .expect("load")
        .into_iter()
        .find(|binding| binding.session_id == "s-frozen")
        .expect("stored");
    assert_eq!(stored, frozen);
    assert!(
        fs::read_to_string(store.path())
            .expect("read store")
            .contains(&format!("\"profile_revision\":\"{REVISION_HEX}\"")),
        "the revision is stored as its hex form"
    );
}

#[test]
fn resume_line_with_a_malformed_profile_revision_is_dropped() {
    let store = Store::new(temp_store_path("resume-profile-revision-corrupt"));
    for malformed in ["\"nothex\"", "\"ABCDEF\"", "7"] {
        let line = format!(
            concat!(
                r#"{{"kind":"resume","schema_version":26,"session_id":"s-bad","agent":"claude","#,
                r#""agent_base":"claude","cwd":"/w","cols":80,"rows":24,"native_session_id":"n","#,
                r#""profile_revision":{}}}"#,
                "\n"
            ),
            malformed
        );
        write_private(store.path(), &line);
        assert!(
            store.load_resume().expect("load").is_empty(),
            "{malformed} must not load as a binding"
        );
    }
}

#[test]
fn resume_legacy_line_loads_with_default_snapshot() {
    // A resume line written before the C.4 snapshot existed (no program/args/
    // input_rules/resume fields) still loads for inspection. This is not
    // a compatibility promise: absent resume fields default fail-closed rather
    // than inferring current compiled provider behavior.
    let store = Store::new(temp_store_path("resume-legacy"));
    let legacy = concat!(
        r#"{"kind":"resume","schema_version":7,"session_id":"s-old","agent":"claude","agent_base":"claude","#,
        r#""cwd":"/w","cols":80,"rows":24,"native_session_id":"native-old"}"#,
        "\n"
    );
    write_private(store.path(), legacy);
    store.migrate_to_current().expect("migrate schema-7 store");
    let loaded = store.load_resume().expect("load legacy");
    assert_eq!(loaded.len(), 1);
    let b = &loaded[0];
    assert_eq!(b.session_id, "s-old");
    assert_eq!(b.native_session_id.as_deref(), Some("native-old"));
    assert_eq!(b.program, "");
    assert!(b.args.is_empty());
    assert_eq!(b.input_rules, StoredInputRules::default());
    assert_eq!(b.native_launch, None);
    assert!(!b.resumable());
    assert_eq!(b.reference_kind(), None);
    assert!(b.metadata.is_empty());
}

#[test]
fn resume_legacy_line_without_agent_base_infers_base_kind_from_agent_name() {
    let store = Store::new(temp_store_path("resume-legacy-agent-base"));
    let legacy = concat!(
        r#"{"kind":"resume","schema_version":7,"session_id":"s-codex","agent":"codex","#,
        r#""cwd":"/w","cols":80,"rows":24,"native_session_id":"native-codex"}"#,
        "\n",
        r#"{"kind":"resume","schema_version":7,"session_id":"s-claude","agent":"claude","#,
        r#""cwd":"/w","cols":100,"rows":30,"native_session_id":"native-claude"}"#,
        "\n"
    );
    write_private(store.path(), legacy);

    store.migrate_to_current().expect("migrate schema-7 store");

    let loaded = store.load_resume().expect("load legacy lines");

    assert_eq!(loaded.len(), 2);
    let codex = loaded
        .iter()
        .find(|binding| binding.session_id == "s-codex")
        .expect("codex legacy binding");
    let claude = loaded
        .iter()
        .find(|binding| binding.session_id == "s-claude")
        .expect("claude legacy binding");
    assert_eq!(codex.agent_base, RuntimeRef::codex());
    assert_eq!(claude.agent_base, RuntimeRef::claude());
}

#[test]
fn kinds_outside_the_runtime_id_grammar_are_neither_loaded_nor_persisted() {
    let path = temp_store_path("invalid-agent-kind");
    let store = Store::new(path.clone());
    let mut binding = resume("s-future", "native-future");
    binding.agent_base = RuntimeRef::from_wire("Future Agent");

    let error = store
        .record_resume(&binding)
        .expect_err("a non-runtime-id kind must fail closed on write");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(!path.exists(), "rejected record must not create the store");

    write_private(
        &path,
        concat!(
            r#"{"kind":"resume","schema_version":26,"session_id":"s-future","agent":"future-agent","#,
            r#""agent_base":"Future Agent","cwd":"/w","cols":80,"rows":24}"#,
            "\n"
        ),
    );
    assert!(
        store.load_resume().expect("load future record").is_empty(),
        "a persisted record whose kind is not a runtime id must be ignored"
    );
}

#[test]
fn an_uninstalled_runtime_keeps_its_binding_across_unrelated_writes() {
    let path = temp_store_path("inert-binding");
    let store = Store::new(path);
    let mut inert = resume("s-inert", "native-inert");
    inert.agent_base = RuntimeRef::from_wire("acme");
    inert.launch_binding = LaunchPin::Pinned(Box::new(package_binding("acme")));
    store.record_resume(&inert).expect("record inert binding");

    // Every mutation rewrites the whole file, so an unrelated write is the
    // moment a binding that failed to resolve would be erased.
    store
        .record_resume(&resume("s-other", "native-other"))
        .expect("record unrelated resume binding");
    store
        .record_worktree(&worktree("s-other", "x"))
        .expect("record unrelated worktree binding");
    store.remove_resume("s-other").expect("remove unrelated");

    let loaded = store.load_resume().expect("load");
    assert_eq!(loaded, vec![inert], "the inert binding survives untouched");
}

#[test]
fn a_line_without_a_launch_binding_loads_unpinned_and_a_pin_round_trips() {
    let path = temp_store_path("launch-pin");
    let store = Store::new(path.clone());
    write_private(
        &path,
        concat!(
            r#"{"kind":"resume","schema_version":7,"session_id":"s-old","agent":"claude","agent_base":"claude","#,
            r#""cwd":"/w","cols":80,"rows":24}"#,
            "\n"
        ),
    );
    store.migrate_to_current().expect("migrate schema-7 store");
    let loaded = store.load_resume().expect("load");
    assert_eq!(loaded[0].launch_binding, LaunchPin::Unpinned);

    let mut pinned = resume("s-new", "native-new");
    pinned.launch_binding = LaunchPin::Pinned(Box::new(package_binding("claude")));
    store.record_resume(&pinned).expect("record pinned");
    let loaded = store.load_resume().expect("reload");
    let found = loaded
        .iter()
        .find(|binding| binding.session_id == "s-new")
        .expect("pinned binding present");
    assert_eq!(found.launch_binding, pinned.launch_binding);
    assert!(
        loaded
            .iter()
            .find(|binding| binding.session_id == "s-old")
            .expect("old line present")
            .launch_binding
            .is_unpinned(),
        "rewriting does not invent a pin for a line that had none"
    );
}

#[test]
fn worktree_round_trips_find_and_remove() {
    let store = Store::new(temp_store_path("worktree-roundtrip"));
    let a = worktree("s-1", "x");
    store.record_worktree(&a).expect("record a");

    let found = store
        .find_worktree("s-1", &a.repository, "x")
        .expect("find")
        .expect("present");
    assert_eq!(found, a);

    // A second branch of the same (session, repo) coexists, not overwrite.
    let b = worktree("s-1", "y");
    store.record_worktree(&b).expect("record b");
    assert_eq!(store.load_worktrees().expect("load").len(), 2);

    // Find-for-session returns one of the session's active bindings.
    let for_session = store
        .find_worktree_for_session("s-1")
        .expect("find for session")
        .expect("present");
    assert_eq!(for_session.session_id, "s-1");

    let removed = store
        .remove_worktree_session("s-1")
        .expect("remove")
        .into_value();
    assert_eq!(removed, 2);
    assert!(store.load_worktrees().expect("load").is_empty());
}

#[test]
fn worktree_binding_removal_drops_only_the_keyed_binding() {
    let store = Store::new(temp_store_path("worktree-remove-one"));
    let kept_branch = worktree("s-1", "x");
    let removed_branch = worktree("s-1", "y");
    let other_session = worktree("s-2", "y");
    for binding in [&kept_branch, &removed_branch, &other_session] {
        store.record_worktree(binding).expect("record binding");
    }

    let removed = store
        .remove_worktree_binding(&removed_branch)
        .expect("remove one binding")
        .into_value();
    let again = store
        .remove_worktree_binding(&removed_branch)
        .expect("repeat removal")
        .into_value();

    assert!(removed, "the keyed binding is removed");
    assert!(!again, "a repeated removal is a no-op success");
    assert_eq!(
        store.load_worktrees().expect("load"),
        [kept_branch, other_session],
        "the session's other branch and other sessions keep their bindings"
    );
}

#[test]
fn worktree_write_preserves_the_committed_uncertain_outcome() {
    let store = Store::new(temp_store_path("worktree-committed-uncertain"));
    let binding = worktree("s-1", "x");
    store.fail_next_parent_sync_after_rename();

    assert!(matches!(
        store.record_worktree(&binding).expect("committed write"),
        StoreMutation::CommittedDurabilityUncertain { value: (), .. }
    ));
    assert_eq!(
        store.load_worktrees().expect("load committed binding"),
        vec![binding]
    );
}

/// Every write renames a new file over the store while another handle on
/// the same path polls it, as a second process or a test observer does.
/// A load must return one whole version, never fail on the replaced file.
#[test]
fn loads_survive_a_concurrent_writer_on_another_handle() {
    // Enough rewrites that the reader lands inside the window between
    // inspecting the old file and the rename replacing it.
    const REWRITES: usize = 400;
    let path = temp_store_path("concurrent-read");
    let writer = Store::new(path.clone());
    let reader = Store::new(path);
    writer
        .record_resume(&resume("s-1", "native-1"))
        .expect("seed resume");
    std::thread::scope(|scope| {
        let writing = scope.spawn(|| {
            for round in 0..REWRITES {
                writer
                    .record_resume(&resume("s-1", &format!("native-{round}")))
                    .expect("rewrite resume");
            }
        });
        while !writing.is_finished() {
            let bindings = reader
                .load_resume()
                .expect("a load racing a rewrite must still succeed");
            assert_eq!(bindings.len(), 1, "each load sees one whole version");
        }
        writing.join().expect("writer thread completes");
    });
}

#[cfg(unix)]
#[test]
fn store_file_is_owner_private() {
    use std::os::unix::fs::PermissionsExt;

    let path = temp_store_path("perms");
    let store = Store::new(path.clone());
    store
        .record_resume(&resume("s-1", "native-1"))
        .expect("record");
    let mode = fs::metadata(&path).expect("metadata").permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "store file must be owner-private");
}

#[cfg(unix)]
#[test]
fn owner_private_replace_options_create_files_0600() {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt;

    let path = temp_store_path("replace-options");
    let mut file = super::owner_private_replace_options()
        .open(&path)
        .expect("open owner-private file");
    file.write_all(b"data").expect("write owner-private file");

    let mode = fs::metadata(&path).expect("metadata").permissions().mode();
    assert_eq!(
        mode & 0o777,
        super::OWNER_PRIVATE_FILE_MODE,
        "owner-private store files must be created with the final mode"
    );
}

#[cfg(unix)]
#[test]
fn write_owner_private_tightens_existing_file() {
    use std::os::unix::fs::PermissionsExt;

    let path = temp_store_path("tighten-existing");
    fs::write(&path, b"old").expect("write loose file");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).expect("set loose mode");

    super::write_owner_private(&path, b"new").expect("rewrite private file");

    let mode = fs::metadata(&path).expect("metadata").permissions().mode();
    assert_eq!(mode & 0o777, super::OWNER_PRIVATE_FILE_MODE);
    assert_eq!(fs::read(&path).expect("read"), b"new");
}

#[cfg(unix)]
#[test]
fn store_rejects_symlink_target_without_touching_referent() {
    use std::os::unix::fs::symlink;

    let path = temp_store_path("symlink-store");
    let referent = path.with_file_name("referent");
    fs::write(&referent, b"keep").expect("write referent");
    symlink(&referent, &path).expect("create store symlink");
    let store = Store::new(path);

    let error = store
        .record_resume(&resume("s-1", "native-1"))
        .expect_err("store symlink must be rejected");

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(fs::read(referent).expect("read referent"), b"keep");
}

#[cfg(unix)]
#[test]
fn store_ignores_stale_symlink_temporary_file_without_touching_referent() {
    use std::os::unix::fs::symlink;

    let path = temp_store_path("symlink-temp");
    let store = Store::new(path.clone());
    let referent = path.with_file_name("temp-referent");
    fs::write(&referent, b"keep").expect("write referent");
    symlink(&referent, store.temp_path()).expect("create temp symlink");

    store
        .record_resume(&resume("s-1", "native-1"))
        .expect("fresh unique temporary name avoids stale symlink");

    assert_eq!(fs::read(referent).expect("read referent"), b"keep");
    assert!(path.exists(), "safe write creates the store");
}

// --- projects (milestone: projects M2) -----------------------------------

#[test]
fn project_round_trips_and_upserts_by_common_dir() {
    let store = Store::new(temp_store_path("project-roundtrip"));
    store
        .record_project(&project("/code/ui/.git", "/code/ui", None))
        .expect("record ui");
    store
        .record_project(&project("/code/api/.git", "/code/api", None))
        .expect("record api");

    // Re-recording the same git_common_dir updates in place, never appends.
    let mut updated = project("/code/ui/.git", "/code/ui", Some("dashboard"));
    updated.source = ProjectSource::Manual;
    updated.last_used_at = "2026-06-20T00:00:00Z".to_owned();
    store.record_project(&updated).expect("re-record ui");

    let loaded = store.load_projects().expect("load");
    assert_eq!(loaded.len(), 2, "common-dir is the key: no duplicate");
    let ui = loaded
        .iter()
        .find(|p| p.git_common_dir == Path::new("/code/ui/.git"))
        .expect("ui present");
    assert_eq!(ui.custom_name.as_deref(), Some("dashboard"));
    assert_eq!(ui.source, ProjectSource::Manual);
    assert_eq!(ui.last_used_at, "2026-06-20T00:00:00Z");
}

/// A write that fails before the rename leaves the file, and so the next
/// load, as it was; the next write commits.
#[test]
fn a_write_that_fails_before_the_rename_changes_nothing() {
    let path = temp_store_path("fail-before-rename");
    let store = Store::new(path.clone());
    store
        .record_project(&project("/code/ui/.git", "/code/ui", None))
        .expect("record ui");
    let before = std::fs::read(&path).expect("read the store");
    assert_eq!(store.load_projects().expect("load").len(), 1);

    store.fail_next_write_before_rename();
    store
        .record_project(&project("/code/api/.git", "/code/api", None))
        .expect_err("the write fails before the rename");
    assert_eq!(std::fs::read(&path).expect("read the store"), before);
    assert_eq!(
        store.load_projects().expect("load").len(),
        1,
        "the failed write is not visible"
    );

    store
        .record_project(&project("/code/api/.git", "/code/api", None))
        .expect("record api");
    assert_eq!(store.load_projects().expect("load").len(), 2);
    assert_eq!(
        Store::new(path).load_projects().expect("load").len(),
        2,
        "a fresh handle reads the same records"
    );
}

/// A rename whose parent sync fails has committed: the next load returns the
/// new records, and they equal what a fresh handle decodes.
#[test]
fn a_write_whose_parent_sync_fails_is_visible_to_the_next_load() {
    let path = temp_store_path("fail-parent-sync");
    let store = Store::new(path.clone());
    store
        .record_project(&project("/code/ui/.git", "/code/ui", None))
        .expect("record ui");

    store.fail_next_parent_sync_after_rename();
    let outcome = store
        .record_project(&project("/code/api/.git", "/code/api", None))
        .expect("the rename committed");
    assert!(matches!(
        outcome,
        StoreMutation::CommittedDurabilityUncertain { .. }
    ));
    let loaded = store.load_projects().expect("load");
    assert_eq!(loaded.len(), 2);
    assert_eq!(
        loaded,
        Store::new(path).load_projects().expect("load"),
        "the remembered records equal a fresh decode"
    );
}

#[test]
fn mutate_project_creates_when_absent_and_preserves_other_kinds() {
    let store = Store::new(temp_store_path("mutate-create"));
    store.record_resume(&resume("s-1", "native-1")).expect("r");
    store.record_worktree(&worktree("s-1", "x")).expect("w");

    // Absent project: the closure receives `None` and a create-if-missing
    // policy returns `Some`, so the record is inserted.
    let created = store
        .mutate_project(Path::new("/code/ui/.git"), |existing| {
            assert!(existing.is_none(), "project is absent");
            Some(project("/code/ui/.git", "/code/ui", None))
        })
        .expect("mutate")
        .into_value()
        .expect("a record was written");
    assert_eq!(created.git_common_dir, PathBuf::from("/code/ui/.git"));
    assert_eq!(store.load_projects().expect("p").len(), 1);
    // The atomic rewrite preserves the other record kinds.
    assert_eq!(store.load_resume().expect("r").len(), 1, "resume kept");
    assert_eq!(store.load_worktrees().expect("w").len(), 1, "worktree kept");
}

#[test]
fn mutate_project_passes_current_record_and_merges_edits() {
    // This is the fix for the metadata-clobber race: each edit reads the
    // freshest record *under the write lock* and mutates only its own field,
    // so a later edit cannot revert an earlier one from a stale snapshot.
    let store = Store::new(temp_store_path("mutate-merge"));
    store
        .record_project(&project("/code/ui/.git", "/code/ui", None))
        .expect("seed");

    // Edit A: set the default base branch (as `project add --base-branch`).
    store
        .mutate_project(Path::new("/code/ui/.git"), |existing| {
            let mut record = existing.expect("present");
            record.default_base_branch = Some("develop".to_owned());
            Some(record)
        })
        .expect("edit A");

    // Edit B: set the custom name (as `project rename`). Because the closure
    // reads the freshest record, it observes edit A's base branch and keeps it.
    let after = store
        .mutate_project(Path::new("/code/ui/.git"), |existing| {
            let mut record = existing.expect("present");
            record.custom_name = Some("dashboard".to_owned());
            Some(record)
        })
        .expect("edit B")
        .into_value()
        .expect("written");

    assert_eq!(after.custom_name.as_deref(), Some("dashboard"));
    assert_eq!(
        after.default_base_branch.as_deref(),
        Some("develop"),
        "edit B must not revert edit A's field"
    );
    assert_eq!(store.load_projects().expect("p").len(), 1, "no duplicate");
}

#[test]
fn mutate_project_declining_writes_nothing() {
    let store = Store::new(temp_store_path("mutate-decline"));
    store
        .record_project(&project("/code/ui/.git", "/code/ui", Some("dash")))
        .expect("seed");

    // An update-only policy on a present record may still decline (return
    // `None`); nothing is written and the result is `None`.
    let result = store
        .mutate_project(Path::new("/code/ui/.git"), |_existing| None)
        .expect("mutate present")
        .into_value();
    assert!(result.is_none(), "declined ⇒ no record returned");
    let loaded = store.load_projects().expect("p");
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].custom_name.as_deref(), Some("dash"), "untouched");

    // Update-only on an *absent* project writes nothing and returns `None`
    // (the `touch`/`rename`-on-a-removed-project path).
    let missing = store
        .mutate_project(Path::new("/code/gone/.git"), |existing| {
            existing.map(|mut record| {
                record.custom_name = Some("never".to_owned());
                record
            })
        })
        .expect("mutate absent")
        .into_value();
    assert!(missing.is_none(), "absent + update-only ⇒ None");
    assert_eq!(store.load_projects().expect("p").len(), 1, "nothing added");
}

#[test]
fn the_three_record_kinds_coexist_and_writes_preserve_the_others() {
    // The M2 extension of the M9 invariant: writing/removing any one kind
    // never drops the others; all three live in one atomically-rewritten file.
    let store = Store::new(temp_store_path("three-kinds"));
    store
        .record_project(&project("/code/ui/.git", "/code/ui", None))
        .expect("project");
    store
        .record_resume(&resume("s-1", "native-1"))
        .expect("resume");
    store
        .record_worktree(&worktree("s-1", "x"))
        .expect("worktree");

    assert_eq!(store.load_projects().expect("p").len(), 1);
    assert_eq!(store.load_resume().expect("r").len(), 1);
    assert_eq!(store.load_worktrees().expect("w").len(), 1);

    // Updating the project must keep the resume and worktree records.
    store
        .record_project(&project("/code/ui/.git", "/code/ui", Some("dash")))
        .expect("update project");
    assert_eq!(store.load_resume().expect("r").len(), 1, "resume kept");
    assert_eq!(store.load_worktrees().expect("w").len(), 1, "worktree kept");

    // Removing the resume record keeps the project and worktree.
    store.remove_resume("s-1").expect("remove resume");
    assert!(store.load_resume().expect("r").is_empty());
    assert_eq!(store.load_projects().expect("p").len(), 1, "project kept");
    assert_eq!(store.load_worktrees().expect("w").len(), 1, "worktree kept");
}

#[test]
fn worktree_project_id_round_trips_and_a_legacy_line_loads() {
    let store = Store::new(temp_store_path("wt-project-id"));
    let mut bound = worktree("s-1", "x");
    bound.project_id = Some("p-deadbeef".to_owned());
    store.record_worktree(&bound).expect("record");
    let loaded = store.load_worktrees().expect("load");
    assert_eq!(loaded[0].project_id.as_deref(), Some("p-deadbeef"));

    // A line written before the project_id field existed (the field absent)
    // still loads, defaulting project_id to None — the store's only
    // compatibility concession (serde default), not a guarantee.
    let legacy = concat!(
        r#"{"kind":"worktree","schema_version":7,"session_id":"s-2","repository":"/r","branch":"feat/y","#,
        r#""base_branch":"main","branch_slug":"feat-y","path":"/p","status":"active","#,
        r#""created_at":"2026-06-19T00:00:00Z","updated_at":"2026-06-19T00:00:00Z"}"#,
        "\n"
    );
    write_private(store.path(), legacy);
    store.migrate_to_current().expect("migrate schema-7 store");
    let loaded = store.load_worktrees().expect("load legacy");
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].session_id, "s-2");
    assert_eq!(loaded[0].project_id, None, "absent field defaults to None");
}

#[test]
fn find_project_resolves_by_id_then_label_and_reports_ambiguity() {
    let store = Store::new(temp_store_path("find-project"));
    // Two distinct repos that happen to share the basename label "ui".
    store
        .record_project(&project("/a/ui/.git", "/a/ui", None))
        .expect("a/ui");
    store
        .record_project(&project("/b/ui/.git", "/b/ui", None))
        .expect("b/ui");
    store
        .record_project(&project("/c/api/.git", "/c/api", None))
        .expect("c/api");

    // Exact id match wins and is unambiguous even though "ui" is shared.
    let a_ui_id = project("/a/ui/.git", "/a/ui", None).id();
    match store.find_project(&a_ui_id).expect("by id") {
        ProjectResolution::Found(found) => {
            assert_eq!(found.git_common_dir, PathBuf::from("/a/ui/.git"));
        }
        other => panic!("expected Found by id, got {other:?}"),
    }

    // A unique label resolves.
    match store.find_project("api").expect("by label") {
        ProjectResolution::Found(found) => assert_eq!(found.repo_root, PathBuf::from("/c/api")),
        other => panic!("expected Found by label, got {other:?}"),
    }

    // A shared label is ambiguous and returns ALL candidates for the CLI to
    // print with their ids.
    match store.find_project("ui").expect("ambiguous") {
        ProjectResolution::Ambiguous(candidates) => {
            assert_eq!(candidates.len(), 2);
            let keys: Vec<&PathBuf> = candidates.iter().map(|c| &c.git_common_dir).collect();
            assert!(keys.contains(&&PathBuf::from("/a/ui/.git")));
            assert!(keys.contains(&&PathBuf::from("/b/ui/.git")));
        }
        other => panic!("expected Ambiguous, got {other:?}"),
    }

    // An unknown reference is NotFound.
    assert_eq!(
        store.find_project("nope").expect("not found"),
        ProjectResolution::NotFound
    );
}

#[test]
fn remove_project_forgets_only_the_record() {
    let store = Store::new(temp_store_path("remove-project"));
    store
        .record_project(&project("/code/ui/.git", "/code/ui", None))
        .expect("project");
    store
        .record_worktree(&worktree("s-1", "x"))
        .expect("worktree");

    assert!(
        store
            .remove_project(&PathBuf::from("/code/ui/.git"))
            .expect("remove")
            .into_value(),
        "removed an existing project"
    );
    assert!(store.load_projects().expect("p").is_empty());
    assert_eq!(
        store.load_worktrees().expect("w").len(),
        1,
        "removing a project never touches worktree records"
    );
    assert!(
        !store
            .remove_project(&PathBuf::from("/code/ui/.git"))
            .expect("remove missing")
            .into_value(),
        "removing an absent project is a no-op false"
    );
}

#[test]
fn a_corrupt_line_is_skipped_preserving_every_valid_record_kind() {
    let store = Store::new(temp_store_path("corrupt-line"));
    // A valid project, a garbage line, and a valid resume — interleaved.
    let mut body = String::new();
    super::append_line(
        &mut body,
        &super::Record::Project(project("/code/ui/.git", "/code/ui", None)),
    )
    .expect("project line");
    body.push_str("{not valid json at all\n");
    super::append_line(
        &mut body,
        &super::Record::Resume(Box::new(resume("s-1", "native-1"))),
    )
    .expect("resume line");
    write_private(store.path(), body);

    assert_eq!(
        store.load_projects().expect("p").len(),
        1,
        "the corrupt line must not block loading the project"
    );
    assert_eq!(
        store.load_resume().expect("r").len(),
        1,
        "the corrupt line must not block loading the resume binding"
    );
}

#[test]
fn durable_atomic_write_resolves_parent_for_absolute_and_relative_store_paths() {
    assert_eq!(
        crate::parent_directory(Path::new("/var/lib/pohunek/metadata.jsonl")),
        Path::new("/var/lib/pohunek")
    );
    assert_eq!(
        crate::parent_directory(Path::new("metadata.jsonl")),
        Path::new(".")
    );
}
