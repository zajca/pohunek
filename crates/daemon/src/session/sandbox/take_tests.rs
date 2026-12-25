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
