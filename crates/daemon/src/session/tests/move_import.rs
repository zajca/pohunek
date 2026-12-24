//! `handover.stage` and `handover.commit` on a target that can take the
//! session, fed with a checkpoint captured from a real source worktree, also
//! across restarts of the target.

// Rust guideline compliant 2026-06-26

use super::move_preflight::Target;
use super::*;
use crate::checkpoint::{
    export_conversation, import_code_journaled, sha256_hex, snapshot, target_haves, BundlePart,
    ConversationSection, Destination, HostRef as SourceHost, ImportRequest, Manifest,
    ManifestParts, RuntimeSection, SnapshotRequest, Staging, BUNDLE_PART,
};
use crate::session::move_record::MovedRecord;
use crate::store::{Custody, MoveOutcome, MoveRecord, MoveRole, SentContent, Store};
use protocol::{
    CustodyState, HandoverOpenParams, HandoverOutcome, HostRef, MoveRequestedBy, MoveStep,
};

pub(super) const SESSION: &str = "s-01J00000000000000000001563";
pub(super) const REFERENCE: &str = "moved-conversation";
/// A profile of the target whose config home is private to the test.
const AGENT: &str = "relocated";

pub(super) fn source_host() -> HostRef {
    HostRef {
        host_id: "h-source".to_owned(),
        overlay: "netbird".to_owned(),
        peer_id: "peer-source".to_owned(),
        label: "laptop".to_owned(),
    }
}

pub(super) fn session() -> SessionId {
    SessionId(SESSION.to_owned())
}

/// What a source sends for [`SESSION`].
pub(super) struct Checkpoint {
    pub(super) manifest: Vec<u8>,
    pub(super) digest: String,
    pub(super) parts: Vec<(String, Vec<u8>)>,
}

fn output(dir: &Path, args: &[&str]) -> String {
    let out = pohunek_test_support::git::command()
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout).expect("utf-8")
}

/// A source worktree with a commit the target lacks and an untracked file, and
/// its conversation, captured as the move `move_id` from `epoch`.
pub(super) fn capture(target: &Target, move_id: &str, epoch: u64) -> Checkpoint {
    capture_with(target, move_id, epoch, |_| {}, |_| {})
}

/// [`capture`] with the source worktree and the travelled record adjusted.
pub(super) fn capture_with(
    target: &Target,
    move_id: &str,
    epoch: u64,
    prepare: impl FnOnce(&Path),
    adjust: impl FnOnce(&mut MovedRecord),
) -> Checkpoint {
    let worktree = source_worktree(target, move_id);
    prepare(&worktree);
    capture_of(target, move_id, move_id, epoch, None, adjust)
}

/// A later capture of the source worktree of `first`, linked to `prepared`.
pub(super) fn capture_again(
    target: &Target,
    first: &str,
    move_id: &str,
    prepared: &str,
) -> Checkpoint {
    let worktree = target.root.join(format!("source-{first}/worktree"));
    fs::write(worktree.join("later.txt"), "a later turn\n").expect("write");
    capture_of(target, first, move_id, 1, Some(prepared), |_| {})
}

/// A clone of the target's repository with a worktree that is ahead of it.
fn source_worktree(target: &Target, source_name: &str) -> PathBuf {
    let source = target.root.join(format!("source-{source_name}"));
    fs::create_dir_all(&source).expect("source dir");
    output(
        &source,
        &[
            "clone",
            "--quiet",
            target.repo.to_str().expect("utf-8"),
            "clone",
        ],
    );
    let worktree = source.join("worktree");
    output(
        &source.join("clone"),
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "topic",
            worktree.to_str().expect("utf-8"),
        ],
    );
    fs::write(
        worktree.join("committed.txt"),
        "a commit the target lacks\n",
    )
    .expect("write");
    git_in(&worktree, &["add", "committed.txt"]);
    git_in(&worktree, &["commit", "--quiet", "-m", "ahead"]);
    fs::write(worktree.join("untracked.txt"), "untracked\n").expect("write");
    worktree
}

