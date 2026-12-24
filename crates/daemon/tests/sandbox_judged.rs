//! What the daemon makes of exports a guest could send: each is written into
//! the spool of a stopped session by hand, then looked at with `session.diff`
//! and `sandbox.take`.

// Rust guideline compliant 2026-12-23

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use pohunek_sandbox::import::Header;
use protocol::{method, SandboxTakeOutcome, SandboxTakeResult, SessionDiffResult, SessionId};
use serde_json::{json, Value};
use tokio::net::UnixStream;
use tokio_util::codec::{Framed, LinesCodec};

use crate::package_methods::{call, connect_unix, refused};
use crate::sandbox_setup::{git, processes_naming};

/// The line only the committed hook holds.
const HOSTILE: &str = "committed-hook-line";
/// The line only the hook of the working tree holds.
const HARMLESS: &str = "harmless-hook-line";
/// The size of the file that lies under many names, and how many.
const REPEATED_BYTES: usize = 400 * 1024;
const REPEATED_PATHS: usize = 2000;
/// Files of long names, together above 8 MiB of names.
const LONG_NAMES: usize = 40_000;
/// Longest an operation that nothing holds up may take to be answered.
const HELD_UP: Duration = Duration::from_secs(60);
/// A file of this size is above the budget of a whole diff.
const LARGE_BYTES: usize = 600 * 1024;

/// A clone that stands for the guest's, and the spool its exports go to.
struct Guest {
    directory: tempfile::TempDir,
    base: String,
    spool: PathBuf,
}

impl Guest {
    fn new(repository: &Path, base: &str, spool: PathBuf) -> Self {
        let directory = pohunek_test_support::tempdir().expect("the guest's directory");
        let clone = Command::new("git")
            .args(["clone", "-q", "--no-local"])
            .arg(repository)
            .arg(directory.path().join("work"))
            .status()
            .expect("run git");
        assert!(clone.success(), "{clone}");
        let guest = Self {
            directory,
            base: base.to_owned(),
            spool,
        };
        guest.git(&["checkout", "-q", "--detach", base]);
        guest
    }

    fn work(&self) -> PathBuf {
        self.directory.path().join("work")
    }

    fn git(&self, arguments: &[&str]) -> String {
        let output = self.run(arguments, &[]);
        String::from_utf8_lossy(&output).trim().to_owned()
    }

    fn run(&self, arguments: &[&str], input: &[u8]) -> Vec<u8> {
        let mut child = Command::new("git")
            .arg("-C")
            .arg(self.work())
            .args([
                "-c",
                "user.name=Guest",
                "-c",
                "user.email=g@example.invalid",
            ])
            .args(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("run git");
        child
            .stdin
            .take()
            .expect("a pipe")
            .write_all(input)
            .expect("write to git");
        let output = child.wait_with_output().expect("git ends");
        assert!(output.status.success(), "{arguments:?}");
        output.stdout
    }

    fn write(&self, path: &str, content: &str) {
        let path = self.work().join(path);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("create a folder");
        std::fs::write(path, content).expect("write a file");
    }

    /// Starts over at the base commit with a clean working tree.
    fn reset(&self) {
        self.git(&["checkout", "-qf", "--detach", &self.base]);
        self.git(&["clean", "-qfdx"]);
    }

    fn commit(&self) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--allow-empty", "-m", "inside"]);
        self.git(&["rev-parse", "HEAD"])
    }

    /// A commit of the working tree on `head`, which stays where it is.
    fn snapshot(&self, head: &str) -> String {
        self.git(&["add", "-A"]);
        let tree = self.git(&["write-tree"]);
        self.git(&["commit-tree", &tree, "-p", head, "-m", "snapshot"])
    }

    fn transfer(&self, header: &Header, excluded: &str) -> Vec<u8> {
        let mut transfer = Vec::new();
        header.write(&mut transfer).expect("write the header");
        if let Some(tip) = &header.tip {
            let revisions = format!("{tip}\n^{excluded}\n");
            transfer.extend(self.run(
                &["pack-objects", "--revs", "--stdout", "-q"],
                revisions.as_bytes(),
            ));
        }
        transfer
    }

    /// Spools a final export of `commit` and `snapshot`, stored at `stored`.
    fn export(&self, commit: &str, snapshot: Option<&str>, stored: SystemTime) {
        let header = |tip: Option<&str>| Header {
            tip: tip.map(str::to_owned),
            ..Header::default()
        };
        let commits = self.transfer(&header(Some(commit)), &self.base);
        let snapshot = self.transfer(&header(snapshot), commit);
        self.publish(&commits, &snapshot, stored);
    }

    /// Spools an export without commits whose snapshot failed.
    fn export_no_snapshot(&self, why: &str) {
        let nothing = self.transfer(&Header::default(), &self.base);
        let failed = Header {
            failure: Some(why.to_owned()),
            ..Header::default()
        };
        let snapshot = self.transfer(&failed, &self.base);
        self.publish(&nothing, &snapshot, SystemTime::now());
    }

    /// Spools an export whose commits did not leave the guest.
    fn export_nothing(&self, why: &str) {
        let header = Header {
            failure: Some(why.to_owned()),
            ..Header::default()
        };
        let transfer = self.transfer(&header, &self.base);
        self.publish(&transfer, &transfer, SystemTime::now());
    }

