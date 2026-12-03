//! Ratchet on the line count of Rust source files.
//!
//! A file that grows past [`MAX_LINES`] becomes unreadable in review and
//! concentrates merge conflicts, so this ratchet records every file already
//! over the threshold in `file_size_ratchet_baseline.txt` next to this test.
//! A listed file may only shrink: growing above its baseline fails, and so does
//! staying below it, because the baseline is lowered in the same change. A file
//! that is not listed may not cross the threshold.
//!
//! After lowering a count or splitting a file, rewrite the baseline with
//! `cargo nextest run -p xtask --run-ignored only -E 'test(regenerate_file_size_baseline)'`.
//! The regeneration test refuses to raise any file above the committed
//! baseline; it only creates a baseline from scratch when none exists.

// Rust guideline compliant 2026-10-01

use std::collections::BTreeMap;
use std::fs;

use xtask::ratchet::{format_baseline, parse_baseline};
use xtask::test_code::read_sources;

/// Workspace-relative path of the committed baseline.
const BASELINE_PATH: &str = "crates/xtask/tests/file_size_ratchet_baseline.txt";

/// Largest line count a Rust source file may have without a baseline entry.
const MAX_LINES: usize = 3_000;

/// Header written at the top of the baseline file.
const BASELINE_HEADER: &str =
    "# Ratchet baseline for tests/file_size_ratchet.rs: Rust source files at\n\
# more than 3,000 lines, per file. Format: `<workspace-relative path> <count>`.\n\
# Counts may only go down and an entry disappears when its file does;\n\
# regenerate with the ignored `regenerate_file_size_baseline` test.\n";

/// Line count of every Rust source file below `crates/`.
fn current_counts() -> BTreeMap<String, usize> {
    let files = read_sources(&pohunek_test_support::workspace_root())
        .unwrap_or_else(|e| panic!("read workspace sources: {e}"));
    files
        .into_iter()
        .map(|(path, text)| (path, text.lines().count()))
        .collect()
}

/// Baseline entries for the files at or above the threshold.
fn over_threshold(counts: &BTreeMap<String, usize>) -> BTreeMap<String, usize> {
    counts
        .iter()
        .filter(|&(_, &count)| count > MAX_LINES)
        .map(|(path, &count)| (path.clone(), count))
        .collect()
}

/// Renders the baseline for `counts`.
fn format_current(counts: &BTreeMap<String, usize>) -> String {
    format_baseline(BASELINE_HEADER, &over_threshold(counts))
}

/// Failure messages for `counts` measured against `baseline`; empty when the
/// ratchet holds.
fn evaluate(counts: &BTreeMap<String, usize>, baseline: &BTreeMap<String, usize>) -> Vec<String> {
    let mut failures = Vec::new();
    for (path, &count) in counts {
        match baseline.get(path).copied() {
            Some(allowed) if count > allowed => failures.push(format!(
                "{path}: {count} lines, baseline allows {allowed} (the ratchet only goes down).\n  \
                 Split the file by concern or lower the baseline with `cargo nextest run -p xtask \
                 --run-ignored only -E 'test(regenerate_file_size_baseline)'`."
            )),
            Some(allowed) if count < allowed => failures.push(format!(
                "{path}: {count} lines found but the baseline allows {allowed}; lower the baseline \
                 to {count} (the ratchet only goes down). Rewrite it with `cargo nextest run -p \
                 xtask --run-ignored only -E 'test(regenerate_file_size_baseline)'`."
            )),
            Some(_) => {}
            None if count > MAX_LINES => failures.push(format!(
                "{path}: {count} lines crosses the {MAX_LINES}-line limit without a baseline entry.\n  \
                 Split the file by concern; the ratchet does not accept a new large file."
            )),
            None => {}
        }
    }
    for (path, &allowed) in baseline {
        if !counts.contains_key(path) {
            failures.push(format!(
                "{path}: no source file found but the baseline allows {allowed}; remove the \
                 stale baseline entry with `cargo nextest run -p xtask --run-ignored only -E \
                 'test(regenerate_file_size_baseline)'`."
            ));
        }
    }
    failures
}

