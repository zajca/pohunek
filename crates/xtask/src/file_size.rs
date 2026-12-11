//! Ratchet on the line count of Rust source files.
//!
//! A file that grows past [`MAX_LINES`] becomes unreadable in review and
//! concentrates merge conflicts, so the ratchet records every file already over
//! the threshold in `file_size_ratchet_baseline.txt`. A listed file may only
//! shrink: growing above its baseline fails, and so does staying below it,
//! because the baseline is lowered in the same change. A file that is not
//! listed may not cross the threshold.
//!
//! The committed baseline alone cannot tell a split from a widened file: a
//! change can grow a file and raise its entry by the same amount, and every
//! rule above then passes. [`run`] therefore also compares every count with the
//! baseline at the merge base of `HEAD` and a base revision, where an entry may
//! not be raised above what the base allows. A file that genuinely cannot be
//! split carries a `# raised: <path> <count> #<issue> <reason>` line in the
//! baseline instead: one declaration per raise, naming the issue that plans the
//! split, so a widening shows up in review as a deliberate line rather than as
//! a number nobody reads.
//!
//! The merge base is reachable only from a checkout with history, so the
//! hermetic test in `tests/file_size_ratchet.rs` checks the committed baseline,
//! and the pull request job checks the merge base with
//! `cargo xtask file-size --base`.

// Rust guideline compliant 2026-10-01

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use sha2::{Digest as _, Sha256};

use crate::affected::{command_output, merge_base, resolve_base, GIT};
use crate::ratchet::{format_baseline, is_valid_marker, parse_baseline};
use crate::test_code::read_sources;
use crate::XtaskError;

/// Workspace-relative path of the committed baseline.
pub const BASELINE_PATH: &str = "crates/xtask/tests/file_size_ratchet_baseline.txt";

/// Largest line count a Rust source file may have without a baseline entry.
pub const MAX_LINES: usize = 3_000;

/// Header written at the top of the baseline file.
pub const BASELINE_HEADER: &str =
    "# Ratchet baseline for tests/file_size_ratchet.rs: Rust source files at\n\
     # more than 3,000 lines, per file. Format: `<workspace-relative path> <count>`.\n\
     # Counts may only go down and an entry disappears when its file does.\n\
     # A file that cannot be split declares its raise instead:\n\
     # `# raised: <workspace-relative path> <count> #<issue> <reason>`.\n\
     # Regenerate with the ignored `regenerate_file_size_baseline` test.\n";

/// Keyword that introduces a declared raise in the baseline file.
const RAISE_KEYWORD: &str = "# raised:";

/// Options of `cargo xtask file-size`.
#[derive(Debug, clap::Args)]
pub struct Options {
    /// A git revision whose merge base with `HEAD` holds the baseline every
    /// count is compared with; an entry may not be raised above it. Defaults to
    /// the first of `origin/main` and `main` that names a commit.
    #[arg(long, value_name = "REV")]
    pub base: Option<String>,
}

/// A deliberate raise of one baseline entry, declared in the baseline file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Raised {
    /// Line count the declaration permits for its file.
    pub count: usize,
    /// The `#<issue> <reason>` text that follows the count.
    pub marker: String,
}

/// The committed baseline: the counts it allows and the raises it declares.
#[derive(Clone, Debug, Default)]
pub struct Baseline {
    /// Line counts the baseline allows, per workspace-relative path.
    pub entries: BTreeMap<String, usize>,
    /// Declared raises, per workspace-relative path.
    pub raised: BTreeMap<String, Raised>,
}

