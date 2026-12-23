//! A repository that requires a sandbox gets no program on the host, whichever
//! way a client names it and whatever the client asked for.

// Rust guideline compliant 2026-12-23

use std::path::{Path, PathBuf};

use protocol::{method, ProjectInfo, SandboxStatus};
use serde_json::{json, Value};
use tokio::net::UnixStream;
use tokio_util::codec::{Framed, LinesCodec};

use crate::package_methods::{
    call, connect_unix, refused, spawn_servers_configured, spawn_servers_over,
};
use crate::sandbox_setup::{config, doctor_sandbox, git};

type Client = Framed<UnixStream, LinesCodec>;

const REQUIRED: &str = "required = true\n";

/// A repository with one commit, in `directory/name`.
fn repository(directory: &Path, name: &str) -> PathBuf {
    let repository = directory.join(name);
    std::fs::create_dir(&repository).expect("create the repository");
    git(&repository, &["init", "-q", "-b", "main"]);
    git(
        &repository,
        &["commit", "-q", "--allow-empty", "-m", "first"],
    );
    std::fs::canonicalize(&repository).expect("resolve the repository")
}

fn write_policy(checkout: &Path, content: &str) {
    let directory = checkout.join(".pohunek");
    std::fs::create_dir_all(&directory).expect("create .pohunek");
    std::fs::write(directory.join("sandbox.toml"), content).expect("write the policy");
}

fn commit_policy(repository: &Path, content: &str) {
    write_policy(repository, content);
    git(repository, &["add", "--all"]);
    git(repository, &["commit", "-q", "-m", "policy"]);
}

/// A `session.new` of a shell that does not know of sandboxes.
fn plain(fields: &Value) -> Value {
    let mut request = json!({"agent": "shell", "cols": 80, "rows": 24});
    let target = request.as_object_mut().expect("an object");
    target.extend(fields.as_object().expect("an object").clone());
    request
}

async fn assert_no_session(local: &mut Client) {
    let sessions: Vec<Value> = call(local, method::SESSION_LIST, json!({})).await;
    assert!(sessions.is_empty(), "{sessions:?}");
}

async fn refuses(local: &mut Client, fields: Value, code: &str) {
    let refusal = refused(local, method::SESSION_NEW, plain(&fields)).await;
    assert_eq!(refusal.code, code, "{fields}: {refusal:?}");
    assert_no_session(local).await;
}

