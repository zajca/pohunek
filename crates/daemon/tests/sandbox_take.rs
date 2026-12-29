//! `sandbox.take` of a real guest's work: the only step that writes into the
//! owner's repository.

// Rust guideline compliant 2026-12-23

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::path::Path;

use protocol::{method, SandboxNames, SandboxTakeOutcome, SandboxTakeResult};
use serde_json::{json, Value};
use tokio::net::UnixStream;
use tokio_util::codec::{Framed, LinesCodec};

use crate::package_methods::{call, connect_unix, refused};
use crate::sandbox_setup::{git, processes_naming, read_screen, GUEST_SCRATCH, HOLDS_MORE};

/// Leaves one commit and uncommitted files in the guest, each with something
/// that a tool on the host would run by itself and something it would not.
const WORK: &str = "echo one > made; echo 'export A=1' > .envrc; mkdir sub .husky .pohunek; \
    mkdir -p .github/workflows .claude; ln -s ../../../etc/hosts sub/out; ln -s ../made sub/in; \
    git mv tool .husky/pre-commit; echo x > .pohunek/hooks; echo x > Claude.md; \
    echo x > .github/workflows/ci.yml; echo '* text=auto' > .gitattributes; \
    printf '[submodule \"v\"]\\n\\tpath = vendor\\n\\turl = https://example.invalid/v\\n' \
    > .gitmodules; printf x > .claude/$(printf 'a\\033b'); git add -A; mkdir vendor; \
    git update-index --add --cacheinfo 160000,$(git rev-parse HEAD),vendor; \
    git commit -qm work; echo loose > loose; mkdir .vscode; echo '{}' > .vscode/tasks.json; \
    printf do-%s ne";

/// The files of the commit that a tool would run or follow by itself.
const RUNS_BY_ITSELF: &[&str] = &[
    ".claude/a\\u{1b}b",
    ".envrc",
    ".gitattributes",
    ".github/workflows/ci.yml",
    ".gitmodules",
    ".husky/pre-commit",
    ".pohunek/hooks",
    "Claude.md",
    "sub/out",
    "vendor",
];

pub(crate) async fn takes_work_out(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    repository: &Path,
) {
    std::fs::write(repository.join("tool"), "#!/bin/sh\n").expect("write a file");
    git(repository, &["add", "tool"]);
    git(repository, &["commit", "-q", "-m", "a tool"]);
    let created: protocol::SessionNewResult = call(
        local,
        method::SESSION_NEW,
        json!({"agent": "shell", "cols": 100, "rows": 30, "sandbox": true, "repo": repository,
               "name": "taker"}),
    )
    .await;
    let id = created.session.id;
    let _: Value = call(
        local,
        method::SESSION_INPUT,
        json!({"session_id": id, "text": WORK}),
    )
    .await;
    pohunek_test_support::wait::wait_until("the guest's work", || {
        read_screen(socket, &id, &["do-ne"])
    })
    .await;
    let _: Value = call(local, method::SESSION_STOP, json!(id)).await;

    // A hook of the owner leaves a mark when git runs one.
    let mark = repository.join("hook-ran");
    let hook = repository.join(".git/hooks/reference-transaction");
    write_hook(&hook, &mark);

    let request = |extra: Value| {
        let mut request = json!({"session_id": id});
        request
            .as_object_mut()
            .expect("an object")
            .extend(extra.as_object().expect("an object").clone());
        request
    };

    let preview: SandboxTakeResult = call(
        local,
        method::SANDBOX_TAKE,
        request(json!({"preview": true})),
    )
    .await;
    assert_eq!(preview.outcome, SandboxTakeOutcome::Preview, "{preview:?}");
    assert_eq!(preview.branch, "sandbox/taker");
    assert_eq!(preview.commits, 1);
    assert_eq!(
        listed(&preview.uncommitted),
        [".vscode/tasks.json", "loose"]
    );
    assert_eq!(sorted(&preview.auto_run), RUNS_BY_ITSELF);
    let mut all = RUNS_BY_ITSELF.to_vec();
    all.push(".vscode/tasks.json");
    all.sort_unstable();
    assert_eq!(sorted(&preview.auto_run_uncommitted), all);
    assert_eq!(branch_at(repository, "sandbox/taker"), None);

    let unaccepted = refused(local, method::SANDBOX_TAKE, request(json!({}))).await;
    assert_eq!(
        unaccepted.code, "sandbox_take_needs_confirmation",
        "{unaccepted:?}"
    );
    assert!(unaccepted.msg.contains(".envrc"), "{unaccepted:?}");

    let mut stale = serde_json::to_value(preview.state.expect("a result")).expect("serialize");
    stale["branch_at"] = json!(preview.tip);
    let moved = refused(
        local,
        method::SANDBOX_TAKE,
        request(json!({"accept_auto_run_files": true, "expected": stale})),
    )
    .await;
    assert_eq!(moved.code, "sandbox_result_changed", "{moved:?}");

    let checked_out = refused(
        local,
        method::SANDBOX_TAKE,
        request(json!({"branch": "main", "accept_auto_run_files": true})),
    )
    .await;
    assert_eq!(
        checked_out.code, "sandbox_branch_checked_out",
        "{checked_out:?}"
    );

    std::fs::remove_file(&hook).expect("remove the hook");
    git(repository, &["checkout", "-q", "-b", "elsewhere"]);
    git(
        repository,
        &["commit", "-q", "--allow-empty", "-m", "of its own"],
    );
    git(repository, &["checkout", "-q", "main"]);
    write_hook(&hook, &mark);
    let diverged = refused(
        local,
        method::SANDBOX_TAKE,
        request(json!({"branch": "elsewhere", "accept_auto_run_files": true})),
    )
    .await;
    assert_eq!(diverged.code, "sandbox_branch_diverged", "{diverged:?}");

    takes_in_two_steps(local, repository, &id, &request).await;
    assert!(!mark.exists(), "a hook of the owner's repository ran");
    std::fs::remove_file(&hook).expect("remove the hook");

    let _: protocol::SessionRemoveResult = call(local, method::SESSION_REMOVE, json!(id)).await;
}