fn baseline_file() -> std::path::PathBuf {
    pohunek_test_support::workspace_root().join(BASELINE_PATH)
}

#[test]
fn rust_sources_stay_within_the_file_size_baseline() {
    let text =
        fs::read_to_string(baseline_file()).unwrap_or_else(|e| panic!("read {BASELINE_PATH}: {e}"));
    let failures = evaluate(&current_counts(), &parse_baseline(&text));
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

#[test]
#[ignore = "rewrites the committed baseline; run it after splitting a file or lowering a count"]
fn regenerate_file_size_baseline() {
    let current = current_counts();
    let next = over_threshold(&current);
    if let Ok(text) = fs::read_to_string(baseline_file()) {
        let committed = parse_baseline(&text);
        let raised: Vec<_> = next
            .iter()
            .filter(|&(path, &count)| {
                committed.get(path).is_some_and(|&allowed| count > allowed)
            })
            .map(|(path, _)| path.as_str())
            .collect();
        assert!(
            raised.is_empty(),
            "the baseline only goes down; split the larger files in {raised:?}"
        );
    }
    fs::write(baseline_file(), format_current(&current))
        .unwrap_or_else(|e| panic!("write {BASELINE_PATH}: {e}"));
}

const DEMO: &str = "crates/demo/src/lib.rs";

/// A source text of exactly `lines` lines.
fn source_of(lines: usize) -> String {
    let mut text = String::new();
    for _ in 0..lines {
        text.push_str("// filler\n");
    }
    text
}

#[test]
fn a_listed_file_that_grows_fails_the_ratchet() {
    let counts = BTreeMap::from([(DEMO.to_owned(), 3_100)]);
    let baseline = BTreeMap::from([(DEMO.to_owned(), 3_000)]);
    let failures = evaluate(&counts, &baseline);
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(failures[0].contains("3100 lines"), "{failures:?}");
    assert!(failures[0].contains("baseline allows 3000"), "{failures:?}");
}

#[test]
fn a_new_file_over_the_limit_fails_the_ratchet() {
    let counts = BTreeMap::from([(DEMO.to_owned(), MAX_LINES + 1)]);
    let failures = evaluate(&counts, &BTreeMap::new());
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(failures[0].contains("crosses the 3000-line limit"));
}

#[test]
fn a_file_at_the_limit_needs_no_baseline_entry() {
    let counts = BTreeMap::from([(DEMO.to_owned(), MAX_LINES)]);
    assert!(evaluate(&counts, &BTreeMap::new()).is_empty());
}

#[test]
fn a_count_below_the_baseline_fails_so_the_baseline_can_only_go_down() {
    let counts = BTreeMap::from([(DEMO.to_owned(), 2_500)]);
    let baseline = BTreeMap::from([(DEMO.to_owned(), 3_000)]);
    let failures = evaluate(&counts, &baseline);
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(failures[0].contains("lower the baseline to 2500"));
}

#[test]
fn a_removed_file_leaves_no_stale_baseline_entry() {
    let baseline = BTreeMap::from([(DEMO.to_owned(), 3_000)]);
    let failures = evaluate(&BTreeMap::new(), &baseline);
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(failures[0].contains("remove the stale baseline entry"));
}

#[test]
fn the_baseline_lists_only_files_over_the_limit_and_is_sorted() {
    let text = fs::read_to_string(baseline_file()).unwrap_or_else(|e| panic!("read: {e}"));
    let baseline = parse_baseline(&text);
    for (path, &count) in &baseline {
        assert!(
            count > MAX_LINES,
            "{path}: a baseline entry at or below {MAX_LINES} must be removed"
        );
    }
    let paths: Vec<_> = text
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
        .map(|line| line.trim_end().rsplit_once(' ').expect("path and count").0)
        .collect();
    let mut sorted = paths.clone();
    sorted.sort_unstable();
    assert_eq!(paths, sorted, "the baseline is not sorted");
}

#[test]
fn line_count_ignores_a_missing_final_newline_only_in_its_last_line() {
    assert_eq!("a\nb\n".lines().count(), 2);
    assert_eq!("a\nb".lines().count(), 2);
    assert_eq!(source_of(MAX_LINES + 1).lines().count(), MAX_LINES + 1);
}
