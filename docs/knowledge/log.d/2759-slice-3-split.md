## Unreleased (2026-12-11, internal crate split, #2759)

- Two internal crates now sit below `pohunek-daemon` and neither depends back
  on it: `pohunek-native-session` (`crates/native-session/`) holds the native
  session reference vocabulary, launch templates, and reference strategies;
  `pohunek-daemon-store` (`crates/daemon-store/`) holds the JSON-lines
  metadata store — session resume, worktree, and project records with
  startup schema migration. The daemon re-exports both at their historical
  paths (`pohunek_daemon::agent::…`, `pohunek_daemon::store::…`), so no call
  site changes.
- Daemon-owned policy stays in the daemon. `InputRules` never moved: its
  conversions to and from the persisted `StoredInputRules` now live in the
  daemon beside `InputRules` (`from_stored`, `with_stored_framing`); the
  store keeps `StoredInputRules` as plain data. `LaunchPin` and
  `ProfileRevision` moved to the store crate as plain data, and a
  `RuntimeDefinition` records its pin through `launch_pin()`; the keyed
  profile-revision MAC machinery stays in `agent/host/source.rs`.
  `project_id` moved with the store. The store holds its own frozen legacy
  runtime-id set (`LEGACY_BASE_RUNTIME_IDS`), pinned against the daemon's
  `RESERVED_RUNTIME_IDS` by a daemon test.
- The store's startup migration returns its own `StartupMigrationError`;
  the daemon maps it onto `DaemonError::StoreSchema` / `StoreMigration`,
  preserving the error text. Fault injection is behind the store crate's
  `test-util` feature, enabled only from the daemon's dev-dependencies.
- No persisted change: every store fixture and shape snapshot is a byte
  rename, `STORE_SCHEMA_VERSION` is untouched, and there is no protocol
  change. Editing `crates/daemon-store/src/schema.rs` now rebuilds only the
  store crate's test target instead of the whole daemon test target.
