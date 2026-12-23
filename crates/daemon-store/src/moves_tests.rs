//! The ownership writes of a move at the store boundary.

// Rust guideline compliant 2026-06-26

use std::fmt::Write as _;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;

use protocol::{CustodyState, HostRef, MoveStep};

use super::{
    CommitRefusal, CommitResult, Custody, MoveOutcome, MoveRecord, MoveRequester, MoveRole,
    ResolveResult, SessionRecord, Store, WorktreeBinding, WorktreeStatus, STORE_SCHEMA_VERSION,
};
use std::path::PathBuf;

const SCHEMA_24: &str = include_str!("fixtures/schema-24/metadata.jsonl");
const NOW: &str = "2026-12-22T10:00:00Z";
const DIGEST: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";

struct Fixture {
    _root: Box<dyn std::any::Any>,
    store: Store,
    /// A session record of the previous release, migrated.
    imported: SessionRecord,
}

/// A store migrated from the previous release, and one of its session records
/// standing in for the record a target imports.
fn fixture() -> Fixture {
    let root = pohunek_test_support::tempdir().expect("private fixture root");
    let path = root.path().join("metadata.jsonl");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .expect("create owner-private store")
        .write_all(SCHEMA_24.as_bytes())
        .expect("write the previous release's store");
    let store = Store::new(path);
    store.migrate_to_current().expect("migrate");
    let imported = store
        .load_sessions()
        .expect("load sessions")
        .into_iter()
        .next()
        .expect("the fixture holds a session");
    store
        .remove_session(&imported.session_id)
        .expect("the target does not hold the session yet");
    Fixture {
        _root: Box::new(root),
        store,
        imported,
    }
}

fn staged(fixture: &Fixture, move_id: &str, epoch_to: u64) -> MoveRecord {
    MoveRecord {
        schema_version: STORE_SCHEMA_VERSION,
        move_id: move_id.to_owned(),
        session_id: fixture.imported.session_id.clone(),
        role: MoveRole::Target,
        epoch_from: epoch_to - 1,
        epoch_to,
        peer: HostRef {
            host_id: "h-a".to_owned(),
            overlay: "netbird".to_owned(),
            peer_id: "peer-a".to_owned(),
            label: "a".to_owned(),
        },
        step: MoveStep::Staged,
        manifest_digest: Some(DIGEST.to_owned()),
        reason: None,
        requested_by: MoveRequester::Owner,
        outcome: None,
        restart_on_rollback: false,
        interrupted: false,
        request: None,
        sent: None,
        notice_epoch: None,
        notice_owner: None,
        created_at: NOW.to_owned(),
        updated_at: NOW.to_owned(),
        peer_acknowledged: false,
        archived: false,
        post_create: None,
        forgotten: false,
        peer_newer_work: false,
        checkpoint_id: None,
    }
}

fn binding(fixture: &Fixture) -> WorktreeBinding {
    WorktreeBinding {
        session_id: fixture.imported.session_id.clone(),
        repository: PathBuf::from("/repo"),
        branch: "topic".to_owned(),
        base_branch: "main".to_owned(),
        branch_slug: "topic".to_owned(),
        path: PathBuf::from("/worktrees/topic"),
        agent: "claude".to_owned(),
        status: WorktreeStatus::Active,
        project_id: None,
        skip_repo_hooks: false,
        created_at: NOW.to_owned(),
        updated_at: NOW.to_owned(),
    }
}

fn owned(fixture: &Fixture, epoch: u64) -> SessionRecord {
    let mut record = fixture.imported.clone();
    record.custody = Some(Box::new(Custody {
        epoch,
        state: CustodyState::Owner,
        move_id: None,
        peer: None,
        since: NOW.to_owned(),
        may_hold_newer_work: false,
    }));
    record
}

