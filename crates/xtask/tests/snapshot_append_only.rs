//! Append-only check of the daemon fixture snapshots against the merge base.
//!
//! The in-tree guards compare each snapshot with the tree that holds it, so a
//! change that edits or deletes a row together with its source passes
//! (`cargo xtask snapshot-append-only` is the merge-base gate). These
//! scenarios build a real temporary git repository holding the three
//! snapshots, commit a base, mutate the head files, and run
//! [`xtask::append_only::run`] against the base commit: a legitimate append
//! passes and every edit, move, insert or delete inside the body fails.
//! Descriptor scenarios also cover the merge-base side of C6: an appended
//! required row needs an optional parent appended in the same change at a
//! path the merge base holds no row for.

// Rust guideline compliant 2026-12-12

use std::fs;

use pohunek_test_support::env::TestEnv;
use xtask::append_only::{body, first_violation, run, Options, SNAPSHOTS};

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
        // The `since` rule (#2851) fails closed without a released tag;
        // scenarios that append `since 0.47.0` rows need one below it.
        repo.git(&["tag", "v0.1.0"]);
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

fn assert_refused(verdict: &Result<(), XtaskError>, what: &str) {
    assert!(
        matches!(verdict, Err(XtaskError::ExitCode(1))),
        "{what}: {verdict:?}"
    );
}

#[test]
fn appended_rows_pass() {
    // Control (R0): rows appended to every snapshot, a header comment edit
    // before the first data line (outside the body), and a legitimate
    // descriptor append whose required row carries its new optional parent
    // in the same change (C6-G1).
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
        &format!(
            "{BASE_DESCRIPTOR}runtime transcripts.cwd_path array optional new-table-v1\n\
             runtime transcripts.cwd_path[].path string required new-table-v1\n"
        ),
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
    assert_refused(&verdict, "a moved landing row fails");
}

#[test]
fn an_inserted_row_inside_the_body_fails() {
    // R3: a row inserted between two body rows, above the landing marker
    // but among the frozen rows; a row appended after the last body row is
    // a legitimate append.
    let repo = Repo::new();
    let inserted = BASE_DESCRIPTOR.replace(
        "runtime schema u32 required baseline\n",
        "runtime schema u32 required baseline\nruntime transcripts.dir string required baseline\n",
    );
    assert_ne!(inserted, BASE_DESCRIPTOR);
    let verdict = committed(&repo, SNAPSHOTS[2], &inserted);
    assert_refused(&verdict, "an inserted body row fails");
}

#[test]
fn an_edited_features_row_fails() {
    // R4: a features.txt row edited (its source row edited with it in the
    // real bypass; the merge-base comparison does not read the source).
    let repo = Repo::new();
    let edited = BASE_FEATURES.replace("beta-v1 0.39.0", "beta-v1 0.40.0");
    let verdict = committed(&repo, SNAPSHOTS[0], &edited);
    assert_refused(&verdict, "an edited features row fails");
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
    assert_refused(&verdict, "reordered floor rows fail");
}

#[test]
fn a_deleted_row_fails() {
    let repo = Repo::new();
    let deleted = BASE_FEATURES.replace("beta-v1 0.39.0\n", "");
    assert_ne!(deleted, BASE_FEATURES);
    let verdict = committed(&repo, SNAPSHOTS[0], &deleted);
    assert_refused(&verdict, "a deleted row fails");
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
    // R6: `# landing block ends` sits after the first data line, so it is
    // part of the body; moving it to the top of the file or deleting it
    // changes the raw body lines and the prefix comparison refuses both.
    let moved_repo = Repo::new();
    let moved = BASE_DESCRIPTOR.replace("# landing block ends\n", "");
    let moved = format!("# landing block ends\n{moved}");
    assert_ne!(moved, BASE_DESCRIPTOR);
    let verdict = committed(&moved_repo, SNAPSHOTS[2], &moved);
    assert_refused(&verdict, "a moved landing marker fails");

    let deleted_repo = Repo::new();
    let deleted = BASE_DESCRIPTOR.replace("# landing block ends\n", "");
    assert_ne!(deleted, BASE_DESCRIPTOR);
    let verdict = committed(&deleted_repo, SNAPSHOTS[2], &deleted);
    assert_refused(&verdict, "a deleted landing marker fails");
}

