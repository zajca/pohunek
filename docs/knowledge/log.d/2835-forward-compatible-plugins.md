## Unreleased (2026-12-12, plugins stay forward compatible, #2835)

- A plugin release stays installable on later core releases of the same
  major: its index entry's `core` range runs from the computed floor to
  the next major (`>=<floor>, <1.0.0` while core is 0.x), never to the
  next minor: at a major core release a new plugin release is required
  (the range never admits the new major), and a same-major core release
  by itself requires no plugin release.
  The release skill now makes the assistant plugin release conditional:
  it is required when the runtime API (`SUPPORTED_RUNTIME_API` or a
  required runtime feature), the descriptor/bundle schema
  (`SUPPORTED_SCHEMA`, the context descriptor shape, or the context
  reader's expected bundle shape), or the protocol
  (`PROTOCOL_VERSION`/`MIN_PROTOCOL_VERSION`, for runtime plugins)
  changes, each with its detecting check, and at a major bump (detected
  from the release bump); otherwise it is optional, decided at release
  with the decision recorded (step 9 of the release skill); moving the index
  `CORE_TAG` and admitting a new assistant release are optional
  release-time steps. See
  [Compatibility declaration](guides/plugin-repositories.md#compatibility-declaration)
  and
  [Choosing the core floor of an index entry](guides/runtime-packages.md#choosing-the-core-floor-of-an-index-entry).
  Scenarios `s7`/`s8` in `crates/cli/tests/assistant_setup_install.rs`
  prove the forward range installs on a later core minor and that a
  one-minor-capped entry is refused with the not-listed recovery
  (#2835). `scripts/release` now also diffs the plugin-facing
  `SUPPORTED_SCHEMA` and `SUPPORTED_RUNTIME_API`
  (`compat_constants`), so a release that changes either aborts until
  the notes name it, with a regression scenario in
  `scripts/tests/test_release_compat_check.py` (#2835). The installed
  package version is no longer tied to the core version in the CLI:
  `pohunek assistant` warns only when the index lists a newer package
  for this core, and `service upgrade` reports an already-current
  package as current instead of `not_published`. A frozen published-shape
  bundle fixture in `crates/knowledge/tests/` is read with the current
  reader, so a reader change that breaks published bundles goes red
  (#2835).
