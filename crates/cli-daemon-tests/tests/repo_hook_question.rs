//! The question about repository hook scripts, asked by the real `pohunek` on a
//! pseudo terminal against a real daemon.
//!
//! The client runs under a shell that stays the leader of the terminal until
//! the scenario releases it, so no output is lost when the client exits.

// Rust guideline compliant 2026-06-26

#![cfg(unix)]

use std::fs;
use std::io::{Read as _, Write as _};
use std::sync::{Arc, Mutex};
use std::thread;

use pohunek_service_config::RequiredHook;
use pohunek_test_support::bin_exe;
use pohunek_test_support::wait::poll_until;
use portable_pty::{native_pty_system, CommandBuilder, PtySize};

use crate::repo_hook_permission::{path_str, Scene};

/// Wide enough that no line of the question wraps in the transcript.
const TERMINAL_COLS: u16 = 400;
const TERMINAL_ROWS: u16 = 50;

/// The key limit of the scenario that leaves the question unanswered, in
/// milliseconds; every other scenario answers long before the shipped limit.
const SHORT_KEY_LIMIT: (&str, &str) = ("POHUNEK_TEST_HOOK_KEY_LIMIT_MS", "500");

/// Ends the question line.
const QUESTION: &str = "Ctrl-C = ";

/// What the shell prints after the client exits.
const EXITED: &str = "client-exit:";

/// Bytes a terminal in raw mode reads for Ctrl-C.
const CTRL_C: &[u8] = b"\x03";

/// One `pohunek` invocation on a pseudo terminal.
struct Terminal {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    writer: Box<dyn std::io::Write + Send>,
    output: Arc<Mutex<Vec<u8>>>,
    reader: thread::JoinHandle<()>,
    _master: Box<dyn portable_pty::MasterPty + Send>,
}

impl Terminal {
    fn start(scene: &Scene, arguments: &[&str], extra: &[(&str, &str)]) -> Self {
        Self::under(scene, arguments, extra, "\"$0\" \"$@\"")
    }

    /// Runs the client the way the shell line `run` does, with `$0` and
    /// `$@` naming it and its arguments.
    fn under(scene: &Scene, arguments: &[&str], extra: &[(&str, &str)], run: &str) -> Self {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: TERMINAL_ROWS,
                cols: TERMINAL_COLS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open a pty");
        let std_command = scene.env().command(bin_exe("pohunek"));
        let mut command = CommandBuilder::new("/bin/sh");
        command.arg("-c");
        command.arg(format!("{run}; echo \"{EXITED}$?:\"; read release"));
        command.arg(std_command.get_program());
        command.args(arguments);
        command.env_clear();
        for (name, value) in std_command.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        for (name, value) in extra {
            command.env(name, value);
        }
        command.cwd(scene.env().cwd());
        let child = pair.slave.spawn_command(command).expect("start pohunek");
        drop(pair.slave);
        let mut source = pair.master.try_clone_reader().expect("pty reader");
        let writer = pair.master.take_writer().expect("pty writer");
        let output = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&output);
        let reader = thread::spawn(move || {
            let mut chunk = [0_u8; 4096];
            // The read fails once the last process left the terminal.
            while let Ok(read) = source.read(&mut chunk) {
                if read == 0 {
                    break;
                }
                sink.lock()
                    .expect("transcript lock")
                    .extend_from_slice(&chunk[..read]);
            }
        });
        Self {
            child,
            writer,
            output,
            reader,
            _master: pair.master,
        }
    }

    fn transcript(&self) -> String {
        let output = self.output.lock().expect("transcript lock");
        String::from_utf8_lossy(&output).replace("\r\n", "\n")
    }

    /// Waits until the transcript holds `text` at least `times` times.
    fn wait_for_nth(&self, text: &str, times: usize) {
        poll_until(&format!("the terminal to show {text:?}"), || {
            let seen = self.transcript();
            // A client that ended will not print it any more.
            assert!(
                seen.matches(text).count() >= times || !seen.contains(EXITED),
                "the client ended before showing {text:?}:\n{seen}"
            );
            (seen.matches(text).count() >= times).then_some(())
        });
    }

    fn wait_for(&self, text: &str) {
        self.wait_for_nth(text, 1);
    }

    fn type_keys(&mut self, keys: &[u8]) {
        self.writer.write_all(keys).expect("type into the terminal");
        self.writer.flush().expect("flush the terminal");
    }

    /// Waits for the client, releases the shell and returns the client's exit
    /// status with everything it printed.
    fn finish(mut self) -> (i32, String) {
        self.wait_for(EXITED);
        poll_until("the exit status", || {
            let seen = self.transcript();
            let status = seen.split_once(EXITED)?.1;
            status.contains(':').then_some(())
        });
        self.type_keys(b"\n");
        poll_until("the shell to exit", || {
            self.child.try_wait().expect("poll the shell")
        });
        self.reader.join().expect("transcript thread");
        let output = self.output.lock().expect("transcript lock");
        let text = String::from_utf8_lossy(&output).replace("\r\n", "\n");
        let (printed, status) = text.split_once(EXITED).expect("an exit status");
        let status = status
            .split_once(':')
            .and_then(|(code, _)| code.parse().ok())
            .expect("a number");
        (status, printed.to_owned())
    }
}

