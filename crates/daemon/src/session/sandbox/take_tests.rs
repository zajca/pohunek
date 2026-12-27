use std::path::Path;

use super::*;

use protocol::{SandboxAttestation, SandboxKind, SandboxNetwork, SandboxProvider};

/// Runs git in `dir` with a fixed identity and without the host's global or
/// system configuration, so no host configuration leaks in.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = pohunek_test_support::git::command()
        .current_dir(dir)
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .expect("git spawns");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Whether `ancestor` is an ancestor of `tip` in `dir`.
fn is_ancestor(dir: &Path, ancestor: &str, tip: &str) -> bool {
    let out = pohunek_test_support::git::command()
        .current_dir(dir)
        .args(["merge-base", "--is-ancestor", ancestor, tip])
        .output()
        .expect("git spawns");
    match out.status.code() {
        Some(0) => true,
        Some(1) => false,
        _ => panic!(
            "git merge-base failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ),
    }
}

fn commit(dir: &Path, file: &str, body: &str, message: &str) -> String {
    std::fs::write(dir.join(file), body).expect("fixture file is written");
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

#[test]
fn k1_replaces_the_snapshot_branch_with_the_commit() {
    let tmp = pohunek_test_support::tempdir().expect("temp dir");
    let owner = tmp.path().join("owner");
    let results = tmp.path().join("results");
    std::fs::create_dir_all(&owner).expect("owner dir");

    // owner: one commit `base` on main.
    git(&owner, &["init", "-q", "-b", "main"]);
    let base = commit(&owner, "base.txt", "base\n", "base");

    // results: clone of owner, commit C, then snapshot S on top of C.
    git(
        tmp.path(),
        &[
            "clone",
            "-q",
            owner.to_str().expect("utf-8 path"),
            results.to_str().expect("utf-8 path"),
        ],
    );
    let c = commit(&results, "a.txt", "a\n", "C");
    let s = commit(&results, "loose.txt", "loose\n", "S");
    git(&results, &["update-ref", SNAPSHOT_REF, &s]);

    // An earlier take fetched S as the branch `sandbox/test`.
    git(
        &owner,
        &[
            "fetch",
            "-q",
            results.to_str().expect("utf-8 path"),
            &format!("{s}:refs/heads/sandbox/test"),
        ],
    );

    // results moves off the snapshot to T; the last export has no uncommitted
    // files.
    git(&results, &["reset", "--hard", "-q", &c]);
    let t = commit(&results, "b.txt", "b\n", "T");
    assert!(
        !is_ancestor(&results, &s, &t),
        "T diverges from the snapshot S"
    );
    let git_dir = results.join(".git");
    git(&results, &["update-ref", RESULT_REF, &t]);
    git(&results, &["update-ref", "-d", SNAPSHOT_REF]);

    let search = crate::runtime::SearchPath::process();
    let take = Take {
        scope: GitScope::new(RepoHookLayer::Skip, &search),
        repository: owner.clone(),
        results: ResultRepository {
            git: crate::git::executable(&search).expect("git resolves"),
            directory: git_dir,
        },
        session: SessionId("s-test".into()),
        branch: "sandbox/test".to_owned(),
        sandbox: SessionSandbox {
            provider: SandboxProvider::Firecracker,
            kind: SandboxKind::Vm,
            network: SandboxNetwork::Public,
            attestation: SandboxAttestation::Channel,
            login: None,
            login_use: None,
            image: "0".repeat(64),
            base_commit: base,
            branch: "sandbox/test".to_owned(),
            result: Some(SandboxResult {
                commit: t.clone(),
                commits_failure: None,
                snapshot_state: SandboxSnapshotState::Clean,
                snapshot: None,
                snapshot_failure: None,
                exported_at: "2026-01-01T00:00:00Z".to_owned(),
                left_out: Vec::new(),
                left_out_omitted: 0,
            }),
            fully_exported: true,
            only_memory_left: false,
            taken: Some(SandboxTaken {
                commit: c,
                snapshot: Some(s.clone()),
            }),
            refused: Vec::new(),
        },
        live: false,
    };

    let (result, taken) = take
        .run(&SandboxTakeParams {
            session_id: SessionId("s-test".into()),
            branch: None,
            uncommitted: false,
            accept_auto_run_files: true,
            preview: false,
            expected: None,
        })
        .expect("take runs");

    assert_eq!(result.outcome, SandboxTakeOutcome::Replaced);
    assert_eq!(git(&owner, &["rev-parse", "refs/heads/sandbox/test"]), t);
    assert_eq!(
        result
            .state
            .as_ref()
            .and_then(|state| state.branch_at.as_deref()),
        Some(s.as_str())
    );
    assert!(result.notes.iter().any(|note| note.contains(&s)));
    assert_eq!(taken.expect("take records").snapshot, None);
    assert!(!is_ancestor(&owner, &s, &t), "the branch holds T, not S");
}

/// An owner repository with one `base` commit and a clone of it to write the
/// guest's commits in.
fn repo_pair(tmp: &Path) -> (std::path::PathBuf, std::path::PathBuf, String) {
    let owner = tmp.join("owner");
    let results = tmp.join("results");
    std::fs::create_dir_all(&owner).expect("owner dir");
    git(&owner, &["init", "-q", "-b", "main"]);
    let base = commit(&owner, "base.txt", "base\n", "base");
    git(
        tmp,
        &[
            "clone",
            "-q",
            owner.to_str().expect("utf-8 path"),
            results.to_str().expect("utf-8 path"),
        ],
    );
    (owner, results, base)
}

fn result(
    commit: &str,
    snapshot: Option<&str>,
    snapshot_state: SandboxSnapshotState,
) -> SandboxResult {
    SandboxResult {
        commit: commit.to_owned(),
        commits_failure: None,
        snapshot_state,
        snapshot: snapshot.map(str::to_owned),
        snapshot_failure: None,
        exported_at: "2026-01-01T00:00:00Z".to_owned(),
        left_out: Vec::new(),
        left_out_omitted: 0,
    }
}

fn params(uncommitted: bool) -> SandboxTakeParams {
    SandboxTakeParams {
        session_id: SessionId("s-test".into()),
        branch: None,
        uncommitted,
        accept_auto_run_files: true,
        preview: false,
        expected: None,
    }
}

/// A take against `owner` with `results` as its result repository.
fn take_of(
    owner: &Path,
    results: &Path,
    base: &str,
    result: SandboxResult,
    taken: Option<SandboxTaken>,
) -> Take {
    let search = crate::runtime::SearchPath::process();
    Take {
        scope: GitScope::new(RepoHookLayer::Skip, &search),
        repository: owner.to_path_buf(),
        results: ResultRepository {
            git: crate::git::executable(&search).expect("git resolves"),
            directory: results.join(".git"),
        },
        session: SessionId("s-test".into()),
        branch: "sandbox/test".to_owned(),
        sandbox: SessionSandbox {
            provider: SandboxProvider::Firecracker,
            kind: SandboxKind::Vm,
            network: SandboxNetwork::Public,
            attestation: SandboxAttestation::Channel,
            login: None,
            login_use: None,
            image: "0".repeat(64),
            base_commit: base.to_owned(),
            branch: "sandbox/test".to_owned(),
            result: Some(result),
            fully_exported: true,
            only_memory_left: false,
            taken,
            refused: Vec::new(),
        },
        live: false,
    }
}

#[test]
fn k2_replaces_the_snapshot_branch_with_a_new_snapshot() {
    let tmp = pohunek_test_support::tempdir().expect("temp dir");
    let (owner, results, base) = repo_pair(tmp.path());

    let c = commit(&results, "a.txt", "a\n", "C");
    let s = commit(&results, "loose.txt", "loose\n", "S");
    git(&results, &["update-ref", SNAPSHOT_REF, &s]);
    git(
        &owner,
        &[
            "fetch",
            "-q",
            results.to_str().expect("utf-8 path"),
            &format!("{s}:refs/heads/sandbox/test"),
        ],
    );

    // results moves off the earlier snapshot to T, with a new snapshot S2.
    git(&results, &["reset", "--hard", "-q", &c]);
    let t = commit(&results, "b.txt", "b\n", "T");
    let s2 = commit(&results, "loose2.txt", "loose2\n", "S2");
    assert!(
        !is_ancestor(&results, &s, &t),
        "T diverges from the snapshot S"
    );
    git(&results, &["update-ref", RESULT_REF, &t]);
    git(&results, &["update-ref", SNAPSHOT_REF, &s2]);

    let take = take_of(
        &owner,
        &results,
        &base,
        result(&t, Some(&s2), SandboxSnapshotState::Taken),
        Some(SandboxTaken {
            commit: c,
            snapshot: Some(s.clone()),
        }),
    );

    let (result, taken) = take
        .run(&params(true))
        .expect("the snapshot branch is replaced");

    assert_eq!(result.outcome, SandboxTakeOutcome::Replaced);
    assert_eq!(git(&owner, &["rev-parse", "refs/heads/sandbox/test"]), s2);
    assert_eq!(
        result
            .state
            .as_ref()
            .and_then(|state| state.branch_at.as_deref()),
        Some(s.as_str())
    );
    assert!(result.notes.iter().any(|note| note.contains(&s)));
    assert_eq!(
        taken,
        Some(SandboxTaken {
            commit: t,
            snapshot: Some(s2),
        })
    );
}

#[test]
fn k3_refuses_when_owner_committed_on_top_of_snapshot() {
    let tmp = pohunek_test_support::tempdir().expect("temp dir");
    let (owner, results, base) = repo_pair(tmp.path());

    let c = commit(&results, "a.txt", "a\n", "C");
    let s = commit(&results, "loose.txt", "loose\n", "S");
    git(&results, &["update-ref", SNAPSHOT_REF, &s]);
    git(
        &owner,
        &[
            "fetch",
            "-q",
            results.to_str().expect("utf-8 path"),
            &format!("{s}:refs/heads/sandbox/test"),
        ],
    );

    // The owner commits O on top of the snapshot branch, then returns to main.
    git(&owner, &["checkout", "-q", "sandbox/test"]);
    let o = commit(&owner, "owner.txt", "owner\n", "O");
    git(&owner, &["checkout", "-q", "main"]);

    // results advances from C to T; the last export has no uncommitted files.
    let t = commit(&results, "b.txt", "b\n", "T");
    git(&results, &["update-ref", RESULT_REF, &t]);
    git(&results, &["update-ref", "-d", SNAPSHOT_REF]);

    let take = take_of(
        &owner,
        &results,
        &base,
        result(&t, None, SandboxSnapshotState::Clean),
        Some(SandboxTaken {
            commit: c,
            snapshot: Some(s),
        }),
    );

    let err = take.run(&params(false)).expect_err("the branch diverged");

    assert_eq!(err.code, SANDBOX_BRANCH_DIVERGED_CODE);
    assert_eq!(git(&owner, &["rev-parse", "refs/heads/sandbox/test"]), o);
}

#[test]
fn k4_refuses_when_guest_rewrote_earlier_taken_commit() {
    let tmp = pohunek_test_support::tempdir().expect("temp dir");
    let (owner, results, base) = repo_pair(tmp.path());

    let c = commit(&results, "a.txt", "a\n", "C");
    let s = commit(&results, "loose.txt", "loose\n", "S");
    git(&results, &["update-ref", SNAPSHOT_REF, &s]);
    git(
        &owner,
        &[
            "fetch",
            "-q",
            results.to_str().expect("utf-8 path"),
            &format!("{s}:refs/heads/sandbox/test"),
        ],
    );

    // results rewrites history from base: T does not build on C.
    git(&results, &["reset", "--hard", "-q", &base]);
    let t = commit(&results, "rewritten.txt", "rewritten\n", "T");
    git(&results, &["update-ref", RESULT_REF, &t]);
    git(&results, &["update-ref", "-d", SNAPSHOT_REF]);

    let take = take_of(
        &owner,
        &results,
        &base,
        result(&t, None, SandboxSnapshotState::Clean),
        Some(SandboxTaken {
            commit: c,
            snapshot: Some(s.clone()),
        }),
    );

    let err = take.run(&params(false)).expect_err("the branch diverged");

    assert_eq!(err.code, SANDBOX_BRANCH_DIVERGED_CODE);
    assert_eq!(git(&owner, &["rev-parse", "refs/heads/sandbox/test"]), s);
}

#[test]
fn k5_refuses_when_branch_is_held_by_worktree_bisect_or_update_refs() {
    let tmp = pohunek_test_support::tempdir().expect("temp dir");
    let (owner, results, base) = repo_pair(tmp.path());

    let c = commit(&results, "a.txt", "a\n", "C");
    let s = commit(&results, "loose.txt", "loose\n", "S");
    git(&results, &["update-ref", SNAPSHOT_REF, &s]);
    git(
        &owner,
        &[
            "fetch",
            "-q",
            results.to_str().expect("utf-8 path"),
            &format!("{s}:refs/heads/sandbox/test"),
        ],
    );
    let t = commit(&results, "b.txt", "b\n", "T");
    git(&results, &["update-ref", RESULT_REF, &t]);
    git(&results, &["update-ref", "-d", SNAPSHOT_REF]);

    let held = || {
        let take = take_of(
            &owner,
            &results,
            &base,
            result(&t, None, SandboxSnapshotState::Clean),
            Some(SandboxTaken {
                commit: c.clone(),
                snapshot: Some(s.clone()),
            }),
        );
        take.run(&params(false)).expect_err("the branch is held")
    };

    // (a) checked out in a linked worktree.
    let worktree = tmp.path().join("worktree");
    git(
        &owner,
        &[
            "worktree",
            "add",
            "-q",
            worktree.to_str().expect("utf-8 path"),
            "sandbox/test",
        ],
    );
    assert_eq!(held().code, SANDBOX_BRANCH_CHECKED_OUT_CODE);
    git(
        &owner,
        &[
            "worktree",
            "remove",
            "--force",
            worktree.to_str().expect("utf-8 path"),
        ],
    );

    // (b) an in-progress bisect that started on the branch.
    let git_dir = owner.join(".git");
    std::fs::write(git_dir.join("BISECT_LOG"), "git bisect start\n")
        .expect("the bisect log is written");
    std::fs::write(git_dir.join("BISECT_START"), "sandbox/test\n")
        .expect("the bisect start is written");
    assert_eq!(held().code, SANDBOX_BRANCH_CHECKED_OUT_CODE);
    std::fs::remove_file(git_dir.join("BISECT_LOG")).expect("the bisect log is removed");
    std::fs::remove_file(git_dir.join("BISECT_START")).expect("the bisect start is removed");

    // (c) an in-progress rebase that lists the branch to update.
    let rebase = git_dir.join("rebase-merge");
    std::fs::create_dir_all(&rebase).expect("the rebase state is created");
    std::fs::write(rebase.join("update-refs"), "refs/heads/sandbox/test\n")
        .expect("the rebase update-refs is written");
    assert_eq!(held().code, SANDBOX_BRANCH_CHECKED_OUT_CODE);
    std::fs::remove_dir_all(&rebase).expect("the rebase state is removed");
}

/// The repository pair of K1: a `base` commit on `main`, a commit `C` and a
/// snapshot `S` on top of it in the result repository, `S` fetched to
/// `refs/heads/sandbox/test`, and the result repository back at `C` so that a
/// later commit `T` diverges from `S`.
fn taken_pair(
    tmp: &Path,
) -> (
    std::path::PathBuf,
    std::path::PathBuf,
    String,
    String,
    String,
) {
    let (owner, results, base) = repo_pair(tmp);
    let c = commit(&results, "a.txt", "a\n", "C");
    let s = commit(&results, "loose.txt", "loose\n", "S");
    git(&results, &["update-ref", SNAPSHOT_REF, &s]);
    git(
        &owner,
        &[
            "fetch",
            "-q",
            results.to_str().expect("utf-8 path"),
            &format!("{s}:refs/heads/sandbox/test"),
        ],
    );
    git(&results, &["reset", "--hard", "-q", &c]);
    (owner, results, base, c, s)
}

/// Commits `T` in `results`, off the snapshot `S`, and asserts that `T`
/// diverges from `S` rather than fast-forwarding on top of it.
fn commit_diverging(results: &Path, s: &str) -> String {
    let t = commit(results, "b.txt", "b\n", "T");
    assert!(
        !is_ancestor(results, s, &t),
        "T diverges from the snapshot S"
    );
    t
}

#[test]
fn k6_refuses_when_branch_moves_between_check_and_write() {
    let tmp = pohunek_test_support::tempdir().expect("temp dir");
    let (owner, results, base, c, s) = taken_pair(tmp.path());

    // results moves off the snapshot to T; the last export has no uncommitted
    // files.
    let t = commit_diverging(&results, &s);
    git(&results, &["update-ref", RESULT_REF, &t]);
    git(&results, &["update-ref", "-d", SNAPSHOT_REF]);

    // The owner moves the branch to O after the check would have seen S.
    git(&owner, &["checkout", "-q", "sandbox/test"]);
    let o = commit(&owner, "owner.txt", "owner\n", "O");
    git(&owner, &["checkout", "-q", "main"]);

    let take = take_of(
        &owner,
        &results,
        &base,
        result(&t, None, SandboxSnapshotState::Clean),
        Some(SandboxTaken {
            commit: c,
            snapshot: Some(s.clone()),
        }),
    );

    // The write names S as the old tip, which no longer matches.
    let err = take
        .replace_tip(&s, &t, false)
        .expect_err("the branch moved before the write");

    assert_eq!(err.code, SANDBOX_RESULT_CHANGED_CODE);
    assert_eq!(git(&owner, &["rev-parse", "refs/heads/sandbox/test"]), o);
}

#[test]
fn k7_replaces_without_uncommitted_when_loose_files_remain_and_notes_flag() {
    let tmp = pohunek_test_support::tempdir().expect("temp dir");
    let (owner, results, base) = repo_pair(tmp.path());

    let c = commit(&results, "a.txt", "a\n", "C");
    let s = commit(&results, "loose.txt", "loose\n", "S");
    git(&results, &["update-ref", SNAPSHOT_REF, &s]);
    git(
        &owner,
        &[
            "fetch",
            "-q",
            results.to_str().expect("utf-8 path"),
            &format!("{s}:refs/heads/sandbox/test"),
        ],
    );

    // The guest moves off C, commits T there, and still has loose files,
    // snapshot S2.
    git(&results, &["reset", "--hard", "-q", &c]);
    let t = commit(&results, "b.txt", "b\n", "T");
    assert!(
        !is_ancestor(&results, &s, &t),
        "T diverges from the snapshot S"
    );
    let s2 = commit(&results, "loose2.txt", "loose2\n", "S2");
    git(&results, &["update-ref", RESULT_REF, &t]);
    git(&results, &["update-ref", SNAPSHOT_REF, &s2]);

    let take = take_of(
        &owner,
        &results,
        &base,
        result(&t, Some(&s2), SandboxSnapshotState::Taken),
        Some(SandboxTaken {
            commit: c,
            snapshot: Some(s.clone()),
        }),
    );

    let (result, taken) = take
        .run(&params(false))
        .expect("the branch is replaced with the commit");

    assert_eq!(result.outcome, SandboxTakeOutcome::Replaced);
    assert_eq!(git(&owner, &["rev-parse", "refs/heads/sandbox/test"]), t);
    let files = git(
        &owner,
        &["ls-tree", "--name-only", "refs/heads/sandbox/test"],
    );
    assert!(
        !files.lines().any(|name| name == "loose.txt"),
        "the loose file of the snapshot is not in the branch: {files:?}"
    );
    assert!(
        files.lines().any(|name| name == "b.txt"),
        "the commit T is in the branch: {files:?}"
    );
    assert!(
        result
            .notes
            .iter()
            .any(|note| note.contains(&s) && note.contains("--uncommitted")),
        "{:?}",
        result.notes
    );
    assert_eq!(
        taken,
        Some(SandboxTaken {
            commit: t,
            snapshot: None,
        })
    );
}

#[test]
fn k8_refuses_first_branch_after_later_take_to_second_branch() {
    let tmp = pohunek_test_support::tempdir().expect("temp dir");
    let (owner, results, base) = repo_pair(tmp.path());

    // First take --uncommitted writes snapshot S1 to sandbox/first.
    let c1 = commit(&results, "a.txt", "a\n", "C1");
    let s1 = commit(&results, "loose.txt", "loose\n", "S1");
    git(
        &owner,
        &[
            "fetch",
            "-q",
            results.to_str().expect("utf-8 path"),
            &format!("{s1}:refs/heads/sandbox/first"),
        ],
    );

    // A later take --uncommitted writes snapshot S2 to sandbox/second.
    git(&results, &["reset", "--hard", "-q", &c1]);
    let t = commit(&results, "b.txt", "b\n", "T");
    let s2 = commit(&results, "loose2.txt", "loose2\n", "S2");
    git(&results, &["update-ref", RESULT_REF, &t]);
    git(&results, &["update-ref", SNAPSHOT_REF, &s2]);
    git(
        &owner,
        &[
            "fetch",
            "-q",
            results.to_str().expect("utf-8 path"),
            &format!("{s2}:refs/heads/sandbox/second"),
        ],
    );

    let mut take = take_of(
        &owner,
        &results,
        &base,
        result(&t, Some(&s2), SandboxSnapshotState::Taken),
        Some(SandboxTaken {
            commit: t,
            snapshot: Some(s2),
        }),
    );
    take.branch = "sandbox/first".to_owned();

    // The record holds one take and no branch name, so the first branch is
    // no longer the snapshot recorded.
    let err = take
        .run(&params(true))
        .expect_err("the first branch diverged");

    assert_eq!(err.code, SANDBOX_BRANCH_DIVERGED_CODE);
    assert_eq!(git(&owner, &["rev-parse", "refs/heads/sandbox/first"]), s1);
}

#[test]
fn k9_succeeds_with_note_when_recording_taken_fails() {
    let tmp = pohunek_test_support::tempdir().expect("temp dir");
    let (owner, results, base, c, s) = taken_pair(tmp.path());

    let t = commit_diverging(&results, &s);
    git(&results, &["update-ref", RESULT_REF, &t]);
    git(&results, &["update-ref", "-d", SNAPSHOT_REF]);

    let take = take_of(
        &owner,
        &results,
        &base,
        result(&t, None, SandboxSnapshotState::Clean),
        Some(SandboxTaken {
            commit: c,
            snapshot: Some(s),
        }),
    );

    let (mut result, taken) = take.run(&params(false)).expect("the branch is written");
    assert!(taken.is_some());

    apply_record_taken(
        &mut result,
        Err(runtime_error("sandbox_take_failed", "store read-only")),
    );

    assert_eq!(result.outcome, SandboxTakeOutcome::Replaced);
    assert!(
        result
            .notes
            .iter()
            .any(|note| note.contains("not recorded") && note.contains("store read-only")),
        "{:?}",
        result.notes
    );
}

#[test]
fn k10_never_runs_owner_hooks_including_reference_transaction() {
    use std::os::unix::fs::PermissionsExt as _;

    let tmp = pohunek_test_support::tempdir().expect("temp dir");
    let (owner, results, base, c, s) = taken_pair(tmp.path());

    let t = commit_diverging(&results, &s);
    git(&results, &["update-ref", RESULT_REF, &t]);
    git(&results, &["update-ref", "-d", SNAPSHOT_REF]);

    // A hook of the owner would leave a mark and refuse the update.
    let mark = owner.join("hook-ran");
    let hook = owner.join(".git/hooks/reference-transaction");
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\ntouch '{}'\nexit 1\n",
            mark.to_str().expect("utf-8 path")
        ),
    )
    .expect("the hook is written");
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))
        .expect("the hook is executable");

    let take = take_of(
        &owner,
        &results,
        &base,
        result(&t, None, SandboxSnapshotState::Clean),
        Some(SandboxTaken {
            commit: c,
            snapshot: Some(s),
        }),
    );

    let (result, _) = take.run(&params(false)).expect("the branch is replaced");

    assert_eq!(result.outcome, SandboxTakeOutcome::Replaced);
    assert_eq!(git(&owner, &["rev-parse", "refs/heads/sandbox/test"]), t);
    assert!(!mark.exists(), "a hook of the owner ran");
}