#[test]
fn a_commit_writes_the_session_and_the_outcome_once() {
    let fixture = fixture();
    let store = &fixture.store;
    let id = fixture.imported.session_id.as_str();
    store
        .record_move(&staged(&fixture, "m-1", 1))
        .expect("stage");

    let commit = |digest: &str, epoch| {
        store
            .commit_move(
                "m-1",
                digest,
                &owned(&fixture, epoch),
                &binding(&fixture),
                NOW,
            )
            .expect("commit")
    };
    assert_eq!(
        commit("sha256:other", 1),
        CommitResult::Refused(CommitRefusal::DigestMismatch)
    );
    assert_eq!(
        commit(DIGEST, 2),
        CommitResult::Refused(CommitRefusal::RecordMismatch)
    );
    assert_eq!(commit(DIGEST, 1), CommitResult::Committed);
    assert_eq!(
        commit(DIGEST, 1),
        CommitResult::Settled(MoveOutcome::Committed)
    );
    assert_eq!(store.highest_owned_epoch(id).expect("epoch"), 1);

    // A general write built from an older snapshot keeps the custody.
    let mut stale = fixture.imported.clone();
    stale.custody = None;
    store.record_session(&stale).expect("write");
    assert_eq!(
        store
            .load_session(id)
            .expect("load")
            .and_then(|record| record.custody)
            .map(|custody| custody.epoch),
        Some(1)
    );

    // The outcome outlives the session, and nothing rewrites it.
    store.remove_session(id).expect("remove the session");
    let mut revoked = staged(&fixture, "m-1", 1);
    revoked.outcome = Some(MoveOutcome::Revoked);
    assert!(!store.record_move(&revoked).expect("refused").into_value());
    assert_eq!(
        store
            .resolve_move(&staged(&fixture, "m-1", 1), NOW)
            .expect("resolve"),
        ResolveResult::Settled(MoveOutcome::Committed)
    );

    // An epoch this host already owned cannot be committed again.
    store
        .record_move(&staged(&fixture, "m-2", 1))
        .expect("stage");
    assert_eq!(
        store
            .commit_move("m-2", DIGEST, &owned(&fixture, 1), &binding(&fixture), NOW)
            .expect("commit"),
        CommitResult::Refused(CommitRefusal::StaleEpoch)
    );
}

#[test]
fn a_late_commit_after_revoked_is_refused_also_after_the_session_is_gone() {
    let fixture = fixture();
    let store = &fixture.store;
    // A resolve of a move never heard of settles it first.
    assert_eq!(
        store
            .resolve_move(&staged(&fixture, "m-1", 1), NOW)
            .expect("resolve"),
        ResolveResult::Settled(MoveOutcome::Revoked)
    );
    assert_eq!(
        store
            .commit_move("m-1", DIGEST, &owned(&fixture, 1), &binding(&fixture), NOW)
            .expect("late commit"),
        CommitResult::Settled(MoveOutcome::Revoked)
    );
    assert!(store
        .load_sessions()
        .expect("load sessions")
        .iter()
        .all(|record| record.session_id != fixture.imported.session_id));
}

#[test]
fn an_uncertain_write_is_not_settled_and_an_unreadable_line_is_not_absence() {
    let fixture = fixture();
    let store = &fixture.store;
    store
        .record_move(&staged(&fixture, "m-1", 1))
        .expect("stage");
    store.fail_next_parent_sync_after_rename();
    assert_eq!(
        store
            .commit_move("m-1", DIGEST, &owned(&fixture, 1), &binding(&fixture), NOW)
            .expect("commit"),
        CommitResult::NotSettled
    );
    assert_eq!(
        store
            .commit_move("m-1", DIGEST, &owned(&fixture, 1), &binding(&fixture), NOW)
            .expect("ask again"),
        CommitResult::Settled(MoveOutcome::Committed)
    );

    let mut body = std::fs::read_to_string(store.path()).expect("read");
    writeln!(
        body,
        "{{\"kind\":\"move\",\"schema_version\":{STORE_SCHEMA_VERSION},\"move_id\":\"m-9\"}}"
    )
    .expect("append to a string");
    std::fs::write(store.path(), body).expect("write an unreadable move line");
    store
        .resolve_move(&staged(&fixture, "m-9", 2), NOW)
        .expect_err("an unreadable line may hold this move's outcome");
}

#[test]
fn a_take_back_epoch_counts_after_the_session_is_gone() {
    let fixture = fixture();
    let mut taken = staged(&fixture, "m-1", 1);
    taken.role = MoveRole::Source;
    taken.step = MoveStep::TakenBack;
    taken.notice_epoch = Some(2);
    fixture.store.record_move(&taken).expect("take back");
    assert_eq!(
        fixture
            .store
            .highest_owned_epoch(&fixture.imported.session_id)
            .expect("epoch"),
        2
    );
}