impl Baseline {
    /// Parses the baseline text.
    ///
    /// # Panics
    ///
    /// Panics, naming the line, on a line that is neither `<path> <count>` nor
    /// a declaration: the baseline is a checked-in artifact whose shape a
    /// review guarantees, so a malformed one must not pass as a smaller
    /// baseline.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        Self {
            entries: parse_baseline(text),
            raised: parse_raises(text),
        }
    }

    /// Renders `counts` as baseline text, keeping every declaration whose path
    /// is still listed at the count the declaration permits.
    ///
    /// A declaration whose file has shrunk is dropped: the entry it raised is
    /// gone, so the raise no longer needs permission.
    #[must_use]
    pub fn render(&self, counts: &BTreeMap<String, usize>) -> String {
        let next = over_threshold(counts);
        let mut head = BASELINE_HEADER.to_owned();
        for (path, raised) in &self.raised {
            if next.get(path) == Some(&raised.count) {
                writeln!(
                    head,
                    "{RAISE_KEYWORD} {path} {} {}",
                    raised.count, raised.marker
                )
                .expect("writing to a String cannot fail");
            }
        }
        format_baseline(&head, &next)
    }
}

/// Line count of every Rust source file below `crates/` in `root`.
///
/// # Errors
///
/// Returns [`XtaskError::Io`] when a source cannot be read and
/// [`XtaskError::InvalidPath`] for a file outside `root`.
pub fn current_counts(root: &Path) -> Result<BTreeMap<String, usize>, XtaskError> {
    let files = read_sources(root)?;
    Ok(files
        .into_iter()
        .map(|(path, text)| (path, text.lines().count()))
        .collect())
}

/// Baseline entries for the files at or above the threshold.
#[must_use]
pub fn over_threshold(counts: &BTreeMap<String, usize>) -> BTreeMap<String, usize> {
    counts
        .iter()
        .filter(|&(_, &count)| count > MAX_LINES)
        .map(|(path, &count)| (path.clone(), count))
        .collect()
}

/// Failure messages for `counts` measured against `committed` and, when the
/// merge base holds a baseline, against `base`; empty when the ratchet holds.
///
/// `base` is `None` when the merge base holds no baseline: the change that
/// introduces it. Every later change has one.
///
/// `moved_from` maps a path the merge base does not carry to the path it was
/// verified to move from: the file the merge base held at that old path has
/// byte-identical content, so the diff is a pure move. Only such a verified
/// move may use a declared raise for a path the merge base does not carry;
/// a brand-new large file always fails.
#[must_use]
pub fn evaluate(
    counts: &BTreeMap<String, usize>,
    committed: &Baseline,
    base: Option<&Baseline>,
    moved_from: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut failures = Vec::new();
    if let Some(base) = base {
        for (path, &count) in counts {
            match base.entries.get(path) {
                Some(&allowed) if count > allowed => {
                    if declared_raise(committed, path, count) {
                        continue;
                    }
                    failures.push(format!(
                        "{path}: {count} lines, the merge base's baseline allows {allowed}, so the \
                         entry may not be raised (the ratchet only goes down).\n  Split the file by \
                         concern. A file that genuinely cannot be split declares the raise with \
                         `{RAISE_KEYWORD} {path} {count} #<issue> <reason>` in the baseline."
                    ));
                }
                None if count > MAX_LINES => {
                    if declared_raise(committed, path, count) && moved_from.contains_key(path) {
                        continue;
                    }
                    failures.push(format!(
                        "{path}: {count} lines crosses the {MAX_LINES}-line limit, and the merge base \
                         does not allow an entry for it.\n  Split the file by concern; the ratchet does \
                         not accept a new large file."
                    ));
                }
                Some(_) | None => {}
            }
        }
    }
    for (path, &count) in counts {
        match committed.entries.get(path).copied() {
            Some(allowed) if count > allowed => {
                if declared_raise(committed, path, count) {
                    continue;
                }
                failures.push(format!(
                    "{path}: {count} lines, baseline allows {allowed} (the ratchet only goes down).\n  \
                     Split the file by concern or rewrite the baseline with `cargo nextest run -p \
                     xtask --run-ignored only -E 'test(regenerate_file_size_baseline)'`."
                ));
            }
            Some(allowed) if count < allowed && count <= MAX_LINES => failures.push(format!(
                "{path}: {count} lines found, at or below the {MAX_LINES}-line limit, but the \
                 baseline allows {allowed}; remove the entry. Rewrite the baseline with `cargo \
                 nextest run -p xtask --run-ignored only -E \
                 'test(regenerate_file_size_baseline)'`."
            )),
            Some(allowed) if count < allowed => failures.push(format!(
                "{path}: {count} lines found but the baseline allows {allowed}; lower the baseline \
                 to {count} (the ratchet only goes down). Rewrite it with `cargo nextest run -p \
                 xtask --run-ignored only -E 'test(regenerate_file_size_baseline)'`."
            )),
            None if count > MAX_LINES => failures.push(format!(
                "{path}: {count} lines crosses the {MAX_LINES}-line limit without a baseline \
                 entry.\n  Split the file by concern; the ratchet does not accept a new large file."
            )),
            Some(_) | None => {}
        }
    }
    for (path, &allowed) in &committed.entries {
        if !counts.contains_key(path) {
            failures.push(format!(
                "{path}: no source file found but the baseline allows {allowed}; remove the stale \
                 baseline entry with `cargo nextest run -p xtask --run-ignored only -E \
                 'test(regenerate_file_size_baseline)'`."
            ));
        }
    }
    for (path, raised) in &committed.raised {
        match committed.entries.get(path) {
            None => failures.push(format!(
                "{path}: the baseline declares a raise of {count} lines but has no entry for it; \
                 remove the declaration.",
                count = raised.count
            )),
            Some(&entry) if entry != raised.count => failures.push(format!(
                "{path}: the baseline declares {declared} lines but its entry allows {entry}; the \
                 declaration and the entry name the same count.",
                declared = raised.count
            )),
            Some(_) => {}
        }
    }
    failures
}

