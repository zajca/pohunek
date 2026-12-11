## Unreleased (2026-12-11, supported upstream ranges run to the next major, #2825)

- The plugin-authoring guides state the range rule for every new plugin:
  a descriptor's `version_probe` range runs to the next major release of
  `min` (`below` is that major, never the next minor), and an official
  package always declares `below`, because an omitted `below` would admit a
  new upstream major without a package release reviewing it. See
  [Declaring a version probe](guides/runtime-packages.md#declaring-a-version-probe)
  and the same rule in
  [Plugin repositories](guides/plugin-repositories.md#compatibility-declaration);
  the public API's version-probe section states it for the descriptor shape.
- The guides also state how to choose an index entry's `core` floor: the
  highest of the required runtime features' `since` versions, the first core
  accepting the descriptor's `runtime_api`, and the first core whose
  descriptor schema parses the descriptor (the `[fork]` table is required
  by cores 0.40.x and optional from 0.41.0). `built_with` is never the
  floor: it names the core tag the archive was rebuilt with at admission,
  and copying it excludes older cores that load the package. See
  [Choosing the core floor of an index entry](guides/runtime-packages.md#choosing-the-core-floor-of-an-index-entry);
  proving the floor at admission is #2829.
- `packaging/official-plugins.lock.json` is synced to the signed official
  index release `index-1796988460`: the lock now admits vibe 0.2.0
  (sha256:e624d29436885a444db9f4a758d399fe2a08812e9b052fe9ce29f0e92c791bd6),
  agy 0.1.1, cline 0.2.1, muse 0.2.1 and opencode 0.1.0, so `plugin
  lock-check` is clean and a fresh install resolves the current revision
  of every official plugin.
