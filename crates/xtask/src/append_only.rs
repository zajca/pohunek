//! Append-only check of the daemon fixture snapshots against the merge base.
//!
//! The in-tree guards compare each snapshot with the tree that holds it, so a
//! change that edits or deletes a row together with its source passes. [`run`]
//! therefore compares every snapshot with the file at the merge base of `HEAD`
//! and a base revision: the base file's data lines must be a prefix of the
//! head file's. For `descriptor-keys.txt` that is the landing block unchanged
//! with rows only appended after it; for `features.txt` and `floor-rules.txt`
//! it is the same rule over the whole file. Comment and empty lines are not
//! data lines and may change, so a header comment can be edited while the
//! rows stay append-only — with one exception: the `# landing block ends`
//! marker of `descriptor-keys.txt` is a data line for this check, because
//! the descriptor guard derives the landing boundary from that exact comment.
//! Moving, deleting or duplicating it would silently reclassify landing rows
//! as post-landing appends, so the prefix rule freezes its position among
//! the data lines.
//!
//! A snapshot absent at the merge base passes with a note: the change that
//! introduces it has nothing to be a prefix of. A missing head file fails, and
//! a base revision with no merge base is a usage error, never a pass.

// Rust guideline compliant 2026-12-11

use std::fs;
use std::path::Path;

use crate::affected::{command_output, merge_base, resolve_base, GIT};
use crate::XtaskError;

/// Workspace-relative paths of the append-only daemon fixture snapshots.
pub const SNAPSHOTS: [&str; 3] = [
    "crates/daemon/src/agent/host/fixtures/features.txt",
    "crates/daemon/src/agent/host/fixtures/floor-rules.txt",
    "crates/daemon/src/agent/host/fixtures/descriptor-keys.txt",
];

/// Process exit code of a rejected change, so a workflow tells a failed gate
/// from a refused invocation.
const GATE_FAILED_EXIT_CODE: i32 = 1;

/// Options of `cargo xtask snapshot-append-only`.
#[derive(Debug, clap::Args)]
pub struct Options {
    /// A git revision whose merge base with `HEAD` holds the snapshots every
    /// head file is compared with. Defaults to the first of `origin/main` and
    /// `main` that names a commit.
    #[arg(long, value_name = "REV")]
    pub base: Option<String>,
}

/// The comment that ends the landing block of `descriptor-keys.txt`; the
/// descriptor guard derives the landing boundary from this exact line.
pub const LANDING_MARKER: &str = "# landing block ends";

/// The data lines of a snapshot: every non-empty line that is not a comment,
/// plus — for `descriptor-keys.txt` only — the [`LANDING_MARKER`] line, whose
/// position freezes the landing boundary the guard reads it from. The marker
/// is recognised with exactly the guard's `line.trim()` normalisation, so a
/// marker line with trailing whitespace is a data line here too; the raw
/// line is kept, so the prefix comparison still refuses the whitespace
/// change itself.
#[must_use]
pub fn data_lines<'a>(path: &str, text: &'a str) -> Vec<&'a str> {
    let is_descriptor_keys = path.ends_with("descriptor-keys.txt");
    text.lines()
        .filter(|line| {
            let trimmed_start = line.trim_start();
            if trimmed_start.is_empty() {
                return false;
            }
            if trimmed_start.starts_with('#') {
                return is_descriptor_keys && line.trim() == LANDING_MARKER;
            }
            true
        })
        .collect()
}

/// Why `head` is not an append-only extension of `base`, or `None` when the
/// base data lines are a prefix of the head data lines.
#[must_use]
pub fn first_violation(path: &str, base: &str, head: &str) -> Option<String> {
    let base_lines = data_lines(path, base);
    let head_lines = data_lines(path, head);
    for (index, base_line) in base_lines.iter().enumerate() {
        let line_number = index + 1;
        match head_lines.get(index) {
            Some(head_line) if head_line == base_line => {}
            Some(head_line) => {
                return Some(format!(
                    "{path}: data line {line_number} is `{head_line}`, the merge base has \
                     `{base_line}`.\n  Append new rows only; never edit, move or insert above \
                     existing rows (comment and empty lines may change, except the \
                     `# landing block ends` marker)."
                ));
            }
            None => {
                return Some(format!(
                    "{path}: data line {line_number} `{base_line}` is missing at HEAD; the \
                     head ends after {} data lines.\n  Append new rows only; never delete an \
                     existing row (comment and empty lines may change, except the \
                     `# landing block ends` marker).",
                    head_lines.len()
                ));
            }
        }
    }
    None
}

/// Runs `cargo xtask snapshot-append-only`, printing one line per violation.
///
/// # Errors
///
/// Returns [`XtaskError::Io`] when a head snapshot cannot be read,
/// [`XtaskError::Usage`] when the base revision cannot be resolved or has no
/// merge base with `HEAD`, and [`XtaskError::ExitCode`] with
/// [`GATE_FAILED_EXIT_CODE`] when a snapshot at the merge base is not a prefix
/// of the head file.
pub fn run(root: &Path, options: &Options) -> Result<(), XtaskError> {
    let revision = resolve_base(root, options.base.as_deref())?;
    let commit = merge_base(root, &revision)?;
    if commit.is_empty() {
        return Err(XtaskError::Usage(format!(
            "snapshot-append-only: `{revision}` has no merge base with HEAD, so the \
             snapshots cannot be compared"
        )));
    }
    let mut failures = Vec::new();
    let mut checked = 0_usize;
    for path in SNAPSHOTS {
        let head_path = root.join(path);
        let head = fs::read_to_string(&head_path).map_err(|source| XtaskError::Io {
            path: head_path.clone(),
            source,
        })?;
        let listed = command_output(root, GIT, &["ls-tree", "--name-only", &commit, path])?;
        if String::from_utf8_lossy(&listed).trim().is_empty() {
            println!(
                "snapshot-append-only: {path} is absent at the merge base; the introducing \
                 change has nothing to be a prefix of"
            );
            continue;
        }
        let base = command_output(
            root,
            GIT,
            &["show", "--end-of-options", &format!("{commit}:{path}")],
        )?;
        let base_text = String::from_utf8_lossy(&base);
        if let Some(violation) = first_violation(path, &base_text, &head) {
            failures.push(violation);
        }
        checked += 1;
    }
    if failures.is_empty() {
        println!(
            "snapshot-append-only ok: {checked} snapshots are append-only against the merge \
             base with `{revision}`"
        );
        return Ok(());
    }
    for failure in &failures {
        eprintln!("{failure}");
    }
    Err(XtaskError::ExitCode(GATE_FAILED_EXIT_CODE))
}