/// Whether `path` carries a declaration that permits exactly `count` lines.
fn declared_raise(committed: &Baseline, path: &str, count: usize) -> bool {
    committed
        .raised
        .get(path)
        .is_some_and(|raised| raised.count == count)
}

/// Parses the `# raised: <path> <count> #<issue> <reason>` lines of the
/// baseline text.
///
/// # Panics
///
/// Panics, naming the line, on a malformed declaration and on a duplicate
/// declaration of the same path.
fn parse_raises(text: &str) -> BTreeMap<String, Raised> {
    let mut raised = BTreeMap::new();
    for (index, line) in text.lines().enumerate() {
        let Some(rest) = line.trim().strip_prefix(RAISE_KEYWORD) else {
            continue;
        };
        let malformed = |why: &str| -> ! {
            panic!("baseline line {}: {why}", index + 1);
        };
        let (entry, reason) = rest.trim().split_once(" #").unwrap_or_else(|| {
            malformed("expected `<path> <count> #<issue> <reason>` after the keyword")
        });
        let (path, count) = entry
            .trim_end()
            .rsplit_once(' ')
            .unwrap_or_else(|| malformed("expected `<path> <count>` before the issue"));
        let marker = format!("#{reason}");
        if !is_valid_marker(&format!(":{marker}")) {
            malformed(&format!("expected `#<issue> <reason>`, found `{marker}`"));
        }
        let count = count
            .parse()
            .unwrap_or_else(|error| malformed(&format!("bad count: {error}")));
        let path = path.trim().to_owned();
        assert!(
            raised
                .insert(path.clone(), Raised { count, marker })
                .is_none(),
            "baseline line {}: duplicate declaration for {path}",
            index + 1
        );
    }
    raised
}

/// The baseline committed at the merge base of `base` and `HEAD`, or `None`
/// when that commit holds no baseline file.
///
/// `None` means the change introduces the ratchet: there is nothing to compare
/// with yet. A repository that cannot answer fails instead of passing silently.
///
/// # Errors
///
/// Returns [`XtaskError::Usage`] when `base` has no merge base with `HEAD` or a
/// git query fails.
pub fn baseline_at_merge_base(root: &Path, base: &str) -> Result<Option<Baseline>, XtaskError> {
    let commit = merge_base(root, base)?;
    if commit.is_empty() {
        return Err(XtaskError::Usage(format!(
            "file-size: `{base}` has no merge base with HEAD, so the baseline cannot be compared"
        )));
    }
    let listed = command_output(
        root,
        GIT,
        &["ls-tree", "--name-only", &commit, BASELINE_PATH],
    )?;
    if String::from_utf8_lossy(&listed).trim().is_empty() {
        return Ok(None);
    }
    let text = command_output(
        root,
        GIT,
        &[
            "show",
            "--end-of-options",
            &format!("{commit}:{BASELINE_PATH}"),
        ],
    )?;
    Ok(Some(Baseline::parse(&String::from_utf8_lossy(&text))))
}

