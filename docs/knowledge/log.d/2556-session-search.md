## Unreleased (2026-11-28, session search across output rings, #2556)

- `session.search` searches the retained output rings of live sessions with a
  bounded regex: hit cap (per session and overall), deadline, and a result of
  per-hit session target, match cursor and line excerpt, so a client jumps to
  the cursor with `session output`. The scan runs on each session's own worker
  over a snapshot of its ring (worker protocol 10 adds the capability-gated
  `SearchOutput` request, window `9..=10`), and the daemon fans out over the
  selected sessions — an empty target list searches every live managed session
  — off the registry lock, skipping a worker that predates the method instead
  of failing the call. The CLI command is `pohunek session search <regex>
  [--session <target>]... [--all-hosts] --json`. Scrollback stays
  owner-private: excerpts are returned to the caller only, never logged or
  persisted.
