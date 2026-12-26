## Unreleased (2026-12-26, supervision retry isolation and startup sweep budget, #2925)

The background supervision retry serves up to eight pending sessions at once
(one pass per session), so a stuck worker job holding its supervisor settle
bound no longer delays healthy sessions waiting behind it. During daemon
startup, lost-runtime process sweeps and surveys share the existing 15 s
startup budget with worker job retirements; a sweep the budget does not cover
defers its session as `reconnecting` (`runtime_supervision_unavailable`)
without retiring its job or publishing it as ended, and the background retry
finishes it with no budget. See [concepts/sessions.md](concepts/sessions.md)
and [runbooks/debug-session-runtime.md](runbooks/debug-session-runtime.md).
