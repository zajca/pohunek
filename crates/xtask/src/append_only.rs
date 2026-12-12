//! Append-only check of the daemon fixture snapshots against the merge base.
//!
//! The in-tree guards compare each snapshot with the tree that holds it, so a
//! change that edits or deletes a row together with its source passes. This
//! check compares the working tree against the merge base instead: the
//! *body* of each snapshot — the raw lines from the first data line to the
//! last non-empty line — must start with exactly the merge-base body, so
//! new rows only ever append after it. Comment lines before the first data
//! line and blank lines after the body may change freely; every other
//! line, comments included, is body.
//!
//! `descriptor-keys.txt` carries one more rule (C6 of the descriptor
//! guard): a required row appended after the body must sit below an
//! optional parent row appended in the same change, at a path the merge
//! base holds no row for. The same predicate judges the daemon guard
//! in-tree, with the landing block as `before`; here `before` is the
//! merge-base snapshot, which is what makes a parent appended by an
//! earlier change fail. That rule reads no version: released and
//! unreleased parents are judged by the same rows.
//!
//! `features.txt` carries the `since` rule (#2851): `since` is floor data
//! the plugin index derives admission floors from, so a row appended in a
//! change must name a `since` strictly greater than the highest released
//! `v*` tag. "Released" is every `v<semver>` tag in the local repository,
//! including tags not on `main` (a maintenance release ships elsewhere
//! but has still shipped); the maximum is the fail-closed reading. Tags
//! come from local git, never the network, and when the repository holds
//! no `v*` tag the check refuses the invocation rather than passing
//! open — CI fetches tags explicitly.
//!
//! A snapshot absent at the merge base passes with a note: the change that
//! introduces it has nothing to be a prefix of. A missing head file fails, and
//! a base revision with no merge base is a usage error, never a pass.

// Rust guideline compliant 2026-12-11

use std::fs;
use std::path::Path;

use persisted_shape::descriptor_rows::{split_row, unparented_required, SnapshotRow};

use crate::affected::{command_output, merge_base, resolve_base, GIT};
use crate::XtaskError;

/// Workspace-relative paths of the append-only daemon fixture snapshots.
pub const SNAPSHOTS: [&str; 3] = [
    "crates/daemon/src/agent/host/fixtures/features.txt",
    "crates/daemon/src/agent/host/fixtures/floor-rules.txt",
    "crates/daemon/src/agent/host/fixtures/descriptor-keys.txt",
];

/// The descriptor snapshot, whose appended required rows C6 judges.
const DESCRIPTOR_KEYS: &str = "crates/daemon/src/agent/host/fixtures/descriptor-keys.txt";

/// The features snapshot, whose appended rows the `since` rule judges.
const FEATURES: &str = "crates/daemon/src/agent/host/fixtures/features.txt";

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

/// Whether `line` is a data line: non-empty and not a comment (`#` after
/// trimming leading whitespace).
fn is_data_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    !trimmed.is_empty() && !trimmed.starts_with('#')
}

/// The body of one snapshot: the raw lines from the first data line to the
/// last non-empty line, inclusive. Every line in between is body, comments
/// included, so moving the landing marker fails as an edited body row. A
/// snapshot with no data line has an empty body.
#[must_use]
pub fn body(text: &str) -> Vec<&str> {
    let lines: Vec<&str> = text.lines().collect();
    let Some(first) = lines.iter().position(|line| is_data_line(line)) else {
        return Vec::new();
    };
    let last = lines
        .iter()
        .rposition(|line| !line.trim().is_empty())
        .expect("the first data line is non-empty");
    lines[first..=last].to_vec()
}

/// The first way `head` violates append-only against `base`: a body
/// position whose raw line differs, or a base body longer than the head
/// body. `None` when the head body starts with the whole base body (or the
/// base body is empty).
#[must_use]
pub fn first_violation(path: &str, base: &str, head: &str) -> Option<String> {
    let base_body = body(base);
    let head_body = body(head);
    for (index, base_line) in base_body.iter().enumerate() {
        match head_body.get(index) {
            Some(head_line) if head_line == base_line => {}
            Some(head_line) => {
                return Some(format!(
                    "{path}: line {} changed from `{base_line}` to `{head_line}`; \
                     snapshot rows are append-only, append a new row after the last row instead",
                    index + 1
                ));
            }
            None => {
                return Some(format!(
                    "{path}: line {} `{base_line}` is missing; \
                     snapshot rows are append-only, append a new row after the last row instead",
                    index + 1
                ));
            }
        }
    }
    None
}

/// The data rows of the appended tail of `descriptor-keys.txt`: the body
/// lines after the base body length, parsed and numbered by their position
/// in the head body. A malformed appended line is a gate failure naming
/// its line; the daemon guard's own parse refuses malformed lines in the
/// base body too.
fn appended_rows<'a>(
    path: &str,
    base_body: &[&str],
    head_body: &'a [&'a str],
) -> Result<Vec<SnapshotRow<'a>>, Option<String>> {
    let mut rows = Vec::new();
    for (offset, line) in head_body.iter().enumerate().skip(base_body.len()) {
        let line_no = offset + 1;
        if !is_data_line(line) {
            continue;
        }
        let [kind, row_path, shape, status, origin] = split_row(line).map_err(|error| {
            Some(format!(
                "{path}: body line {line_no} is not a five-column snapshot row ({error}): `{line}`"
            ))
        })?;
        rows.push(SnapshotRow {
            line: line_no,
            kind,
            path: row_path,
            shape,
            status,
            origin,
        });
    }
    Ok(rows)
}