/// A running session is asked for what it has now, and what its program ends
/// with is the same work, so nothing is left to take.
pub(crate) async fn takes_from_a_running_session(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    directory: &Path,
    repository: &Path,
) {
    let created: protocol::SessionNewResult = call(
        local,
        method::SESSION_NEW,
        json!({"agent": "shell", "cols": 100, "rows": 30, "sandbox": true, "repo": repository,
               "name": "live"}),
    )
    .await;
    let id = created.session.id;

    // The progress report says that the shell is idle.
    let first = "echo first > one; printf '\\033]9;4;0\\007'; printf wr-%s one";
    type_line(local, socket, &id, first, "wr-one").await;
    // The idle program is asked without anyone looking.
    let spooled = directory
        .join("sandbox/state/instances")
        .join(&id.0)
        .join("export/live/commits");
    pohunek_test_support::wait::wait_until("an export of the idle session", || async {
        spooled.is_file().then_some(())
    })
    .await;
    let seen = diff_of(local, &id).await;
    assert!(seen.diff.contains("+first"), "{seen:?}");
    // What the export wrote leaves the repository the user's to commit in.
    let commit = "git add one && git commit -qm kept && printf com-%s mitted";
    type_line(local, socket, &id, commit, "com-mitted").await;
    type_line(
        local,
        socket,
        &id,
        "git reset -q HEAD^; printf un-%s done",
        "un-done",
    )
    .await;

    type_line(
        local,
        socket,
        &id,
        "echo second > two; printf wr-%s two",
        "wr-two",
    )
    .await;
    let later = diff_of(local, &id).await;
    assert!(later.diff.contains("+second"), "{later:?}");
    let info: protocol::SessionInfo = call(local, method::SESSION_INSPECT, json!(id)).await;
    let sandbox = info.sandbox.expect("sandboxed");
    assert!(
        !sandbox.fully_exported,
        "the program still runs: {sandbox:?}"
    );

    let preview: SandboxTakeResult = call(
        local,
        method::SANDBOX_TAKE,
        json!({"session_id": id, "preview": true}),
    )
    .await;
    assert_eq!(listed(&preview.uncommitted), ["one", "two"], "{preview:?}");
    let taken: SandboxTakeResult = call(
        local,
        method::SANDBOX_TAKE,
        json!({"session_id": id, "uncommitted": true, "expected": preview.state}),
    )
    .await;
    assert_eq!(taken.outcome, SandboxTakeOutcome::Created, "{taken:?}");

    let _: Value = call(local, method::SESSION_STOP, json!(id)).await;
    a_crash_after_an_export_keeps_the_disk(local, socket, &id).await;
}