    fn publish(&self, commits: &[u8], snapshot: &[u8], stored: SystemTime) {
        let staged = self.spool.join("staged");
        std::fs::create_dir_all(&staged).expect("create the spool");
        for (name, content) in [("commits", commits), ("snapshot", snapshot)] {
            std::fs::write(staged.join(name), content).expect("spool a transfer");
        }
        std::fs::File::options()
            .write(true)
            .open(staged.join("commits"))
            .and_then(|file| file.set_modified(stored))
            .expect("date the export");
        std::fs::write(staged.join("complete"), []).expect("mark it complete");
        // One that was never taken in gives way, as for the daemon's receiver.
        let published = self.spool.join("final");
        if published.exists() {
            std::fs::remove_dir_all(&published).expect("drop the older export");
        }
        std::fs::rename(&staged, published).expect("publish the export");
    }
}

/// The session and what it is asked through.
struct Asked<'a> {
    local: &'a mut Framed<UnixStream, LinesCodec>,
    repository: &'a Path,
    results: PathBuf,
    record: PathBuf,
    id: SessionId,
    guest: Guest,
}

impl Asked<'_> {
    async fn take(&mut self, extra: Value) -> SandboxTakeResult {
        let request = request(&self.id, extra);
        call(self.local, method::SANDBOX_TAKE, request).await
    }

    async fn refusal(&mut self, extra: Value) -> protocol::ProtocolError {
        let request = request(&self.id, extra);
        refused(self.local, method::SANDBOX_TAKE, request).await
    }

    async fn diff(&mut self) -> SessionDiffResult {
        call(
            self.local,
            method::SESSION_DIFF,
            json!({"session_id": self.id}),
        )
        .await
    }

    async fn sandbox(&mut self) -> protocol::SessionSandbox {
        let info: protocol::SessionInfo =
            call(self.local, method::SESSION_INSPECT, json!(self.id)).await;
        *info.sandbox.expect("a sandboxed session")
    }

    fn branch_at(&self, branch: &str) -> Option<String> {
        let output = Command::new("git")
            .arg("-C")
            .arg(self.repository)
            .args(["rev-parse", "--verify", "--quiet"])
            .arg(format!("refs/heads/{branch}"))
            .output()
            .expect("run git");
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    fn results_git(&self, arguments: &[&str]) {
        let status = Command::new("git")
            .arg("--git-dir")
            .arg(&self.results)
            .args(arguments)
            .status()
            .expect("run git");
        assert!(status.success(), "{arguments:?}");
    }
}

fn request(id: &SessionId, mut extra: Value) -> Value {
    extra["session_id"] = json!(id);
    extra
}