#[tokio::test]
async fn a_repository_that_requires_a_sandbox_starts_nothing_on_the_host() {
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let worktrees = directory.path().join("worktrees");
    let servers = spawn_servers_configured("policy-off", Some(""), |config| {
        config.worktree_root = Some(worktrees);
    })
    .await;
    let mut local = connect_unix(&servers.socket).await;

    let strict = repository(directory.path(), "strict");
    commit_policy(&strict, REQUIRED);
    std::fs::create_dir(strict.join("sub")).expect("create a subdirectory");
    let project: ProjectInfo = call(&mut local, method::PROJECT_ADD, json!({"path": strict})).await;
    for target in [
        json!({"cwd": strict}),
        json!({"cwd": strict.join("sub")}),
        json!({"repo": strict}),
        json!({"repo": strict, "branch": "feature"}),
        json!({"project": project.id}),
    ] {
        refuses(&mut local, target, "sandbox_required").await;
    }
    // The refusal names the owner's way out, and it wins over the file.
    let asked = plain(&json!({"cwd": strict}));
    let refusal = refused(&mut local, method::SESSION_NEW, asked.clone()).await;
    let way_out = format!("run `pohunek project set {} --sandbox off`", project.id);
    assert_eq!(refusal.recover.as_deref(), Some(way_out.as_str()));
    let set = json!({"reference": project.id, "required": false});
    let waived: ProjectInfo = call(&mut local, method::PROJECT_SET_SANDBOX, set).await;
    assert!(waived.sandbox_waived && !waived.sandbox_required);
    for target in [asked, plain(&json!({"repo": strict, "branch": "feature2"}))] {
        let started: Value = call(&mut local, method::SESSION_NEW, target).await;
        assert!(started["sandbox"].is_null(), "{started}");
        let id = started["id"].clone();
        let _: Value = call(&mut local, method::SESSION_STOP, id.clone()).await;
        let _: Value = call(&mut local, method::SESSION_REMOVE, id).await;
    }

    // Where git names no repository, the nearest `.git` marks the root.
    let broken = directory.path().join("broken");
    std::fs::create_dir_all(broken.join("sub")).expect("create a directory");
    std::fs::write(broken.join(".git"), "gitdir: /nonexistent\n").expect("write .git");
    write_policy(&broken, REQUIRED);
    refuses(
        &mut local,
        json!({"cwd": broken.join("sub")}),
        "sandbox_required",
    )
    .await;

    // The main checkout's file counts in a linked worktree, committed or not.
    let uncommitted = repository(directory.path(), "uncommitted");
    let linked = directory.path().join("linked");
    let linked_path = linked.to_str().expect("a UTF-8 path");
    git(
        &uncommitted,
        &["worktree", "add", "-q", "-b", "other", linked_path],
    );
    write_policy(&uncommitted, REQUIRED);
    refuses(&mut local, json!({"cwd": linked}), "sandbox_required").await;

    // A branch that requires one is not checked out on the host.
    let branched = repository(directory.path(), "branched");
    git(&branched, &["checkout", "-q", "-b", "strict"]);
    commit_policy(&branched, REQUIRED);
    git(&branched, &["checkout", "-q", "main"]);
    for target in [
        json!({"repo": branched, "branch": "strict"}),
        json!({"repo": branched, "branch": "topic", "base_branch": "strict"}),
    ] {
        refuses(&mut local, target, "sandbox_required").await;
    }

    // A daemon without a sandbox lets no project require one.
    let free = repository(directory.path(), "free");
    let project: ProjectInfo = call(&mut local, method::PROJECT_ADD, json!({"path": free})).await;
    let set = json!({"reference": project.id, "required": true});
    let refusal = refused(&mut local, method::PROJECT_SET_SANDBOX, set).await;
    assert_eq!(refusal.code, "sandbox_unavailable");
    let set = json!({"reference": project.id, "required": false});
    let _: ProjectInfo = call(&mut local, method::PROJECT_SET_SANDBOX, set).await;

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn a_requirement_only_the_fetch_brings_stops_the_checkout() {
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let worktrees = directory.path().join("worktrees");
    let servers = spawn_servers_configured("policy-fetch", Some(""), |config| {
        config.worktree_root = Some(worktrees);
    })
    .await;
    let mut local = connect_unix(&servers.socket).await;
    let origin = repository(directory.path(), "origin");
    let clone = directory.path().join("clone");
    let cloned = clone.to_str().expect("a UTF-8 path");
    git(directory.path(), &["clone", "-q", "origin", cloned]);
    // Made after the clone, so that nothing local says it requires one.
    git(&origin, &["checkout", "-q", "-b", "topic"]);
    commit_policy(&origin, REQUIRED);
    let marker = directory.path().join("checked-out");
    let hook = clone.join(".git/hooks/post-checkout");
    std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display()))
        .expect("write a hook");
    std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .expect("make the hook run");

    let target = json!({"repo": clone, "branch": "topic", "branch_source": "remote"});
    refuses(&mut local, target, "sandbox_required").await;

    assert!(!marker.exists(), "the branch was checked out");
    let listed = std::process::Command::new("git")
        .arg("-C")
        .arg(&clone)
        .args(["branch", "--list", "topic"])
        .output()
        .expect("run git");
    assert!(
        listed.status.success() && listed.stdout.is_empty(),
        "{listed:?}"
    );

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn a_policy_file_that_is_not_one_refuses_instead_of_being_ignored() {
    let servers = spawn_servers_over("policy-file", Some("")).await;
    let mut local = connect_unix(&servers.socket).await;
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let outside = directory.path().join("outside.toml");
    std::fs::write(&outside, "required = false\n").expect("write a file outside");

    let oversized = format!("# {}\nrequired = false\n", "x".repeat(8192));
    for (name, content) in [
        ("unknown-key", "required = false\nallow = true\n"),
        ("not-toml", "required = \n"),
        ("oversized", oversized.as_str()),
    ] {
        // Both where the file is and where only a commit holds it.
        let checkout = repository(directory.path(), name);
        write_policy(&checkout, content);
        refuses(&mut local, json!({"cwd": checkout}), "sandbox_required").await;
        git(&checkout, &["checkout", "-q", "-b", "policy"]);
        commit_policy(&checkout, content);
        git(&checkout, &["checkout", "-q", "main"]);
        let target = json!({"repo": checkout, "branch": "policy"});
        refuses(&mut local, target, "sandbox_required").await;
    }

    // A link is not followed, wherever it leads.
    let linked = repository(directory.path(), "linked-file");
    std::fs::create_dir(linked.join(".pohunek")).expect("create .pohunek");
    std::os::unix::fs::symlink(&outside, linked.join(".pohunek/sandbox.toml")).expect("link");
    refuses(&mut local, json!({"cwd": linked}), "sandbox_required").await;
    git(&linked, &["checkout", "-q", "-b", "policy"]);
    git(&linked, &["add", "--all"]);
    git(&linked, &["commit", "-q", "-m", "a link"]);
    git(&linked, &["checkout", "-q", "main"]);
    let target = json!({"repo": linked, "branch": "policy"});
    refuses(&mut local, target, "sandbox_required").await;

    // Neither is waited for nor read: a directory and a pipe.
    let folder = repository(directory.path(), "folder");
    std::fs::create_dir_all(folder.join(".pohunek/sandbox.toml")).expect("create a directory");
    refuses(&mut local, json!({"cwd": folder}), "sandbox_required").await;
    let pipe = repository(directory.path(), "pipe");
    std::fs::create_dir(pipe.join(".pohunek")).expect("create .pohunek");
    let made = std::process::Command::new("mkfifo")
        .arg(pipe.join(".pohunek/sandbox.toml"))
        .status()
        .expect("run mkfifo");
    assert!(made.success());
    refuses(&mut local, json!({"cwd": pipe}), "sandbox_required").await;

    // A linked or plain `.pohunek` with no policy behind it is no policy.
    let elsewhere = directory.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).expect("create a directory");
    let shared = repository(directory.path(), "shared-settings");
    std::os::unix::fs::symlink(&elsewhere, shared.join(".pohunek")).expect("link");
    let plain_file = repository(directory.path(), "plain-file");
    std::fs::write(plain_file.join(".pohunek"), "x").expect("write a file");
    for checkout in [&shared, &plain_file] {
        git(checkout, &["add", "--all"]);
        git(checkout, &["commit", "-q", "-m", "no policy"]);
        let target = plain(&json!({"cwd": checkout}));
        let started: Value = call(&mut local, method::SESSION_NEW, target).await;
        let id = started["id"].clone();
        let _: Value = call(&mut local, method::SESSION_STOP, id.clone()).await;
        let _: Value = call(&mut local, method::SESSION_REMOVE, id).await;
    }
    // With a policy behind the link it cannot be read safely.
    std::fs::write(elsewhere.join("sandbox.toml"), REQUIRED).expect("write a policy");
    refuses(&mut local, json!({"cwd": shared}), "sandbox_required").await;

    // A file that requires nothing changes nothing.
    let free = repository(directory.path(), "free");
    commit_policy(&free, "required = false\n");
    let started: Value = call(
        &mut local,
        method::SESSION_NEW,
        plain(&json!({"cwd": free})),
    )
    .await;
    assert!(started["sandbox"].is_null(), "{started}");
    let _: Value = call(&mut local, method::SESSION_STOP, started["id"].clone()).await;

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn a_project_the_owner_set_to_require_a_sandbox_keeps_requiring_it() {
    let servers = spawn_servers_over("policy-set", Some("")).await;
    let mut local = connect_unix(&servers.socket).await;
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    // A sandbox whose programs are not there: it cannot start, and nothing
    // starts in its place.
    let absent = directory.path().join("pohunek-sandbox");
    servers
        .registry
        .enable_sandbox(config(directory.path(), absent.clone(), absent));
    let status: SandboxStatus = call(&mut local, method::SANDBOX_STATUS, json!(null)).await;
    assert_ne!(status.state, protocol::SandboxSetupState::Ready);

    let checkout = repository(directory.path(), "checkout");
    // Even a repository file that requires nothing lifts nothing.
    commit_policy(&checkout, "required = false\n");
    let added: ProjectInfo = call(&mut local, method::PROJECT_ADD, json!({"path": checkout})).await;
    let set = json!({"reference": added.id, "required": true});
    let project: ProjectInfo = call(&mut local, method::PROJECT_SET_SANDBOX, set).await;
    assert!(project.sandbox_required);
    // Adding the project again keeps the requirement.
    let again: ProjectInfo = call(&mut local, method::PROJECT_ADD, json!({"path": checkout})).await;
    assert!(again.sandbox_required);
    // Nothing was set up here, which `doctor` says once a project needs it.
    assert_eq!(
        doctor_sandbox(&mut local).await,
        Some(protocol::DoctorStatus::Warn)
    );

    for target in [json!({"cwd": checkout}), json!({"project": added.id})] {
        refuses(&mut local, target, "sandbox_required").await;
    }

    let set = json!({"reference": added.id, "required": false});
    let _: ProjectInfo = call(&mut local, method::PROJECT_SET_SANDBOX, set).await;
    let started: Value = call(
        &mut local,
        method::SESSION_NEW,
        plain(&json!({"cwd": checkout})),
    )
    .await;
    let _: Value = call(&mut local, method::SESSION_STOP, started["id"].clone()).await;

    drop(local);
    servers.stop().await;
}
