---
kind: changed
---
The update-after-release runbook named integration asset version 18 while the shipped hooks carry `EXPECTED_INTEGRATION_VERSION` 21. The runbook, the Claude package guide and the public API now name `EXPECTED_INTEGRATION_VERSION` (`crates/protocol/src/integration.rs`) as the source of the current value instead of repeating a number that goes stale at the next bump; the runbook keeps the current value for an operator reading it offline. ([#2894](https://github.com/zajca/pohunek/issues/2894))
