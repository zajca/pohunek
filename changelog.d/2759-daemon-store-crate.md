---
kind: changed
---
The JSON-lines metadata store — session resume, worktree, and project records with startup schema migration — moves from `crates/daemon/src/store/` into a new internal workspace crate `pohunek-daemon-store` (`crates/daemon-store/`); the daemon mounts it at the historical `crate::store` path, so no call site, persisted format version, fixture, or on-disk record changes. `LaunchPin`, `ProfileRevision`, and `project_id` move with it as plain data; `InputRules` stays in the daemon and converts at the boundary. ([#2759](https://github.com/zajca/pohunek/issues/2759))