/// Runs `cargo xtask file-size`, printing one line per failure.
///
/// # Errors
///
/// Returns [`XtaskError::Io`] when a source or the committed baseline cannot be
/// read, [`XtaskError::Usage`] when the base revision cannot be resolved, and
/// [`XtaskError::ExitCode`] with [`GATE_FAILED_EXIT_CODE`] when the ratchet
/// rejects the change.
pub fn run(root: &Path, options: &Options) -> Result<(), XtaskError> {
    let baseline_path = root.join(BASELINE_PATH);
    let text = fs::read_to_string(&baseline_path).map_err(|source| XtaskError::Io {
        path: baseline_path.clone(),
        source,
    })?;
    let committed = Baseline::parse(&text);
    let counts = current_counts(root)?;
    let revision = resolve_base(root, options.base.as_deref())?;
    let base = baseline_at_merge_base(root, &revision)?;
    match &base {
        Some(base) => println!(
            "file-size: {} files, {} baseline entries at HEAD; the merge base with `{revision}` \
             holds {} entries",
            counts.len(),
            committed.entries.len(),
            base.entries.len()
        ),
        None => println!(
            "file-size: {} files, {} baseline entries at HEAD; `{revision}` has no baseline at the \
             merge base, so the change introduces it",
            counts.len(),
            committed.entries.len()
        ),
    }
    let moved_from = verified_moves(root, &revision, &counts, &committed, base.as_ref());
    let failures = evaluate(&counts, &committed, base.as_ref(), &moved_from);
    if failures.is_empty() {
        println!(
            "file-size ok: {} files, {} above the {MAX_LINES}-line limit",
            counts.len(),
            over_threshold(&counts).len()
        );
        return Ok(());
    }
    for failure in &failures {
        eprintln!("{failure}");
    }
    Err(XtaskError::ExitCode(GATE_FAILED_EXIT_CODE))
}

/// Verified pure moves among the over-limit files the merge base does not carry:
/// a file whose declared raise could excuse it is a move only when the merge
/// base held a file at a removed path -- one absent from `counts` -- with the
/// same line count and byte-identical content. The map is new path -> old
/// path, and holds an entry only on exactly one such candidate; zero or
/// several candidates leave the file a brand-new large file, which the
/// ratchet rejects. A merge base without a baseline, or a base blob that
/// cannot be read, verifies nothing.
fn verified_moves(
    root: &Path,
    revision: &str,
    counts: &BTreeMap<String, usize>,
    committed: &Baseline,
    base: Option<&Baseline>,
) -> BTreeMap<String, String> {
    let Some(base) = base else {
        return BTreeMap::new();
    };
    let Ok(commit) = merge_base(root, revision) else {
        return BTreeMap::new();
    };
    if commit.is_empty() {
        return BTreeMap::new();
    }
    let mut moves = BTreeMap::new();
    for (path, &count) in counts {
        if count <= MAX_LINES
            || base.entries.contains_key(path)
            || !declared_raise(committed, path, count)
        {
            continue;
        }
        let Ok(text) = fs::read_to_string(root.join(path)) else {
            continue;
        };
        let digest = normalized_digest(text.as_bytes());
        let mut candidate = None;
        for (old_path, &old_count) in &base.entries {
            if old_count != count || counts.contains_key(old_path) {
                continue;
            }
            let Ok(blob) = command_output(
                root,
                GIT,
                &["show", "--end-of-options", &format!("{commit}:{old_path}")],
            ) else {
                continue;
            };
            if normalized_digest(&blob) == digest {
                if candidate.is_some() {
                    candidate = None;
                    break;
                }
                candidate = Some(old_path);
            }
        }
        if let Some(old_path) = candidate {
            moves.insert(path.clone(), old_path.clone());
        }
    }
    moves
}