/// Runs `session new` in a worktree on `branch`, typing `keys` once asked.
/// `None` expects no question.
fn start_on(scene: &Scene, branch: &str, extra: &[&str], keys: Option<&[u8]>) -> (i32, String) {
    let repo = path_str(&scene.repo).to_owned();
    let mut arguments = vec![
        "session", "new", "--agent", "toggler", "--repo", &repo, "--branch", branch,
    ];
    arguments.extend_from_slice(extra);
    answer(scene, &arguments, keys)
}

fn answer(scene: &Scene, arguments: &[&str], keys: Option<&[u8]>) -> (i32, String) {
    let mut terminal = Terminal::start(scene, arguments, &[]);
    if let Some(keys) = keys {
        terminal.wait_for(QUESTION);
        terminal.type_keys(keys);
        return terminal.finish();
    }
    let (status, printed) = terminal.finish();
    assert!(!printed.contains(QUESTION), "asked:\n{printed}");
    (status, printed)
}

fn post_create(scene: &Scene, tag: &str) -> (String, String) {
    (
        ".pohunek/hooks/post-create".to_owned(),
        scene.script("post-create", tag),
    )
}

/// One key allows every script shown, they run in that start, and the
/// next start is silent.
#[tokio::test]
async fn yes_runs_the_scripts_in_this_start_and_is_not_asked_again() {
    let scene = Scene::start(Vec::new(), &["pre-create", "post-create"]).await;
    let pre = (
        ".pohunek/hooks/pre-create".to_owned(),
        scene.script("pre-create", "v1"),
    );
    scene.init_repo(&[pre, post_create(&scene, "v1")]);

    let (status, shown) = start_on(&scene, "feature/first", &[], Some(b"y"));
    assert_eq!(status, 0, "{shown}");
    assert!(
        shown.contains("This repository has 2 scripts that would run on this computer as you:"),
        "{shown}"
    );
    assert!(
        shown.contains("post-create   .pohunek/hooks/post-create   2 lines, new"),
        "{shown}"
    );
    assert!(shown.contains("Run them?"), "{shown}");
    assert!(
        !shown.contains("v = show everything"),
        "nothing is cut:\n{shown}"
    );
    assert_eq!(scene.ran("pre-create"), ["v1"]);
    assert_eq!(scene.ran("post-create"), ["v1"]);

    let (status, shown) = start_on(&scene, "feature/second", &[], None);
    assert_eq!(status, 0, "{shown}");
    assert_eq!(scene.ran("post-create"), ["v1", "v1"]);
    scene.stop_all().await;
}

/// "no" is kept per script: two branches with different scripts keep
/// their answers, and only a changed script is asked about again.
#[tokio::test]
async fn an_answer_is_kept_per_script_until_the_script_changes() {
    let scene = Scene::start(Vec::new(), &["post-create"]).await;
    scene.init_repo(&[post_create(&scene, "declined")]);
    scene.git(&["checkout", "-q", "-b", "allowed"]);
    scene.commit(&[post_create(&scene, "allowed")], "other script");
    scene.git(&["checkout", "-q", "main"]);

    let (status, shown) = start_on(&scene, "no/one", &[], Some(b"n"));
    assert_eq!(status, 0, "{shown}");
    assert!(shown.contains("Run it?"), "{shown}");
    assert_eq!(scene.ran("post-create"), Vec::<String>::new());
    let (status, shown) = start_on(&scene, "no/two", &[], None);
    assert_eq!(status, 0, "{shown}");

    let (_, shown) = start_on(&scene, "yes/one", &["--base-branch", "allowed"], Some(b"y"));
    assert!(shown.contains("new"), "{shown}");
    start_on(&scene, "no/three", &[], None);
    start_on(&scene, "yes/two", &["--base-branch", "allowed"], None);
    assert_eq!(scene.ran("post-create"), ["allowed", "allowed"]);

    scene.commit(&[post_create(&scene, "changed")], "change the script");
    let (_, shown) = start_on(&scene, "changed/one", &[], Some(b"y"));
    assert!(
        shown.contains("differs from what is already allowed"),
        "{shown}"
    );
    assert_eq!(scene.ran("post-create"), ["allowed", "allowed", "changed"]);
    scene.stop_all().await;
}

/// Runs `git rebase` in `worktree` onto `main`, stopped after its first commit.
fn stop_rebase(scene: &Scene, worktree: &str, extra: &[&str]) {
    let output = pohunek_test_support::git::command()
        .args(["-C", worktree, "rebase", "--exec", "false"])
        .args(extra)
        .arg("main")
        .current_dir(&scene.repo)
        .output()
        .expect("run git rebase");
    assert!(!output.status.success(), "the rebase did not stop");
}