/// The source worktree `source_name` captured as `move_id`.
#[expect(
    clippy::too_many_lines,
    reason = "one checkpoint: the conversation and the manifest naming it and the code"
)]
fn capture_of(
    target: &Target,
    source_name: &str,
    move_id: &str,
    epoch: u64,
    link: Option<&str>,
    adjust: impl FnOnce(&mut MovedRecord),
) -> Checkpoint {
    let source = target.root.join(format!("source-{source_name}"));
    let worktree = source.join("worktree");
    let config_home = source.join("config-home");
    let folder = config_home.join("sessions/anywhere");
    fs::create_dir_all(&folder).expect("conversation dir");
    // A later capture finds what the conversation gained meanwhile.
    if !folder.join(format!("{REFERENCE}.jsonl")).exists() {
        fs::write(
            folder.join(format!("{REFERENCE}.jsonl")),
            format!("{{\"id\":\"{REFERENCE}\"}}\n"),
        )
        .expect("conversation");
    }

    let limits = pohunek_service_config::DEFAULT_MOVE_LIMITS;
    let area = Staging::open(&source.join(format!("staging-{move_id}")), limits)
        .expect("staging")
        .area(move_id)
        .expect("area");
    let context = crate::checkpoint::Context::new(std::env::var_os("PATH"), limits);
    let haves = target_haves(&context, &target.repo, area.path()).expect("haves");
    let captured = snapshot(
        &context,
        &SnapshotRequest {
            worktree: &worktree,
            move_id,
            target_has: &haves,
            link,
            area: &area,
        },
    )
    .expect("snapshot");
    let agent = target
        .registry
        .inner
        .profiles
        .resolve_agent_with(
            AGENT,
            crate::agent::profile::OptionRequest::Recorded(&BTreeMap::new()),
        )
        .expect("agent");
    let conversation: ConversationSection = export_conversation(
        agent.definition.transfer().expect("transfer"),
        &config_home,
        REFERENCE,
        &area,
    )
    .expect("export");

    let BundlePart {
        size, ref sha256, ..
    } = captured.code.bundle;
    let mut parts = vec![(
        BUNDLE_PART.to_owned(),
        fs::read(area.part(BUNDLE_PART, size, sha256).expect("bundle")).expect("read"),
    )];
    for (index, part) in conversation.parts.iter().enumerate() {
        let name = format!("conversation-{index}");
        let path = area.part(&name, part.size, &part.sha256).expect("part");
        parts.push((name, fs::read(path).expect("read")));
    }
    let mut record = MovedRecord {
        name: Some("carried".to_owned()),
        agent: AGENT.to_owned(),
        agent_options: BTreeMap::new(),
        metadata: BTreeMap::from([("ticket".to_owned(), "1".to_owned())]),
        spawned_by: None,
        cols: 100,
        rows: 40,
        skip_repo_hooks: false,
        launch_rights: None,
        base_branch: "main".to_owned(),
        created_at: "2026-12-22T00:00:00Z".to_owned(),
        worktree_path: "/source/worktree".to_owned(),
    };
    adjust(&mut record);
    let serde_json::Value::Object(record) = serde_json::to_value(record).expect("record") else {
        panic!("a record is an object");
    };
    let host = source_host();
    let (manifest, digest) = Manifest::new(ManifestParts {
        checkpoint_id: move_id.to_owned(),
        session_id: SESSION.to_owned(),
        epoch,
        source: SourceHost {
            host_id: host.host_id,
            overlay: host.overlay,
            peer_id: host.peer_id,
            label: host.label,
        },
        created_at: "2026-12-22T00:00:00Z".to_owned(),
        record,
        runtime: RuntimeSection {
            runtime_id: "codex".to_owned(),
            package_id: "pohunek.runtime.codex".to_owned(),
            package_version: "1.0.0".to_owned(),
            package_digest: sha256_hex(b"package"),
            program_version: None,
            args_digest: format!("sha256:{}", sha256_hex(b"args")),
        },
        conversation,
        repository: "github.com/acme/app".to_owned(),
        code: captured.code,
        left_behind: captured.left_behind,
    })
    .expect("manifest")
    .encode()
    .expect("canonical bytes");
    Checkpoint {
        manifest,
        digest,
        parts,
    }
}

fn moves(target: &Target) -> PathBuf {
    target.root.join("moves")
}

