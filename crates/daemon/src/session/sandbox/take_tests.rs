use std::path::Path;
use std::process::Command;

use super::*;

use protocol::{SandboxAttestation, SandboxKind, SandboxNetwork, SandboxProvider};
use tempfile::tempdir;

/// Runs git in `dir` with a fixed identity, so no host configuration leaks in.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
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

fn commit(dir: &Path, file: &str, body: &str, message: &str) -> String {
    std::fs::write(dir.join(file), body).expect("fixture file is written");
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

#[test]
fn k1_replaces_the_snapshot_branch_with_the_commit() {
    let tmp = tempdir().expect("temp dir");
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

    // results advances from C to T; the last export has no uncommitted files.
    let t = commit(&results, "b.txt", "b\n", "T");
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
    let tmp = tempdir().expect("temp dir");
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
    let tmp = tempdir().expect("temp dir");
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
    let tmp = tempdir().expect("temp dir");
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
    let tmp = tempdir().expect("temp dir");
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