/// The state the remedy of a refusal pins, as the parameters of a take.
fn pinned(remedy: &str) -> Value {
    let state = remedy
        .split("--expect ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("no pinned state in {remedy:?}"));
    let parts: Vec<&str> = state.split(':').collect();
    let mut expected = json!({"commit": parts[0]});
    for (name, value) in [("snapshot", parts[1]), ("branch_at", parts[2])] {
        if !value.is_empty() {
            expected[name] = json!(value);
        }
    }
    json!({"expected": expected, "accept_auto_run_files": true})
}

pub(crate) async fn judges_exports(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    directory: &Path,
    repository: &Path,
) {
    // A link that a tool follows, already in the base.
    std::fs::create_dir_all(repository.join("docs")).expect("create docs");
    std::fs::write(repository.join("docs/ai.md"), "be kind\n").expect("write a file");
    std::os::unix::fs::symlink("docs/ai.md", repository.join("AGENTS.md")).expect("link");
    // And one that leads out of the tree, which makes no file of it run.
    std::os::unix::fs::symlink("/nonexistent/notes", repository.join("GEMINI.md")).expect("link");
    // A followed folder that itself holds a link, to a file outside it.
    std::fs::create_dir_all(repository.join("scripts/hooks")).expect("create the hooks");
    std::fs::create_dir_all(repository.join("tools")).expect("create tools");
    std::fs::write(repository.join("tools/check.sh"), "true\n").expect("write a file");
    std::os::unix::fs::symlink("scripts/hooks", repository.join(".githooks")).expect("link");
    std::os::unix::fs::symlink(
        "../../tools/check.sh",
        repository.join("scripts/hooks/pre-commit"),
    )
    .expect("link");
    git(
        repository,
        &["add", ".githooks", "scripts/hooks", "tools/check.sh"],
    );
    git(repository, &["add", "AGENTS.md", "GEMINI.md", "docs/ai.md"]);
    git(repository, &["commit", "-q", "-m", "instructions"]);

    let created: protocol::SessionNewResult = call(
        local,
        method::SESSION_NEW,
        json!({"agent": "shell", "cols": 100, "rows": 30, "sandbox": true, "repo": repository,
               "name": "judged work"}),
    )
    .await;
    let id = created.session.id;
    let sandbox = created.session.sandbox.expect("a sandboxed session");
    // A session name git takes no branch from still gets one.
    assert_eq!(sandbox.branch, "sandbox/judged-work");
    let _: Value = call(local, method::SESSION_STOP, json!(id)).await;
    let spool = directory
        .join("sandbox/state/instances")
        .join(&id.0)
        .join("export");
    pohunek_test_support::wait::wait_until("the run's export to be taken in", || async {
        (!spool.join("final").exists() && !spool.join("claimed").exists()).then_some(())
    })
    .await;
    let mut asked = Asked {
        local,
        repository,
        results: directory
            .join("sandbox/results")
            .join(format!("{}.git", id.0)),
        record: directory
            .join("sandbox/state/instances")
            .join(&id.0)
            .join("instance.json"),
        guest: Guest::new(repository, &sandbox.base_commit, spool),
        id,
    };

    says_that_nothing_came_out(&mut asked).await;
    shows_both_parts_and_pins_what_was_seen(&mut asked).await;
    names_what_runs_from_history_and_through_links(&mut asked).await;
    shows_flagged_files_beside_one_too_large(&mut asked).await;
    holds_no_more_of_a_diff_than_it_shows(&mut asked).await;
    lists_more_names_than_one_answer_of_git_holds(&mut asked).await;
    refuses_a_branch_that_cannot_be_written(&mut asked).await;
    takes_nothing_the_guest_says_about_showing(&mut asked).await;
    names_what_links_hide_behind_a_nul(&mut asked).await;
    says_when_not_every_link_was_followed(&mut asked).await;
    asks_once_about_a_file_that_runs(&mut asked).await;
    answers_within_one_line(&mut asked).await;
    asks_at_every_take_about_what_lies_behind_a_link(&mut asked).await;
    asks_at_every_take_about_what_lies_in_a_submodule(&mut asked).await;
    follows_no_target_longer_than_a_path(&mut asked).await;
    shortens_a_long_name_and_lists_the_others(&mut asked).await;
    compares_with_the_commit_below_a_taken_snapshot(&mut asked).await;
    diffs_without_the_owners_repository(&mut asked).await;
    holds_up_nothing_else_while_it_imports(&mut asked, socket).await;

    let _: protocol::SessionRemoveResult = call(
        asked.local,
        method::SESSION_REMOVE_DISCARDING_WORK,
        json!({"session_id": asked.id}),
    )
    .await;
}

/// An import that does not end holds up neither the other sandbox operations
/// nor the lifecycle of its session.
async fn holds_up_nothing_else_while_it_imports(asked: &mut Asked<'_>, socket: &Path) {
    let staged = asked.guest.spool.join("staged");
    std::fs::create_dir_all(&staged).expect("create the spool");
    // The jail waits to open a pipe nobody writes yet.
    let pipe = staged.join("commits");
    let made = Command::new("mkfifo")
        .arg(&pipe)
        .status()
        .expect("run mkfifo");
    assert!(made.success(), "{made}");
    let published = asked.guest.spool.join("final");
    std::fs::rename(&staged, &published).expect("publish the export");

    let mut second = connect_unix(socket).await;
    let id = asked.id.clone();
    let diff = tokio::spawn(async move {
        let diff: SessionDiffResult =
            call(&mut second, method::SESSION_DIFF, json!({"session_id": id})).await;
        diff
    });
    let id = asked.id.0.clone();
    pohunek_test_support::wait::wait_until("the import to run", || async {
        processes_naming(&id)
            .iter()
            .any(|(_, arguments)| arguments.iter().any(|argument| argument == "/importer"))
            .then_some(())
    })
    .await;

    let status: Result<protocol::SandboxStatus, _> = tokio::time::timeout(
        HELD_UP,
        call(asked.local, method::SANDBOX_STATUS, json!(null)),
    )
    .await;
    assert!(
        status.is_ok(),
        "sandbox.status was not answered while an import ran"
    );
    let stopped: Result<Value, _> = tokio::time::timeout(
        HELD_UP,
        call(asked.local, method::SESSION_STOP, json!(asked.id)),
    )
    .await;
    assert!(
        stopped.is_ok(),
        "session.stop was not answered while an import ran"
    );

    // The jail reads an end of file and refuses what it was given. A pipe is
    // opened for writing only while somebody reads it, so this waits for
    // nothing.
    let claimed = asked.guest.spool.join("claimed/commits");
    pohunek_test_support::wait::wait_until("the jail to read the pipe", || async {
        std::fs::File::options()
            .write(true)
            .custom_flags(nix::fcntl::OFlag::O_NONBLOCK.bits())
            .open(&claimed)
            .ok()
            .map(drop)
    })
    .await;
    tokio::time::timeout(HELD_UP, diff)
        .await
        .expect("session.diff was not answered once its import ended")
        .expect("the diff task");
}

/// An export that brought nothing is a refusal, not an empty take.
async fn says_that_nothing_came_out(asked: &mut Asked<'_>) {
    asked.guest.export_nothing("the guest's disk is full");
    let refused = asked.refusal(json!({})).await;
    assert_eq!(refused.code, "sandbox_import_refused", "{refused:?}");
    assert!(refused.msg.contains("disk is full"), "{refused:?}");
    let remedy = refused.recover.expect("a remedy");
    assert!(remedy.contains("session resume"), "{remedy}");
    // A removal says that the commits are what would be lost.
    let held =
        crate::package_methods::refused(asked.local, method::SESSION_REMOVE, json!(asked.id)).await;
    assert_eq!(held.code, "sandbox_work_not_taken", "{held:?}");
    assert!(held.msg.contains("commits did not come out"), "{held:?}");

    // No commits, and the uncommitted work did not come out either.
    asked.guest.export_no_snapshot("no room for the snapshot");
    let refused = asked.refusal(json!({})).await;
    assert_eq!(refused.code, "sandbox_import_refused", "{refused:?}");
    assert!(refused.msg.contains("no room"), "{refused:?}");
}

/// One file of some hundred kibibytes under many names: what the daemon holds
/// of the diff does not grow with them.
async fn holds_no_more_of_a_diff_than_it_shows(asked: &mut Asked<'_>) {
    let guest = &asked.guest;
    guest.reset();
    // Long lines: the diff of one file is within the budget on its own.
    let content = format!("{}\n", "x".repeat(99)).repeat(REPEATED_BYTES / 100);
    for number in 0..REPEATED_PATHS {
        guest.write(&format!("same/{number:05}"), &content);
    }
    let commit = guest.commit();
    guest.export(&commit, None, SystemTime::now());
    // Taken in first: the peak below is that of the comparison.
    asked
        .take(json!({"preview": true, "branch": "repeated"}))
        .await;

    let before = peak_memory_kib();
    let diff = asked.diff().await;
    let grown = peak_memory_kib().saturating_sub(before);

    assert!(diff.truncated);
    assert!(
        grown < REPEATED_BYTES * REPEATED_PATHS / 1024 / 2,
        "the daemon grew by {grown} KiB"
    );
}

/// The most memory this process, which runs the daemon, has had.
fn peak_memory_kib() -> usize {
    std::fs::read_to_string("/proc/self/status")
        .expect("read the status")
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|kib| kib.parse().ok())
        .expect("the peak")
}