/// Sends every part of `checkpoint` as the move `move_id`.
pub(super) async fn send(target: &Target, move_id: &str, checkpoint: &Checkpoint) {
    send_at(target, move_id, checkpoint, 1).await;
}

/// [`send`] for a move whose commit would establish `epoch_to`.
async fn send_at(target: &Target, move_id: &str, checkpoint: &Checkpoint, epoch_to: u64) {
    let registry = &target.registry;
    let manifest = ("manifest".to_owned(), checkpoint.manifest.clone());
    for (part, content) in std::iter::once(&manifest).chain(&checkpoint.parts) {
        let opened = registry
            .open_incoming_part(
                &HandoverOpenParams {
                    move_id: move_id.to_owned(),
                    session_id: session(),
                    source_host_id: source_host().host_id,
                    requested_by: MoveRequestedBy::Owner,
                    epoch_to,
                    part: part.clone(),
                    size: content.len() as u64,
                    sha256: sha256_hex(content),
                    restart: false,
                },
                source_host(),
                moves(target),
            )
            .await
            .expect("open");
        let pending = registry
            .take_move_stream(&opened.stream_id.expect("a stream"))
            .expect("pending");
        let mut stream = registry
            .begin_move_stream(pending.clone(), moves(target))
            .await
            .expect("begin");
        stream.writer.write(content).expect("write");
        stream.writer.finish().expect("verified");
        drop(stream.slot);
        registry
            .finish_move_part(&pending, moves(target))
            .await
            .expect("finish");
    }
}

pub(super) async fn stage(target: &Target, move_id: &str, digest: &str) -> Result<String, String> {
    target
        .registry
        .stage_incoming_move(
            session(),
            move_id.to_owned(),
            digest.to_owned(),
            source_host(),
        )
        .await
        .map(|staged| staged.branch)
        .map_err(|error| format!("{}: {}", error.code, error.msg))
}

pub(super) async fn commit(
    target: &Target,
    move_id: &str,
    digest: &str,
) -> Result<Option<HandoverOutcome>, String> {
    target
        .registry
        .commit_incoming_move(
            session(),
            move_id.to_owned(),
            digest.to_owned(),
            source_host(),
        )
        .await
        .map_err(|error| error.code)
}

async fn resolve(target: &Target, move_id: &str) -> Option<HandoverOutcome> {
    let outcome = target
        .registry
        .resolve_incoming_move(&session(), move_id, 1, source_host())
        .await
        .expect("resolve");
    if outcome == Some(HandoverOutcome::Revoked) {
        target
            .registry
            .discard_incoming(move_id)
            .await
            .expect("discard");
    }
    outcome
}

pub(super) fn record_of(target: &Target, move_id: &str) -> MoveRecord {
    Store::new(target.root.join("metadata.jsonl"))
        .load_move(move_id)
        .expect("store")
        .expect("record")
}

/// Waits for the start of the committed move to settle.
pub(super) async fn started(target: &Target, move_id: &str) -> MoveStep {
    loop {
        let step = record_of(target, move_id).step;
        if !matches!(step, MoveStep::Committed | MoveStep::Starting) {
            return step;
        }
        tokio::task::yield_now().await;
    }
}

/// The worktree of the session's current binding.
fn bound_worktree(target: &Target) -> Option<PathBuf> {
    Store::new(target.root.join("metadata.jsonl"))
        .find_worktree_for_session(SESSION)
        .expect("store")
        .map(|binding| binding.path)
}

fn conversations(target: &Target) -> usize {
    fn walk(at: &Path) -> usize {
        let Ok(entries) = fs::read_dir(at) else {
            return 0;
        };
        entries
            .map(|entry| entry.expect("entry").path())
            .map(|path| {
                if path.is_dir() {
                    walk(&path)
                } else {
                    usize::from(path.ends_with(format!("{REFERENCE}.jsonl")))
                }
            })
            .sum()
    }
    walk(&target.root.join("relocated-home/sessions"))
}

/// Nothing of the import is left on the target.
fn assert_nothing_imported(target: &Target, move_id: &str) {
    assert_eq!(
        output(&target.repo, &["for-each-ref", "refs/heads/topic"]),
        ""
    );
    let worktrees = output(&target.repo, &["worktree", "list"]);
    assert_eq!(worktrees.lines().count(), 1, "{worktrees}");
    assert_eq!(conversations(target), 0);
    assert!(!moves(target).join(move_id).exists());
    assert_eq!(bound_worktree(target), None);
}

