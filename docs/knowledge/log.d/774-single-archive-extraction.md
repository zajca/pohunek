## Unreleased (2026-12-05, one nextest archive extraction per checkout, #774)

- `scripts/test-partitions` extracts a nextest archive once per checkout
  instead of once per invocation. After a successful list it records the
  archive's SHA-256, the digests of the extracted metadata files and the stat
  fingerprint (size, inode, mtime, ctime) of the extracted binaries in `target/nextest/extraction-provenance.json`; a later invocation
  reuses the extraction only while the record matches the archive it is given
  and the files on disk (a build that rewrote a binary invalidates it), and
  otherwise removes the record and extracts again. The heavy CI job's
  `check --parts`, `check-ignored-buckets` and `run heavy --part` steps share
  one extraction, as do `check-macos` and `run-macos`.
