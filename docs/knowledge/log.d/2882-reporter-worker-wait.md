## Unreleased (2026-12-12, hook reporter waits for the worker answer, #2882)

- The Codex `session` action, the Claude `session` action and the Claude
  `release` action wait for the worker's answer on the connection they sent
  the report on, up to the remaining announced retry deadline (never less
  than the 0.5 s socket timeout), when the daemon announced a retry policy.
  Without a policy the 0.5 s bound stands, the daemon fallback keeps 0.5 s,
  and the Claude `stop` repeat of the identity report keeps 0.5 s. The
  report is never resent: a worker-route timeout still traces
  `worker_timeout` and falls back. No wire, worker-protocol, environment or
  journal change.
- Why: the worker rechecks the reporting process when it processes the
  report, so a reporter that exits after a 0.5 s timeout loses its report
  permanently (no native reference reaches the daemon). Waiting keeps the
  reporter alive until the worker decides; the worker still refuses a
  report whose reporter exited, as the worker-boundary scenarios pin.
- `EXPECTED_INTEGRATION_VERSION` and `POHUNEK_INTEGRATION_VERSION` go 19 to
  20 for every managed asset. Sessions launched after the upgrade get the
  new bytes without a reinstall; running sessions keep the script they
  launched with, and copies in a config home read as outdated until
  `pohunek integration install` runs.
