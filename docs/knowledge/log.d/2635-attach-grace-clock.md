## Unreleased (2026-12-02, attach grace clock, #2635)

- A disconnected attach owner's grace now lapses on the daemon's timer at the
  deadline instead of on the next ownership read. The promotion and the
  worker's role update therefore happen before a later terminal query, so a
  worker and a connected `auto` client can no longer both answer it. See
  [Sessions](concepts/sessions.md).
