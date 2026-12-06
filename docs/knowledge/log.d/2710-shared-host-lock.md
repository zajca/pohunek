## Unreleased (2026-12-05, shared host lock for unreadable-holder tests, #2710)

- Test hosts only: a registry that observes the real process table takes the
  host lock of unreadable-holder tests shared, and a test that starts such a
  holder takes it exclusively. A `test-util` build of `pohunekd` takes it for
  the process lifetime on a background thread, so readiness does not wait;
  only reading process ownership markers waits for an exclusive holder. The
  release daemon does not compile this. A static guard in `xtask` fails a
  producer without the exclusive lock.