/// SHA-256 of `bytes` with module-path attribute lines removed.
///
/// A verified move may differ only in `#[path = "..."]` lines, which name
/// where the moved file's modules live now; every other byte must match the
/// merge base's file.
fn normalized_digest(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for line in bytes.split(|byte| *byte == b'\n') {
        let trimmed = line
            .iter()
            .take_while(|byte| byte.is_ascii_whitespace())
            .count();
        if line[trimmed..].starts_with(b"#[path") {
            continue;
        }
        hasher.update(line);
        hasher.update(b"\n");
    }
    hasher.finalize().into()
}

/// Process exit code of a rejected change, so a workflow tells a failed gate
/// from a refused invocation.
const GATE_FAILED_EXIT_CODE: i32 = 1;

#[cfg(test)]
mod tests {
    use super::*;

    const DEMO: &str = "crates/demo/src/lib.rs";

    /// A baseline whose single entry allows `lines` for [`DEMO`].
    fn baseline(lines: usize) -> Baseline {
        Baseline {
            entries: BTreeMap::from([(DEMO.to_owned(), lines)]),
            raised: BTreeMap::new(),
        }
    }

    /// The counts of a single file at `lines`.
    fn counts(lines: usize) -> BTreeMap<String, usize> {
        BTreeMap::from([(DEMO.to_owned(), lines)])
    }

    /// No verified moves: every path is judged on its own baseline entries.
    fn no_moves() -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    #[test]
    fn a_raised_entry_fails_against_the_merge_base_baseline() {
        let failures = evaluate(
            &counts(3_100),
            &baseline(3_100),
            Some(&baseline(3_000)),
            &no_moves(),
        );
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(
            failures[0].contains("the merge base's baseline allows 3000"),
            "{failures:?}"
        );
        assert!(failures[0].contains(RAISE_KEYWORD), "{failures:?}");
    }

    #[test]
    fn a_declared_raise_passes_against_the_merge_base_baseline() {
        let committed = Baseline::parse(&format!(
            "{RAISE_KEYWORD} {DEMO} 3100 #2555 no split yet\n{DEMO} 3100\n"
        ));
        assert!(evaluate(
            &counts(3_100),
            &committed,
            Some(&baseline(3_000)),
            &no_moves()
        )
        .is_empty());
    }

    #[test]
    fn a_declared_raise_without_a_verified_move_still_fails_for_a_new_large_file() {
        // A brand-new large file is not excused by a declared raise: the merge
        // base carries no file it moved from, so no verified move covers it.
        let committed = Baseline::parse(&format!(
            "{RAISE_KEYWORD} {DEMO} 3100 #2555 brand new\n{DEMO} 3100\n"
        ));
        let failures = evaluate(
            &counts(3_100),
            &committed,
            Some(&Baseline::default()),
            &no_moves(),
        );
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(
            failures[0].contains("does not allow an entry"),
            "{failures:?}"
        );
    }

    #[test]
    fn a_declared_raise_passes_for_a_verified_move_the_merge_base_does_not_carry() {
        // A file moved to a new path without changing: the merge base carried
        // it under its old path only, so the new path has no entry there; the
        // verified move and the declared raise in the committed baseline
        // cover the move.
        let committed = Baseline::parse(&format!(
            "{RAISE_KEYWORD} {DEMO} 3100 #2555 moved unchanged\n{DEMO} 3100\n"
        ));
        let moved_from = BTreeMap::from([(DEMO.to_owned(), "crates/old/src/lib.rs".to_owned())]);
        assert!(evaluate(
            &counts(3_100),
            &committed,
            Some(&Baseline::default()),
            &moved_from,
        )
        .is_empty());
    }