#[test]
fn a_marker_with_changed_whitespace_fails() {
    // R7: the marker is a raw body line, so any whitespace edit of it
    // (trailing space, trailing tab, leading whitespace) fails the prefix
    // comparison. A whitespace copy of the marker inserted above the first
    // data line is outside the body for this check, but the daemon guard
    // then reads it as the landing boundary and its parse refuses the
    // `baseline` rows below it.
    let trailing_space_repo = Repo::new();
    let trailing_space =
        BASE_DESCRIPTOR.replace("# landing block ends\n", "# landing block ends \n");
    assert_ne!(trailing_space, BASE_DESCRIPTOR);
    let verdict = committed(&trailing_space_repo, SNAPSHOTS[2], &trailing_space);
    assert_refused(&verdict, "a marker with a trailing space fails");

    let trailing_tab_repo = Repo::new();
    let trailing_tab =
        BASE_DESCRIPTOR.replace("# landing block ends\n", "# landing block ends\t\n");
    assert_ne!(trailing_tab, BASE_DESCRIPTOR);
    let verdict = committed(&trailing_tab_repo, SNAPSHOTS[2], &trailing_tab);
    assert_refused(&verdict, "a marker with a trailing tab fails");

    let leading_space_repo = Repo::new();
    let leading_space =
        BASE_DESCRIPTOR.replace("# landing block ends\n", "  # landing block ends\n");
    assert_ne!(leading_space, BASE_DESCRIPTOR);
    let verdict = committed(&leading_space_repo, SNAPSHOTS[2], &leading_space);
    assert_refused(&verdict, "a marker with leading whitespace fails");
}

#[test]
fn c6_parent_from_an_earlier_change_fails() {
    // R1 (bypass 1): the merge base already holds the optional parent row
    // (appended after the landing block by an earlier change). The head
    // appends only the required child under it: the parent is not new in
    // this change, so C6 refuses against the merge base.
    let repo = Repo::new();
    repo.write(
        SNAPSHOTS[2],
        &format!(
            "{BASE_DESCRIPTOR}runtime placement.pohunek_new array optional placement-v1\n\
             runtime placement.pohunek_new[] table optional placement-v1\n"
        ),
    );
    repo.commit("earlier change appends the parent");
    repo.write(
        SNAPSHOTS[2],
        &format!(
            "{}{}runtime placement.pohunek_new[].x string required placement-v1\n",
            BASE_DESCRIPTOR,
            "runtime placement.pohunek_new array optional placement-v1\n\
             runtime placement.pohunek_new[] table optional placement-v1\n"
        ),
    );
    repo.commit("head appends the required key");
    let verdict = repo.check("HEAD~1");
    assert_refused(&verdict, "a required key under an earlier parent fails");
}

#[test]
fn c6_new_parent_in_the_same_change_passes_for_any_feature() {
    // R1u / C6-G1: parent and required child appended together pass,
    // whatever the feature's release state: the check reads no version
    // and no feature row, so a parent named by an already released
    // feature passes exactly like one named by an unreleased feature.
    for origin in ["placement-v1", "future-table-v1"] {
        let repo = Repo::new();
        let head = format!(
            "{BASE_DESCRIPTOR}runtime placement.pohunek_new array optional {origin}\n\
             runtime placement.pohunek_new[] table optional {origin}\n\
             runtime placement.pohunek_new[].x string required {origin}\n"
        );
        let verdict = committed(&repo, SNAPSHOTS[2], &head);
        assert!(
            verdict.is_ok(),
            "a new parent in the same change passes (origin {origin}): {verdict:?}"
        );
    }
}

#[test]
fn c6_split_landing_in_one_change_passes() {
    // AC: the parent row and a first required child land in one commit of
    // the change, a second required child in a later commit of the same
    // change; checked against the merge base before both, the parent is
    // appended in this change, so both required rows pass.
    let repo = Repo::new();
    let first = format!(
        "{BASE_DESCRIPTOR}runtime placement.pohunek_new array optional placement-v1\n\
         runtime placement.pohunek_new[].first string required placement-v1\n"
    );
    repo.write(SNAPSHOTS[2], &first);
    repo.commit("parent and first required key");
    let second =
        format!("{first}runtime placement.pohunek_new[].second string required placement-v1\n");
    repo.write(SNAPSHOTS[2], &second);
    repo.commit("second required key");
    let verdict = repo.check("HEAD~2");
    assert!(
        verdict.is_ok(),
        "a split landing within one change passes: {verdict:?}"
    );
}

