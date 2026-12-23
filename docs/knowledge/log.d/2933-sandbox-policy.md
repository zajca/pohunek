## Unreleased (2026-12-23, projects that require a sandbox, #2933)

A project requires a sandbox by the owner's `project set --sandbox required` or
by `.pohunek/sandbox.toml` in a checkout or commit of its repository.
`crates/daemon/src/sandbox_policy.rs` answers it when a create starts, on the
commit about to be checked out, and before any program starts on the host. Only
the owner's `--sandbox off` sets a requirement aside, and one that cannot be met
refuses the start.

The host rules of a sandboxed session are decided by its record: no directory of
its guest is looked up on the host and none of its repository hooks runs.