    #[test]
    fn a_declaration_must_name_the_count_of_its_entry() {
        let committed = Baseline::parse(&format!(
            "{RAISE_KEYWORD} {DEMO} 3100 #2555 no split yet\n{DEMO} 3200\n"
        ));
        let failures = evaluate(
            &counts(3_200),
            &committed,
            Some(&baseline(3_000)),
            &no_moves(),
        );
        assert_eq!(failures.len(), 2, "{failures:?}");
        assert!(
            failures
                .iter()
                .any(|failure| failure.contains("the entry may not be raised")),
            "{failures:?}"
        );
        assert!(
            failures
                .iter()
                .any(|failure| failure.contains("declares 3100 lines but its entry allows 3200")),
            "{failures:?}"
        );
    }

    #[test]
    fn a_declaration_without_an_entry_fails() {
        let committed =
            Baseline::parse(&format!("{RAISE_KEYWORD} {DEMO} 3100 #2555 no split yet\n"));
        let failures = evaluate(&counts(3_100), &committed, None, &no_moves());
        assert!(
            failures
                .iter()
                .any(|failure| failure.contains("has no entry for it")),
            "{failures:?}"
        );
    }

    #[test]
    #[should_panic(expected = "after the keyword")]
    fn a_malformed_declaration_panics() {
        let _ = Baseline::parse(&format!("{RAISE_KEYWORD} {DEMO}\n"));
    }

    #[test]
    fn a_grown_file_with_a_lowered_entry_fails_against_the_committed_baseline() {
        let failures = evaluate(&counts(3_100), &baseline(3_000), None, &no_moves());
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(failures[0].contains("baseline allows 3000"), "{failures:?}");
    }

    #[test]
    fn a_file_without_a_merge_base_entry_cannot_cross_the_limit() {
        let failures = evaluate(
            &counts(MAX_LINES + 1),
            &Baseline::default(),
            Some(&Baseline::default()),
            &no_moves(),
        );
        assert_eq!(failures.len(), 2, "{failures:?}");
        assert!(
            failures
                .iter()
                .any(|failure| failure.contains("does not allow an entry")),
            "{failures:?}"
        );
    }

    #[test]
    fn an_entry_that_dropped_to_the_limit_is_removed_rather_than_lowered() {
        let failures = evaluate(&counts(MAX_LINES), &baseline(3_100), None, &no_moves());
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(failures[0].contains("remove the entry"), "{failures:?}");
        assert!(
            !failures[0].contains("lower the baseline to 3000"),
            "{failures:?}"
        );
    }

    #[test]
    fn a_lowered_entry_above_the_limit_is_lowered_to_the_count() {
        let failures = evaluate(&counts(3_050), &baseline(3_100), None, &no_moves());
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(
            failures[0].contains("lower the baseline to 3050"),
            "{failures:?}"
        );
    }

    #[test]
    fn a_change_that_splits_a_file_passes_both_comparisons() {
        let failures = evaluate(
            &counts(2_900),
            &Baseline::default(),
            Some(&baseline(3_100)),
            &no_moves(),
        );
        assert!(failures.is_empty(), "{failures:?}");
    }

    #[test]
    fn the_rendered_baseline_keeps_a_declaration_while_its_entry_stands() {
        let committed =
            Baseline::parse(&format!("{RAISE_KEYWORD} {DEMO} 3100 #2555 no split yet\n"));
        let text = committed.render(&counts(3_100));
        assert!(text.contains(&format!("{RAISE_KEYWORD} {DEMO} 3100 #2555 no split yet")));
        assert!(text.contains(&format!("{DEMO} 3100")));
        assert_eq!(Baseline::parse(&text).raised, committed.raised);
    }

    #[test]
    fn the_rendered_baseline_drops_a_declaration_whose_entry_shrank() {
        let committed =
            Baseline::parse(&format!("{RAISE_KEYWORD} {DEMO} 3100 #2555 no split yet\n"));
        let text = committed.render(&counts(3_050));
        assert!(!text.contains(&format!("{RAISE_KEYWORD} {DEMO}")), "{text}");
    }
}
