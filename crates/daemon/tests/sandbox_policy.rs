//! A repository that requires a sandbox gets no program on the host, whichever
//! way a client names it and whatever the client asked for.

// Rust guideline compliant 2026-12-23

use std::path::{Path, PathBuf};

use pohunek_test_support::process_env::{in_own_process, ProcessEnv};
use protocol::{method, ProjectInfo, RepoHookScript, SandboxStatus};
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

    // Refused before anything is made: a file only the main checkout holds
    // leaves no branch behind, as the check of the checkout would.
    let early = repository(directory.path(), "early");
    write_policy(&early, REQUIRED);
    let target = json!({"repo": early, "branch": "never"});
    refuses(&mut local, target, "sandbox_required").await;
    let listed = std::process::Command::new("git")
        .arg("-C")
        .arg(&early)
        .args(["branch", "--list", "never"])
        .output()
        .expect("run git");
    assert!(
        listed.status.success() && listed.stdout.is_empty(),
        "{listed:?}"
    );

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

        // The refusal names the owner's way past the file too, and it works.
        let asked = plain(&json!({"cwd": checkout}));
        git(&checkout, &["checkout", "-q", "policy"]);
        let refusal = refused(&mut local, method::SESSION_NEW, asked.clone()).await;
        let recover = refusal.recover.expect("a step");
        let (_, step) = recover
            .split_once("`pohunek project set ")
            .unwrap_or_else(|| panic!("{recover}"));
        let (id, _) = step.split_once(' ').expect("the project");
        let set = json!({"reference": id, "required": false});
        let _: ProjectInfo = call(&mut local, method::PROJECT_SET_SANDBOX, set).await;
        let started: Value = call(&mut local, method::SESSION_NEW, asked).await;
        let _: Value = call(&mut local, method::SESSION_STOP, started["id"].clone()).await;
        let _: Value = call(&mut local, method::SESSION_REMOVE, started["id"].clone()).await;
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

/// Starts a shell for `fields`, which must run on the host, and ends it.
async fn starts(local: &mut Client, fields: Value) {
    let started: Value = call(local, method::SESSION_NEW, plain(&fields)).await;
    assert!(started["sandbox"].is_null(), "{fields}: {started}");
    let _: Value = call(local, method::SESSION_STOP, started["id"].clone()).await;
    let _: Value = call(local, method::SESSION_REMOVE, started["id"].clone()).await;
}

