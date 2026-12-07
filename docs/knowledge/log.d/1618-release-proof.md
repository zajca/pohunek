## Unreleased (2026-12-06, official plugin snapshot and release proof, #1618)

- The release input is the official plugin snapshot:
  `packaging/official-plugins.lock.json` (schema 1), one entry per official
  runtime package with `repo`, `repo_id`, `tag`, `package_id`, `runtime_id`,
  `version`, `sha256`, `platforms` and `index_sequence`. The committed file is
  the four official plugins the current index publishes (`agy` 0.1.0,
  `cline` 0.2.0, `muse` 0.2.0, `vibe` 0.1.0) at index sequence 1796558076; a
  context package serves no runtime and stays out.
- `cargo xtask plugin sync-lock` takes the snapshot from the published signed
  index: it verifies the document with the daemon's own verifier against the
  committed anchor and channel file, reads each entry's `[source]` from the
  entries tree of the same `index-<sequence>` release (the signed entry carries
  no source metadata), refuses a repository, tag, digest, URL or platform list
  that differs from the signed entry, and rewrites the file atomically only
  when it changed. `cargo xtask plugin lock-check` fails when the index no
  longer authorizes a locked archive and warns when it admits a newer version.
- A hotfix leaves a package out or holds one version through the reviewed
  `packaging/official-plugins.exclusions.json` (schema 1: `action` `exclude` or
  `pin`, `package_id`, optional `version`, `reason`), never by hand-editing the
  lock. `sync-lock` refuses an unknown id, a malformed or duplicate entry, an
  unsorted list or a missing file by name, records the applied exceptions in
  the lock's `exclusions` array, and resolves a pin only to a version the
  current index still lists with the digest the previous lock records; a
  version the index dropped, or one it now lists with another digest, is
  refused by name. `lock-check` exempts a pin from the drift warning alone,
  because holding that version is why the pin exists, and keeps its revocation
  check like every other entry's. A lock with every package excluded proves
  zero plugins, so a core-only hotfix ships without the proof gate blocking it;
  an empty lock whose exclusions do not cover every runtime package the index
  publishes fails `lock-check`, because that file was truncated or emptied by
  hand rather than reviewed.
- The nightly CI tier runs `plugin lock-check`, so drift between the lock and
  the index is reported every day; `scripts/release` runs `sync-lock` in the
  release commit and checks the lock when the tree was already bumped.
- `release-evidence.yml` carries the proof protocol: `plugin-lock` (the lock
  check) and `prove` (`scripts/release-workflow/prove-plugins`: dispatch this
  repository's own `plugin-proof.yml` once per locked plugin with the run's own
  token and `actions: write`, poll every run in one loop, cancel and fail on the
  120-minute budget, verify the evidence against
  `zajca/pohunek/.github/workflows/plugin-proof.yml` at the dispatched ref and
  the locked package digest). `assemble` requires a successful proof, and the
  verdict requires the protocol of each mode.
- The proof runs from core: `.github/workflows/plugin-proof.yml` is dispatched
  per locked plugin, takes the kit bundle and the core daemon archive from the
  calling run's artifacts, reads the entry from the locked index sequence and
  verifies the plugin's own release provenance with the index's admission
  predicate (core's reusable `plugin-release.yml` at the entry's
  `[source].built_with` tag object, qualified by the source tag and commit). The
  trade-off is named in the guide: the evidence attestation is core's statement
  and restates what collect already knows, while the asset's origin stays the
  plugin repository's own statement, verified through that reusable workflow.
  The [plugin repositories guide](guides/plugin-repositories.md#release-snapshot)
  states it, the owner setup it needs (the `plugin-release-prove` environment,
  the `pohunek-release-prover` App, its variable and secret), and that the
  rehearsal now stages and deletes one prerelease outside `zajca/pohunek`.
- Step 6 of the issue (signing the locked entries into the release catalog and
  bundling their archives under `runtime/`) and the offline-install regression
  of #1011 and #1013 are not in this change: they are downstream of a proof
  that cannot run before the plugin side ships, and the catalog and the
  installer have no plugin-package contract yet.
