## Unreleased (2026-12-01, attach emits the attached session's state as OSC 7501, #2625)

- `pohunek attach` writes the attached session's live agent state to its own
  (outer) terminal as OSC 7501 program-status records. The mapping is the
  daemon's detection translated one-to-one: `working` → `state=working`,
  `blocked` with a reported wait → `state=blocked:kind=…` (a blocked without a
  reported wait sends no `kind`), the first idle → `state=idle`, an idle after
  a turn → `state=done`, a session that exited or was lost → `state=error`, a
  purposeful detach → `state=clear`. Every record carries `app=pohunek` and
  the runtime id (the worker instance id) as a `runtime=` pair — a custom pair
  the protocol ignores today, because no record key can hold a runtime id: an
  `id` segment is capped at 32 bytes. Provider subagents are reported as child
  records `id=sub/<subagent-id>` with a `title` label when the provider names
  one.
- The records are the attach client's own output: they are queued with its
  other terminal output and never written into the attach stream, so they
  cannot reach the session's PTY input, and they do not touch the worker's
  OSC 7501 probe answers or the reply order of #2622. The state source is the
  control-plane subscription the client already holds (`agent_state`,
  `subagent_state`, `session_*` events) plus the first `session.inspect`
  snapshot — the client never reads the screen.
- The emission is on by default (`attach_program_status=false` in
  `attach.conf` turns it off) because a terminal that does not implement the
  protocol ignores unknown OSCs; the off switch exists for terminals that
  misbehave.
- Regression coverage: `crates/cli/tests/attach_program_status.rs` runs a real
  shell session behind the real daemon and a real attach client on a pseudo
  terminal, drives `working → blocked → idle` through the terminal title, and
  asserts the exact record bytes on the client side plus `state=clear` on
  detach; a second scenario starts a raw-mode recorder inside the session and
  proves the typed bytes arrive exactly and no 7501 opener reaches the
  session's PTY input while the records flow.
