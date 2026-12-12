//! Append-only check of the daemon fixture snapshots against the merge base.
//!
//! The in-tree guards compare each snapshot with the tree that holds it, so a
//! change that edits or deletes a row together with its source passes
//! (`cargo xtask snapshot-append-only` is the merge-base gate). These
//! scenarios build a real temporary git repository holding the three
//! snapshots, commit a base, mutate the head files, and run
//! [`xtask::append_only::run`] against the base commit: a legitimate append
//! passes and every edit, move, insert or delete of a data row fails.

// Rust guideline compliant 2026-12-11

use std::fs;

use pohunek_test_support::env::TestEnv;
use xtask::append_only::{data_lines, first_violation, run, Options, SNAPSHOTS};

use xtask::XtaskError;

/// The three snapshots as the base commit holds them.
const BASE_FEATURES: &str = "alpha-v1 0.38.0\nbeta-v1 0.39.0\n";
const BASE_FLOOR: &str = "# Floor rules header.\n#\n# Rows are append-only.\n0.41.0 table-shape fork\n0.41.0 value-type native_reference.assign_fork\n";
const BASE_DESCRIPTOR: &str = "# Descriptor key-set snapshot.\n#\n# Columns: kind path shape status origin.\nruntime runtime.version string required baseline\nruntime schema u32 required baseline\nruntime setup any optional package-setup-v1\n# landing block ends\n";

/// A temporary git repository holding the three snapshots at a base commit,
/// with the head files ready to mutate.
struct Repo {
    root: std::path::PathBuf,
    env: TestEnv,
}

impl Repo {
    fn new() -> Self {
        let env = TestEnv::new().expect("hermetic test environment");
        let root = env.cwd().to_path_buf();
        let repo = Self { root, env };
        repo.git(&["init", "--quiet", "--initial-branch=main"]);
        repo.write(SNAPSHOTS[0], BASE_FEATURES);
        repo.write(SNAPSHOTS[1], BASE_FLOOR);
        repo.write(SNAPSHOTS[2], BASE_DESCRIPTOR);
        repo.commit("base");
        repo
    }

    fn git(&self, args: &[&str]) {
        let output = self.env.git_command().args(args).output().expect("run git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn write(&self, path: &str, text: &str) {
        let target = self.root.join(path);
        fs::create_dir_all(target.parent().expect("snapshot directory"))
            .expect("create the snapshot directory");
        fs::write(&target, text).expect("write a snapshot");
    }

    fn commit(&self, message: &str) {
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "-m", message]);
    }

    /// Runs the check against the base commit (`HEAD~1` after a head commit,
    /// `HEAD` for the uncommitted control).
    fn check(&self, base: &str) -> Result<(), XtaskError> {
        run(
            &self.root,
            &Options {
                base: Some(base.to_owned()),
            },
        )
    }
}

/// Writes `text` at the head, commits it, and returns the check verdict
/// against the base commit.
fn committed(repo: &Repo, path: &str, text: &str) -> Result<(), XtaskError> {
    repo.write(path, text);
    repo.commit("head");
    repo.check("HEAD~1")
}

#[test]
fn appended_rows_pass() {
    // Control (R0): rows appended to every snapshot, plus a header comment
    // edit in the floor rules, which is not a data line.
    let repo = Repo::new();
    repo.write(SNAPSHOTS[0], &format!("{BASE_FEATURES}gamma-v1 0.47.0\n"));
    repo.write(
        SNAPSHOTS[1],
        &format!(
            "{}# Edited header comment.\n0.41.0 manifest-key rules.below_authority\n",
            BASE_FLOOR.replace("# Rows are append-only.\n", "")
        ),
    );
    repo.write(
        SNAPSHOTS[2],
        &format!("{BASE_DESCRIPTOR}runtime transcripts.cwd_path array optional transcripts-head-paths-v1\n"),
    );
    repo.commit("append rows");
    let verdict = repo.check("HEAD~1");
    assert!(verdict.is_ok(), "appended rows pass: {verdict:?}");
}

#[test]
fn a_moved_landing_row_fails() {
    // R2: two landing rows of descriptor-keys.txt swapped.
    let repo = Repo::new();
    let moved = BASE_DESCRIPTOR.replace(
        "runtime runtime.version string required baseline\nruntime schema u32 required baseline\n",
        "runtime schema u32 required baseline\nruntime runtime.version string required baseline\n",
    );
    assert_ne!(moved, BASE_DESCRIPTOR);
    let verdict = committed(&repo, SNAPSHOTS[2], &moved);
    assert!(
        matches!(verdict, Err(XtaskError::ExitCode(1))),
        "a moved landing row fails: {verdict:?}"
    );
}

