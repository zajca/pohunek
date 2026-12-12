---
kind: fixed
---
The Codex and Claude hook reporters now wait for the worker's answer to the identity report and the Claude release, up to the announced retry deadline, instead of giving up after 0.5 s. A report sent to a busy worker is no longer lost when the reporter exits before the worker processes it. `EXPECTED_INTEGRATION_VERSION` and `POHUNEK_INTEGRATION_VERSION` go 19 to 20 for every managed asset, so installed copies read as outdated until the next `pohunek integration install`. ([#2882](https://github.com/zajca/pohunek/issues/2882))
