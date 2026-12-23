## Unreleased (2026-12-23, work out of a sandboxed session, #2933)

A sandboxed session has no working tree on the host. `session.diff` compares
trees of its result repository, and `sandbox.take`
(`crates/daemon/src/session/sandbox/take.rs`) is the only step that writes the
work into the owner's repository.
