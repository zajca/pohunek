---
kind: changed
---
The native session reference vocabulary — `native_launch`, `native_reference` (with `dir_name`), and `SessionRef`/`SessionRefKind` — moves from `crates/daemon/src/agent/` into a new internal workspace crate `pohunek-native-session` (`crates/native-session/`); the daemon re-exports every type at its historical `crate::agent::…` path, so no call site, persisted format version, fixture, or on-disk record changes. ([#2759](https://github.com/zajca/pohunek/issues/2759))
