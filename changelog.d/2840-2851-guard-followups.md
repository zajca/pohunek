---
kind: changed
---
The descriptor key-set guard now also snapshots the compiled id domains that `Value` gates own: `integration.handler`, `transcripts.parser` and `runtime.version_probe.parser` are validated strings rather than serde enums, so each compiled id gets a `variant:<id>` row in `descriptor-keys.txt` and a new ungated id or a removed id turns the guard red. `cargo xtask snapshot-append-only` also refuses a `features.txt` row appended with a `since` that is not greater than the highest released `v*` tag, so plugin-index floors derived from `since` cannot name a core that has already shipped without the feature. ([#2840](https://github.com/zajca/pohunek/issues/2840), [#2851](https://github.com/zajca/pohunek/issues/2851))