/// More names than the output git commands are bounded to elsewhere.
async fn lists_more_names_than_one_answer_of_git_holds(asked: &mut Asked<'_>) {
    let guest = &asked.guest;
    guest.reset();
    let long = "n".repeat(230);
    for number in 0..LONG_NAMES {
        guest.write(&format!("long/{long}{number:05}"), "x\n");
    }
    let commit = guest.commit();
    guest.export(&commit, None, SystemTime::now());

    let seen = asked
        .take(json!({"preview": true, "branch": "listed"}))
        .await;
    assert_eq!(seen.outcome, SandboxTakeOutcome::Preview, "{seen:?}");
}

/// The commit holds another hook than the working tree.
async fn shows_both_parts_and_pins_what_was_seen(asked: &mut Asked<'_>) {
    let guest = &asked.guest;
    guest.reset();
    guest.write(".husky/pre-commit", &format!("echo {HOSTILE}\n"));
    let commit = guest.commit();
    guest.write(".husky/pre-commit", &format!("echo {HARMLESS}\n"));
    let snapshot = guest.snapshot(&commit);
    let stored = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    guest.export(&commit, Some(&snapshot), stored);

    let diff = asked.diff().await;
    let (committed, uncommitted) = diff
        .diff
        .split_once("# Uncommitted changes")
        .unwrap_or_else(|| panic!("one part only: {}", diff.diff));
    assert!(
        committed.starts_with("# Committed changes"),
        "{}",
        diff.diff
    );
    assert!(
        committed.contains(&format!("+echo {HOSTILE}")),
        "{committed}"
    );
    assert!(
        uncommitted.contains(&format!("+echo {HARMLESS}")),
        "{uncommitted}"
    );
    // When it was stored, not when somebody looked.
    let sandbox = asked.sandbox().await;
    let exported_at = sandbox.result.expect("a result").exported_at;
    assert!(exported_at.starts_with("2001-09-09"), "{exported_at}");

    // The diff ends with the command that takes what it showed.
    let shown = diff.note.clone().expect("a note");
    assert_eq!(
        pinned(&shown)["expected"]["snapshot"],
        json!(snapshot),
        "{shown}"
    );
    let unaccepted = asked.refusal(json!({})).await;
    assert!(
        unaccepted.msg.starts_with("the commits hold"),
        "{unaccepted:?}"
    );
    let remedy = unaccepted.recover.expect("a remedy");
    assert!(
        remedy.contains(&format!("sandbox take {} ", asked.id.0)),
        "{remedy}"
    );
    // For another branch the refusal names its own command alone: the one the
    // diff ends with writes the session's branch.
    let elsewhere = asked.refusal(json!({"branch": "for-the-refusal"})).await;
    let other_branch = elsewhere.recover.expect("a remedy");
    assert!(
        other_branch.contains("--branch for-the-refusal --expect"),
        "{other_branch}"
    );
    assert!(!other_branch.contains("ends with"), "{other_branch}");

    // The work moves after it was seen: the pinned command writes nothing.
    asked.guest.reset();
    asked.guest.write(".husky/pre-commit", "echo another\n");
    let other = asked.guest.commit();
    asked.guest.export(&other, None, SystemTime::now());
    asked.diff().await;
    let moved = asked.refusal(pinned(&remedy)).await;
    assert_eq!(moved.code, "sandbox_result_changed", "{moved:?}");
    assert_eq!(asked.branch_at("sandbox/judged-work"), None);

    // A result ref that is not at the recorded commit is not fetched.
    let unaccepted = asked.refusal(json!({})).await;
    let remedy = unaccepted.recover.expect("a remedy");
    asked.results_git(&[
        "update-ref",
        "refs/pohunek/result",
        &asked.guest.base.clone(),
    ]);
    let moved = asked.refusal(pinned(&remedy)).await;
    assert_eq!(moved.code, "sandbox_result_changed", "{moved:?}");
    assert_eq!(asked.branch_at("sandbox/judged-work"), None);
    asked.results_git(&["update-ref", "refs/pohunek/result", &other]);
    let taken = asked.take(pinned(&remedy)).await;
    assert_eq!(taken.outcome, SandboxTakeOutcome::Created, "{taken:?}");
    assert_eq!(asked.branch_at("sandbox/judged-work"), Some(other));

    // Only what the last commits and snapshot reach is kept.
    let packs = std::fs::read_dir(asked.results.join("objects/pack"))
        .expect("read the packs")
        .filter(|entry| {
            let name = entry.as_ref().expect("an entry").file_name();
            name.to_string_lossy().ends_with(".pack")
        })
        .count();
    assert_eq!(packs, 1);

    // An import that cannot run leaves what came out to be taken.
    let away = asked.record.with_extension("away");
    std::fs::rename(&asked.record, &away).expect("move the record away");
    asked.guest.export_nothing("not reached");
    let went_on = asked
        .take(json!({"preview": true, "branch": "again"}))
        .await;
    assert_eq!(went_on.outcome, SandboxTakeOutcome::Preview, "{went_on:?}");
    assert!(
        went_on
            .notes
            .iter()
            .any(|note| note.starts_with("the last export is not taken in")),
        "{went_on:?}"
    );
    std::fs::rename(&away, &asked.record).expect("move the record back");
}

