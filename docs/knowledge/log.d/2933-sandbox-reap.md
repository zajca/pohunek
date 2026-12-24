## Unreleased (2026-12-22, reaping a sandbox instance, #2933)

- `reap` answers `Gone` only when every recorded process is known to have ended:
  a process status that cannot be read is an error, and a record without the
  jail's own process is refused. A reaped instance keeps its session disk and
  the record of its launch gate, and loses its run files.