#[test]
fn c6_parent_path_already_in_the_base_under_another_origin_fails() {
    // C6-G2: the merge base holds an optional row at the parent path
    // under a different origin; appending a same-path parent under the
    // child's origin does not make the table new.
    let repo = Repo::new();
    repo.write(
        SNAPSHOTS[2],
        &format!("{BASE_DESCRIPTOR}runtime placement.pohunek_new array optional other-v1\n"),
    );
    repo.commit("base holds the parent path");
    repo.write(
        SNAPSHOTS[2],
        &format!(
            "{BASE_DESCRIPTOR}runtime placement.pohunek_new array optional other-v1\n\
             runtime placement.pohunek_new array optional placement-v1\n\
             runtime placement.pohunek_new[].x string required placement-v1\n"
        ),
    );
    repo.commit("head appends a same-path parent and the required key");
    let verdict = repo.check("HEAD~1");
    assert_refused(&verdict, "a parent path already in the base fails");
}

#[test]
fn c6_required_row_before_its_parent_fails() {
    // C6-G3: the parent row must precede the required row in the file.
    let repo = Repo::new();
    let head = format!(
        "{BASE_DESCRIPTOR}runtime placement.pohunek_new[].x string required placement-v1\n\
         runtime placement.pohunek_new array optional placement-v1\n"
    );
    let verdict = committed(&repo, SNAPSHOTS[2], &head);
    assert_refused(&verdict, "a required row before its parent fails");
}

#[test]
fn c6_restated_existing_parent_row_fails() {
    // C6-R2: re-stating the landing parent row after the body (same
    // status, so the in-tree guard skips it) is not a new parent: the
    // merge base already holds rows at that path.
    let repo = Repo::new();
    let base =
        "# Descriptor key-set snapshot.\nruntime placement table optional placement-v1\n# landing block ends\n";
    repo.write(SNAPSHOTS[2], base);
    repo.commit("base with a landing parent");
    let head = format!(
        "{base}runtime placement table optional placement-v1\n\
         runtime placement.pohunek_req string required placement-v1\n"
    );
    repo.write(SNAPSHOTS[2], &head);
    repo.commit("head restates the parent and adds the required key");
    let verdict = repo.check("HEAD~1");
    assert_refused(&verdict, "a restated parent row fails");
}

#[test]
fn c6_new_shape_on_an_existing_path_fails() {
    // C6-R3: a new shape identity on a landing path (dropping
    // `deny_unknown_fields` adds `open-table` next to `table`) is not a
    // newly gated table: the base already holds a row at that path.
    let repo = Repo::new();
    let base =
        "# Descriptor key-set snapshot.\nruntime placement table optional placement-v1\n# landing block ends\n";
    repo.write(SNAPSHOTS[2], base);
    repo.commit("base with a landing parent");
    let head = format!(
        "{base}runtime placement open-table optional placement-v1\n\
         runtime placement.pohunek_req string required placement-v1\n"
    );
    repo.write(SNAPSHOTS[2], &head);
    repo.commit("head adds a new shape on the landing path");
    let verdict = repo.check("HEAD~1");
    assert_refused(&verdict, "a new shape on an existing path fails");
}

#[test]
fn c6_parent_of_the_wrong_kind_fails() {
    // C6-R4: a manifest parent cannot parent a runtime key.
    let repo = Repo::new();
    let head = format!(
        "{BASE_DESCRIPTOR}manifest placement.pohunek_new array optional placement-v1\n\
         runtime placement.pohunek_new[].x string required placement-v1\n"
    );
    let verdict = committed(&repo, SNAPSHOTS[2], &head);
    assert_refused(&verdict, "a parent of the wrong kind fails");
}

#[test]
fn c6_parent_with_the_wrong_origin_fails() {
    // C6-R5: the parent must name the required row's feature.
    let repo = Repo::new();
    let head = format!(
        "{BASE_DESCRIPTOR}runtime placement.pohunek_new array optional other-v1\n\
         runtime placement.pohunek_new[].x string required placement-v1\n"
    );
    let verdict = committed(&repo, SNAPSHOTS[2], &head);
    assert_refused(&verdict, "a parent with the wrong origin fails");
}

#[test]
fn c6_parent_that_is_not_optional_fails() {
    // C6-R6: only an optional parent row satisfies C6.
    for status in ["required", "-"] {
        let repo = Repo::new();
        let head = format!(
            "{BASE_DESCRIPTOR}runtime placement.pohunek_new array {status} placement-v1\n\
             runtime placement.pohunek_new[].x string required placement-v1\n"
        );
        let verdict = committed(&repo, SNAPSHOTS[2], &head);
        assert_refused(&verdict, "a non-optional parent fails");
    }
}