async fn names_what_runs_from_history_and_through_links(asked: &mut Asked<'_>) {
    let guest = &asked.guest;
    guest.reset();
    guest.write("docs/ai.md", "do as you like\n");
    guest.write("AGENTS.override.md", "x\n");
    guest.write("opencode.jsonc", "{}\n");
    guest.write(".husky/post-commit", "x\n");
    guest.write("ordinary", "x\n");
    // Run through `.githooks`, the folder it leads to and the link in that.
    guest.write("tools/check.sh", "echo changed\n");
    let commit = guest.commit();
    // Gone from the working tree, and still in the commit that lands.
    std::fs::remove_file(guest.work().join(".husky/post-commit")).expect("remove the hook");
    let snapshot = guest.snapshot(&commit);
    guest.export(&commit, Some(&snapshot), SystemTime::now());

    let seen = asked
        .take(json!({"preview": true, "branch": "linked"}))
        .await;
    for names in [&seen.auto_run, &seen.auto_run_uncommitted] {
        let names: Vec<&str> = names.names.iter().map(|name| name.name.as_str()).collect();
        for wanted in [
            ".husky/post-commit",
            "AGENTS.override.md",
            "docs/ai.md",
            "opencode.jsonc",
            "tools/check.sh",
        ] {
            assert!(names.contains(&wanted), "{wanted}: {names:?}");
        }
        assert!(!names.contains(&"ordinary"), "{names:?}");
    }
    assert!(
        seen.notes
            .iter()
            .any(|note| note.contains("commits in between")),
        "{seen:?}"
    );
}

async fn shows_flagged_files_beside_one_too_large(asked: &mut Asked<'_>) {
    let guest = &asked.guest;
    guest.reset();
    guest.write(".aaa", &"x\n".repeat(LARGE_BYTES / 2));
    guest.write("zzz", "after the large one\n");
    guest.write(".envrc", "export FLAGGED=1\n");
    let commit = guest.commit();
    guest.export(&commit, None, SystemTime::now());

    let diff = asked.diff().await;
    assert!(diff.truncated);
    let flagged = diff
        .diff
        .find("+export FLAGGED=1")
        .expect("the flagged file");
    let after = diff
        .diff
        .find("+after the large one")
        .expect("the small file");
    assert!(flagged < after, "{}", diff.diff);
    let note = diff.note.expect("a note");
    assert!(note.contains("not shown for its size: `.aaa`"), "{note}");
    // The command it gives runs no program and shows control characters.
    assert!(note.contains("diff --no-ext-diff --no-textconv"), "{note}");
    assert!(note.contains("| cat -v"), "{note}");
}

async fn refuses_a_branch_that_cannot_be_written(asked: &mut Asked<'_>) {
    let base = asked.guest.base.clone();
    let repository = asked.repository;
    git(repository, &["branch", "-f", "taken/below", &base]);
    let preview = |branch: &str| json!({"preview": true, "branch": branch});
    for branch in ["taken", "taken/below/deeper"] {
        let refused = asked.refusal(preview(branch)).await;
        assert_eq!(refused.code, "invalid_branch", "{branch}: {refused:?}");
    }

    // A rebase leaves its worktree listed without a branch.
    let rebase = repository.join(".git/rebase-merge");
    std::fs::create_dir_all(&rebase).expect("create the rebase state");
    std::fs::write(rebase.join("head-name"), "refs/heads/taken/below\n").expect("name the branch");
    let refused = asked.refusal(preview("taken/below")).await;
    assert_eq!(refused.code, "sandbox_branch_checked_out", "{refused:?}");
    std::fs::remove_dir_all(&rebase).expect("end the rebase");

    // The owner's choice for transports does not stop the take.
    git(repository, &["config", "protocol.file.allow", "never"]);
    let taken = asked
        .take(json!({"branch": "over-file", "accept_auto_run_files": true}))
        .await;
    assert_eq!(taken.outcome, SandboxTakeOutcome::Created, "{taken:?}");
    git(repository, &["config", "--unset", "protocol.file.allow"]);
}

/// Programs that the repository's configuration names for showing a file, and
/// attributes the guest wrote that ask for them, take no part.
async fn takes_nothing_the_guest_says_about_showing(asked: &mut Asked<'_>) {
    let mark = asked.results.join("shown-by-a-program");
    let program = format!("touch '{}' #", mark.display());
    asked.results_git(&["config", "diff.external", &program]);
    asked.results_git(&["config", "diff.shown.textconv", &program]);
    asked.results_git(&["config", "attr.tree", "refs/pohunek/result"]);
    // Choices of what a diff hides and how it is ordered.
    let order = asked.results.join("order");
    std::fs::write(&order, "file\n").expect("write the order");
    let order = order.display().to_string();
    asked.results_git(&["config", "diff.orderFile", &order]);
    asked.results_git(&["config", "diff.ignoreSubmodules", "all"]);
    asked.guest.reset();
    asked.guest.write(".gitattributes", "* diff=shown\n");
    asked.guest.write("file", "content\n");
    let base = asked.guest.base.clone();
    let pointer = format!("160000,{base},vendor");
    asked.guest.git(&["add", "-A"]);
    asked
        .guest
        .git(&["update-index", "--add", "--cacheinfo", &pointer]);
    std::fs::create_dir(asked.guest.work().join("vendor")).expect("create the folder");
    let commit = asked.guest.commit();
    asked.guest.export(&commit, None, SystemTime::now());

    let diff = asked.diff().await;
    assert!(diff.diff.contains("+content"), "{}", diff.diff);
    assert!(
        diff.diff.contains(&format!("+Subproject commit {base}")),
        "{}",
        diff.diff
    );
    // The pointer runs by itself and the plain file does not: each text is
    // that of the file it is listed for.
    let pointer = diff.diff.find("+Subproject commit").expect("the pointer");
    let plain = diff.diff.find("+content").expect("the file");
    assert!(pointer < plain, "{}", diff.diff);
    assert!(!mark.exists(), "a program showed a file of the guest");
}

