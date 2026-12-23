//! `sandbox.take` of a real guest's work: the only step that writes into the
//! owner's repository.

// Rust guideline compliant 2026-12-23

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::path::Path;

use protocol::{method, SandboxNames, SandboxTakeOutcome, SandboxTakeResult};
use serde_json::{json, Value};
use tokio::net::UnixStream;
use tokio_util::codec::{Framed, LinesCodec};

use crate::package_methods::{call, refused};
use crate::sandbox_setup::{git, read_screen};

/// Leaves one commit and uncommitted files in the guest, each with something
/// that a tool on the host would run by itself and something it would not.
const WORK: &str = "echo one > made; echo 'export A=1' > .envrc; mkdir sub; \
    ln -s ../../../etc/hosts sub/out; ln -s ../made sub/in; git add -A; git commit -qm work; \
    echo loose > loose; mkdir .vscode; echo '{}' > .vscode/tasks.json; printf do-%s ne";

pub(crate) async fn takes_work_out(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    repository: &Path,
) {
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
    assert_eq!(listed(&preview.auto_run), [".envrc", "sub/out"]);
    assert_eq!(
        listed(&preview.auto_run_uncommitted),
        [".envrc", ".vscode/tasks.json", "sub/out"]
    );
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
