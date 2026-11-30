## Unreleased (2026-11-28, session search across output rings, #2556)

- `session.search` searches the retained output rings of live sessions with a
  bounded regex: hit cap (per session and overall), deadline, and a
  serialized-result ceiling, and a result of per-hit session target, match
  cursor and line excerpt (clipped at a UTF-8 character boundary), so a
  client jumps to the cursor with `session output`. Each scan runs on the
  session's own worker over a snapshot of its ring — one transient ring copy
  per scan, at most eight in flight — on a dedicated data stream off the
  worker's control connection (worker protocol 10 adds the capability-gated
  `SearchOutput` open and the `Search` stream mode, window `8..=10`; version 9
  never shipped, and the shipped release's workers negotiating at most 8 must
  stay adoptable), so input, resize and event forwarding never wait behind a
  search. The daemon fans out over the selected sessions — an empty target
  list searches every live managed session — skipping a worker that predates
  the method (`search_unsupported`) or whose scan would start after the
  deadline (`deadline_truncated`) instead of failing the call. The skip-reason
  enum is tolerant on clients: an unknown value from a newer daemon decodes as
  `unknown` and displays as `unknown`. The CLI command is `pohunek session
  search <regex> [--session <target>]... [--all-hosts] --json`; with targets on
  several hosts, `--json` prints one `{hosts: [...]}` document. Scrollback
  stays owner-private: excerpts are returned to the caller only, never logged
  or persisted.