/// A start on a branch another worktree holds is refused without a question. A
/// branch that git still adds is asked about and starts: one a stopped rebase
/// only lists to update, and one named by the rebase state of a worktree that
/// is on another branch.
#[tokio::test]
async fn a_start_on_a_held_branch_asks_nothing() {
    let scene = Scene::start(Vec::new(), &["post-create"]).await;
    scene.init_repo(&[post_create(&scene, "v1")]);

    // The main checkout holds `main`.
    let (status, shown) = start_on(&scene, "main", &[], None);
    assert_ne!(status, 0, "{shown}");
    assert!(shown.contains("worktree_branch_in_use"), "{shown}");
    assert_eq!(scene.ran("post-create"), Vec::<String>::new());

    scene.git(&["checkout", "-q", "-b", "lower"]);
    scene.commit(&[post_create(&scene, "lower")], "lower");
    scene.git(&["checkout", "-q", "-b", "upper"]);
    scene.commit(&[("upper".to_owned(), "upper\n".to_owned())], "upper");
    scene.git(&["checkout", "-q", "-b", "stale", "main"]);
    scene.commit(&[post_create(&scene, "stale")], "stale");
    scene.git(&["checkout", "-q", "main"]);
    let stacked = scene.env().root().join("stacked");
    let stacked = path_str(&stacked);
    scene.git(&["worktree", "add", "-q", stacked, "upper"]);
    stop_rebase(&scene, stacked, &["--update-refs"]);
    let left = scene.env().root().join("left");
    let left = path_str(&left);
    scene.git(&["worktree", "add", "-q", left, "stale"]);
    stop_rebase(&scene, left, &[]);
    scene.git(&["-C", left, "checkout", "-q", "-b", "elsewhere"]);

    // Git does not add the branch under the running rebase.
    let (status, shown) = start_on(&scene, "upper", &[], None);
    assert_ne!(status, 0, "{shown}");
    assert!(shown.contains("worktree_branch_in_use"), "{shown}");
    assert!(
        shown.contains("is being rebased in another worktree"),
        "{shown}"
    );

    for branch in ["lower", "stale"] {
        let (status, shown) = start_on(&scene, branch, &[], Some(b"y"));
        assert_eq!(status, 0, "{shown}");
    }
    assert_eq!(scene.ran("post-create"), ["lower", "stale"]);
    scene.stop_all().await;
}

/// Ctrl-C makes nothing; Enter, other keys and keys typed ahead give no
/// answer; without a key the start goes on and asks again the next time.
#[tokio::test]
async fn only_a_key_pressed_at_the_question_answers_it() {
    let scene = Scene::start(Vec::new(), &["post-create"]).await;
    scene.init_repo(&[post_create(&scene, "v1")]);
    let repo = path_str(&scene.repo).to_owned();
    let arguments = [
        "session",
        "new",
        "--agent",
        "toggler",
        "--repo",
        &repo,
        "--branch",
        "feature/keys",
    ];

    let mut terminal = Terminal::start(&scene, &arguments, &[]);
    // Typed before the question shows: dropped.
    terminal.type_keys(b"y");
    terminal.wait_for(QUESTION);
    terminal.type_keys(b"\r\nqx ");
    terminal.type_keys(CTRL_C);
    let (status, shown) = terminal.finish();
    assert_ne!(status, 0, "{shown}");
    assert!(
        shown.contains("Cancelled. No session was started."),
        "{shown}"
    );
    assert!(!shown.contains("daemon error"), "{shown}");
    assert_eq!(scene.ran("post-create"), Vec::<String>::new());
    assert_eq!(scene.git(&["worktree", "list"]).lines().count(), 1);
    assert_eq!(scene.git(&["branch", "--list", "feature/keys"]), "");
    assert_eq!(scene.session_count().await, 0);

    let (status, shown) = Terminal::start(&scene, &arguments, &[SHORT_KEY_LIMIT]).finish();
    assert_eq!(status, 0, "{shown}");
    assert!(
        shown.contains("No answer; starting without the scripts."),
        "{shown}"
    );
    assert!(
        shown.contains("Repository scripts are off until you allow them: post-create."),
        "{shown}"
    );
    assert_eq!(scene.ran("post-create"), Vec::<String>::new());

    let (_, shown) = start_on(&scene, "feature/asked-again", &[], Some(b"y"));
    assert!(shown.contains("post-create"), "{shown}");
    assert_eq!(scene.ran("post-create"), ["v1"]);
    scene.stop_all().await;
}