#[tokio::test]
async fn a_waiver_lifts_nothing_of_another_repository() {
    let servers = spawn_servers_over("policy-waiver", Some("")).await;
    let mut local = connect_unix(&servers.socket).await;
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let waived = repository(directory.path(), "waived");
    let strict = repository(directory.path(), "strict");
    commit_policy(&strict, REQUIRED);
    let added: ProjectInfo = call(&mut local, method::PROJECT_ADD, json!({"path": waived})).await;
    let set = json!({"reference": added.id, "required": false});
    let _: ProjectInfo = call(&mut local, method::PROJECT_SET_SANDBOX, set).await;

    for target in [
        json!({"project": added.id, "cwd": strict}),
        json!({"repo": waived, "cwd": strict}),
    ] {
        refuses(&mut local, target, "sandbox_required").await;
    }
    starts(&mut local, json!({"project": added.id, "cwd": waived})).await;

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn a_linked_worktree_git_refuses_is_still_its_repositorys() {
    let servers = spawn_servers_over("policy-refused", Some("")).await;
    let mut local = connect_unix(&servers.socket).await;
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let main = repository(directory.path(), "main");
    let linked = directory.path().join("linked");
    let linked_path = linked.to_str().expect("a UTF-8 path");
    git(
        &main,
        &["worktree", "add", "-q", "-b", "other", linked_path],
    );
    write_policy(&main, REQUIRED);
    // A repository format git does not know: it reads nothing of it.
    git(&main, &["config", "core.repositoryformatversion", "99"]);

    refuses(&mut local, json!({"cwd": linked}), "sandbox_required").await;

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn a_directory_that_cannot_be_listed_starts_a_session() {
    let servers = spawn_servers_over("policy-search", Some("")).await;
    let mut local = connect_unix(&servers.socket).await;
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let searchable = directory.path().join("searchable");
    std::fs::create_dir(&searchable).expect("create a directory");
    let mode = |bits| std::os::unix::fs::PermissionsExt::from_mode(bits);
    std::fs::set_permissions(&searchable, mode(0o311)).expect("forbid listing it");

    starts(&mut local, json!({"cwd": searchable})).await;

    std::fs::set_permissions(&searchable, mode(0o700)).expect("allow listing it");
    write_policy(&searchable, REQUIRED);
    std::fs::set_permissions(&searchable, mode(0o311)).expect("forbid listing it");
    refuses(&mut local, json!({"cwd": searchable}), "sandbox_required").await;

    std::fs::set_permissions(&searchable, mode(0o700)).expect("allow removing it");
    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn a_partial_clone_without_its_origin_starts_a_session() {
    let servers = spawn_servers_over("policy-partial", Some("")).await;
    let mut local = connect_unix(&servers.socket).await;
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let origin = repository(directory.path(), "origin");
    git(&origin, &["config", "uploadpack.allowFilter", "true"]);
    let url = format!("file://{}", origin.display());
    let clone = directory.path().join("clone");
    let cloned = clone.to_str().expect("a UTF-8 path");
    git(
        directory.path(),
        &["clone", "-q", "--filter=tree:0", &url, cloned],
    );
    // A commit of `origin/main` whose tree the clone does not hold.
    std::fs::write(origin.join("later"), "later").expect("write a file");
    git(&origin, &["add", "--all"]);
    git(&origin, &["commit", "-q", "-m", "later"]);
    git(&clone, &["fetch", "-q", "origin"]);
    std::fs::rename(&origin, directory.path().join("gone")).expect("take the origin away");
    // The record names the default branch, whose tree at `origin` is missing.
    let _: ProjectInfo = call(
        &mut local,
        method::PROJECT_ADD,
        json!({"path": clone, "base_branch": "main"}),
    )
    .await;

    starts(&mut local, json!({"cwd": clone})).await;

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn a_required_sandbox_keeps_the_repositorys_hooks_off_the_host() {
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let worktrees = directory.path().join("worktrees");
    let servers = spawn_servers_configured("policy-hooks", Some(""), |config| {
        config.worktree_root = Some(worktrees);
    })
    .await;
    let mut local = connect_unix(&servers.socket).await;
    let absent = directory.path().join("pohunek-sandbox");
    servers
        .registry
        .enable_sandbox(config(directory.path(), absent.clone(), absent));

    let checkout = repository(directory.path(), "hooked");
    let marker = directory.path().join("hook-ran");
    let hooks = checkout.join(".pohunek/hooks");
    std::fs::create_dir_all(&hooks).expect("create the hook directory");
    let script = format!("#!/bin/sh\ntouch '{}'\n", marker.display());
    std::fs::write(hooks.join("pre-remove"), script).expect("write the hook");
    let executable: std::fs::Permissions = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(hooks.join("pre-remove"), executable).expect("make it run");
    git(&checkout, &["add", "--all"]);
    git(&checkout, &["commit", "-q", "-m", "hook"]);
    let project: ProjectInfo =
        call(&mut local, method::PROJECT_ADD, json!({"path": checkout})).await;
    let allowed: Vec<RepoHookScript> =
        pohunek_service_config::repo_hooks::scripts(&checkout, &checkout)
            .into_iter()
            .filter_map(|(event, script)| match script {
                pohunek_service_config::repo_hooks::Script::Ready { sha256, .. } => {
                    Some(RepoHookScript { event, sha256 })
                }
                _ => None,
            })
            .collect();
    let answer = json!({"reference": project.id, "hooks": allowed, "allow": true});
    let _: Value = call(&mut local, method::PROJECT_ANSWER_HOOKS, answer).await;

    let target = plain(&json!({"repo": checkout, "branch": "first"}));
    let free: Value = call(&mut local, method::SESSION_NEW, target).await;
    let _: Value = call(&mut local, method::SESSION_STOP, free["id"].clone()).await;
    let _: Value = call(&mut local, method::SESSION_REMOVE, free["id"].clone()).await;
    assert!(
        marker.exists(),
        "the allowed hook runs without a requirement"
    );
    std::fs::remove_file(&marker).expect("forget the run");

    // A session stored before the requirement.
    let target = plain(&json!({"repo": checkout, "branch": "second"}));
    let earlier: Value = call(&mut local, method::SESSION_NEW, target).await;
    let _: Value = call(&mut local, method::SESSION_STOP, earlier["id"].clone()).await;
    let set = json!({"reference": project.id, "required": true});
    let _: ProjectInfo = call(&mut local, method::PROJECT_SET_SANDBOX, set).await;
    let removed: Value = call(&mut local, method::SESSION_REMOVE, earlier["id"].clone()).await;
    assert!(!marker.exists(), "the repository's hook ran on the host");
    assert!(
        removed.to_string().contains("requires a sandbox"),
        "{removed}"
    );

    drop(local);
    servers.stop().await;
}

/// The command a remedy names between its first backticks, run by the shell.
fn run_named(remedy: &str) {
    let command = remedy.split('`').nth(1).expect("a command to run");
    let completed = std::process::Command::new("sh")
        .args(["-c", command])
        .status()
        .expect("run the remedy");
    assert!(completed.success(), "{remedy}");
}

/// The main `HEAD` counts for a linked worktree also where git names no folder
/// of the main worktree, as with a separate git directory.
#[tokio::test]
async fn a_main_head_requires_a_sandbox_with_a_separate_git_directory() {
    let servers = spawn_servers_over("policy-apart", Some("")).await;
    let mut local = connect_unix(&servers.socket).await;
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let path = |at: &Path| at.to_str().expect("a UTF-8 path").to_owned();

    let apart = directory.path().join("apart");
    let git_dir = directory.path().join("apart.git");
    git(
        directory.path(),
        &[
            "init",
            "-q",
            "-b",
            "main",
            "--separate-git-dir",
            &path(&git_dir),
            &path(&apart),
        ],
    );
    git(&apart, &["commit", "-q", "--allow-empty", "-m", "first"]);
    let linked = directory.path().join("apart-linked");
    git(
        &apart,
        &["worktree", "add", "-q", "-b", "other", &path(&linked)],
    );
    commit_policy(&apart, REQUIRED);
    refuses(&mut local, json!({"cwd": linked}), "sandbox_required").await;

    drop(local);
    servers.stop().await;
}

/// A repository whose worktrees git cannot list is not taken for a bare one.
#[tokio::test]
async fn a_main_head_requires_a_sandbox_when_git_cannot_list_the_worktrees() {
    let servers = spawn_servers_over("policy-unlisted", Some("")).await;
    let mut local = connect_unix(&servers.socket).await;
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let project = repository(directory.path(), "unlisted");
    let linked = directory.path().join("linked");
    let linked_path = linked.to_str().expect("a UTF-8 path");
    git(
        &project,
        &["worktree", "add", "-q", "-b", "other", linked_path],
    );
    commit_policy(&project, REQUIRED);
    // A value `git worktree` refuses, and no other command reads.
    git(&project, &["config", "worktree.guessRemote", "perhaps"]);

    refuses(&mut local, json!({"cwd": linked}), "sandbox_required").await;

    drop(local);
    servers.stop().await;
}

/// In a submodule too, git names the git directory as the main worktree.
#[tokio::test]
async fn a_main_head_requires_a_sandbox_in_a_submodule() {
    let servers = spawn_servers_over("policy-submodule", Some("")).await;
    let mut local = connect_unix(&servers.socket).await;
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let path = |at: &Path| at.to_str().expect("a UTF-8 path").to_owned();

    let library = repository(directory.path(), "library");
    commit_policy(&library, REQUIRED);
    let outer = repository(directory.path(), "outer");
    git(
        &outer,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &path(&library),
            "inner",
        ],
    );
    let linked = directory.path().join("submodule-linked");
    git(
        &outer.join("inner"),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "other",
            &path(&linked),
            "HEAD~1",
        ],
    );
    refuses(&mut local, json!({"cwd": linked}), "sandbox_required").await;

    drop(local);
    servers.stop().await;
}

/// The main `HEAD` of a partial clone can list a policy file whose content was
/// never downloaded: a worktree of a branch without it starts nothing, and the
/// refusal names the fetch and the waiver.
#[tokio::test]
async fn a_main_policy_file_that_is_not_downloaded_is_refused_with_the_fetch() {
    let servers = spawn_servers_over("policy-main-blob", Some("")).await;
    let mut local = connect_unix(&servers.socket).await;
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let origin = repository(directory.path(), "origin");
    git(&origin, &["config", "uploadpack.allowFilter", "true"]);
    commit_policy(&origin, "required = false\n");
    let url = format!("file://{}", origin.display());
    let clone = directory.path().join("clone");
    let cloned = clone.to_str().expect("a UTF-8 path");
    git(
        directory.path(),
        &[
            "clone",
            "-q",
            "--filter=blob:none",
            "--no-checkout",
            &url,
            cloned,
        ],
    );
    let linked = directory.path().join("linked");
    let linked_path = linked.to_str().expect("a UTF-8 path");
    git(
        &clone,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "other",
            linked_path,
            "HEAD~1",
        ],
    );

    let refusal = refused(
        &mut local,
        method::SESSION_NEW,
        plain(&json!({"cwd": linked})),
    )
    .await;
    assert_eq!(refusal.code, "sandbox_required", "{refusal:?}");
    let remedy = refusal.recover.expect("a remedy");
    assert!(
        remedy.contains("show main-worktree/HEAD:.pohunek/sandbox.toml"),
        "{remedy}"
    );
    assert!(remedy.contains("--sandbox off"), "{remedy}");
    assert_no_session(&mut local).await;

    run_named(&remedy);
    starts(&mut local, json!({"cwd": linked})).await;

    drop(local);
    servers.stop().await;
}

/// A main `HEAD` that holds the policy as a link holds no policy that can be
/// read, so a worktree of a branch without it starts nothing.
#[tokio::test]
async fn a_main_policy_that_is_a_link_is_refused() {
    let servers = spawn_servers_over("policy-main-link", Some("")).await;
    let mut local = connect_unix(&servers.socket).await;
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let project = repository(directory.path(), "linking");
    let linked = directory.path().join("linked");
    let linked_path = linked.to_str().expect("a UTF-8 path");
    git(
        &project,
        &["worktree", "add", "-q", "-b", "other", linked_path],
    );
    std::fs::create_dir(project.join(".pohunek")).expect("create .pohunek");
    // Git stores a link as its target, which here reads as a policy that
    // requires nothing.
    std::os::unix::fs::symlink("required = false", project.join(".pohunek/sandbox.toml"))
        .expect("make a link");
    git(&project, &["add", "--all"]);
    git(&project, &["commit", "-q", "-m", "a link"]);

    refuses(&mut local, json!({"cwd": linked}), "sandbox_required").await;

    drop(local);
    servers.stop().await;
}

/// A worktree of a bare repository is judged by what it holds: the repository
/// has nothing checked out, whatever its `HEAD` lacks and however git is set.
#[tokio::test]
async fn a_worktree_of_a_bare_repository_starts_whatever_the_repository_lacks() {
    if !in_own_process() {
        return;
    }
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let settings = directory.path().join("gitconfig");
    std::fs::write(&settings, "").expect("write the settings");
    let mut environment = ProcessEnv::lock();
    environment.set("GIT_CONFIG_GLOBAL", &settings);
    let servers = spawn_servers_over("policy-bare", Some("")).await;
    let mut local = connect_unix(&servers.socket).await;

    let origin = repository(directory.path(), "origin");
    git(&origin, &["config", "uploadpack.allowFilter", "true"]);
    git(&origin, &["checkout", "-q", "-b", "other"]);
    std::fs::write(origin.join("other"), "other").expect("write a file");
    git(&origin, &["add", "--all"]);
    git(&origin, &["commit", "-q", "-m", "other"]);
    git(&origin, &["checkout", "-q", "main"]);
    std::fs::write(origin.join("main"), "main").expect("write a file");
    git(&origin, &["add", "--all"]);
    git(&origin, &["commit", "-q", "-m", "main"]);
    let url = format!("file://{}", origin.display());
    let bare = directory.path().join("bare.git");
    let cloned = bare.to_str().expect("a UTF-8 path");
    git(
        directory.path(),
        &["clone", "-q", "--bare", "--filter=tree:0", &url, cloned],
    );
    let worktree = directory.path().join("worktree");
    let added = worktree.to_str().expect("a UTF-8 path");
    git(&bare, &["worktree", "add", "-q", added, "other"]);
    std::fs::rename(&origin, directory.path().join("gone")).expect("take the origin away");

    starts(&mut local, json!({"cwd": worktree})).await;
    std::fs::write(&settings, "[safe]\n\tbareRepository = explicit\n").expect("set the setting");
    starts(&mut local, json!({"cwd": worktree})).await;

    drop(local);
    servers.stop().await;
}

/// A policy file a partial clone never downloaded may require a sandbox, so
/// nothing starts; the refusal names the command that fetches it.
#[tokio::test]
async fn a_policy_file_that_is_not_downloaded_is_refused_with_the_fetch() {
    let servers = spawn_servers_over("policy-blob", Some("")).await;
    let mut local = connect_unix(&servers.socket).await;
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let origin = repository(directory.path(), "origin");
    git(&origin, &["config", "uploadpack.allowFilter", "true"]);
    commit_policy(&origin, "required = false\n");
    let url = format!("file://{}", origin.display());
    let clone = directory.path().join("clone");
    let cloned = clone.to_str().expect("a UTF-8 path");
    git(
        directory.path(),
        &[
            "clone",
            "-q",
            "--filter=blob:none",
            "--sparse",
            &url,
            cloned,
        ],
    );

    let refusal = refused(
        &mut local,
        method::SESSION_NEW,
        plain(&json!({"cwd": clone})),
    )
    .await;
    assert_eq!(refusal.code, "sandbox_required", "{refusal:?}");
    let remedy = refusal.recover.expect("a remedy");
    assert!(
        remedy.contains("show HEAD:.pohunek/sandbox.toml"),
        "{remedy}"
    );
    assert!(remedy.contains("--sandbox off"), "{remedy}");
    assert_no_session(&mut local).await;

    run_named(&remedy);
    starts(&mut local, json!({"cwd": clone})).await;

    drop(local);
    servers.stop().await;
}

/// A directory that is no repository and holds the file, as an unpacked archive
/// of one that commits it, is refused with a command that settles it.
#[tokio::test]
async fn a_policy_file_outside_any_repository_is_refused_with_its_removal() {
    let servers = spawn_servers_over("policy-loose", Some("")).await;
    let mut local = connect_unix(&servers.socket).await;
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let unpacked = directory.path().join("unpacked archive");
    write_policy(&unpacked, REQUIRED);

    let refusal = refused(
        &mut local,
        method::SESSION_NEW,
        plain(&json!({"cwd": unpacked})),
    )
    .await;
    assert_eq!(refusal.code, "sandbox_required", "{refusal:?}");
    let remedy = refusal.recover.expect("a remedy");
    assert!(remedy.contains("git init"), "{remedy}");
    assert!(!remedy.contains("status"), "{remedy}");
    assert_no_session(&mut local).await;

    run_named(&remedy);
    starts(&mut local, json!({"cwd": unpacked})).await;

    drop(local);
    servers.stop().await;
}

/// Finds the real `git` executable on `PATH`.
fn find_git() -> PathBuf {
    let path = std::env::var_os("PATH").expect("PATH is set");
    std::env::split_paths(&path)
        .map(|dir| dir.join("git"))
        .find(|candidate| candidate.is_file())
        .expect("git exists on PATH")
}

/// Writes a `git` wrapper script that logs every invocation's arguments to
/// `log` before execing `real_git`, and returns its bin directory.
fn install_git_logger(root: &Path, real_git: &Path, log: &Path) -> PathBuf {
    let bin = root.join("git-shim");
    std::fs::create_dir(&bin).expect("create shim dir");
    let shim = bin.join("git");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
        log.display(),
        real_git.display()
    );
    std::fs::write(&shim, script).expect("write git shim");
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&shim, mode).expect("chmod git shim");
    bin
}