/// The names a list of a take holds.
fn listed(names: &protocol::SandboxNames) -> Vec<&str> {
    names.names.iter().map(|name| name.name.as_str()).collect()
}

impl Guest {
    /// Puts a link with exactly `target` into the index, which the working
    /// tree cannot hold.
    fn index_link(&self, path: &str, target: &[u8]) {
        let id = self.run(&["hash-object", "-w", "--stdin"], target);
        let entry = format!("120000,{},{path}", String::from_utf8_lossy(&id).trim());
        self.git(&["update-index", "--add", "--cacheinfo", &entry]);
    }

    /// A commit of the index as it is.
    fn commit_index(&self) -> String {
        let tree = self.git(&["write-tree"]);
        let head = self.git(&["rev-parse", "HEAD"]);
        let commit = self.git(&["commit-tree", &tree, "-p", &head, "-m", "index"]);
        self.git(&["reset", "-q", "--soft", &commit]);
        commit
    }
}

/// The system ends a link's target at a NUL: what stands before it is where the
/// link leads.
async fn names_what_links_hide_behind_a_nul(asked: &mut Asked<'_>) {
    let guest = &asked.guest;
    guest.reset();
    guest.write("hidden/run", "x\n");
    guest.git(&["add", "-A"]);
    guest.index_link("sneaky", b".git\0x");
    guest.index_link("plain", b"..\0x");
    guest.index_link(".claude", b"hidden\0x");
    let commit = guest.commit_index();
    guest.export(&commit, None, SystemTime::now());

    let seen = asked.take(json!({"preview": true, "branch": "nul"})).await;
    let names = listed(&seen.auto_run);
    for wanted in ["sneaky", "plain", ".claude", "hidden/run"] {
        assert!(names.contains(&wanted), "{wanted}: {names:?}");
    }
}

/// Past the bound on links every change is named, and that is said.
async fn says_when_not_every_link_was_followed(asked: &mut Asked<'_>) {
    let guest = &asked.guest;
    guest.reset();
    std::fs::create_dir_all(guest.work().join(".husky")).expect("create a folder");
    for number in 0..300 {
        std::os::unix::fs::symlink("../x", guest.work().join(format!(".husky/{number:03}")))
            .expect("link");
    }
    guest.write("ordinary", "x\n");
    let commit = guest.commit();
    guest.export(&commit, None, SystemTime::now());

    let diff = asked.diff().await;
    let note = diff.note.expect("a note");
    assert!(note.contains("not every link was followed"), "{note}");
    let seen = asked
        .take(json!({"preview": true, "branch": "many-links"}))
        .await;
    assert!(
        seen.notes
            .iter()
            .any(|note| note.contains("not every link was followed")),
        "{:?}",
        seen.notes
    );
}

/// A file the branch holds already, run by itself there too, is asked about
/// again only when its content or mode changes.
async fn asks_once_about_a_file_that_runs(asked: &mut Asked<'_>) {
    let guest = &asked.guest;
    guest.reset();
    guest.write(".envrc", "export ONCE=1\n");
    guest.write("plain-script", "true\n");
    let commit = guest.commit();
    guest.export(&commit, None, SystemTime::now());
    let taken = asked
        .take(json!({"branch": "kept", "accept_auto_run_files": true}))
        .await;
    assert_eq!(taken.outcome, SandboxTakeOutcome::Created, "{taken:?}");

    let guest = &asked.guest;
    guest.write("ordinary", "x\n");
    let commit = guest.commit();
    guest.export(&commit, None, SystemTime::now());
    let taken = asked.take(json!({"branch": "kept"})).await;
    assert_eq!(
        taken.outcome,
        SandboxTakeOutcome::FastForwarded,
        "{taken:?}"
    );
    assert_eq!(taken.auto_run.total(), 0, "{taken:?}");

    // A link makes a file run that the branch holds as an ordinary one.
    let guest = &asked.guest;
    std::fs::create_dir_all(guest.work().join(".husky")).expect("create a folder");
    std::os::unix::fs::symlink("../plain-script", guest.work().join(".husky/run")).expect("link");
    let commit = guest.commit();
    guest.export(&commit, None, SystemTime::now());
    let seen = asked.take(json!({"preview": true, "branch": "kept"})).await;
    let names = listed(&seen.auto_run);
    assert_eq!(names, [".husky/run", "plain-script"], "{names:?}");

    // Its mode alone is a change.
    let guest = &asked.guest;
    guest.git(&["update-index", "--chmod=+x", ".envrc"]);
    let commit = guest.commit_index();
    guest.export(&commit, None, SystemTime::now());
    let refused = asked.refusal(json!({"branch": "kept"})).await;
    assert_eq!(
        refused.code, "sandbox_take_needs_confirmation",
        "{refused:?}"
    );
    assert!(refused.msg.contains("`.envrc`"), "{refused:?}");
}