/// A long script is cut with a count of what is left out, `v` shows all
/// of it, and nothing reaches the terminal unescaped.
#[tokio::test]
async fn a_long_script_is_cut_and_shown_in_full_on_v() {
    let scene = Scene::start(Vec::new(), &[]).await;
    let mut body = "#!/bin/sh\necho '\u{1b}[2J'\n".to_owned();
    body.extend(["# ", &"w".repeat(10_000), "\n"]);
    for line in 0..30 {
        body.extend(["# line ", &line.to_string(), "\n"]);
    }
    body.push_str("# the-last-line\n");
    scene.init_repo(&[(".pohunek/hooks/post-create".to_owned(), body)]);

    let repo = path_str(&scene.repo).to_owned();
    let arguments = [
        "session",
        "new",
        "--agent",
        "toggler",
        "--repo",
        &repo,
        "--branch",
        "feature/long",
    ];
    let mut terminal = Terminal::start(&scene, &arguments, &[]);
    terminal.wait_for(QUESTION);
    let first = terminal.transcript();
    assert!(first.contains("34 lines, new"), "{first}");
    assert!(first.contains("... (9802 more characters)"), "{first}");
    assert!(
        first.contains("... 24 more lines, press v to read them"),
        "{first}"
    );
    assert!(first.contains("v = show everything"), "{first}");
    assert!(!first.contains("the-last-line"), "{first}");
    assert!(first.contains("\\u{1b}[2J"), "{first}");
    assert!(!first.contains('\u{1b}'), "{first:?}");

    terminal.type_keys(b"v");
    terminal.wait_for_nth(QUESTION, 2);
    terminal.wait_for("the-last-line");
    terminal.type_keys(b"n");
    let (status, shown) = terminal.finish();
    assert_eq!(status, 0, "{shown}");
    assert!(!shown.contains('\u{1b}'), "{shown:?}");
    scene.stop_all().await;
}

/// The question shows the version that then runs: of an existing
/// branch, of the base as fetched, and of a branch taken from the remote.
#[tokio::test]
async fn the_question_shows_the_scripts_the_worktree_will_hold() {
    let scene = Scene::start(Vec::new(), &[]).await;
    let script = |tag: &str| {
        (
            ".pohunek/hooks/post-create".to_owned(),
            scene.script("post-create", tag),
        )
    };
    scene.init_repo(&[script("local-main")]);
    scene.git(&["checkout", "-q", "-b", "existing"]);
    scene.commit(&[script("existing-branch")], "existing branch");
    scene.git(&["checkout", "-q", "main"]);
    let origin = scene.env().root().join("origin.git");
    let origin = path_str(&origin).to_owned();
    scene.git(&["clone", "-q", "--bare", ".", &origin]);
    scene.git(&["remote", "add", "origin", &origin]);
    for (branch, tag) in [("main", "fetched-main"), ("remote-only", "remote-branch")] {
        scene.git(&["checkout", "-q", "-B", "push-source", "main"]);
        scene.commit(&[script(tag)], tag);
        scene.git(&["push", "-q", "origin", &format!("push-source:{branch}")]);
        scene.git(&["checkout", "-q", "main"]);
    }
    scene.git(&["branch", "-q", "-D", "push-source"]);

    for (branch, extra, tag) in [
        ("existing", &[][..], "existing-branch"),
        (
            "feature/from-base",
            &["--base-branch", "main"][..],
            "fetched-main",
        ),
        ("remote-only", &["--from-remote"][..], "remote-branch"),
    ] {
        let (status, shown) = start_on(&scene, branch, extra, Some(b"y"));
        assert_eq!(status, 0, "{branch}: {shown}");
        assert!(
            shown.contains(&format!("repo:post-create:{tag}")),
            "{branch}: {shown}"
        );
        assert_eq!(
            scene.ran("post-create").last().map(String::as_str),
            Some(tag)
        );
    }
    scene.stop_all().await;
}

/// A script a filter rewrites on checkout is asked about with the text
/// that would run, once, and runs after the answer.
#[tokio::test]
async fn a_filtered_script_is_asked_about_with_the_checked_out_text() {
    let scene = Scene::start(Vec::new(), &[]).await;
    scene.init_repo(&[]);
    scene.git(&[
        "config",
        "filter.tag.smudge",
        "sed s/committed/checked-out/",
    ]);
    scene.git(&["config", "filter.tag.clean", "sed s/checked-out/committed/"]);
    scene.commit(
        &[
            (
                ".gitattributes".to_owned(),
                ".pohunek/hooks/post-create filter=tag\n".to_owned(),
            ),
            post_create(&scene, "checked-out"),
        ],
        "filtered script",
    );

    // The question follows the checkout: cancelling removes it and names the
    // new branch that stays.
    let (status, shown) = start_on(&scene, "feature/cancelled", &[], Some(CTRL_C));
    assert_ne!(status, 0, "{shown}");
    assert!(
        shown.contains("The branch feature/cancelled was kept."),
        "{shown}"
    );
    assert_eq!(scene.git(&["worktree", "list"]).lines().count(), 1);
    assert_eq!(scene.session_count().await, 0);

    let (status, shown) = start_on(&scene, "feature/filtered", &[], Some(b"y"));
    assert_eq!(status, 0, "{shown}");
    assert!(shown.contains("repo:post-create:checked-out"), "{shown}");
    assert!(!shown.contains("committed"), "{shown}");
    assert_eq!(shown.matches(QUESTION).count(), 1, "{shown}");
    assert_eq!(scene.ran("post-create"), ["checked-out"]);
    scene.stop_all().await;
}

