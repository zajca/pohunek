## Unreleased (2026-12-11, daemon fixture snapshots append-only against the merge base, #2839)

- `cargo xtask snapshot-append-only` runs in the `docs` CI job beside the
  file-size ratchet with the same per-event merge base: every data line of
  `features.txt`, `floor-rules.txt` and `descriptor-keys.txt` at the merge
  base must be a prefix of the head file (comment and empty lines may
  change, except the `# landing block ends` marker, which is a data line
  for `descriptor-keys.txt` because the guard derives the landing
  boundary from it), so a row edited, moved, inserted above or deleted together with
  its source fails although the in-tree snapshot guards compare only the
  edited tree. For `descriptor-keys.txt` the landing block is that prefix
  and later rows are only appended.
- Rule C6 of the descriptor key-set guard additionally requires the parent
  table's feature to be unreleased (its `since` greater than the crate's
  package version): a parent table an earlier, already released change
  appended after the landing block no longer satisfies a new required key.
  The guard stays test-only and never refuses a published descriptor at
  load (#2835). See
  [Runtime packages](guides/runtime-packages.md).