fn count_git(log: &Path, needle: &str) -> (usize, String) {
    let calls = std::fs::read_to_string(log).expect("read git log");
    let count = calls.lines().filter(|line| line.contains(needle)).count();
    (count, calls)
}

async fn setup_hooked_repo(local: &mut Client, root: &Path) -> PathBuf {
    let checkout = repository(root, "batched");
    let hooks = checkout.join(".pohunek/hooks");
    std::fs::create_dir_all(&hooks).expect("create hooks dir");
    let executable: std::fs::Permissions = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    for event in ["pre-create", "post-create"] {
        let script = hooks.join(event);
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").expect("write hook");
        std::fs::set_permissions(&script, executable.clone()).expect("chmod hook");
    }
    git(&checkout, &["add", "--all"]);
    git(&checkout, &["commit", "-q", "-m", "hooks"]);
    let project: ProjectInfo = call(
        local,
        method::PROJECT_ADD,
        json!({"path": checkout, "base_branch": "main"}),
    )
    .await;
    let allowed: Vec<RepoHookScript> =
        pohunek_service_config::repo_hooks::scripts(&checkout, &checkout)
            .into_iter()
            .filter_map(|(event, script)| match script {
                pohunek_service_config::repo_hooks::Script::Ready { sha256, .. } => {
                    Some(RepoHookScript { event, sha256 })
                }
                _ => None,
            })
            .collect();
    let answer = json!({"reference": project.id, "hooks": allowed, "allow": true});
    let _: Value = call(local, method::PROJECT_ANSWER_HOOKS, answer).await;
    checkout
}