fn assert_moved_in(target: &Target) {
    let worktree = bound_worktree(target).expect("binding");
    for (file, content) in [
        ("committed.txt", "a commit the target lacks\n"),
        ("untracked.txt", "untracked\n"),
    ] {
        assert_eq!(
            fs::read_to_string(worktree.join(file)).expect(file),
            content
        );
    }
    assert_eq!(conversations(target), 1);
}

/// Makes the move `move_id` look untouched since long ago.
fn abandon(target: &Target, move_id: &str) {
    let mut record = record_of(target, move_id);
    record.updated_at = "2026-01-01T00:00:00Z".to_owned();
    Store::new(target.root.join("metadata.jsonl"))
        .record_move(&record)
        .expect("record");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_abandoned_staged_move_is_revoked_and_reverted() {
    let mut target = Target::new("import-expiry");
    let first = capture(&target, "move-0001", 0);
    send(&target, "move-0001", &first).await;
    stage(&target, "move-0001", &first.digest)
        .await
        .expect("stage");
    abandon(&target, "move-0001");

    target.restart().await;
    assert_nothing_imported(&target, "move-0001");
    assert_eq!(
        commit(&target, "move-0001", &first.digest).await,
        Ok(Some(HandoverOutcome::Revoked))
    );
    assert_eq!(
        resolve(&target, "move-0001").await,
        Some(HandoverOutcome::Revoked)
    );

    // A new move of the session does not wait behind an abandoned one.
    let second = capture(&target, "move-0002", 0);
    send(&target, "move-0002", &second).await;
    abandon(&target, "move-0002");
    let third = capture(&target, "move-0003", 0);
    send(&target, "move-0003", &third).await;
    assert_eq!(
        record_of(&target, "move-0002").outcome,
        Some(MoveOutcome::Revoked)
    );
    assert_eq!(
        stage(&target, "move-0003", &third.digest).await,
        Ok("topic".to_owned())
    );
}

/// A large pack takes minutes to index; a `session new` in the repository
/// waits for its lock only as long as one git command.
#[tokio::test(flavor = "multi_thread")]
async fn an_import_receives_the_pack_without_the_repository_lock() {
    let target = Target::new("import-unlocked");
    let checkpoint = capture(&target, "move-0001", 0);
    let manifest =
        Manifest::decode(&checkpoint.manifest, &checkpoint.digest).expect("the manifest");
    let context = target.registry.move_context().await;
    let area = Staging::open(&target.root.join("import-area"), context.limits)
        .and_then(|staging| staging.area("move-0001"))
        .expect("area");
    let bundle = &manifest.code.bundle;
    let mut writer = area
        .writer(BUNDLE_PART, bundle.size, &bundle.sha256, 0, None)
        .expect("writer");
    let (_, bytes) = checkpoint
        .parts
        .iter()
        .find(|(name, _)| name == BUNDLE_PART)
        .expect("the bundle part");
    writer.write(bytes).expect("write");
    writer.finish().expect("verified");

    let (repo, path) = (target.repo.clone(), target.root.join("arrived"));
    tokio::task::spawn_blocking(move || {
        let scope = crate::worktree::GitScope::new(
            crate::worktree::RepoHookLayer::Skip,
            &context.search_path,
        );
        let lock = crate::worktree::admin_lock(&repo, &scope).expect("the lock");
        let mut held =
            Some(crate::worktree::lock_within(&lock, Duration::from_secs(1)).expect("held"));
        let path_for = move |_branch: &str| Ok(path.clone());
        import_code_journaled(
            &context,
            &ImportRequest {
                repo: &repo,
                move_id: "move-0001",
                code: &manifest.code,
                area: &area,
                prepared: None,
                kept: false,
                destination: Destination {
                    new_worktree: &path_for,
                    kept: None,
                },
            },
            // The changes of the worktree need the lock; receiving did not.
            &mut |_plan| {
                held.take();
                Ok(())
            },
        )
        .expect("import");
    })
    .await
    .expect("joined");
}

/// The launch rights of the session's durable record.
fn owner_equivalent(target: &Target) -> bool {
    Store::new(target.root.join("metadata.jsonl"))
        .load_sessions()
        .expect("store")
        .into_iter()
        .find(|record| record.session_id == SESSION)
        .and_then(|record| record.launch_rights)
        .expect("launch rights")
        .owner_equivalent
}

fn injecting(target: &Target) -> &Store {
    target.registry.inner.store.as_deref().expect("store")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_moved_session_starts_in_its_new_directory_with_no_wider_rights() {
    let target = Target::new("import-rights");
    // The profile here grants owner rights, which the move must not add.
    let profile = target.root.join("agents/relocated.toml");
    let text = fs::read_to_string(&profile).expect("profile");
    fs::write(
        &profile,
        format!("{text}[rights]\nowner_equivalent = true\n"),
    )
    .expect("profile");
    assert!(
        target
            .registry
            .profile_rights("relocated")
            .await
            .owner_equivalent
    );
    let checkpoint = capture(&target, "move-0001", 0);
    send(&target, "move-0001", &checkpoint).await;
    stage(&target, "move-0001", &checkpoint.digest)
        .await
        .expect("stage");
    commit(&target, "move-0001", &checkpoint.digest)
        .await
        .expect("commit");
    assert_eq!(started(&target, "move-0001").await, MoveStep::Running);
    let worktree = bound_worktree(&target).expect("binding");
    let expected = format!("resume {REFERENCE} --cd {}", worktree.display());
    wait_for_file_contains(&target.root.join("resumed"), &expected).await;
    // The travelled session recorded no rights, so it never gets owner rights.
    assert!(!owner_equivalent(&target));

    target.registry.stop(&session()).await.expect("stop");
    target.registry.resume(&session()).await.expect("resume");
    assert!(!owner_equivalent(&target));
    target.registry.stop(&session()).await.expect("stop");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_staged_step_of_uncertain_durability_keeps_the_import() {
    let target = Target::new("import-uncertain-stage");
    let checkpoint = capture(&target, "move-0001", 0);
    send(&target, "move-0001", &checkpoint).await;
    injecting(&target).fail_next_parent_sync_after_rename();
    stage(&target, "move-0001", &checkpoint.digest)
        .await
        .expect_err("the write is not durable");
    assert_eq!(
        stage(&target, "move-0001", &checkpoint.digest).await,
        Ok("topic".to_owned())
    );
    commit(&target, "move-0001", &checkpoint.digest)
        .await
        .expect("commit");
    assert_eq!(started(&target, "move-0001").await, MoveStep::Running);
    assert_moved_in(&target);
    target.registry.stop(&session()).await.expect("stop");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_of_uncertain_durability_is_answered_on_the_retry() {
    let target = Target::new("import-uncertain-commit");
    let checkpoint = capture(&target, "move-0001", 0);
    send(&target, "move-0001", &checkpoint).await;
    stage(&target, "move-0001", &checkpoint.digest)
        .await
        .expect("stage");
    injecting(&target).fail_next_parent_sync_after_rename();
    assert_eq!(
        commit(&target, "move-0001", &checkpoint.digest).await,
        Ok(None)
    );
    assert_eq!(
        commit(&target, "move-0001", &checkpoint.digest).await,
        Ok(Some(HandoverOutcome::Committed))
    );
    assert_eq!(started(&target, "move-0001").await, MoveStep::Running);
    assert_moved_in(&target);
    let resumed = wait_for_file_contains(&target.root.join("resumed"), "resume").await;
    target.registry.stop(&session()).await.expect("stop");
    assert_eq!(resumed.lines().count(), 1, "{resumed}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_target_ended_after_the_commit_keeps_the_import_and_starts_it() {
    let mut target = Target::new("import-committed");
    let checkpoint = capture(&target, "move-0001", 0);
    send(&target, "move-0001", &checkpoint).await;
    stage(&target, "move-0001", &checkpoint.digest)
        .await
        .expect("stage");
    // The commit point is written and the daemon ends before anything else.
    let directory = moves(&target).join("move-0001");
    let prepared: serde_json::Value =
        serde_json::from_slice(&fs::read(directory.join("prepared.json")).expect("prepared"))
            .expect("json");
    injecting(&target)
        .commit_move(
            "move-0001",
            &checkpoint.digest,
            &serde_json::from_value(prepared["session"].clone()).expect("session"),
            &serde_json::from_value(prepared["worktree"].clone()).expect("worktree"),
            "2026-12-22T00:00:00Z",
        )
        .expect("commit");
    assert!(directory.join("journal.json").exists());

    target.restart().await;
    assert_eq!(started(&target, "move-0001").await, MoveStep::Running);
    assert_moved_in(&target);
    cleared(&directory).await;
    target.registry.stop(&session()).await.expect("stop");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_staged_move_commits_into_a_running_session_once() {
    let target = Target::new("import-commit");
    let checkpoint = capture(&target, "move-0001", 0);
    send(&target, "move-0001", &checkpoint).await;
    assert_eq!(
        commit(&target, "move-0001", &checkpoint.digest).await,
        Err("move_not_staged".to_owned())
    );
    assert_eq!(
        stage(&target, "move-0001", &checkpoint.digest).await,
        Ok("topic".to_owned())
    );
    assert_eq!(
        stage(&target, "move-0001", &checkpoint.digest).await,
        Ok("topic".to_owned())
    );
    assert!(
        target.registry.inspect(&session()).await.is_err(),
        "a staged move is no session"
    );

    assert_eq!(
        commit(&target, "move-0001", &checkpoint.digest).await,
        Ok(Some(HandoverOutcome::Committed))
    );
    assert_eq!(started(&target, "move-0001").await, MoveStep::Running);
    let info = target.registry.inspect(&session()).await.expect("session");
    assert_eq!(info.name.as_deref(), Some("carried"));
    assert_eq!(info.metadata.get("ticket").map(String::as_str), Some("1"));
    assert_eq!(info.custody.expect("custody").epoch, 1);
    assert_moved_in(&target);
    cleared(&moves(&target).join("move-0001")).await;

    // A repeated or late answer changes nothing.
    assert_eq!(
        commit(&target, "move-0001", &checkpoint.digest).await,
        Ok(Some(HandoverOutcome::Committed))
    );
    assert_eq!(
        resolve(&target, "move-0001").await,
        Some(HandoverOutcome::Committed)
    );
    assert_eq!(record_of(&target, "move-0001").step, MoveStep::Running);
    assert_moved_in(&target);
    target.registry.stop(&session()).await.expect("stop");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_target_restarted_at_staged_commits_and_one_restarted_after_it_starts() {
    let mut target = Target::new("import-restart");
    let checkpoint = capture(&target, "move-0001", 0);
    send(&target, "move-0001", &checkpoint).await;
    stage(&target, "move-0001", &checkpoint.digest)
        .await
        .expect("stage");
    target.restart().await;
    assert_eq!(record_of(&target, "move-0001").step, MoveStep::Staged);
    assert_eq!(
        commit(&target, "move-0001", &checkpoint.digest).await,
        Ok(Some(HandoverOutcome::Committed))
    );
    assert_eq!(started(&target, "move-0001").await, MoveStep::Running);
    assert_moved_in(&target);
    target.registry.stop(&session()).await.expect("stop");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resolved_staged_move_leaves_nothing_and_a_later_move_succeeds() {
    let mut target = Target::new("import-resolve");
    let first = capture(&target, "move-0001", 0);
    send(&target, "move-0001", &first).await;
    stage(&target, "move-0001", &first.digest)
        .await
        .expect("stage");
    target.restart().await;
    assert_eq!(
        resolve(&target, "move-0001").await,
        Some(HandoverOutcome::Revoked)
    );
    assert_nothing_imported(&target, "move-0001");
    assert_eq!(
        commit(&target, "move-0001", &first.digest).await,
        Ok(Some(HandoverOutcome::Revoked))
    );

    let second = capture(&target, "move-0002", 0);
    send(&target, "move-0002", &second).await;
    stage(&target, "move-0002", &second.digest)
        .await
        .expect("stage");
    assert_eq!(
        commit(&target, "move-0002", &second.digest).await,
        Ok(Some(HandoverOutcome::Committed))
    );
    assert_eq!(started(&target, "move-0002").await, MoveStep::Running);
    assert_moved_in(&target);
    target.registry.stop(&session()).await.expect("stop");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_reverts_an_import_revoked_before_it_was_undone() {
    let mut target = Target::new("import-revoked");
    let checkpoint = capture(&target, "move-0001", 0);
    send(&target, "move-0001", &checkpoint).await;
    stage(&target, "move-0001", &checkpoint.digest)
        .await
        .expect("stage");
    // The answer is durable and the daemon ends before it reverts anything.
    target
        .registry
        .resolve_incoming_move(&session(), "move-0001", 1, source_host())
        .await
        .expect("resolve");
    assert_eq!(
        record_of(&target, "move-0001").outcome,
        Some(MoveOutcome::Revoked)
    );
    assert!(moves(&target).join("move-0001/journal.json").exists());

    target.restart().await;
    assert_nothing_imported(&target, "move-0001");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_import_cut_off_by_a_restart_is_reverted_and_run_again() {
    let mut target = Target::new("import-cut");
    let checkpoint = capture(&target, "move-0001", 0);
    send(&target, "move-0001", &checkpoint).await;
    stage(&target, "move-0001", &checkpoint.digest)
        .await
        .expect("stage");
    // As a daemon that ended during the import leaves it: everything made,
    // nothing recorded as staged.
    let mut record = record_of(&target, "move-0001");
    record.step = MoveStep::Staging;
    Store::new(target.root.join("metadata.jsonl"))
        .record_move(&record)
        .expect("record");
    target.restart().await;

    assert_eq!(
        stage(&target, "move-0001", &checkpoint.digest).await,
        Ok("topic".to_owned())
    );
    assert_eq!(
        commit(&target, "move-0001", &checkpoint.digest).await,
        Ok(Some(HandoverOutcome::Committed))
    );
    assert_eq!(started(&target, "move-0001").await, MoveStep::Running);
    assert_moved_in(&target);
    target.registry.stop(&session()).await.expect("stop");
}

/// Gives the moved-in session away again, as the source of a move back leaves
/// it: custody `away`, the fingerprint of what was sent, no conversation.
async fn give_away(target: &mut Target) -> PathBuf {
    target.registry.stop(&session()).await.expect("stop");
    let worktree = bound_worktree(target).expect("binding");
    let scratch = target.root.join("scratch");
    fs::create_dir_all(&scratch).expect("scratch");
    let context = crate::checkpoint::Context::new(
        std::env::var_os("PATH"),
        pohunek_service_config::DEFAULT_MOVE_LIMITS,
    );
    let state = crate::checkpoint::inspect(&context, &worktree, &scratch)
        .expect("inspect")
        .state;
    let mut record = record_of(target, "move-0001");
    record.move_id = "move-away".to_owned();
    record.role = MoveRole::Source;
    record.epoch_from = 1;
    record.epoch_to = 2;
    record.step = MoveStep::Away;
    record.sent = Some(SentContent {
        tree_digest: state.digest(),
        conversation: target.root.join("relocated-home/sessions"),
        companions: None,
    });
    let custody = Custody {
        epoch: 2,
        state: CustodyState::Away,
        move_id: Some(record.move_id.clone()),
        peer: Some(source_host()),
        since: "2026-12-22T00:00:00Z".to_owned(),
        may_hold_newer_work: false,
    };
    Store::new(target.root.join("metadata.jsonl"))
        .record_custody(&custody, &record)
        .expect("away");
    fs::remove_dir_all(target.root.join("relocated-home/sessions")).expect("archive");
    target.restart().await;
    worktree
}

/// Moves the session in, gives it away, lets `meanwhile` change the worktree
/// left behind and moves the session back. Returns the worktree left behind.
async fn there_and_back(target: &mut Target, meanwhile: impl FnOnce(&Path)) -> PathBuf {
    let first = capture(target, "move-0001", 0);
    send(target, "move-0001", &first).await;
    stage(target, "move-0001", &first.digest)
        .await
        .expect("stage");
    commit(target, "move-0001", &first.digest)
        .await
        .expect("commit");
    assert_eq!(started(target, "move-0001").await, MoveStep::Running);
    let left = give_away(target).await;
    meanwhile(&left);

    let back = capture(target, "move-0002", 2);
    send_at(target, "move-0002", &back, 3).await;
    stage(target, "move-0002", &back.digest)
        .await
        .expect("stage back");
    assert_eq!(
        commit(target, "move-0002", &back.digest).await,
        Ok(Some(HandoverOutcome::Committed))
    );
    assert_eq!(started(target, "move-0002").await, MoveStep::Running);
    let info = target.registry.inspect(&session()).await.expect("session");
    assert_eq!(info.custody.expect("custody").epoch, 3);
    assert_moved_in(target);
    left
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_comes_back_takes_its_unchanged_worktree() {
    let mut target = Target::new("import-back");
    let left = there_and_back(&mut target, |_| {}).await;
    assert_eq!(bound_worktree(&target).as_ref(), Some(&left));
    target.registry.stop(&session()).await.expect("stop");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_comes_back_to_a_changed_worktree_runs_in_a_new_one() {
    let mut target = Target::new("import-back-changed");
    let left = there_and_back(&mut target, |worktree| {
        fs::write(worktree.join("edited.txt"), "after the move\n").expect("edit");
    })
    .await;
    let new = bound_worktree(&target).expect("binding");
    assert_ne!(new, left);
    assert!(left.join("edited.txt").exists());

    // Also a later daemon finds the worktree the session runs in.
    target.registry.stop(&session()).await.expect("stop");
    target.restart().await;
    assert_eq!(bound_worktree(&target).as_ref(), Some(&new));
    target.registry.resume(&session()).await.expect("resume");
    let info = target.registry.inspect(&session()).await.expect("session");
    assert_eq!(info.worktree_path.as_ref(), Some(&new));
    target.registry.stop(&session()).await.expect("stop");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spawn_list_that_travelled_binds_under_a_bare_runtime_name() {
    let target = Target::new("import-bare-rights");
    // The source ran a limited profile named like the runtime; this host has
    // only the runtime under that name.
    let checkpoint = capture_with(
        &target,
        "move-0001",
        0,
        |_| {},
        |record| {
            "codex".clone_into(&mut record.agent);
            record.launch_rights = Some(crate::store::LaunchRights {
                owner_equivalent: false,
                spawn_profiles: Some(vec!["worker".to_owned()]),
            });
        },
    );
    send(&target, "move-0001", &checkpoint).await;
    stage(&target, "move-0001", &checkpoint.digest)
        .await
        .expect("stage");
    commit(&target, "move-0001", &checkpoint.digest)
        .await
        .expect("commit");
    assert_eq!(started(&target, "move-0001").await, MoveStep::Running);

    let rights = target
        .registry
        .session_profile_rights(&session())
        .await
        .expect("rights");
    assert_eq!(rights.spawn_profiles, Some(vec!["worker".to_owned()]));
    target.registry.stop(&session()).await.expect("stop");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_required_hook_script_that_arrived_and_is_off_refuses_the_stage() {
    let target = Target::requiring_post_create("import-required-hook");
    let checkpoint = capture_with(
        &target,
        "move-0001",
        0,
        |worktree| {
            let hooks = worktree.join(".pohunek/hooks");
            fs::create_dir_all(&hooks).expect("hooks dir");
            fs::write(hooks.join("post-create"), "#!/bin/sh\n").expect("write the hook");
        },
        |_| {},
    );
    send(&target, "move-0001", &checkpoint).await;

    let refused = stage(&target, "move-0001", &checkpoint.digest)
        .await
        .expect_err("the required script is not allowed here");

    assert_eq!(refused, "move_blocked: hook_required_not_allowed");
    assert_eq!(bound_worktree(&target), None);
    assert_eq!(
        resolve(&target, "move-0001").await,
        Some(HandoverOutcome::Revoked)
    );
    assert_nothing_imported(&target, "move-0001");
}

/// Waits until nothing a move staged is left at `directory`. The note for the
/// agent stays until an agent has read it.
pub(super) async fn cleared(directory: &std::path::Path) {
    wait_until("the staged files of the move to go", || async {
        std::fs::read_dir(directory)
            .map_or(true, |mut entries| {
                entries.all(|entry| entry.is_ok_and(|entry| entry.file_name() == "note.json"))
            })
            .then_some(())
    })
    .await;
}
