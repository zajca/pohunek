## Unreleased (2026-12-02, Claude StopFailure condition, #2668)

- The managed Claude `StopFailure` hook maps the payload's typed `error` to the
  same closed `agent_error` classes Pi reports: `rate_limit` to `rate_limit`,
  `overloaded` to `overloaded`, `authentication_failed` and `billing_error` to
  `credential`, and every other value to `other`. A payload with no `error`
  sends no class, so the session shows no condition rather than a guessed
  `other`. The hook never reads `error_details` or `last_assistant_message`, so
  provider text and key material never reach the daemon, a log, an error or the
  wire. The condition follows Pi's lifecycle: present from the report until the
  next turn, cleared by a `working` edge, never stored, and
  `SessionInfo::condition()` reads `error` while it is set. The integration
  asset is version 18; `pohunek service upgrade`, or `integration install` on a
  home with installed hooks, refreshes an older reporter. See
  [Sessions](concepts/sessions.md), the [Claude package](guides/claude-package.md)
  and the `agent_error` field in `docs/public-api.md`.