/// Verifies that `session.new` batches `sandbox_policy` git reads: commits
/// sharing one OID are checked once, detection uses combined `rev-parse`, and
/// a `cwd` matching `--repo` is not checked twice.
#[tokio::test]
async fn session_new_batches_sandbox_policy_git_reads() {
    if !in_own_process() {
        return;
    }
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let real_git = find_git();
    let log = directory.path().join("git.log");
    let shim_dir = install_git_logger(directory.path(), &real_git, &log);
    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let mut new_path = std::ffi::OsString::from(&shim_dir);
    new_path.push(":");
    new_path.push(&old_path);
    let mut environment = ProcessEnv::lock();
    environment.set("PATH", &new_path);

    let worktrees = directory.path().join("worktrees");
    let servers = spawn_servers_configured("policy-batch", Some(""), |config| {
        config.worktree_root = Some(worktrees);
    })
    .await;
    let mut local = connect_unix(&servers.socket).await;
    let checkout = setup_hooked_repo(&mut local, directory.path()).await;

    // Scenario 1: worktree create with repo hooks and matching base/default branch.
    std::fs::write(&log, "").expect("reset git log");
    let started: Value = call(
        &mut local,
        method::SESSION_NEW,
        plain(&json!({"repo": checkout, "branch": "feature", "base_branch": "main"})),
    )
    .await;
    let (ls_tree, calls) = count_git(&log, "--no-replace-objects ls-tree");
    let (cat_file, _) = count_git(&log, "--no-replace-objects cat-file");
    let (rev_parse, _) = count_git(&log, "rev-parse");
    assert!(
        ls_tree <= 5,
        "expected batched policy ls-tree calls (<= 5), got {ls_tree}:\n{calls}"
    );
    assert!(
        cat_file <= 5,
        "expected batched policy cat-file calls (<= 5), got {cat_file}:\n{calls}"
    );
    assert!(
        rev_parse <= 10,
        "expected combined rev-parse calls (<= 10), got {rev_parse}:\n{calls}"
    );
    let id = started["id"].clone();
    let _: Value = call(&mut local, method::SESSION_STOP, id.clone()).await;
    let _: Value = call(&mut local, method::SESSION_REMOVE, id).await;

    // Scenario 2: no branch, cwd == repo (must not run a duplicate `beside` check).
    std::fs::write(&log, "").expect("reset git log");
    let started: Value = call(
        &mut local,
        method::SESSION_NEW,
        plain(&json!({"repo": checkout, "cwd": checkout})),
    )
    .await;
    let (ls_tree, calls) = count_git(&log, "--no-replace-objects ls-tree");
    let (cat_file, _) = count_git(&log, "--no-replace-objects cat-file");
    assert!(
        ls_tree <= 2,
        "expected no duplicate beside ls-tree (<= 2), got {ls_tree}:\n{calls}"
    );
    assert!(
        cat_file <= 2,
        "expected no duplicate beside cat-file (<= 2), got {cat_file}:\n{calls}"
    );
    let id = started["id"].clone();
    let _: Value = call(&mut local, method::SESSION_STOP, id.clone()).await;
    let _: Value = call(&mut local, method::SESSION_REMOVE, id).await;

    drop(local);
    servers.stop().await;
}