/// The data rows of a base body, for the C6 `before` set. Malformed base
/// lines become no row: the merge base is already merged history, and the
/// installed tree is parse-checked by the daemon guard.
fn base_rows<'a>(base_body: &'a [&'a str]) -> Vec<SnapshotRow<'a>> {
    let mut rows = Vec::new();
    for (offset, line) in base_body.iter().enumerate() {
        if !is_data_line(line) {
            continue;
        }
        if let Ok([kind, row_path, shape, status, origin]) = split_row(line) {
            rows.push(SnapshotRow {
                line: offset + 1,
                kind,
                path: row_path,
                shape,
                status,
                origin,
            });
        }
    }
    rows
}

/// C6 against the merge base: every required row appended after the base
/// body needs an optional ancestor row appended in the same change, at a
/// path the merge base holds no row of the same kind for. `appended_rows`
/// keeps file order and the predicate mirrors the daemon guard's in-tree
/// side exactly, with the merge-base rows as `before`.
fn c6_violation(path: &str, base: &str, head: &str) -> Option<String> {
    let base_body = body(base);
    let head_body = body(head);
    let appended = match appended_rows(path, &base_body, &head_body) {
        Ok(rows) => rows,
        Err(violation) => return violation,
    };
    let before = base_rows(&base_body);
    unparented_required(&before, &appended).map(|row| {
        format!(
            "{path}: body line {} `{} {} {} {} {}` is required, but no optional parent row \
             was appended with it in this change at a path the merge base has no row for; \
             a new required key needs a newly gated optional parent table appended in the \
             same change",
            row.line, row.kind, row.path, row.shape, row.status, row.origin
        )
    })
}

/// The highest released version among `tags`: every `v<semver>` tag
/// counts, on `main` or not, because a shipped maintenance release has
/// shipped. Non-semver `v*` tags are ignored. `None` when the repository
/// holds no release tag at all.
#[must_use]
pub fn highest_release<'a>(tags: impl Iterator<Item = &'a str>) -> Option<semver::Version> {
    tags.filter_map(|tag| tag.strip_prefix('v'))
        .filter_map(|version| semver::Version::parse(version).ok())
        .max()
}

/// Why an appended `features.txt` row breaks the `since` rule, or `None`:
/// its `since` is not strictly greater than `highest`, the highest
/// released `v*` tag. A row that is not `<id> <since>` fails here too.
#[must_use]
pub fn since_violation(
    path: &str,
    line_no: usize,
    line: &str,
    highest: &semver::Version,
) -> Option<String> {
    let mut columns = line.split_whitespace();
    let (Some(_id), Some(since_text), None) = (columns.next(), columns.next(), columns.next())
    else {
        return Some(format!(
            "{path}: body line {line_no} is not a two-column `<id> <since>` features row: `{line}`"
        ));
    };
    let Ok(since) = semver::Version::parse(since_text) else {
        return Some(format!(
            "{path}: body line {line_no} has no semver `since` (`{since_text}`): `{line}`; \
             an appended row names the release that first has the feature"
        ));
    };
    (since <= *highest).then(|| {
        format!(
            "{path}: body line {line_no} `{line}` has `since` {since}, which is not greater \
             than the highest released tag v{highest}; an appended feature row must name \
             a release that has not shipped yet, or plugin-index floors derived from it \
             would name a core that lacks the feature (#2851)"
        )
    })
}

/// The `since` violations of the rows `features.txt` appends after the
/// base body. Rows at the merge base are never judged again.
fn since_violations(path: &str, base: &str, head: &str, highest: &semver::Version) -> Vec<String> {
    let base_len = body(base).len();
    body(head)
        .iter()
        .enumerate()
        .skip(base_len)
        .filter(|(_offset, line)| is_data_line(line))
        .filter_map(|(offset, line)| since_violation(path, offset + 1, line, highest))
        .collect()
}

/// Runs `cargo xtask snapshot-append-only`, printing one line per violation.
///
/// # Errors
///
/// Returns [`XtaskError::Io`] when a head snapshot cannot be read,
/// [`XtaskError::Usage`] when the base revision cannot be resolved or has no
/// merge base with `HEAD`, and [`XtaskError::ExitCode`] with
/// [`GATE_FAILED_EXIT_CODE`] when a head body does not start with its
/// merge-base body or an appended required row has no new parent.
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
        } else if path == FEATURES {
            let tag_output = command_output(
                root,
                GIT,
                &["tag", "--list", "v*", "--format=%(refname:short)"],
            )?;
            let Some(highest) = highest_release(String::from_utf8_lossy(&tag_output).lines())
            else {
                return Err(XtaskError::Usage(
                    "snapshot-append-only: no released `v*` tag found, so the `since` rule of \
                     `features.txt` cannot be judged; fetch the tags (`git fetch --tags`) — \
                     the check fails closed rather than passing without them (#2851)"
                        .to_owned(),
                ));
            };
            failures.extend(since_violations(path, &base_text, &head, &highest));
        } else if path == DESCRIPTOR_KEYS {
            if let Some(violation) = c6_violation(path, &base_text, &head) {
                failures.push(violation);
            }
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