/// Everything was taken and the next run writes more: what it exported while
/// it ran does not stand for the disk once its worker is gone. Nor does what
/// an earlier run ended with, also when only its memory had held work.
async fn a_crash_after_an_export_keeps_the_disk(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    id: &protocol::SessionId,
) {
    let _: protocol::SessionResumeResult = call(local, method::SESSION_RESUME, json!(id)).await;
    let worktree = format!(
        "git worktree add -q {GUEST_SCRATCH}/wt -b wt && echo x > {GUEST_SCRATCH}/wt/work \
         && printf wr-%s tree"
    );
    type_line(local, socket, id, &worktree, "wr-tree").await;
    // While the machine runs, its memory still holds the worktree.
    let seen = diff_of(local, id).await;
    let note = seen.note.clone().unwrap_or_default();
    assert!(
        note.contains("/wt`") && !note.contains("gone with"),
        "{seen:?}"
    );
    let _: Value = call(local, method::SESSION_STOP, json!(id)).await;
    let held = refused(local, method::SESSION_REMOVE, json!(id)).await;
    let step = held.recover.clone().unwrap_or_default();
    assert!(!step.contains("session resume"), "{held:?}");

    // The next run is cut before anything comes out of it: every process of
    // the session at once, so that nothing is left to export.
    let _: protocol::SessionResumeResult = call(local, method::SESSION_RESUME, json!(id)).await;
    type_line(
        local,
        socket,
        id,
        "echo lost > lost; printf wr-%s lost",
        "wr-lost",
    )
    .await;
    let every: Vec<u32> = processes_naming(&id.0)
        .into_iter()
        .map(|(pid, _)| pid)
        .collect();
    kill(&every, &id.0).await;
    wait_until_run_over(socket, id).await;
    let held = refused(local, method::SESSION_REMOVE, json!(id)).await;
    let step = held.recover.clone().unwrap_or_default();
    assert!(step.contains("session resume"), "{held:?}");
    assert!(held.msg.contains(HOLDS_MORE), "{held:?}");
    let _: protocol::SessionResumeResult = call(local, method::SESSION_RESUME, json!(id)).await;
    type_line(
        local,
        socket,
        id,
        "echo third > three; printf wr-%s three",
        "wr-three",
    )
    .await;
    let seen = diff_of(local, id).await;
    assert!(seen.diff.contains("+third"), "{seen:?}");
    type_line(
        local,
        socket,
        id,
        "echo fourth > four; printf wr-%s four",
        "wr-four",
    )
    .await;

    let worker = processes_naming(&id.0)
        .into_iter()
        .find(|(_, arguments)| arguments.iter().any(|argument| argument == "--session-id"))
        .expect("the worker of the session")
        .0;
    kill(&[worker], &id.0).await;
    wait_until_run_over(socket, id).await;

    let held = refused(local, method::SESSION_REMOVE, json!(id)).await;
    assert_eq!(held.code, "sandbox_work_not_taken", "{held:?}");
    let _: protocol::SessionRemoveResult = call(
        local,
        method::SESSION_REMOVE_DISCARDING_WORK,
        json!({"session_id": id}),
    )
    .await;
}

/// Waits until the daemon records that session `id`'s runtime has ended.
///
/// `mark_worker_unavailable` updates `entry.runtime` and `info.runtime.state`
/// atomically; removing before that transition runs `stop_with_intent` against
/// the dead worker and can observe the retryable
/// `session_runtime_reconnecting` error.
async fn wait_until_run_over(socket: &Path, id: &protocol::SessionId) {
    pohunek_test_support::wait::wait_until("the daemon to see the run is over", || async {
        let mut asking = connect_unix(socket).await;
        let info: protocol::SessionInfo =
            call(&mut asking, method::SESSION_INSPECT, json!(id)).await;
        matches!(
            info.runtime?.state,
            protocol::RuntimeState::Lost | protocol::RuntimeState::Terminal
        )
        .then_some(())
    })
    .await;
}

