//! What the plan of a move says about the content before anything stops: why
//! it cannot move, what stays, what travels that deserves a look, and what the
//! scan leaves in the repository.

// Rust guideline compliant 2026-12-23

use super::super::move_preflight::{Target, JSON_TRUST};
use super::super::*;
use super::{driver, ended, idle, owner, private, serve, session, with_session};
use protocol::{MoveFinding, MoveStep, SessionMoveResult};
use tokio_util::sync::CancellationToken;

/// A source with a live idle session and a target that takes it.
struct Pair {
    source: Target,
    target: Target,
    driving: crate::session_move::drive::Driver,
    target_id: String,
    stop: CancellationToken,
}

impl Pair {
    async fn new(tag: &str, configure: impl FnOnce(&mut SessionRegistryConfig)) -> Self {
        let source = Target::configured(&format!("{tag}-source"), JSON_TRUST, configure);
        let target = Target::new(&format!("{tag}-target"));
        let stop = CancellationToken::new();
        let (target_id, port) = serve(&target, &stop).await;
        with_session(&source).await;
        wait_for_file_contains(&source.root.join("resumed"), "resume").await;
        idle(&source).await;
        let driving = driver(&source, &target_id, port);
        Self {
            source,
            target,
            driving,
            target_id,
            stop,
        }
    }

    async fn worktree(&self) -> PathBuf {
        self.source
            .registry
            .inspect(&session())
            .await
            .expect("inspect")
            .cwd
    }

    /// One more turn of the source agent, which has finished.
    fn turn(&self) {
        self.source.registry.turn_events().note_activity(
            &session(),
            crate::session::TurnActivity {
                owner: crate::session::TurnOwner { entry: 1, agent: 1 },
                previous: Some(protocol::AgentActivity::Idle),
                next: protocol::AgentActivity::Working,
                metadata: &std::collections::BTreeMap::new(),
                detector_observed: false,
                error: None,
            },
        );
    }

    async fn plan(&self) -> SessionMoveResult {
        self.driving
            .move_session(session(), &self.target_id, true, owner(false, false))
            .await
            .expect("a plan")
    }

    async fn end(self) {
        self.source.registry.stop(&session()).await.expect("stop");
        self.stop.cancel();
    }
}

fn finding<'a>(findings: &'a [MoveFinding], code: &str) -> &'a MoveFinding {
    findings
        .iter()
        .find(|finding| finding.code == code)
        .unwrap_or_else(|| panic!("no {code} among {findings:?}"))
}

/// Every object file of the repository `worktree` belongs to.
fn objects(worktree: &Path) -> usize {
    fn walk(at: &Path) -> usize {
        fs::read_dir(at).map_or(0, |entries| {
            entries
                .map(|entry| entry.expect("entry").path())
                .map(|path| if path.is_dir() { walk(&path) } else { 1 })
                .sum()
        })
    }
    let out = pohunek_test_support::git::command()
        .arg("-C")
        .arg(worktree)
        .args([
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ])
        .output()
        .expect("run git");
    walk(Path::new(
        String::from_utf8(out.stdout).expect("utf-8").trim(),
    ))
}