/// In place, a script only a worktree runs does not stop a start; once
/// a session event has one, both are listed and answered together.
#[tokio::test]
async fn an_in_place_start_asks_only_when_a_script_can_fire() {
    let scene = Scene::start(Vec::new(), &["session-start"]).await;
    scene.init_repo(&[post_create(&scene, "v1")]);
    let repo = path_str(&scene.repo).to_owned();
    let arguments = ["session", "new", "--agent", "toggler", "--cwd", &repo];
    let (status, shown) = answer(&scene, &arguments, None);
    assert_eq!(status, 0, "{shown}");
    assert!(!shown.contains("Repository scripts"), "{shown}");

    scene.commit(
        &[(
            ".pohunek/hooks/session-start".to_owned(),
            scene.script("session-start", "v1"),
        )],
        "a session script",
    );
    let (status, shown) = answer(&scene, &arguments, Some(b"y"));
    assert_eq!(status, 0, "{shown}");
    assert!(shown.contains("2 scripts"), "{shown}");
    assert!(
        shown.contains("post-create") && shown.contains("session-start"),
        "{shown}"
    );
    scene.wait_for_repo("session-start", "v1").await;
    scene.stop_all().await;
}

/// A required `post-create` runs after "yes"; the question says a session cannot
/// start without it, "no" is one plain line that keeps nothing, and `--commit`
/// answers it for a start without a terminal.
#[tokio::test]
async fn a_required_script_is_asked_until_it_is_allowed() {
    let scene = Scene::start(vec![RequiredHook::PostCreate], &["post-create"]).await;
    scene.init_repo(&[post_create(&scene, "v1")]);
    for _ in 0..2 {
        let (status, shown) = start_on(&scene, "feature/required", &[], Some(b"n"));
        assert_ne!(status, 0, "{shown}");
        assert!(
            shown.contains("This host requires post-create, so a session cannot start without it."),
            "{shown}"
        );
        assert!(
            shown.contains("y = yes   n = no, do not start   Ctrl-C = cancel"),
            "{shown}"
        );
        assert!(shown.ends_with("\nNo session was started.\n"), "{shown}");
        assert!(!shown.contains("hint:"), "{shown}");
        assert!(!shown.contains("daemon error"), "{shown}");
        assert_eq!(scene.git(&["branch", "--list", "feature/required"]), "");
        assert_eq!(scene.session_count().await, 0);
    }

    let (code, refused) = scene.new_on("feature/unattended", &[]).await;
    assert_ne!(code, 0, "{refused}");
    let recover = refused["err"]["recover"].as_str().expect("a hint");
    let head = scene.git(&["rev-parse", "HEAD"]);
    let project = scene.project_add().await;
    assert!(
        recover.contains(&format!("pohunek project hooks {project} --commit {head}")),
        "{recover}"
    );
    scene
        .ok(&["project", "hooks", &project, "--commit", &head, "--yes"])
        .await;
    let created = scene.created_on("feature/unattended").await;
    assert_eq!(scene.ran("post-create"), ["v1"], "{created}");

    scene.commit(&[post_create(&scene, "v2")], "a new version");
    let (status, shown) = start_on(&scene, "feature/again", &[], Some(b"y"));
    assert_eq!(status, 0, "{shown}");
    assert_eq!(scene.ran("post-create"), ["v1", "v2"]);
    scene.stop_all().await;
}

/// After the upgrade the scripts of the main branch, also of an
/// older base, run without a question; an unmerged branch is asked about.
#[tokio::test]
async fn scripts_in_use_are_not_asked_about_after_the_upgrade() {
    let scene = Scene::start(Vec::new(), &[]).await;
    scene.init_repo(&[post_create(&scene, "older")]);
    scene.git(&["branch", "older"]);
    scene.commit(&[post_create(&scene, "current")], "the current script");
    scene.git(&["checkout", "-q", "-b", "unmerged"]);
    scene.commit(&[post_create(&scene, "unmerged")], "an unmerged script");
    scene.git(&["checkout", "-q", "main"]);
    scene.created_on("feature/live").await;
    assert_eq!(scene.ran("post-create"), Vec::<String>::new());

    let scene = scene.upgraded().await;

    let (status, shown) = start_on(&scene, "feature/main", &[], None);
    assert_eq!(status, 0, "{shown}");
    let (status, shown) = start_on(&scene, "feature/older", &["--base-branch", "older"], None);
    assert_eq!(status, 0, "{shown}");
    assert_eq!(scene.ran("post-create"), ["current", "older"]);
    let extra = ["--base-branch", "unmerged"];
    let (status, shown) = start_on(&scene, "feature/unmerged", &extra, Some(b"y"));
    assert_eq!(status, 0, "{shown}");
    assert!(
        shown.contains("differs from what is already allowed"),
        "{shown}"
    );
    assert_eq!(scene.ran("post-create"), ["current", "older", "unmerged"]);
    scene.stop_all().await;
}