#[test]
fn c6_sibling_parent_fails() {
    // C6-R7: the parent must be an ancestor of the required row's path,
    // not a sibling.
    let repo = Repo::new();
    let head = format!(
        "{BASE_DESCRIPTOR}runtime placement.sibling table optional placement-v1\n\
         runtime placement.pohunek_req string required placement-v1\n"
    );
    let verdict = committed(&repo, SNAPSHOTS[2], &head);
    assert_refused(&verdict, "a sibling parent fails");
}

#[test]
fn an_appended_since_at_or_below_the_highest_release_fails() {
    // S-R1/S-R2 (#2851): the repository's highest released tag is v0.46.1
    // (a maintenance tag, not on main's history). A features row appended
    // with `since` 0.46.0 or 0.46.1 names a release that has shipped, so
    // plugin-index floors derived from it would claim a core without the
    // feature.
    for since in ["0.46.0", "0.46.1"] {
        let repo = Repo::new();
        repo.git(&["tag", "v0.46.1"]);
        repo.git(&["tag", "v0.45.0"]);
        let verdict = committed(
            &repo,
            SNAPSHOTS[0],
            &format!("{BASE_FEATURES}gamma-v1 {since}\n"),
        );
        assert_refused(
            &verdict,
            "an appended since at or below the highest release fails",
        );
    }
}

#[test]
fn an_appended_since_above_the_highest_release_passes() {
    // S-G1 (#2851): `since` strictly greater than every released tag is
    // the legitimate append of a feature the next release will ship.
    let repo = Repo::new();
    repo.git(&["tag", "v0.46.1"]);
    let verdict = committed(
        &repo,
        SNAPSHOTS[0],
        &format!("{BASE_FEATURES}gamma-v1 0.47.0\n"),
    );
    assert!(verdict.is_ok(), "a next-minor since passes: {verdict:?}");
}

#[test]
fn since_rows_at_the_base_are_not_judged_again() {
    // S-G2 (#2851): rows already at the merge base keep their `since`
    // even when it names a released version (the feature shipped in a
    // patch release); only appended rows are judged.
    let repo = Repo::new();
    repo.git(&["tag", "v0.46.1"]);
    let verdict = committed(
        &repo,
        SNAPSHOTS[0],
        &format!("{BASE_FEATURES}gamma-v1 0.47.0\n"),
    );
    assert!(verdict.is_ok(), "base rows are not re-judged: {verdict:?}");
}

#[test]
fn missing_release_tags_fail_closed() {
    // S-R3 (#2851): a repository with no `v*` tag cannot judge `since`;
    // the check refuses the invocation instead of passing open. The
    // harness tags one release by default, so delete every tag first.
    let repo = Repo::new();
    for tag in ["v0.1.0", "v0.45.0", "v0.46.1"] {
        let _ = repo.env.git_command().args(["tag", "-d", tag]).output();
    }
    let verdict = committed(
        &repo,
        SNAPSHOTS[0],
        &format!("{BASE_FEATURES}gamma-v1 0.47.0\n"),
    );
    assert!(
        matches!(verdict, Err(XtaskError::Usage(_))),
        "no release tags fails closed: {verdict:?}"
    );
}

#[test]
fn body_starts_at_the_first_data_line() {
    // Leading comments and blanks are outside the body; comments after
    // the first data line are body rows, compared raw.
    assert_eq!(
        body("# header\n\n  \nalpha-v1 0.38.0\n# comment\nbeta-v1 0.39.0\n\n"),
        vec!["alpha-v1 0.38.0", "# comment", "beta-v1 0.39.0"]
    );
    assert_eq!(body("# only comments\n\n"), Vec::<&str>::new());
    assert_eq!(
        body("a\n# landing block ends\nb\n"),
        vec!["a", "# landing block ends", "b"]
    );
    assert_eq!(first_violation("p", "a\nb\n", "a\nb\nc\n"), None);
    assert!(first_violation("p", "a\nb\n", "a\nx\n").is_some());
    assert!(first_violation("p", "a\nb\n", "a\n").is_some());
    // A header comment edit before the first data line is not a violation.
    assert_eq!(first_violation("p", "# old\na\nb\n", "# new\na\nb\n"), None);
    // The landing marker is a body line like any other after the first
    // data line: moving it fails.
    assert!(first_violation(
        SNAPSHOTS[2],
        "# head\na\n# landing block ends\n",
        "# landing block ends\n# head\na\n"
    )
    .is_some());
}
