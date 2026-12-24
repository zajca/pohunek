## Unreleased (2026-12-23, reviewing and taking sandboxed work, #2933)

`session.diff` of a sandboxed session shows the commits and the uncommitted
changes as two labelled parts and carries `sandbox`; a terminal is shown the
guest's control characters written out. `sandbox.take` names exactly what it
would write (a name too long for the answer is shown shortened, without its
bytes), a link that leads out of the repository or into or through a submodule, or cannot
be followed, and a submodule of a listed name, are asked about at every take and
said not to be examined, a refusal prints a command that
is held to the refused state (`--expect`), and `sandbox_import_refused` says that nothing came out.
The import limits the paths a tree expands to and each session's result
repository keeps only the last commits and snapshot
(`crates/daemon/src/session/sandbox/repository.rs`).
`sandbox.take` and the diff of a sandboxed session wait up to 15 minutes unless
the caller chose a timeout; other diffs keep the ordinary one. Commands shown
for a session of a remote host name the host (those of `plugin`, `service`,
`setup`, `integration`, `daemon` and `doctor` are to be run on it), a take of a running session says
that later work is not included, `HEAD` is refused as a branch, and both work on
a bare project under `safe.bareRepository=explicit`.