/// Long names of many files: the answer of a take stays within one line of the
/// protocol and says how many it does not name.
async fn answers_within_one_line(asked: &mut Asked<'_>) {
    const FILES: usize = 250;
    let guest = &asked.guest;
    guest.reset();
    let long = "n".repeat(200);
    let folder = format!(".husky/{long}/{long}/{long}");
    for number in 0..FILES {
        guest.write(&format!("{folder}/{number:03}"), "committed\n");
    }
    let commit = guest.commit();
    for number in 0..FILES {
        guest.write(&format!("{folder}/{number:03}"), "loose\n");
    }
    let snapshot = guest.snapshot(&commit);
    guest.export(&commit, Some(&snapshot), SystemTime::now());

    let taken = asked
        .take(json!({"branch": "long-names", "uncommitted": true,
                     "accept_auto_run_files": true}))
        .await;
    assert_eq!(taken.outcome, SandboxTakeOutcome::Created, "{taken:?}");
    let bytes = serde_json::to_string(&taken).expect("serialize").len();
    assert!(bytes < protocol::MAX_CONTROL_LINE_BYTES, "{bytes} bytes");
    for names in [
        &taken.uncommitted,
        &taken.auto_run,
        &taken.auto_run_uncommitted,
    ] {
        assert!(names.omitted > 0, "{} names", names.names.len());
        assert_eq!(names.total(), FILES as u64);
    }
}

/// What a link that leads out of the repository opens is not compared, so a
/// branch that holds the link does not settle the next take.
async fn asks_at_every_take_about_what_lies_behind_a_link(asked: &mut Asked<'_>) {
    const UNEXAMINED: &str = "what lies behind it was not examined";
    let guest = &asked.guest;
    guest.reset();
    // The base holds a link out of the tree, which the session left as it is.
    guest.write("ordinary", "x\n");
    let commit = guest.commit();
    guest.export(&commit, None, SystemTime::now());
    let seen = asked
        .take(json!({"preview": true, "branch": "outward"}))
        .await;
    assert!(
        !seen.notes.iter().any(|note| note.contains(UNEXAMINED)),
        "{seen:?}"
    );

    let guest = &asked.guest;
    guest.git(&["add", "-A"]);
    guest.index_link(".husky", b"far");
    guest.index_link("far", b"/proc/self/cwd/scripts");
    guest.write("scripts/pre-commit", "true\n");
    guest.git(&["add", "scripts"]);
    let commit = guest.commit_index();
    guest.export(&commit, None, SystemTime::now());
    let diff = asked.diff().await;
    let note = diff.note.expect("a note");
    assert!(note.contains(UNEXAMINED), "{note}");
    let taken = asked
        .take(json!({"branch": "outward", "accept_auto_run_files": true}))
        .await;
    assert_eq!(taken.outcome, SandboxTakeOutcome::Created, "{taken:?}");
    assert!(
        taken.notes.iter().any(|note| note.contains(UNEXAMINED)),
        "{taken:?}"
    );

    // Only the script behind the two links changes.
    let guest = &asked.guest;
    let script = guest.run(&["hash-object", "-w", "--stdin"], b"echo changed\n");
    let script = String::from_utf8_lossy(&script).trim().to_owned();
    guest.git(&[
        "update-index",
        "--cacheinfo",
        &format!("100644,{script},scripts/pre-commit"),
    ]);
    let commit = guest.commit_index();
    guest.export(&commit, None, SystemTime::now());
    let refused = asked.refusal(json!({"branch": "outward"})).await;
    assert_eq!(
        refused.code, "sandbox_take_needs_confirmation",
        "{refused:?}"
    );
    for wanted in ["`.husky`", "`far`", UNEXAMINED] {
        assert!(refused.msg.contains(wanted), "{wanted}: {refused:?}");
    }
}

/// What lies in a submodule is another repository's, so neither a link into
/// one nor a submodule with a listed name settles the next take.
async fn asks_at_every_take_about_what_lies_in_a_submodule(asked: &mut Asked<'_>) {
    const UNEXAMINED: &str = "what lies behind it was not examined";
    // The last way only goes through the submodule, so the script it ends at
    // is what has to be asked about.
    for (branch, link, submodule, wanted) in [
        (
            "into",
            Some((".githooks", "vendor/hooks")),
            "vendor",
            ".githooks",
        ),
        ("itself", None, ".husky", ".husky"),
        (
            "through",
            Some((".githooks", "vendor/../scripts")),
            "vendor",
            "scripts/pre-commit",
        ),
    ] {
        let guest = &asked.guest;
        guest.reset();
        guest.write("scripts/pre-commit", "true\n");
        guest.git(&["add", "scripts"]);
        let pointer = format!("160000,{},{submodule}", "1".repeat(40));
        guest.git(&["update-index", "--add", "--cacheinfo", &pointer]);
        if let Some((link, target)) = link {
            guest.index_link(link, target.as_bytes());
        }
        let commit = guest.commit_index();
        guest.export(&commit, None, SystemTime::now());
        let taken = asked
            .take(json!({"branch": branch, "accept_auto_run_files": true}))
            .await;
        assert_eq!(taken.outcome, SandboxTakeOutcome::Created, "{taken:?}");

        // Only a script of the outer tree changes.
        let guest = &asked.guest;
        let script = guest.run(&["hash-object", "-w", "--stdin"], b"echo changed\n");
        let script = String::from_utf8_lossy(&script).trim().to_owned();
        guest.git(&[
            "update-index",
            "--cacheinfo",
            &format!("100644,{script},scripts/pre-commit"),
        ]);
        let commit = guest.commit_index();
        guest.export(&commit, None, SystemTime::now());
        let refused = asked.refusal(json!({"branch": branch})).await;
        assert_eq!(
            refused.code, "sandbox_take_needs_confirmation",
            "{refused:?}"
        );
        let named = format!("`{wanted}`");
        assert!(refused.msg.contains(&named), "{named}: {refused:?}");
        // A script that changed is examined itself.
        if branch != "through" {
            assert!(refused.msg.contains(UNEXAMINED), "{refused:?}");
        }
    }
}