/// `project hooks` shows every script and, in a terminal, changes the
/// answer both ways.
#[tokio::test]
async fn project_hooks_shows_and_changes_the_answer() {
    let scene = Scene::start(Vec::new(), &[]).await;
    scene.init_repo(&[post_create(&scene, "v1")]);
    let project = scene.project_add().await;
    let arguments = ["project", "hooks", &project];
    let state = || async {
        scene.ok(&arguments).await["scripts"][0]["state"]
            .as_str()
            .expect("a state")
            .to_owned()
    };
    assert_eq!(state().await, "new");

    let (status, shown) = answer(&scene, &arguments, Some(b"y"));
    assert_eq!(status, 0, "{shown}");
    assert!(shown.contains("2 lines, new"), "{shown}");
    assert_eq!(state().await, "allowed");
    let (_, shown) = answer(&scene, &arguments, Some(b"n"));
    assert!(shown.contains("Turned off."), "{shown}");
    assert_eq!(state().await, "declined");
    let (_, shown) = answer(&scene, &arguments, Some(CTRL_C));
    assert!(shown.contains("Nothing changed."), "{shown}");
    assert_eq!(state().await, "declined");
    let allowed = scene.ok(&["project", "hooks", &project, "--yes"]).await;
    assert_eq!(allowed["scripts"][0]["state"], "allowed", "{allowed}");
    scene.stop_all().await;
}

/// A script changed under a live session is off and its removal says so;
/// a resume that is refused anyway asks nothing.
#[tokio::test]
async fn a_changed_script_is_reported_by_the_removal_and_a_refused_resume_asks_nothing() {
    let scene = Scene::start(Vec::new(), &["session-start"]).await;
    let remove = (
        ".pohunek/hooks/pre-remove".to_owned(),
        scene.script("pre-remove", "v1"),
    );
    let after = (
        ".pohunek/hooks/post-remove".to_owned(),
        scene.script("post-remove", "v1"),
    );
    scene.init_repo(&[remove, after]);
    let (_, shown) = start_on(&scene, "feature/removed", &[], Some(b"y"));
    assert!(shown.contains("pre-remove"), "{shown}");
    let (_, shown) = start_on(&scene, "feature/resumed", &[], None);
    let sessions = scene.ok(&["session", "list"]).await;
    let ids: Vec<String> = sessions
        .as_array()
        .expect("sessions")
        .iter()
        .map(|entry| entry["id"].as_str().expect("id").to_owned())
        .collect();
    assert_eq!(ids.len(), 2, "{shown}");
    for id in &ids {
        let worktree = scene.worktree_of(id).await;
        fs::write(
            std::path::Path::new(&worktree).join(".pohunek/hooks/pre-remove"),
            scene.script("pre-remove", "changed"),
        )
        .expect("change the script");
    }
    // The first worktree's branch holds its change; the second's does not.
    let committed = scene.worktree_of(&ids[0]).await;
    scene.git(&["-C", &committed, "commit", "-q", "-a", "-m", "changed"]);
    fs::write(
        scene.repo.join(".pohunek/hooks/post-remove"),
        scene.script("post-remove", "changed"),
    )
    .expect("change the script");

    scene.ok(&["session", "stop", &ids[0]]).await;
    let removed = scene.ok(&["session", "rm", &ids[0]]).await;
    let warnings = removed["warnings"].to_string();
    for text in [
        "The repository pre-remove script did not run.",
        " --commit ",
        "The repository post-remove script did not run.",
        " --checkout ",
    ] {
        assert!(warnings.contains(text), "{text}: {removed}");
    }
    assert!(!warnings.contains("hook failed"), "{removed}");
    assert_eq!(scene.ran("pre-remove"), Vec::<String>::new());
    assert_eq!(scene.ran("post-remove"), Vec::<String>::new());

    // This agent cannot be resumed, so the refused resume asks nothing.
    let (status, shown) = answer(&scene, &["session", "resume", &ids[1]], None);
    assert_ne!(status, 0, "{shown}");
    assert!(shown.contains("agent_not_resumable"), "{shown}");

    scene.ok(&["session", "stop", &ids[1]]).await;
    let removed = scene.ok(&["session", "rm", &ids[1]]).await;
    let warnings = removed["warnings"].to_string();
    assert!(
        warnings.contains("start a session on a branch that holds it"),
        "{removed}"
    );
    assert!(!warnings.contains(" --commit "), "{removed}");

    scene.stop_all().await;
}

/// A keyed start that was asked creates one session.
#[tokio::test]
async fn a_keyed_start_stays_one_session_across_the_question() {
    let scene = Scene::start(Vec::new(), &[]).await;
    scene.init_repo(&[post_create(&scene, "v1")]);
    let extra = ["--request-id", "asked-on-a-terminal"];
    let (status, shown) = start_on(&scene, "feature/keyed", &extra, Some(b"y"));
    assert_eq!(status, 0, "{shown}");
    let (status, shown) = start_on(&scene, "feature/keyed", &extra, None);
    assert_eq!(status, 0, "{shown}");
    assert_eq!(scene.session_count().await, 1);
    assert_eq!(scene.ran("post-create"), ["v1"]);
    scene.stop_all().await;
}