/// A `git` that runs every command under `safe.bareRepository=explicit`, which
/// opens a bare repository only where it is named as one.
fn git_that_names_bare_repositories(directory: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let git = crate::agent::trusted_program("git", &crate::runtime::SearchPath::process())
        .expect("git resolves");
    std::fs::create_dir_all(directory).expect("the wrapper directory");
    let wrapper = directory.join("git");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexec {} -c safe.bareRepository=explicit \"$@\"\n",
            git.display()
        ),
    )
    .expect("the wrapper is written");
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))
        .expect("the wrapper is executable");
    wrapper
}

/// An owner repository that is bare, and a clone of it to write the guest's
/// commits in.
fn bare_repo_pair(tmp: &Path) -> (std::path::PathBuf, std::path::PathBuf, String) {
    let source = tmp.join("source");
    let owner = tmp.join("owner.git");
    let results = tmp.join("results");
    std::fs::create_dir_all(&source).expect("source dir");
    git(&source, &["init", "-q", "-b", "main"]);
    let base = commit(&source, "base.txt", "base\n", "base");
    git(
        tmp,
        &[
            "clone",
            "-q",
            "--bare",
            source.to_str().expect("utf-8 path"),
            owner.to_str().expect("utf-8 path"),
        ],
    );
    git(
        tmp,
        &[
            "clone",
            "-q",
            owner.to_str().expect("utf-8 path"),
            results.to_str().expect("utf-8 path"),
        ],
    );
    (owner, results, base)
}