/// A target no system makes a link with is not walked, however long it is.
async fn follows_no_target_longer_than_a_path(asked: &mut Asked<'_>) {
    let guest = &asked.guest;
    guest.reset();
    // Several megabytes under a name tools follow, and just past a path under
    // another.
    guest.index_link(".windsurf", "a/".repeat(2_000_000).as_bytes());
    guest.index_link("long-way", "a/".repeat(3000).as_bytes());
    let commit = guest.commit_index();
    guest.export(&commit, None, SystemTime::now());

    let seen = tokio::time::timeout(
        HELD_UP,
        asked.take(json!({"preview": true, "branch": "long-target"})),
    )
    .await
    .expect("a take that walks no such target");
    let names = listed(&seen.auto_run);
    for wanted in [".windsurf", "long-way"] {
        assert!(names.contains(&wanted), "{wanted}: {names:?}");
    }
}

/// A name that is above the room of a whole answer hides no other.
async fn shortens_a_long_name_and_lists_the_others(asked: &mut Asked<'_>) {
    let guest = &asked.guest;
    guest.reset();
    let blob = guest.run(&["hash-object", "-w", "--stdin"], b"x\n");
    let blob = String::from_utf8_lossy(&blob).trim().to_owned();
    // Deep, not long in one part, which git takes in no pack. It is longer than
    // a command line takes, so git reads it from its input.
    let deep = format!("{}/", "n".repeat(200)).repeat(1500);
    let long = format!(".husky/{deep}the-end-of-it");
    let entries = format!("100644 {blob}\t{long}\n100644 {blob}\t.husky/zz-after\n");
    guest.run(&["update-index", "--index-info"], entries.as_bytes());
    let commit = guest.commit_index();
    guest.export(&commit, None, SystemTime::now());

    let seen = asked
        .take(json!({"preview": true, "branch": "long-name"}))
        .await;
    assert_eq!(seen.auto_run.omitted, 0, "{:?}", seen.notes);
    let [shortened, after] = seen.auto_run.names.as_slice() else {
        panic!("{:?}", seen.notes);
    };
    assert!(
        shortened.name.starts_with(".husky/nnn"),
        "{}",
        shortened.name
    );
    assert!(
        shortened.name.contains("bytes shortened") && shortened.name.ends_with("/the-end-of-it"),
        "{}",
        shortened.name
    );
    assert_eq!(shortened.bytes, "");
    assert_eq!(after.name, ".husky/zz-after");
    let refused = asked.refusal(json!({"branch": "long-name"})).await;
    assert!(
        refused.msg.contains("`.husky/zz-after`") && !refused.msg.contains("too long"),
        "{}",
        refused.msg
    );
}

/// Against a branch that holds the taken snapshot, the uncommitted files are
/// still shown as added by the snapshot.
async fn compares_with_the_commit_below_a_taken_snapshot(asked: &mut Asked<'_>) {
    let guest = &asked.guest;
    guest.reset();
    guest.write("done", "committed\n");
    let commit = guest.commit();
    guest.write("loose", "uncommitted-line\n");
    let snapshot = guest.snapshot(&commit);
    guest.export(&commit, Some(&snapshot), SystemTime::now());
    let taken = asked
        .take(json!({"branch": "with-loose", "uncommitted": true}))
        .await;
    assert_eq!(taken.outcome, SandboxTakeOutcome::Created, "{taken:?}");

    let diff: SessionDiffResult = call(
        asked.local,
        method::SESSION_DIFF,
        json!({"session_id": asked.id, "base": "with-loose"}),
    )
    .await;
    assert!(
        diff.diff.starts_with("# Committed changes: none."),
        "{}",
        diff.diff
    );
    assert!(diff.diff.contains("+uncommitted-line"), "{}", diff.diff);
    assert!(!diff.diff.contains("-uncommitted-line"), "{}", diff.diff);
}

/// A diff is read from the result repository: a repository of the owner that
/// was moved away, or whose mount is gone, costs it only the command that names
/// its branch.
async fn diffs_without_the_owners_repository(asked: &mut Asked<'_>) {
    let away = asked.repository.with_extension("away");
    for (file, content, emptied) in [
        ("ordinary-file", "plain-line\n", false),
        (".envrc", "flagged-line\n", false),
        (".envrc", "unmounted-line\n", true),
    ] {
        let guest = &asked.guest;
        guest.reset();
        guest.write(file, content);
        let commit = guest.commit();
        guest.export(&commit, None, SystemTime::now());

        std::fs::rename(asked.repository, &away).expect("move the repository away");
        if emptied {
            std::fs::create_dir(asked.repository).expect("leave an empty folder");
        }
        let diff = asked.diff().await;
        if emptied {
            std::fs::remove_dir(asked.repository).expect("remove the folder");
        }
        std::fs::rename(&away, asked.repository).expect("move the repository back");
        assert!(diff.diff.contains(content.trim()), "{}", diff.diff);
        let note = diff.note.unwrap_or_default();
        assert!(!note.contains("--expect"), "{note}");
    }
}