/// A client outside the terminal's foreground process group, as a background
/// job or under `timeout`, starts without the scripts and is never stopped.
#[tokio::test]
async fn a_background_start_is_not_asked() {
    let scene = Scene::start(Vec::new(), &[]).await;
    scene.init_repo(&[post_create(&scene, "v1")]);
    let repo = path_str(&scene.repo).to_owned();
    let arguments = [
        "session", "new", "--agent", "toggler", "--repo", &repo, "--branch", "bg",
    ];
    // Job control gives the job its own process group and leaves it the
    // terminal as its input.
    let run = "set -m; \"$0\" \"$@\" & wait $!";
    let (status, shown) = Terminal::under(&scene, &arguments, &[], run).finish();
    assert_eq!(status, 0, "{shown}");
    assert!(!shown.contains(QUESTION), "{shown}");
    assert!(
        shown.contains("Repository scripts are off until you allow them: post-create."),
        "{shown}"
    );
    assert_eq!(scene.session_count().await, 1);
    scene.stop_all().await;
}

/// Line-ending attributes that leave the committed text as it is do not defer
/// the question: it comes once, before anything is made.
#[tokio::test]
async fn lf_line_endings_ask_before_anything_is_made() {
    let scene = Scene::start(Vec::new(), &["pre-create", "post-create"]).await;
    scene.init_repo(&[]);
    let pre = (
        ".pohunek/hooks/pre-create".to_owned(),
        scene.script("pre-create", "v1"),
    );
    let attributes = (
        ".gitattributes".to_owned(),
        "* text=auto eol=lf\n".to_owned(),
    );
    scene.commit(&[attributes, pre, post_create(&scene, "v1")], "lf endings");

    let (status, shown) = start_on(&scene, "feature/cancelled", &[], Some(CTRL_C));
    assert_ne!(status, 0, "{shown}");
    assert!(!shown.contains("was kept"), "{shown}");
    assert_eq!(scene.git(&["branch", "--list", "feature/cancelled"]), "");
    assert_eq!(scene.ran("pre-create"), Vec::<String>::new());

    let (status, shown) = start_on(&scene, "feature/lf", &[], Some(b"y"));
    assert_eq!(status, 0, "{shown}");
    assert_eq!(shown.matches(QUESTION).count(), 1, "{shown}");
    assert_eq!(scene.ran("pre-create"), ["v1"]);
    assert_eq!(scene.ran("post-create"), ["v1"]);
    scene.stop_all().await;
}

/// The legacy `crlf` attribute rewrites a script on checkout, so it is asked
/// about once.
#[tokio::test]
async fn the_legacy_crlf_attribute_asks_once() {
    let scene = Scene::start(Vec::new(), &["post-create"]).await;
    scene.init_repo(&[]);
    let attributes = (".gitattributes".to_owned(), "* crlf\n".to_owned());
    scene.commit(&[attributes, post_create(&scene, "v1")], "legacy endings");
    // A `core.autocrlf` of the host's git configuration would outrank `eol`.
    scene.git(&["config", "core.autocrlf", "false"]);
    scene.git(&["config", "core.eol", "crlf"]);

    let (status, shown) = start_on(&scene, "feature/crlf", &[], Some(b"y"));
    assert_eq!(status, 0, "{shown}");
    assert_eq!(shown.matches(QUESTION).count(), 1, "{shown}");
    scene.stop_all().await;
}

/// With such attributes a required script is refused before any side effect,
/// and the command the refusal names answers it.
#[tokio::test]
async fn a_required_script_under_lf_endings_is_answered_by_its_hint() {
    let scene = Scene::start(vec![RequiredHook::PostCreate], &["post-create"]).await;
    scene.init_repo(&[]);
    let attributes = (
        ".gitattributes".to_owned(),
        "* text=auto eol=lf\n".to_owned(),
    );
    scene.commit(&[attributes, post_create(&scene, "v1")], "lf endings");

    let (code, refused) = scene.new_on("feature/unattended", &[]).await;
    assert_ne!(code, 0, "{refused}");
    assert_eq!(scene.git(&["branch", "--list", "feature/unattended"]), "");
    let head = scene.git(&["rev-parse", "HEAD"]);
    let project = scene.project_add().await;
    let recover = refused["err"]["recover"].as_str().expect("a hint");
    assert!(
        recover.contains(&format!("pohunek project hooks {project} --commit {head}")),
        "{recover}"
    );
    let allowed = scene
        .ok(&["project", "hooks", &project, "--commit", &head, "--yes"])
        .await;
    assert_eq!(allowed["scripts"][0]["state"], "allowed", "{allowed}");
    scene.created_on("feature/unattended").await;
    assert_eq!(scene.ran("post-create"), ["v1"]);
    scene.stop_all().await;
}

