## Unreleased (2026-12-22, startup retirements share one budget, #2919)

- Startup reconciliation waits at most 15 s in total for worker jobs to retire,
  so a generation whose process cannot be reaped no longer keeps the daemon
  from reporting readiness within the start timeout. A retirement the budget
  does not cover is a failed one: the session stays `reconnecting` with
  `runtime_supervision_unavailable` and the background retry finishes it. See
  [sessions](concepts/sessions.md) and the
  [runtime runbook](runbooks/debug-session-runtime.md).
