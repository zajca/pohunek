## Unreleased (2026-12-22, session move content, #1563)

Runtime packages can declare what a session move carries in a `[transfer]`
table (feature `transfer-v1`, see
[runtime packages](guides/runtime-packages.md#session-transfer)); the Claude
Code, Codex and Pi packages declare it. `service.toml` takes an optional
`[move]` table with the size, age and time limits of a move (see
[setup](guides/setup.md)).

A move names each reason its content cannot travel, warns about what stays and
about untracked files that look like credentials, keeps closed file permissions,
refuses a target that lacks a git filter of the worktree, and checks the size
before the agent stops ([sessions](concepts/sessions.md#custody)).
