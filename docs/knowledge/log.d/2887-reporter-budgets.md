## Unreleased (2026-12-12, per-action reporter budgets, #2887)

- The async Codex `model-request-pre`/`model-request-post` actions now wait
  for the worker's answer on the connection they sent the claim on, up to
  the remaining announced retry deadline (never less than the 0.5 s socket
  timeout), when the daemon announced a retry policy. Without a policy the
  0.5 s bound stands. The claim is never resent.
- The synchronous worker claims keep the 0.5 s socket bound by a named
  constant: Codex and Claude `subagent-start`/`subagent-stop`, Claude
  `prompt-submit`, the Claude turn-end snapshot and its identity repeat.
  They block the provider's next step, so waiting out the deadline would
  add seconds of visible latency under load. A late answer for these
  actions is still lost until #2885 makes the worker authorize the hook
  peer before waiting for its state lock.
- `EXPECTED_INTEGRATION_VERSION` and `POHUNEK_INTEGRATION_VERSION` go 20 to
  21 for every managed asset. Sessions launched after the upgrade get the
  new bytes without a reinstall; running sessions keep the script they
  launched with, and copies in a config home read as outdated until
  `pohunek integration install` runs. No wire, worker-protocol,
  environment or journal change.
