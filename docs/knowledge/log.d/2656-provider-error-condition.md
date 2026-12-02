## Unreleased (2026-12-02, provider error condition, #2656)

- A turn that ended on a provider error is a session condition instead of a
  finished turn. Pi reports it on OSC 7501 (`state=error` with the error's first
  line as `msg`); the daemon maps that line to the closed reason classes
  `credential`, `rate_limit`, `overloaded` and `other`, keeps the activity at the
  closest existing state (`idle`: the program is at its prompt), reports
  `agent_error` (`class` and `at_ms`), and never puts the program's own text on
  the wire, in a log or in an error. `session.list`, `session.inspect`, the
  `agent_state` event and the `session.wait` turn progress carry the condition,
  and the client-side condition reads `error` instead of `running`, so a
  manager, a board or a tray notices without reading screens. It clears on the
  next turn and a completed turn after it keeps no stale error. The fields are
  additive, so no protocol version changes. Claude Code and Codex report no
  structured error state, so their only failure surface stays transcript text
  and this release reports the condition for Pi. See
  [Sessions](concepts/sessions.md) and the [Pi package](guides/pi-package.md).