/// Kills `processes` of session `id` and waits until none of it is left.
///
/// A process listed by [`processes_naming`] can exit before `SIGKILL` reaches
/// it (for example, once another process in the same list is killed), so
/// `ESRCH` is ignored per PID while other errors still fail the test.
async fn kill(processes: &[u32], id: &str) {
    for &pid in processes {
        let raw = i32::try_from(pid).expect("PID fits i32");
        assert!(raw > 0, "PID must be positive: {pid}");
        match nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(raw),
            nix::sys::signal::Signal::SIGKILL,
        ) {
            Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
            Err(error) => panic!("kill -KILL {pid}: {error}"),
        }
    }
    pohunek_test_support::wait::wait_until("no process of the session", || async {
        processes_naming(id).is_empty().then_some(())
    })
    .await;
}

async fn type_line(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    id: &protocol::SessionId,
    text: &str,
    shown: &str,
) {
    let _: Value = call(
        local,
        method::SESSION_INPUT,
        json!({"session_id": id, "text": text}),
    )
    .await;
    let wanted = [shown];
    pohunek_test_support::wait::wait_until("the guest's answer", || {
        read_screen(socket, id, &wanted)
    })
    .await;
}

pub(crate) async fn diff_of(
    local: &mut Framed<UnixStream, LinesCodec>,
    id: &protocol::SessionId,
) -> protocol::SessionDiffResult {
    call(local, method::SESSION_DIFF, json!({"session_id": id})).await
}

/// The commits first, which leaves the session holding the rest, and then the
/// uncommitted files.
async fn takes_in_two_steps(
    local: &mut Framed<UnixStream, LinesCodec>,
    repository: &Path,
    id: &protocol::SessionId,
    request: &dyn Fn(Value) -> Value,
) {
    let accept = json!({"accept_auto_run_files": true});
    let first: SandboxTakeResult = call(local, method::SANDBOX_TAKE, request(accept.clone())).await;
    assert_eq!(first.outcome, SandboxTakeOutcome::Created, "{first:?}");
    assert_eq!(branch_at(repository, "sandbox/taker"), first.tip);
    assert_eq!(file_of(repository, "made"), Some("one\n".to_owned()));
    assert_eq!(file_of(repository, "loose"), None);
    let held = refused(local, method::SESSION_REMOVE, json!(id)).await;
    assert_eq!(held.code, "sandbox_work_not_taken", "{held:?}");

    let again: SandboxTakeResult = call(local, method::SANDBOX_TAKE, request(accept.clone())).await;
    assert_eq!(again.outcome, SandboxTakeOutcome::AlreadyTaken, "{again:?}");

    let rest: SandboxTakeResult = call(
        local,
        method::SANDBOX_TAKE,
        request(json!({"uncommitted": true, "accept_auto_run_files": true})),
    )
    .await;
    assert_eq!(rest.outcome, SandboxTakeOutcome::FastForwarded, "{rest:?}");
    assert_eq!(file_of(repository, "loose"), Some("loose\n".to_owned()));
    let after: SandboxTakeResult = call(local, method::SANDBOX_TAKE, request(accept)).await;
    assert_eq!(after.outcome, SandboxTakeOutcome::AlreadyTaken, "{after:?}");
}

fn listed(names: &SandboxNames) -> Vec<&str> {
    names.names.iter().map(|name| name.name.as_str()).collect()
}

fn sorted(names: &SandboxNames) -> Vec<&str> {
    let mut names = listed(names);
    names.sort_unstable();
    names
}

fn write_hook(hook: &Path, mark: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(hook, format!("#!/bin/sh\ntouch '{}'\n", mark.display()))
        .expect("write the hook");
    std::fs::set_permissions(hook, std::fs::Permissions::from_mode(0o755))
        .expect("make the hook runnable");
}

fn read_git(repository: &Path, arguments: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(arguments)
        .output()
        .expect("run git");
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn branch_at(repository: &Path, branch: &str) -> Option<String> {
    read_git(
        repository,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .map(|line| line.trim().to_owned())
}

fn file_of(repository: &Path, name: &str) -> Option<String> {
    read_git(
        repository,
        &[
            "cat-file",
            "blob",
            &format!("refs/heads/sandbox/taker:{name}"),
        ],
    )
}
