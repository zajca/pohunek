## Unreleased (2026-12-11, daemon fixture snapshots append-only against the merge base, #2839)

- `cargo xtask snapshot-append-only` runs in the `docs` CI job beside the
  file-size ratchet with the same per-event merge base: the body of
  `features.txt`, `floor-rules.txt` and `descriptor-keys.txt` — the raw
  lines from the first data line to the last non-empty line — must be
  exactly the merge-base body, so a row edited, moved, inserted above or
  deleted together with its source fails although the in-tree snapshot
  guards compare only the edited tree. Comment lines before the first
  data line and blank lines after the body may change; every other line,
  comments included, is body.
- Rule C6 of the descriptor key-set guard is decided against the merge
  base by the same check: every appended `required` row needs an
  optional ancestor row appended in the same change, of the same kind
  and origin, at a path the merge base holds no row for. A parent table
  an earlier change appended after the landing block therefore no
  longer satisfies a new required key. The in-tree guard keeps the
  structural necessary condition only and reads no version, so appends
  never turn it red for rows already in the tree. The guard stays
  test-only and never refuses a published descriptor at load (#2835).
  See [Runtime packages](guides/runtime-packages.md).
