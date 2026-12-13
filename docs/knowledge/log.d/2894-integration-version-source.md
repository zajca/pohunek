## Unreleased (2026-12-13, integration version names its source, #2894)

- The update-after-release runbook and the Claude package guide no longer
  state a hard-coded integration asset version as the current one. Both name
  `EXPECTED_INTEGRATION_VERSION` (`crates/protocol/src/integration.rs`) as the
  source of the current value; the runbook keeps the value at the time of
  writing for an operator reading it offline. The public API likewise names
  the constant instead of repeating its number in the two places that
  described the shipped hooks. Historical entries (this log, the changelog
  history) keep the numbers of the releases they describe.
