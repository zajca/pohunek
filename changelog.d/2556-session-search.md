---
kind: added
---
`pohunek session search <regex> [--session <target>]... [--all-hosts] --json`
searches the retained output rings of live sessions with a bounded regex. The
work is bounded on every side: a per-session hit cap (default 64), an overall
hit cap (default 128), and a deadline (default 10 s, ceiling 30 s). Each hit
carries the session target, the match cursor, and a line excerpt, so a client
jumps straight to the cursor with `session output`. The scan runs on each
session's own worker over a snapshot of its ring, and the daemon fans out over
the selected sessions — without `--session`, every live session on the host.
A worker that predates the method is skipped (`search_unsupported`), and an
invalid regex is the typed `session_search_pattern_invalid` error. Scrollback
stays owner-private: excerpts are returned to the caller only, never logged.