#[tokio::test(flavor = "multi_thread")]
async fn each_reason_the_content_cannot_move_is_named_with_its_next_step() {
    let pair = Pair::new("plan-reasons", |_| {}).await;
    let worktree = pair.worktree().await;
    fs::create_dir(worktree.join("vendored")).expect("dir");
    git_in(&worktree.join("vendored"), &["init", "--quiet"]);
    fs::write(worktree.join("vendored/file"), "x\n").expect("write");

    let nested = pair.plan().await;

    let reason = finding(&nested.blockers, "nested_repository");
    assert!(reason.detail.contains("vendored/"), "{}", reason.detail);
    assert_eq!(reason.names, ["vendored/"]);

    git_in(&worktree, &["switch", "--quiet", "--detach"]);
    let detached = pair.plan().await;
    let reason = finding(&detached.blockers, "detached_head");
    assert!(reason.detail.contains("git switch"), "{}", reason.detail);
    pair.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_writes_no_object_into_the_persons_repository() {
    let pair = Pair::new("plan-objects", |_| {}).await;
    let worktree = pair.worktree().await;
    fs::write(worktree.join("new.txt"), "only on disk\n").expect("write");
    let before = objects(&worktree);

    let planned = pair.plan().await;

    assert_eq!(planned.blockers, []);
    assert_eq!(objects(&worktree), before);
    pair.end().await;
}

/// Room for the session's own parts, not for the file a turn left.
const PART_LIMIT: u64 = 256 * 1024;

#[tokio::test(flavor = "multi_thread")]
async fn a_content_above_the_limit_is_refused_while_the_agent_still_runs() {
    let pair = Pair::new("plan-size", |config| {
        config.move_limits.max_part_bytes = PART_LIMIT;
    })
    .await;
    let worktree = pair.worktree().await;
    fs::write(
        worktree.join("big.bin"),
        vec![0_u8; usize::try_from(2 * PART_LIMIT).expect("size")],
    )
    .expect("write");

    let planned = pair.plan().await;
    let reason = finding(&planned.blockers, "limit_exceeded");
    assert!(reason.detail.contains("big.bin"), "{}", reason.detail);

    let refused = pair
        .driving
        .move_session(session(), &pair.target_id, false, owner(false, false))
        .await
        .expect_err("refused");
    assert_eq!(refused.code, "move_blocked");
    let info = pair
        .source
        .registry
        .inspect(&session())
        .await
        .expect("inspect");
    assert_eq!(info.state, SessionState::Running);
    pair.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_names_what_stays_and_the_files_that_look_like_credentials() {
    let pair = Pair::new("plan-left", |_| {}).await;
    let worktree = pair.worktree().await;
    fs::write(worktree.join(".gitignore"), "build/\n").expect("write");
    fs::create_dir(worktree.join("build")).expect("dir");
    fs::write(worktree.join("build/out"), "x\n").expect("write");
    fs::write(worktree.join("stashed.txt"), "x\n").expect("write");
    git_in(
        &worktree,
        &[
            "stash",
            "push",
            "--quiet",
            "--include-untracked",
            "--",
            "stashed.txt",
        ],
    );
    git_in(&worktree, &["branch", "--quiet", "aside"]);
    fs::write(worktree.join(".env"), "invented\n").expect("write");
    fs::write(worktree.join(".env.example"), "invented\n").expect("write");

    let planned = pair.plan().await;

    assert_eq!(planned.blockers, []);
    let ignored = finding(&planned.warnings, "ignored_stay");
    assert_eq!(
        (ignored.count, ignored.names.as_slice()),
        (Some(1), ["build/".to_owned()].as_slice())
    );
    assert_eq!(finding(&planned.warnings, "stashes_stay").count, Some(1));
    let branches = finding(&planned.warnings, "unpushed_branches_stay");
    assert!(branches.names.contains(&"aside".to_owned()), "{branches:?}");
    let credentials = finding(&planned.warnings, "untracked_credentials");
    assert_eq!(credentials.names, [".env"]);
    assert!(credentials
        .detail
        .contains("git rev-parse --git-path info/exclude"));
    assert!(!format!("{:?}", planned.warnings).contains("invented"));
    // The way the warning names works in the session's own worktree.
    let named = pohunek_test_support::git::command()
        .arg("-C")
        .arg(&worktree)
        .args([
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "info/exclude",
        ])
        .output()
        .expect("run git");
    let exclude = PathBuf::from(String::from_utf8(named.stdout).expect("utf-8").trim());
    fs::create_dir_all(exclude.parent().expect("a parent")).expect("dir");
    fs::write(&exclude, ".env\n").expect("exclude");
    let left = pair.plan().await;
    assert!(
        !left
            .warnings
            .iter()
            .any(|warning| warning.code == "untracked_credentials"),
        "{:?}",
        left.warnings
    );
    pair.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_filter_the_target_does_not_configure_is_refused_before_the_stop() {
    let pair = Pair::new("plan-filter", |_| {}).await;
    let worktree = pair.worktree().await;
    // A filter of this repository alone, as `git-crypt unlock` leaves one.
    git_in(
        &worktree,
        &["config", "filter.seal.clean", "sed s/^/SEALED:/"],
    );
    fs::write(worktree.join(".gitattributes"), "sealed.txt filter=seal\n").expect("write");
    fs::write(worktree.join("sealed.txt"), "invented\n").expect("write");

    let planned = pair.plan().await;

    let reason = finding(&planned.blockers, "filter_not_configured");
    assert!(reason.detail.contains("`seal`"), "{}", reason.detail);
    git_in(
        &pair.target.repo,
        &["config", "filter.seal.clean", "sed s/^/SEALED:/"],
    );
    assert_eq!(pair.plan().await.blockers, []);
    pair.end().await;
}

/// Long enough for each git run of a capture, shorter than the held import.
const SHORT_REQUEST: std::time::Duration = std::time::Duration::from_secs(5);

#[tokio::test(flavor = "multi_thread")]
async fn an_import_slower_than_one_request_still_moves_the_session() {
    let pair = Pair::new("plan-slow", |config| {
        config.move_limits.git_timeout = SHORT_REQUEST;
    })
    .await;
    let repo = pair.target.repo.clone();
    let scope = crate::worktree::GitScope::new(
        crate::worktree::RepoHookLayer::Skip,
        &pair.target.registry.search_path_snapshot(),
    );
    let lock = crate::worktree::admin_lock(&repo, &scope).expect("the lock");
    let (held, holding) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        // The import waits here for the lock before it adds its worktree.
        let guard = crate::worktree::lock_within(&lock, SHORT_REQUEST).expect("held");
        held.send(()).expect("ready");
        // timing-allowed: #1563 a request deadline over a real socket cannot use virtual time.
        std::thread::sleep(SHORT_REQUEST * 2);
        drop(guard);
    });
    holding.recv().expect("the lock is held");

    let moved = pair
        .driving
        .move_session(session(), &pair.target_id, false, owner(false, false))
        .await
        .expect("move")
        .move_id
        .expect("a move");

    assert_eq!(ended(&pair.source, &moved).await, MoveStep::Away);
    holder.join().expect("joined");
    pair.target.registry.stop(&session()).await.expect("stop");
    pair.stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_preparation_shows_why_it_stands_still_and_which_credential_files_it_sent() {
    let pair = Pair::new("plan-prepare", |config| {
        config.move_limits.turn_settle = std::time::Duration::ZERO;
    })
    .await;
    private(
        &pair.source.root.join("move.toml"),
        &format!(
            "[[send]]\nhost_id = \"{}\"\npeer = \"netbird:peer-b\"\n\
             projects = [\"github.com/acme/app\"]\nprepare = [\"github.com/acme/app\"]\n",
            pair.target_id
        ),
    );
    let mut preparer = crate::session_move::prepare::Preparer::new(
        pair.source.registry.clone(),
        pair.driving.peers.clone(),
        "h-a".to_owned(),
        &pair.source.root,
    );
    let worktree = pair.worktree().await;
    let branch = String::from("topic");
    git_in(&worktree, &["switch", "--quiet", "--detach"]);
    let shown = || async {
        pair.source
            .registry
            .inspect(&session())
            .await
            .expect("inspect")
            .preparation
    };

    preparer.pass().await;
    let paused = shown().await.expect("shown although nothing was sent");
    assert_eq!(paused.paused.as_deref(), Some("detached_head"));
    assert_eq!(paused.prepared_at, None);

    git_in(&worktree, &["switch", "--quiet", &branch]);
    fs::write(worktree.join(".env"), "invented\n").expect("write");
    // The next finished turn prepares again.
    pair.turn();
    preparer.pass().await;
    let sent = shown().await.expect("prepared");
    assert_eq!(sent.paused, None);
    assert_eq!(sent.credential_files, [".env"]);
    pair.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_note_names_the_whole_paths_and_what_stayed() {
    let pair = Pair::new(
        "plan-note-of-a-session-with-a-long-name-for-its-host",
        |_| {},
    )
    .await;
    let worktree = pair.worktree().await;
    git_in(&worktree, &["branch", "--quiet", "aside"]);

    let moved = pair
        .driving
        .move_session(session(), &pair.target_id, false, owner(false, false))
        .await
        .expect("move")
        .move_id
        .expect("a move");
    assert_eq!(ended(&pair.source, &moved).await, MoveStep::Away);
    let told = wait_for_file_contains(&pair.target.root.join("typed"), "their instruction").await;
    let arrived = pair
        .target
        .registry
        .inspect(&session())
        .await
        .expect("inspect")
        .cwd;

    let old = worktree.display().to_string();
    assert!(old.len() > 80, "the scenario needs a long path: {old}");
    assert!(told.contains(&old), "{told}");
    assert!(told.contains(&arrived.display().to_string()), "{told}");
    assert!(told.contains("aside"), "{told}");
    pair.target.registry.stop(&session()).await.expect("stop");
    pair.stop.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_broken_branch_elsewhere_does_not_stop_the_plan() {
    let pair = Pair::new("plan-broken", |_| {}).await;
    let worktree = pair.worktree().await;
    let common = pohunek_test_support::git::command()
        .arg("-C")
        .arg(&worktree)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .expect("run git");
    let common = PathBuf::from(String::from_utf8(common.stdout).expect("utf-8").trim());
    // A branch whose commit is gone.
    fs::write(
        common.join("refs/heads/broken"),
        format!("{}\n", "1".repeat(40)),
    )
    .expect("ref");

    let planned = pair.plan().await;

    assert_eq!(planned.blockers, []);
    pair.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_preparation_the_target_cannot_take_shows_the_missing_filter() {
    let pair = Pair::new("plan-prepare-filter", |config| {
        config.move_limits.turn_settle = std::time::Duration::ZERO;
    })
    .await;
    private(
        &pair.source.root.join("move.toml"),
        &format!(
            "[[send]]\nhost_id = \"{}\"\npeer = \"netbird:peer-b\"\n\
             projects = [\"github.com/acme/app\"]\nprepare = [\"github.com/acme/app\"]\n",
            pair.target_id
        ),
    );
    let mut preparer = crate::session_move::prepare::Preparer::new(
        pair.source.registry.clone(),
        pair.driving.peers.clone(),
        "h-a".to_owned(),
        &pair.source.root,
    );
    let worktree = pair.worktree().await;
    git_in(
        &worktree,
        &["config", "filter.seal.clean", "sed s/^/SEALED:/"],
    );
    fs::write(worktree.join(".gitattributes"), "sealed.txt filter=seal\n").expect("write");
    fs::write(worktree.join("sealed.txt"), "invented\n").expect("write");

    preparer.pass().await;

    let shown = pair
        .source
        .registry
        .inspect(&session())
        .await
        .expect("inspect")
        .preparation
        .expect("shown");
    assert_eq!(shown.paused.as_deref(), Some("filter_not_configured"));
    pair.end().await;
}