#[test]
fn an_inserted_landing_row_fails() {
    // R3: a row inserted into the middle of the landing block, between two
    // landing rows (above the marker but among the frozen rows; a row added
    // just above the marker is a legitimate post-landing append).
    let repo = Repo::new();
    let inserted = BASE_DESCRIPTOR.replace(
        "runtime schema u32 required baseline\n",
        "runtime schema u32 required baseline\nruntime transcripts.dir string required baseline\n",
    );
    assert_ne!(inserted, BASE_DESCRIPTOR);
    let verdict = committed(&repo, SNAPSHOTS[2], &inserted);
    assert!(
        matches!(verdict, Err(XtaskError::ExitCode(1))),
        "an inserted landing row fails: {verdict:?}"
    );
}

#[test]
fn an_edited_features_row_fails() {
    // R4: a features.txt row edited (its source row edited with it in the
    // real bypass; the merge-base comparison does not read the source).
    let repo = Repo::new();
    let edited = BASE_FEATURES.replace("beta-v1 0.39.0", "beta-v1 0.40.0");
    let verdict = committed(&repo, SNAPSHOTS[0], &edited);
    assert!(
        matches!(verdict, Err(XtaskError::ExitCode(1))),
        "an edited features row fails: {verdict:?}"
    );
}

#[test]
fn reordered_floor_rows_fail() {
    // R5: two floor-rules.txt rows reordered.
    let repo = Repo::new();
    let reordered = BASE_FLOOR.replace(
        "0.41.0 table-shape fork\n0.41.0 value-type native_reference.assign_fork\n",
        "0.41.0 value-type native_reference.assign_fork\n0.41.0 table-shape fork\n",
    );
    assert_ne!(reordered, BASE_FLOOR);
    let verdict = committed(&repo, SNAPSHOTS[1], &reordered);
    assert!(
        matches!(verdict, Err(XtaskError::ExitCode(1))),
        "reordered floor rows fail: {verdict:?}"
    );
}

#[test]
fn a_deleted_row_fails() {
    let repo = Repo::new();
    let deleted = BASE_FEATURES.replace("beta-v1 0.39.0\n", "");
    let verdict = committed(&repo, SNAPSHOTS[0], &deleted);
    assert!(
        matches!(verdict, Err(XtaskError::ExitCode(1))),
        "a deleted row fails: {verdict:?}"
    );
}

#[test]
fn a_snapshot_absent_at_the_base_passes() {
    // The introducing change has nothing to be a prefix of: the base commit
    // holds no floor snapshot, the head introduces it.
    let repo = Repo::new();
    fs::remove_file(repo.root.join(SNAPSHOTS[1])).expect("remove the floor snapshot");
    repo.commit("base without the floor snapshot");
    repo.write(SNAPSHOTS[1], BASE_FLOOR);
    repo.commit("introduce the floor snapshot");
    let verdict = repo.check("HEAD~1");
    assert!(
        verdict.is_ok(),
        "an introduced snapshot passes: {verdict:?}"
    );
}

#[test]
fn a_moved_or_deleted_landing_marker_fails() {
    // R6 (review round 1): `# landing block ends` is a data line for
    // descriptor-keys.txt, because the descriptor guard derives the landing
    // boundary from that exact comment. Moving it to the top would
    // reclassify every landing row as a post-landing append; deleting it
    // sets the landing end to 0 and disables the post-landing rules.
    let moved_repo = Repo::new();
    let moved = BASE_DESCRIPTOR.replace("# landing block ends\n", "");
    let moved = format!("# landing block ends\n{moved}");
    assert_ne!(moved, BASE_DESCRIPTOR);
    let verdict = committed(&moved_repo, SNAPSHOTS[2], &moved);
    assert!(
        matches!(verdict, Err(XtaskError::ExitCode(1))),
        "a moved landing marker fails: {verdict:?}"
    );

    let deleted_repo = Repo::new();
    let deleted = BASE_DESCRIPTOR.replace("# landing block ends\n", "");
    assert_ne!(deleted, BASE_DESCRIPTOR);
    let verdict = committed(&deleted_repo, SNAPSHOTS[2], &deleted);
    assert!(
        matches!(verdict, Err(XtaskError::ExitCode(1))),
        "a deleted landing marker fails: {verdict:?}"
    );
}