/// Commits a `post-create` script a filter rewrites on checkout.
fn commit_filtered_post_create(scene: &Scene) {
    scene.git(&[
        "config",
        "filter.tag.smudge",
        "sed s/committed/checked-out/",
    ]);
    scene.git(&["config", "filter.tag.clean", "sed s/checked-out/committed/"]);
    let attributes = (
        ".gitattributes".to_owned(),
        ".pohunek/hooks/post-create filter=tag\n".to_owned(),
    );
    scene.commit(&[attributes, post_create(scene, "checked-out")], "filtered");
}

/// A required script only a checkout shows: a start that cannot ask names a
/// start in a terminal, which answers it for the next start that cannot.
#[tokio::test]
async fn a_required_filtered_script_is_answered_by_the_start_its_hint_names() {
    let scene = Scene::start(vec![RequiredHook::PostCreate], &["post-create"]).await;
    scene.init_repo(&[]);
    commit_filtered_post_create(&scene);

    let (code, refused) = scene.new_on("feature/filtered", &[]).await;
    assert_ne!(code, 0, "{refused}");
    let recover = refused["err"]["recover"].as_str().expect("a hint");
    assert!(
        recover.contains("start a session on branch feature/filtered in a terminal"),
        "{recover}"
    );
    let project = scene.project_add().await;
    let shown = scene
        .ok(&["project", "hooks", &project, "--commit", "HEAD"])
        .await;
    assert_eq!(shown["scripts"][0]["state"], "checkout_only", "{shown}");

    let (status, shown) = start_on(&scene, "feature/filtered", &[], Some(b"y"));
    assert_eq!(status, 0, "{shown}");
    scene.created_on("feature/again").await;
    assert_eq!(scene.ran("post-create"), ["checked-out", "checked-out"]);
    scene.stop_all().await;
}

/// A revision that names no commit is an error, not a commit without scripts.
#[tokio::test]
async fn project_hooks_refuses_an_unknown_revision() {
    let scene = Scene::start(Vec::new(), &[]).await;
    scene.init_repo(&[post_create(&scene, "v1")]);
    let project = scene.project_add().await;
    let (code, document) = scene
        .harness_json(&["project", "hooks", &project, "--commit", "no-such-revision"])
        .await;
    assert_ne!(code, 0, "{document}");
    assert!(
        document.to_string().contains("names no commit"),
        "{document}"
    );
    scene.stop_all().await;
}

/// A script that can never run is shown with its reason and is no part of the
/// question; with nothing else there is no question.
#[tokio::test]
async fn a_script_that_cannot_run_is_not_asked_about() {
    let scene = Scene::start(Vec::new(), &[]).await;
    let unusable = (".pohunek/hooks/post-create".to_owned(), "-x\n".to_owned());
    scene.init_repo(std::slice::from_ref(&unusable));
    let project = scene.project_add().await;
    let arguments = ["project", "hooks", &project];

    let (status, shown) = answer(&scene, &arguments, None);
    assert_eq!(status, 0, "{shown}");
    assert!(shown.contains("cannot run"), "{shown}");
    assert!(shown.contains("Nothing to allow"), "{shown}");
    let (status, shown) = answer(&scene, &["project", "hooks", &project, "--yes"], None);
    assert_eq!(status, 0, "{shown}");
    assert!(!shown.contains("Allowed"), "{shown}");
    assert!(shown.contains("Nothing to allow"), "{shown}");

    scene.commit(
        &[(
            ".pohunek/hooks/pre-remove".to_owned(),
            scene.script("pre-remove", "v1"),
        )],
        "a script that runs",
    );
    let (status, shown) = answer(&scene, &arguments, Some(b"y"));
    assert_eq!(status, 0, "{shown}");
    assert!(
        shown.contains("a script that runs on this computer"),
        "{shown}"
    );
    assert!(
        shown.contains("A script without an answer above stays off."),
        "{shown}"
    );
    scene.stop_all().await;
}

/// The question after a reset of a diverged branch names the ref that keeps
/// its previous head, also when the start is cancelled.
#[tokio::test]
async fn a_question_after_a_branch_reset_names_the_backup_ref() {
    let scene = Scene::start(Vec::new(), &[]).await;
    scene.init_repo(&[]);
    commit_filtered_post_create(&scene);
    let origin = scene.env().root().join("origin.git");
    let origin = path_str(&origin).to_owned();
    scene.git(&["clone", "-q", "--bare", ".", &origin]);
    scene.git(&["remote", "add", "origin", &origin]);
    // The remote's branch and the local one each hold a commit of their own.
    for target in ["remote", "local"] {
        scene.git(&["checkout", "-q", "-B", "shared", "main"]);
        scene.commit(&[(format!("{target}.txt"), "content\n".to_owned())], target);
        if target == "remote" {
            scene.git(&["push", "-q", "origin", "shared"]);
        }
        scene.git(&["checkout", "-q", "main"]);
    }

    let extra = ["--from-remote", "--reset-diverged"];
    let (status, shown) = start_on(&scene, "shared", &extra, Some(CTRL_C));
    assert_ne!(status, 0, "{shown}");
    assert!(
        shown.contains("its previous head is kept as backup/shared-"),
        "{shown}"
    );
    scene.stop_all().await;
}
