## Unreleased (2026-12-22, sandboxed sessions: wire and store, #2933)

- `SessionNewParams.sandbox`, `SessionInfo.sandbox` and
  `ProjectInfo.sandbox_required` are on the wire, and store schema 26 keeps
  them. No daemon advertises `session_new_sandbox_supported`: a request for a
  sandbox is refused with `session_new_sandbox_unsupported`, by both clients
  before sending and by the daemon.
