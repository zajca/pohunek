## Unreleased (2026-12-02, provider error condition, #2656)

- A turn that ended on a provider error is a session condition instead of a
  finished turn. Pi reports it on OSC 7501 (`state=error` with the error's first
  line as `msg`); the daemon maps that line to the closed reason classes
  `credential`, `rate_limit`, `overloaded` and `other`, keeps the activity at the
  closest existing state (`idle`: the program is at its prompt), reports
  `agent_error` (`class` and `at_ms`), and never puts the program's own text on
  the wire, in a log or in an error. The failure's HTTP status decides the class
  first, whether it leads the line (`Error: 401 …`) or sits in parentheses
  before a colon (`Azure OpenAI API error (401): …`, the shape Pi writes
  whenever a provider passes a prefix, also when it wraps the failure again in
  a context or compaction step); the provider's error names decide only when no
  status is named, and a number in the message is prose. A restated record keeps
  the time the class was first reported, so `agent_error_age` does not reset; a
  record the program reports again after another recorded state cleared the
  condition carries a new time, while a dialog only the screen sees hides the
  condition and returns the same one. `session.list`, `session.inspect`, the
  `agent_state` event and the `session.wait` turn progress carry the condition,
  and the client-side condition reads `error` instead of `running`, so a
  manager, a board or a tray notices without reading screens. It clears on the
  next turn and a completed turn after it keeps no stale error. The failed turn
  is a `turn_error` turn event, not a `turn_completed` one, so a watcher that
  waits on it wakes. The fields are additive, so no protocol version changes.
  Pi reports the condition in this release. Claude Code has a structured
  failure signal too, its `StopFailure` hook's typed `error`
  (`rate_limit`, `overloaded`, `authentication_failed`, `billing_error`,
  `server_error`, `max_output_tokens`, `unknown`), which already becomes a
  `turn_error`; mapping it to `agent_error` is follow-up work. See
  [Sessions](concepts/sessions.md) and the [Pi package](guides/pi-package.md).