/// A take of a bare owner repository succeeds where git opens a bare repository
/// only when it is named as one, so `branch_holder` runs under the same rule.
#[test]
fn k12_takes_into_a_bare_owner_that_git_opens_only_when_named() {
    let tmp = pohunek_test_support::tempdir().expect("temp dir");
    let (owner, results, base) = bare_repo_pair(tmp.path());

    let c = commit(&results, "a.txt", "a\n", "C");
    let s = commit(&results, "loose.txt", "loose\n", "S");
    git(&results, &["update-ref", SNAPSHOT_REF, &s]);
    git(
        &owner,
        &[
            "fetch",
            "-q",
            results.to_str().expect("utf-8 path"),
            &format!("{s}:refs/heads/sandbox/test"),
        ],
    );
    git(&results, &["reset", "--hard", "-q", &c]);
    let t = commit(&results, "b.txt", "b\n", "T");
    assert!(
        !is_ancestor(&results, &s, &t),
        "T diverges from the snapshot S"
    );
    git(&results, &["update-ref", RESULT_REF, &t]);
    git(&results, &["update-ref", "-d", SNAPSHOT_REF]);

    let wrapper = git_that_names_bare_repositories(&tmp.path().join("bin"));
    // The control: the setting is effective, so a bare repository that is not
    // named as one is not opened.
    let unnamed = std::process::Command::new(&wrapper)
        .arg("-C")
        .arg(&owner)
        .args(["worktree", "list"])
        .output()
        .expect("run the wrapper git");
    assert!(
        !unnamed.status.success(),
        "the setting is not in effect: {}",
        String::from_utf8_lossy(&unnamed.stderr)
    );

    let directory = wrapper.parent().expect("the wrapper directory");
    let search = crate::runtime::SearchPath::new(
        Some(std::env::join_paths([directory]).expect("the search path joins")),
        None,
    );
    let take = Take {
        scope: GitScope::new(RepoHookLayer::Skip, &search),
        repository: owner.clone(),
        results: ResultRepository {
            git: crate::agent::trusted_program("git", &crate::runtime::SearchPath::process())
                .expect("git resolves"),
            directory: results.join(".git"),
        },
        session: SessionId("s-test".into()),
        branch: "sandbox/test".to_owned(),
        sandbox: SessionSandbox {
            provider: SandboxProvider::Firecracker,
            kind: SandboxKind::Vm,
            network: SandboxNetwork::Public,
            attestation: SandboxAttestation::Channel,
            login: None,
            login_use: None,
            image: "0".repeat(64),
            base_commit: base,
            branch: "sandbox/test".to_owned(),
            result: Some(result(&t, None, SandboxSnapshotState::Clean)),
            fully_exported: true,
            only_memory_left: false,
            taken: Some(SandboxTaken {
                commit: c,
                snapshot: Some(s),
            }),
            refused: Vec::new(),
        },
        live: false,
    };

    let (answer, taken) = take.run(&params(false)).expect("the bare take runs");

    assert_eq!(answer.outcome, SandboxTakeOutcome::Replaced);
    assert_eq!(git(&owner, &["rev-parse", "refs/heads/sandbox/test"]), t);
    assert_eq!(
        taken.expect("the take is recorded").commit,
        t,
        "the take records the commit it wrote"
    );
}

#[test]
fn k11_replaces_hand_made_branch_pointing_at_snapshot() {
    let tmp = pohunek_test_support::tempdir().expect("temp dir");
    let (owner, results, base, c, s) = taken_pair(tmp.path());

    let t = commit_diverging(&results, &s);
    git(&results, &["update-ref", RESULT_REF, &t]);
    git(&results, &["update-ref", "-d", SNAPSHOT_REF]);

    // The owner made branch `x` pointing exactly at the snapshot S.
    git(&owner, &["branch", "x", &s]);

    let mut take = take_of(
        &owner,
        &results,
        &base,
        result(&t, None, SandboxSnapshotState::Clean),
        Some(SandboxTaken {
            commit: c,
            snapshot: Some(s.clone()),
        }),
    );
    take.branch = "x".to_owned();

    let (result, _) = take.run(&params(false)).expect("branch x is replaced");

    assert_eq!(result.outcome, SandboxTakeOutcome::Replaced);
    assert_eq!(git(&owner, &["rev-parse", "refs/heads/x"]), t);
    assert_eq!(
        result
            .state
            .as_ref()
            .and_then(|state| state.branch_at.as_deref()),
        Some(s.as_str())
    );
    assert!(result.notes.iter().any(|note| note.contains(&s)));
}
