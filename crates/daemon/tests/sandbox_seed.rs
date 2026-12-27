//! What a session is built from: the seed of the repositories owners have, the
//! builds that may stall, and the checks a changed host runs again.
//!
//! The scenarios need KVM and the `POHUNEK_SANDBOX_*` files of the machine
//! scenarios, and say when they were skipped.

// Rust guideline compliant 2026-12-23

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pohunek_daemon::sandbox_host::{SandboxHost, Work};
use pohunek_sandbox::Checkout;
use pohunek_test_support::process_env::{in_own_process, ProcessEnv};
use protocol::{method, SandboxSetupState, SandboxTakeOutcome, SandboxTakeResult};
use serde_json::json;
use tokio::net::UnixStream;
use tokio_util::codec::{Framed, LinesCodec};

use crate::package_methods::{
    call, connect_unix, refused, spawn_servers_configured, spawn_servers_over,
};
use crate::sandbox_setup::{config, git, machine_files, read_screen, set_up};

/// A file name with characters outside ASCII and a space.
const OUTSIDE_ASCII: &str = "attached-žluťoučký kůň";

/// Longer than any build of these repositories and far shorter than the stall.
const SHORT_DEADLINE: Duration = Duration::from_secs(5);

fn output_of(repository: &Path, arguments: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(arguments)
        .output()
        .expect("run git");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// A repository with three commits, each adding a file.
fn repository_with_history(at: &Path) {
    std::fs::create_dir(at).expect("create the repository");
    git(at, &["init", "-q", "-b", "main"]);
    for name in ["one", "two", "three"] {
        std::fs::write(at.join(name), name).expect("write a file");
        git(at, &["add", name]);
        git(at, &["commit", "-q", "-m", name]);
    }
}

/// A clone of `source` that `arguments` cut or filter.
fn clone_of(source: &Path, at: &Path, arguments: &[&str]) {
    let url = format!("file://{}", source.display());
    let at = at.to_str().expect("a UTF-8 fixture path");
    let mut clone = vec!["clone", "-q"];
    clone.extend_from_slice(arguments);
    clone.extend_from_slice(&[url.as_str(), at]);
    git(source, &clone);
}

fn work(git: &Path, repository: &Path) -> Work {
    Work {
        git: git.to_path_buf(),
        repository: repository.to_path_buf(),
        checkout: Checkout {
            path: "/home/owner/work".to_owned(),
            commit: output_of(repository, &["rev-parse", "HEAD"]),
            branch: "sandbox/scenario".to_owned(),
            author_name: "Owner".to_owned(),
            author_email: "owner@example.invalid".to_owned(),
            started: 0,
            extra_ref: None,
        },
    }
}

/// A `git` that runs `body` before it becomes the host's.
fn git_that(directory: &Path, name: &str, body: &str) -> PathBuf {
    let path = directory.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write the wrapper");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .expect("make it runnable");
    path
}

/// The builds of a create end by a deadline and hold up no status. The seed is
/// built whatever the owner set for git, and a partial clone is refused with a
/// command that completes it.
#[tokio::test]
async fn a_seed_is_built_within_a_deadline_under_any_setting_of_the_owner() {
    let Some([kernel, rootfs, monitor, helper, guest, supervisor]) = machine_files() else {
        return;
    };
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let servers = spawn_servers_over("sandbox-seed", None).await;
    let mut local = connect_unix(&servers.socket).await;
    servers
        .registry
        .enable_sandbox(config(directory.path(), supervisor.clone(), guest.clone()));
    set_up(
        &mut local,
        directory.path(),
        [&monitor, &helper, &rootfs, &kernel],
    )
    .await;
    let repository = directory.path().join("repository");
    repository_with_history(&repository);
    // The short deadline is for the git that never ends alone: what must
    // succeed has the ordinary one.
    let mut settings = config(directory.path(), supervisor.clone(), guest.clone());
    settings.create_budget = SHORT_DEADLINE;
    settings.part_deadline = SHORT_DEADLINE;
    let hurried = SandboxHost::new(settings);
    let host = std::sync::Arc::new(SandboxHost::new(config(
        directory.path(),
        supervisor,
        guest,
    )));

    // A git that never ends, as one on a mount or remote that does not answer.
    let stalls = git_that(
        directory.path(),
        "git-stalls",
        "for argument; do [ \"$argument\" = pack-objects ] && exec sleep 600; done\n\
         exec /usr/bin/git \"$@\"",
    );
    let refused = hurried
        .prepare("s-01STALLED", &work(&stalls, &repository), None)
        .await
        .expect_err("a build that does not end");
    assert!(refused.msg.contains("not built within"), "{refused:?}");
    no_partial_seed(directory.path());

    a_waiting_build_holds_up_no_status(&host, directory.path()).await;
    no_room_for_the_seed_is_named(&host, directory.path()).await;

    // Settings an owner can have, given here as git takes them from anywhere.
    let settings = git_that(
        directory.path(),
        "git-settings",
        "exec /usr/bin/git -c safe.bareRepository=explicit \
         -c init.defaultObjectFormat=sha256 \"$@\"",
    );
    host.prepare("s-01SETTINGS", &work(&settings, &repository), None)
        .await
        .expect("a seed under the owner's settings");

    let sha256 = directory.path().join("sha256");
    std::fs::create_dir(&sha256).expect("create the repository");
    git(&sha256, &["init", "-q", "--object-format=sha256"]);
    git(&sha256, &["commit", "-q", "--allow-empty", "-m", "base"]);
    host.prepare(
        "s-01SHA256",
        &work(Path::new("/usr/bin/git"), &sha256),
        None,
    )
    .await
    .expect("a seed of a SHA-256 repository");

    // Another history, so that no seed of it is there yet.
    let origin = directory.path().join("origin");
    repository_with_history(&origin);
    git(
        &origin,
        &["commit", "-q", "--allow-empty", "-m", "filtered"],
    );
    git(&origin, &["config", "uploadpack.allowFilter", "true"]);
    let partial = directory.path().join("partial");
    clone_of(&origin, &partial, &["--filter=blob:none", "--no-checkout"]);
    let wanted = work(Path::new("/usr/bin/git"), &partial);
    let refused = host
        .prepare("s-01PARTIAL", &wanted, None)
        .await
        .expect_err("objects only the remote has");
    let remedy = refused.recover.clone().expect("a remedy");
    let command = remedy
        .split('`')
        .nth(1)
        .expect("a command to run")
        .split(' ')
        .collect::<Vec<_>>();
    let completed = std::process::Command::new(command[0])
        .args(&command[1..])
        .status()
        .expect("run the remedy");
    assert!(completed.success(), "{remedy}");
    host.prepare("s-01PARTIAL", &wanted, None)
        .await
        .expect("a seed after the remedy");
}

/// A build that waits for the scenario holds up no status.
async fn a_waiting_build_holds_up_no_status(host: &std::sync::Arc<SandboxHost>, directory: &Path) {
    let gated = directory.join("gated");
    repository_with_history(&gated);
    git(&gated, &["commit", "-q", "--allow-empty", "-m", "gated"]);
    let started = directory.join("started");
    let open = directory.join("open");
    let waits = git_that(
        directory,
        "git-waits",
        &format!(
            "for argument; do if [ \"$argument\" = pack-objects ]; then touch {}; \
             while [ ! -e {} ]; do sleep 0.05; done; fi; done\nexec /usr/bin/git \"$@\"",
            started.display(),
            open.display()
        ),
    );
    let waiting = work(&waits, &gated);
    let preparing = tokio::spawn({
        let host = std::sync::Arc::clone(host);
        async move { host.prepare("s-01WAITING", &waiting, None).await }
    });
    pohunek_test_support::wait::wait_until("the waiting git", || async {
        started.exists().then_some(())
    })
    .await;
    let status = host.status().await.expect("a status during a build");
    assert_eq!(status.state, SandboxSetupState::Ready, "{status:?}");
    assert!(!preparing.is_finished(), "the build still runs");
    std::fs::write(&open, "").expect("open the gate");
    preparing
        .await
        .expect("the prepare ends")
        .expect("a seed once the gate is open");
}

/// A disk that fills while the seed is built: the refusal gives the error of
/// the git that met it, not of the one that lost its reader, and the room left.
async fn no_room_for_the_seed_is_named(host: &SandboxHost, directory: &Path) {
    let full = directory.join("full");
    repository_with_history(&full);
    // Incompressible and far above what a pipe holds.
    let mut noise = vec![0; 4 * 1024 * 1024];
    std::io::Read::read_exact(
        &mut std::fs::File::open("/dev/urandom").expect("open the source of noise"),
        &mut noise,
    )
    .expect("read noise");
    std::fs::write(full.join("noise"), noise).expect("write a file");
    git(&full, &["add", "noise"]);
    git(&full, &["commit", "-q", "-m", "noise"]);
    let fills = git_that(
        directory,
        "git-fills",
        "for argument; do if [ \"$argument\" = index-pack ]; then head -c 4096 >/dev/null; \
         said='Na zarizeni neni misto'; [ \"$LC_ALL\" = C ] && said='No space left on device'; \
         echo \"fatal: write error: $said\" >&2; exit 128; fi; done\n\
         exec /usr/bin/git \"$@\"",
    );
    let refused = host
        .prepare("s-01FULL", &work(&fills, &full), None)
        .await
        .expect_err("no room for the seed");
    for said in ["index-pack", "No space left on device", "MiB free"] {
        assert!(refused.msg.contains(said), "{said}: {refused:?}");
    }
    let remedy = refused.recover.expect("a remedy");
    assert!(remedy.starts_with("free space"), "{remedy}");
    no_partial_seed(directory);
}

/// A build that did not finish keeps none of the room it took.
fn no_partial_seed(directory: &Path) {
    let left: Vec<PathBuf> = std::fs::read_dir(directory.join("sandbox/seeds"))
        .expect("the seeds")
        .map(|entry| entry.expect("an entry").path())
        .filter(|path| path.extension().is_some_and(|end| end == "partial"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

/// Adds the file of that name to the last commit, whose subject stays.
fn add_a_name_outside_ascii(repository: &Path) {
    std::fs::write(repository.join(OUTSIDE_ASCII), "held-under-that-name").expect("write a file");
    git(repository, &["add", OUTSIDE_ASCII]);
    git(repository, &["commit", "-q", "--amend", "--no-edit"]);
}

/// The seed holds the file under its own name, and the clone of it is clean.
/// The name is not typed: the guest's shell finds it.
async fn holds_the_name_outside_ascii(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    session: &protocol::SessionInfo,
) {
    let _: serde_json::Value = call(
        local,
        method::SESSION_INPUT,
        json!({"session_id": session.id,
               "text": "echo attached-*; cat attached-*; echo; \
                        echo changed:$(git status --porcelain | wc -l); echo nam\"\"ed"}),
    )
    .await;
    let screen = pohunek_test_support::wait::wait_until("the name inside", || {
        read_screen(socket, &session.id, &["\nnamed"])
    })
    .await;
    for wanted in [OUTSIDE_ASCII, "\nheld-under-that-name", "\nchanged:0"] {
        assert!(
            screen.contains(wanted),
            "the guest does not show {wanted:?}: {screen}"
        );
    }
}

/// What the guest's program says of the history it was given.
async fn history_inside(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    repository: &Path,
    name: &str,
    wanted: &str,
) -> protocol::SessionInfo {
    let created: protocol::SessionNewResult = call(
        local,
        method::SESSION_NEW,
        json!({"agent": "shell", "cols": 100, "rows": 30, "sandbox": true, "repo": repository,
               "name": name}),
    )
    .await;
    let session = created.session;
    let _: serde_json::Value = call(
        local,
        method::SESSION_INPUT,
        json!({"session_id": session.id,
               "text": "echo history:$(git log --format=%s 2>&1 | tr '\\n ' ',_'); echo lis\"\"ted"}),
    )
    .await;
    // Printed after the history, whatever git said about it.
    let screen = pohunek_test_support::wait::wait_until("the history inside", || {
        read_screen(socket, &session.id, &["\nlisted"])
    })
    .await;
    assert!(
        screen.contains(wanted),
        "the guest does not show {wanted:?}: {screen}"
    );
    session
}

/// The record of the setup as one of an earlier kernel.
fn update_the_kernel(directory: &Path) {
    let record = directory.join("sandbox/state/setup.json");
    let mut content: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&record).expect("the setup record"))
            .expect("a record");
    content["kernel_release"] = json!("0.0.0-before-the-update");
    std::fs::write(&record, content.to_string()).expect("write the record");
}

/// A shallow clone arrives with its history ending where the host's does, and a
/// full clone of the same commit with all of it. The work of a repository that
/// names no author still comes out, and after an update of the host's kernel
/// sessions start and resume without a setup by hand.
#[tokio::test]
async fn a_shallow_clone_without_an_author_is_worked_on_and_taken() {
    let Some([kernel, rootfs, monitor, helper, guest, supervisor]) = machine_files() else {
        return;
    };
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let worktrees = directory.path().join("worktrees");
    let servers = spawn_servers_configured("sandbox-shallow", Some(""), |config| {
        config.worktree_root = Some(worktrees);
    })
    .await;
    let mut local = connect_unix(&servers.socket).await;
    servers
        .registry
        .enable_sandbox(config(directory.path(), supervisor, guest));
    set_up(
        &mut local,
        directory.path(),
        [&monitor, &helper, &rootfs, &kernel],
    )
    .await;
    let origin = directory.path().join("origin");
    repository_with_history(&origin);
    add_a_name_outside_ascii(&origin);
    let shallow = directory.path().join("shallow");
    clone_of(&origin, &shallow, &["--depth", "2"]);
    // Empty values here win over whatever the account that runs this has.
    git(&shallow, &["config", "user.name", ""]);
    git(&shallow, &["config", "user.email", ""]);

    update_the_kernel(directory.path());
    let session = history_inside(
        &mut local,
        &servers.socket,
        &shallow,
        "cut",
        "\nhistory:three,two,\n",
    )
    .await;
    holds_the_name_outside_ascii(&mut local, &servers.socket, &session).await;
    // The full history of the same commit is another seed.
    let full = history_inside(
        &mut local,
        &servers.socket,
        &origin,
        "whole",
        "\nhistory:three,two,one,\n",
    )
    .await;
    let _: protocol::SessionRemoveResult = call(
        &mut local,
        method::SESSION_REMOVE_DISCARDING_WORK,
        json!({"session_id": full.id}),
    )
    .await;

    let _: serde_json::Value = call(
        &mut local,
        method::SESSION_INPUT,
        json!({"session_id": session.id,
               "text": "echo inside > made && git add made && \
                        git -c user.name=G -c user.email=g@example.invalid commit -qm made && \
                        echo loose > loose && echo wr\"\"ote"}),
    )
    .await;
    pohunek_test_support::wait::wait_until("the work inside", || {
        read_screen(&servers.socket, &session.id, &["\nwrote"])
    })
    .await;
    let _: serde_json::Value = call(&mut local, method::SESSION_STOP, json!(session.id)).await;

    let shared = tokio::sync::Mutex::new(&mut local);
    let shared = &shared;
    let id = &session.id;
    let diff = pohunek_test_support::wait::wait_until("the result of the run", || async move {
        let mut local = shared.lock().await;
        let diff: protocol::SessionDiffResult = call(
            &mut **local,
            method::SESSION_DIFF,
            json!({"session_id": id}),
        )
        .await;
        diff.diff.contains("+inside").then_some(diff.diff)
    })
    .await;
    assert!(diff.contains("+loose"), "the snapshot came out: {diff}");
    let taken: SandboxTakeResult = call(
        &mut local,
        method::SANDBOX_TAKE,
        json!({"session_id": session.id}),
    )
    .await;
    assert_eq!(taken.outcome, SandboxTakeOutcome::Created, "{taken:?}");
    assert_eq!(
        output_of(&shallow, &["log", "-1", "--format=%s", "sandbox/cut"]),
        "made"
    );

    update_the_kernel(directory.path());
    let resumed: protocol::SessionResumeResult =
        call(&mut local, method::SESSION_RESUME, json!(session.id)).await;
    assert_eq!(resumed.session.id, session.id);
    let _: protocol::SessionRemoveResult = call(
        &mut local,
        method::SESSION_REMOVE_DISCARDING_WORK,
        json!({"session_id": session.id}),
    )
    .await;
}

/// Adding the bare repository `other`, and starting a session in the project
/// that was added before the setting, are refused with git's reason.
async fn refusals_say_why_git_does_not_open(
    local: &mut Framed<UnixStream, LinesCodec>,
    other: &Path,
) {
    let refusal = refused(local, method::PROJECT_ADD, json!({"path": other})).await;
    assert!(refusal.msg.contains("safe.bareRepository"), "{refusal:?}");
    let projects: Vec<protocol::ProjectInfo> = call(local, method::PROJECT_LIST, json!(null)).await;
    let project = projects
        .first()
        .expect("the project of the session")
        .id
        .clone();
    for sandbox in [false, true] {
        let refusal = refused(
            local,
            method::SESSION_NEW,
            json!({"agent": "shell", "cols": 80, "rows": 24, "sandbox": sandbox,
                   "project": project, "branch": "another"}),
        )
        .await;
        assert!(refusal.msg.contains("safe.bareRepository"), "{refusal:?}");
    }
}

/// `git log -1 --format=%s <branch>` of the bare repository `at`.
fn subject_of(at: &Path, branch: &str) -> String {
    let output = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(at)
        .args(["log", "-1", "--format=%s", branch, "--"])
        .output()
        .expect("run git");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// Under `safe.bareRepository=explicit` git opens a bare repository only where
/// it is named as one. The diff and the take of a session of a bare project do
/// so, `project add` says why git refuses another one, and no branch is called
/// `HEAD`.
#[tokio::test]
async fn a_bare_project_is_diffed_and_taken_where_git_opens_named_bare_repositories_only() {
    if !in_own_process() {
        return;
    }
    let Some([kernel, rootfs, monitor, helper, guest, supervisor]) = machine_files() else {
        return;
    };
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let settings = directory.path().join("gitconfig");
    std::fs::write(&settings, "").expect("write the settings");
    let mut environment = ProcessEnv::lock();
    environment.set("GIT_CONFIG_GLOBAL", &settings);

    let worktrees = directory.path().join("worktrees");
    let servers = spawn_servers_configured("sandbox-bare", Some(""), |config| {
        config.worktree_root = Some(worktrees);
    })
    .await;
    let mut local = connect_unix(&servers.socket).await;
    servers
        .registry
        .enable_sandbox(config(directory.path(), supervisor, guest));
    set_up(
        &mut local,
        directory.path(),
        [&monitor, &helper, &rootfs, &kernel],
    )
    .await;
    let origin = directory.path().join("origin");
    repository_with_history(&origin);
    let bare = directory.path().join("bare.git");
    let other = directory.path().join("other.git");
    for clone in [&bare, &other] {
        clone_of(&origin, clone, &["--bare"]);
    }
    let session = history_inside(
        &mut local,
        &servers.socket,
        &bare,
        "work",
        "\nhistory:three,two,one,\n",
    )
    .await;
    let _: serde_json::Value = call(
        &mut local,
        method::SESSION_INPUT,
        json!({"session_id": session.id,
               "text": "echo inside > made && git add made && \
                        git -c user.name=G -c user.email=g@example.invalid commit -qm made && \
                        echo wr\"\"ote"}),
    )
    .await;
    pohunek_test_support::wait::wait_until("the work inside", || {
        read_screen(&servers.socket, &session.id, &["\nwrote"])
    })
    .await;

    // A session that still runs is not said to have lost anything.
    let preview: SandboxTakeResult = call(
        &mut local,
        method::SANDBOX_TAKE,
        json!({"session_id": session.id, "preview": true}),
    )
    .await;
    let notes = preview.notes.join("\n");
    assert!(notes.contains("the session still runs"), "{notes}");
    assert!(!notes.contains("not everything"), "{notes}");
    let refusal = refused(
        &mut local,
        method::SANDBOX_TAKE,
        json!({"session_id": session.id, "branch": "HEAD"}),
    )
    .await;
    assert_eq!(refusal.code, "invalid_branch", "{refusal:?}");
    assert!(refusal.msg.contains("`HEAD`"), "{refusal:?}");
    let _: serde_json::Value = call(&mut local, method::SESSION_STOP, json!(session.id)).await;

    std::fs::write(&settings, "[safe]\n\tbareRepository = explicit\n").expect("set the setting");
    let discovered = std::process::Command::new("git")
        .arg("-C")
        .arg(&bare)
        .args(["rev-parse", "--git-dir"])
        .output()
        .expect("run git");
    assert!(!discovered.status.success(), "the setting is not in effect");

    refusals_say_why_git_does_not_open(&mut local, &other).await;

    let diff: protocol::SessionDiffResult = call(
        &mut local,
        method::SESSION_DIFF,
        json!({"session_id": session.id, "base": "main"}),
    )
    .await;
    assert!(diff.diff.contains("+inside"), "{diff:?}");
    let taken: SandboxTakeResult = call(
        &mut local,
        method::SANDBOX_TAKE,
        json!({"session_id": session.id}),
    )
    .await;
    assert_eq!(taken.outcome, SandboxTakeOutcome::Created, "{taken:?}");
    assert_eq!(subject_of(&bare, "sandbox/work"), "made");
}
