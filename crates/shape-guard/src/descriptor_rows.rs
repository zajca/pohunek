//! Row columns and the shared C6 predicate of the descriptor key-set guard.
//!
//! The daemon guard uses these helpers in-tree (its `before` rows are the
//! landing block) and `cargo xtask snapshot-append-only` uses them against
//! the merge base (its `before` rows are the merge-base snapshot). Keeping
//! one predicate in this crate means the two halves can never disagree
//! about what counts as a new parent table.

// Rust guideline compliant 2026-12-11

/// One data row of `descriptor-keys.txt`: its 1-based line in the file and
/// the five whitespace-separated columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotRow<'a> {
    /// 1-based line number of the row in its file.
    pub line: usize,
    /// Row kind column (`runtime`, `manifest`, ...).
    pub kind: &'a str,
    /// Dotted key path column.
    pub path: &'a str,
    /// Value shape column.
    pub shape: &'a str,
    /// `required`, `optional` or `-`.
    pub status: &'a str,
    /// Owning feature column (`baseline` for landing rows).
    pub origin: &'a str,
}

/// Splits one snapshot line into its five columns.
///
/// # Errors
///
/// A message when the line does not hold exactly five whitespace-separated
/// columns.
pub fn split_row(line: &str) -> Result<[&str; 5], String> {
    let mut parts = line.split_whitespace();
    let (Some(kind), Some(path), Some(shape), Some(status), Some(origin), extra) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return Err(format!(
            "expected `<kind> <path> <shape> <status> <origin>`, found `{line}`"
        ));
    };
    if extra.is_some() {
        return Err(format!("expected five columns, found `{line}`"));
    }
    Ok([kind, path, shape, status, origin])
}

/// The dotted prefixes of `path` from longest to shortest, each proper:
/// `a.b.c` yields `a.b`, `a`. A prefix that is an array item row also
/// yields its `[]`-stripped form: `a[].b` yields `a[]`, `a`, so the array
/// row `a` counts as an ancestor of its item keys (the C6 parent of
/// `a[].b` is `a`, as with the `owned_helpers` pattern).
#[must_use]
pub fn ancestors(path: &str) -> Vec<String> {
    let mut prefixes = Vec::new();
    let mut rest = path;
    while let Some(index) = rest.rfind('.') {
        rest = &rest[..index];
        prefixes.push(rest.to_owned());
    }
    let mut out = Vec::new();
    for prefix in prefixes {
        if !out.contains(&prefix) {
            out.push(prefix.clone());
        }
        if let Some(stripped) = prefix.strip_suffix("[]") {
            let stripped = stripped.to_owned();
            if !out.contains(&stripped) {
                out.push(stripped);
            }
        }
    }
    out
}

/// The first appended `required` row with no new parent, or `None`.
///
/// Every row of `appended` with status `required` needs a row of
/// `appended` that meets all of these: `optional`, the same kind and
/// origin, a path in [`ancestors`] of the required row's path (via the
/// required row's own slice position coming after the candidate — the
/// caller slices keep file order), and no row of the same kind at that
/// path, with any shape, among `before`; the candidate must also be the
/// first appended row at its `(kind, path)`. Rows of `before` are never
/// judged: only rows a change appends can violate C6, so a row that was
/// legitimate when it landed stays green at every later release.
#[must_use]
pub fn unparented_required<'r, 'a>(
    before: &'r [SnapshotRow<'a>],
    appended: &'r [SnapshotRow<'a>],
) -> Option<&'r SnapshotRow<'a>> {
    for (index, row) in appended.iter().enumerate() {
        if row.status != "required" {
            continue;
        }
        let ancestors = ancestors(row.path);
        let has_parent =
            appended[..index]
                .iter()
                .enumerate()
                .any(|(candidate_index, candidate)| {
                    candidate.status == "optional"
                        && candidate.kind == row.kind
                        && candidate.origin == row.origin
                        && ancestors.iter().any(|ancestor| ancestor == candidate.path)
                        && !before
                            .iter()
                            .any(|base| base.kind == candidate.kind && base.path == candidate.path)
                        && appended[..candidate_index].iter().all(|earlier| {
                            earlier.kind != candidate.kind || earlier.path != candidate.path
                        })
                });
        if !has_parent {
            return Some(row);
        }
    }
    None
}
