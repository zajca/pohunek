## Unreleased (2026-12-12, the launch note answered by the serving daemon, #2853)

- The assistant launch note no longer reads a stored index copy on the
  launching host: `assistant.materialize` carries an additive `listed`
  field the serving daemon answers from its own verified stored signed
  index copy, on its own core version and platform — the version it lists
  for this core, or the cause none could be listed (`no_stored_index`,
  `expired`, `unverified`, `not_listed`, `not_listed_for_core`,
  `not_listed_for_platform`). A remote launch is answered about the
  remote host's daemon, and the note's selection is the same highest
  admitted generation the installer picks, so an older host is never
  pointed at a generation built for a newer core. When the bundle's own
  `major.minor` names a newer core minor than the serving daemon's, the
  note names the bundle's core against the daemon's and still runs the
  bundle. The launch itself opens no network connection.
  Scenarios `n2_*`, `n3_*`, `n4_*` and `n5_*` in
  `crates/cli/tests/assistant_setup_install.rs` and
  `crates/cli/tests/plugin_index_n2_install.rs` prove the generation
  selection on both boundaries, the expired-cause answer, the newer-core
  note naming both cores, and that a CLI-side stored copy is never
  consulted. See [Host setup](guides/setup.md) ("Host setup" in
  `docs/cli.md`).
