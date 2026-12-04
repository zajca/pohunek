//! Ratchet on the line count of Rust source files.
//!
//! A file that grows past [`MAX_LINES`] becomes unreadable in review and
//! concentrates merge conflicts, so this ratchet records every file already
//! over the threshold in `file_size_ratchet_baseline.txt` next to this test.
//! A listed file may only shrink: growing above its baseline fails, and so does
//! staying below it, because the baseline is lowered in the same change. A file
//! that is not listed may not cross the threshold.
//!
//! This test compares the counts with the committed baseline and needs no git
//! history. `cargo xtask file-size --base <rev>`, which the pull request
//! pipeline runs, also compares them with the baseline at the merge base, so a
//! change that grows a file and raises its entry by the same amount fails
//! instead of passing, unless the baseline declares the raise with
//! `# raised: <path> <count> #<issue> <reason>`. The rules live in
//! [`xtask::file_size`]; the merge base needs a repository, so the scenario
//! below builds one.
//!
//! After splitting a file or lowering a count, rewrite the baseline with
//! `cargo nextest run -p xtask --run-ignored only -E 'test(regenerate_file_size_baseline)'`.
//! The regeneration test refuses to raise any file above the committed
//! baseline; it only creates a baseline from scratch when none exists.

// Rust guideline compliant 2026-10-01

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use pohunek_test_support::env::TestEnv;
use xtask::file_size::{
    current_counts, evaluate, over_threshold, run, Baseline, Options, BASELINE_HEADER,
    BASELINE_PATH, MAX_LINES,
};
use xtask::ratchet::parse_baseline;
use xtask::XtaskError;

fn root() -> PathBuf {
    pohunek_test_support::workspace_root()
}

fn baseline_text() -> String {
    let path = root().join(BASELINE_PATH);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

#[test]
fn rust_sources_stay_within_the_file_size_baseline() {
    let counts = current_counts(&root()).unwrap_or_else(|e| panic!("read sources: {e}"));
    let committed = Baseline::parse(&baseline_text());
    let failures = evaluate(&counts, &committed, None);
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

#[test]
#[ignore = "rewrites the committed baseline; run it after splitting a file or lowering a count"]
fn regenerate_file_size_baseline() {
    let path = root().join(BASELINE_PATH);
    let counts = current_counts(&root()).unwrap_or_else(|e| panic!("read sources: {e}"));
    let next = over_threshold(&counts);
    let committed = fs::read_to_string(&path)
        .map(|text| Baseline::parse(&text))
        .unwrap_or_default();
    let raised: Vec<&str> = next
        .iter()
        .filter(|&(file, &count)| {
            committed
                .entries
                .get(file)
                .is_some_and(|&allowed| count > allowed)
                && committed
                    .raised
                    .get(file)
                    .is_none_or(|raised| raised.count != count)
        })
        .map(|(file, _)| file.as_str())
        .collect();
    assert!(
        raised.is_empty(),
        "the baseline only goes down; split the larger files in {raised:?}"
    );
    fs::write(&path, committed.render(&counts))
        .unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
}

#[test]
fn the_baseline_lists_only_files_over_the_limit_and_is_sorted() {
    let text = baseline_text();
    let baseline = parse_baseline(&text);
    for (path, &count) in &baseline {
        assert!(
            count > MAX_LINES,
            "{path}: a baseline entry at or below {MAX_LINES} must be removed"
        );
    }
    let paths: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
        .map(|line| line.trim_end().rsplit_once(' ').expect("path and count").0)
        .collect();
    let mut sorted = paths.clone();
    sorted.sort_unstable();
    assert_eq!(paths, sorted, "the baseline is not sorted");
}

/// The source and the baseline a scenario writes, both over the limit.
fn write_fixture(root: &Path, lines: usize, declaration: Option<(&str, usize)>) {
    let source = root.join("crates/demo/src/lib.rs");
    fs::create_dir_all(source.parent().expect("source directory")).expect("create the directory");
    fs::write(&source, "// one line\n".repeat(lines)).expect("write the source");
    let path = root.join(BASELINE_PATH);
    fs::create_dir_all(path.parent().expect("baseline directory"))
        .expect("create the baseline directory");
    let mut text = BASELINE_HEADER.to_owned();
    if let Some((marker, declared)) = declaration {
        writeln!(text, "# raised: crates/demo/src/lib.rs {declared} {marker}")
            .expect("writing to a String cannot fail");
    }
    writeln!(text, "crates/demo/src/lib.rs {lines}").expect("writing to a String cannot fail");
    fs::write(&path, text).expect("write the baseline");
}

/// A repository whose second commit raises an entry together with the file it
/// lists: the committed baseline accepts it, and only the merge base of the
/// first commit rejects the raise. A third commit declares the raise, which the
/// same merge base accepts.
#[test]
fn a_raised_entry_fails_against_the_merge_base_of_the_previous_commit() {
    let env = TestEnv::new().expect("hermetic test environment");
    let root = env.cwd().to_path_buf();
    let git = |args: &[&str]| {
        let output = env.git_command().args(args).output().expect("run git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let commit = |message: &str, lines: usize, declaration: Option<(&str, usize)>| {
        write_fixture(&root, lines, declaration);
        git(&["add", "--all"]);
        git(&["commit", "--quiet", "-m", message]);
    };
    git(&["init", "--quiet", "--initial-branch=main"]);
    commit("one", MAX_LINES + 1, None);
    commit("two", MAX_LINES + 2, None);

    let raised = run(
        &root,
        &Options {
            base: Some("HEAD~1".to_owned()),
        },
    );
    assert!(
        matches!(raised, Err(XtaskError::ExitCode(1))),
        "raising the entry fails against the merge base: {raised:?}"
    );
    let unraised = run(
        &root,
        &Options {
            base: Some("HEAD".to_owned()),
        },
    );
    assert!(
        unraised.is_ok(),
        "the committed baseline alone accepts the raise: {unraised:?}"
    );

    commit(
        "the raise is declared",
        MAX_LINES + 2,
        Some(("#2555 no split yet", MAX_LINES + 2)),
    );
    let declared = run(
        &root,
        &Options {
            base: Some("HEAD~2".to_owned()),
        },
    );
    assert!(declared.is_ok(), "a declared raise passes: {declared:?}");
}
