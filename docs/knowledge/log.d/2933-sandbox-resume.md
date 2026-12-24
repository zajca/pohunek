## Unreleased (2026-12-23, resuming a sandboxed session, #2933)

- `session resume` of a stopped or lost sandboxed session starts its program
  again on the same session disk, with the files and commits of before. A
  missing session disk refuses with `sandbox_unavailable`; no blank disk takes
  its place.
- Such a session reports that it can resume, although `shell` sessions on the
  host cannot.
