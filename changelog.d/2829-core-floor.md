---
kind: changed
---
Index admission proves an entry's core floor instead of trusting its declared range: `cargo xtask index check-entry --stage core-floor --archive <FILE>` verifies the archive against the entry's digest, computes the floor from the descriptor's required features, its `runtime_api` and the descriptor-schema changes no feature gate expresses (the `[fork]` table 0.40.x required, a non-bool `native_reference.assign_fork`, and the detection-manifest `authority_from` / `below_authority` keys, all from 0.41.0), and refuses a range that admits a core below it. A declared floor above the computed one passes and prints both bounds, so a floor copied from `built_with` is visible instead of silently excluding older cores. ([#2829](https://github.com/zajca/pohunek/issues/2829))
