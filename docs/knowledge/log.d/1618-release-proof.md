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
- The nightly CI tier runs `plugin lock-check`, so drift between the lock and
  the index is reported every day; `scripts/release` runs `sync-lock` in the
  release commit and checks the lock when the tree was already bumped.
- `release-evidence.yml` carries the proof protocol: `plugin-lock` (the lock
  check, and a release fails when the plugin App variables are missing),
  `stage` (the candidate kit bundles as the public, digest-pinned, attested
  prerelease `rc-v<X.Y.Z>-<run id>-<attempt>` or `rc-rehearsal-*` of the kit
  repository), `prove` (`scripts/release-workflow/prove-plugins`: dispatch
  `release-proof.yml` in every locked repository at the locked tag with the
  `pohunek-release-prover` App token, poll every run, cancel and fail on the
  120-minute budget, verify the evidence and the locked package digest), and
  `cleanup-stage` (delete the staged prerelease after both outcomes). `assemble`
  requires a successful proof, and the verdict requires the protocol of each
  mode.
- The plugin side is the plugin repository's own `release-proof.yml` at the
  locked tag, with the required evidence shape. The reusable proof logic ships
  here as `.github/workflows/plugin-proof.yml`, and a plugin pins it by core tag
  from its own caller, so a locked tag gains the caller only through a new
  plugin release that pins a core tag carrying it; no locked tag carries one
  today. `prove` therefore asks each locked tag for the caller before it
  dispatches anything, names every repository that has none, records the
  protocol as `inert` in a rehearsal (never as a proof) and stops a release.
  The [plugin repositories guide](guides/plugin-repositories.md#release-snapshot)
  states it, the owner setup it needs (the `plugin-release-prove` environment,
  the `pohunek-release-prover` App, its variable and secret), and that the
  rehearsal now stages and deletes one prerelease outside `zajca/pohunek`.
- Step 6 of the issue (signing the locked entries into the release catalog and
  bundling their archives under `runtime/`) and the offline-install regression
  of #1011 and #1013 are not in this change: they are downstream of a proof
  that cannot run before the plugin side ships, and the catalog and the
  installer have no plugin-package contract yet.