#[test]
fn a_marker_with_trailing_whitespace_fails() {
    // R7 (review round 2): the descriptor guard finds the landing boundary
    // with `line.trim() == LANDING_MARKER`, so a marker line with trailing
    // whitespace is still the boundary for the guard. The append-only check
    // must recognise the marker with exactly the same normalisation,
    // otherwise the changed line drops out of the prefix compared against
    // the merge base and the marker can move in effect while the gate
    // stays green.
    let trailing_space_repo = Repo::new();
    let trailing_space =
        BASE_DESCRIPTOR.replace("# landing block ends\n", "# landing block ends \n");
    assert_ne!(trailing_space, BASE_DESCRIPTOR);
    let verdict = committed(&trailing_space_repo, SNAPSHOTS[2], &trailing_space);
    assert!(
        matches!(verdict, Err(XtaskError::ExitCode(1))),
        "a marker with a trailing space fails: {verdict:?}"
    );

    let trailing_tab_repo = Repo::new();
    let trailing_tab =
        BASE_DESCRIPTOR.replace("# landing block ends\n", "# landing block ends\t\n");
    assert_ne!(trailing_tab, BASE_DESCRIPTOR);
    let verdict = committed(&trailing_tab_repo, SNAPSHOTS[2], &trailing_tab);
    assert!(
        matches!(verdict, Err(XtaskError::ExitCode(1))),
        "a marker with a trailing tab fails: {verdict:?}"
    );

    let leading_space_repo = Repo::new();
    let leading_space =
        BASE_DESCRIPTOR.replace("# landing block ends\n", "  # landing block ends\n");
    assert_ne!(leading_space, BASE_DESCRIPTOR);
    let verdict = committed(&leading_space_repo, SNAPSHOTS[2], &leading_space);
    assert!(
        matches!(verdict, Err(XtaskError::ExitCode(1))),
        "a marker with leading whitespace fails: {verdict:?}"
    );

    // The dangerous combination: a trailing-whitespace copy of the marker
    // above the rows while the exact marker stays at the bottom. The
    // guard's `trim()` takes the first occurrence as the boundary, so
    // every landing row would become post-landing; the old `trim_start()`
    // recognition dropped the copy and the prefix check stayed green.
    let trailing_copy_repo = Repo::new();
    let trailing_copy = format!("# landing block ends \n{BASE_DESCRIPTOR}");
    assert_ne!(trailing_copy, BASE_DESCRIPTOR);
    let verdict = committed(&trailing_copy_repo, SNAPSHOTS[2], &trailing_copy);
    assert!(
        matches!(verdict, Err(XtaskError::ExitCode(1))),
        "a trailing-whitespace marker copy above the rows fails: {verdict:?}"
    );

    // Recognition uses the guard's `trim()`: a marker line with trailing
    // whitespace is a data line (kept raw, so the prefix comparison still
    // refuses the whitespace change), and only for descriptor-keys.txt.
    assert_eq!(
        data_lines(SNAPSHOTS[2], "# landing block ends \na\nb\n"),
        vec!["# landing block ends ", "a", "b"]
    );
    assert_eq!(
        data_lines(SNAPSHOTS[0], "# landing block ends \na\nb\n"),
        vec!["a", "b"]
    );
    assert!(first_violation(
        SNAPSHOTS[2],
        "a\n# landing block ends\n",
        "a\n# landing block ends \n"
    )
    .is_some());
}

#[test]
fn data_lines_skip_comments_and_blanks() {
    let text = "# header\n\n  \nalpha-v1 0.38.0\n# comment\nbeta-v1 0.39.0\n";
    assert_eq!(
        data_lines(SNAPSHOTS[0], text),
        vec!["alpha-v1 0.38.0", "beta-v1 0.39.0"]
    );
    let descriptor = "# landing block ends\na\nb\n";
    assert_eq!(
        data_lines(SNAPSHOTS[2], descriptor),
        vec!["# landing block ends", "a", "b"]
    );
    assert_eq!(first_violation("p", "a\nb\n", "a\nb\nc\n"), None);
    assert!(first_violation("p", "a\nb\n", "a\nx\n").is_some());
    assert!(first_violation("p", "a\nb\n", "a\n").is_some());
    // The marker counts only for descriptor-keys.txt.
    assert!(first_violation(
        SNAPSHOTS[2],
        "a\n# landing block ends\n",
        "# landing block ends\na\n"
    )
    .is_some());
}
