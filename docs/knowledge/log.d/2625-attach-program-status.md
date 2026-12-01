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
  OSC 7501 probe answers or the reply order of #2622. While the session
  runs, a record waits until the forwarded session output is between
  sequences (no escape sequence or UTF-8 character left open), so it never
  splits one of the agent's own sequences; only the newest pending body per
  record is kept, and one that returns to the last written body is dropped.
  The final `error` or `clear` of an ending attach is written at once. While
  the attach menu is open, records go out ahead of the session output the
  menu holds back. Records are
  written only when the client's stdout is a terminal, and a runtime id
  outside the worker identifier grammar is left out of the record. The state source is the
  control-plane subscription the client already holds (`agent_state`,
  `subagent_state`, `session_*` events) plus a `session.inspect` snapshot
  taken after the subscription is up (an `agent_state` older than the newest
  applied activity is skipped; session events carry no activity cursor, so
  once the client has one the activity of that runtime, while it is live,
  comes only from `agent_state`; a lagged subscription re-inspects) — the client never reads the
  screen. The worker does not strip OSC 7501 reports the agent itself prints:
  they pass through to the outer terminal next to the attach client's
  records.
- The emission is on by default (`attach_program_status=false` in
  `attach.conf` turns it off) because a terminal that does not implement the
  protocol ignores unknown OSCs; the off switch exists for terminals that
  misbehave.
- Regression coverage: `crates/cli/tests/attach_program_status.rs` runs a real
  session behind the real daemon and a real attach client on a pseudo
  terminal. One scenario starts from an idle shell, drives
  `working → blocked → idle` through the terminal title and checks the whole
  record stream (exact bytes, `idle` first, the driven states in order, no
  repeated record, `state=clear` on detach last); one starts a raw-mode
  recorder inside the session and proves the typed bytes arrive exactly and
  no 7501 opener reaches the session's PTY input while the records flow; one
  runs a fake agent that reports its own records, so a reported blocked kind
  rides onto the record and a missing one stays off; one stops the session
  while attached and expects exactly one `state=error`, last; one sets
  `attach_program_status=false` and sees no record at all; one runs a fake
  agent that reports working and leaves a CSI sequence open in the same
  write, and the record never lands inside that sequence. Subagent child
  records have no end-to-end scenario yet (#2646).
