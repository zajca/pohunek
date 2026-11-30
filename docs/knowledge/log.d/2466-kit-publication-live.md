## Unreleased (2026-11-29, plugin kit publication, #2466)

- Publication of the kit bundles is live: the owner-side setup of #2465
  (the kit repository `pohunekd/pohunek-plugin-kit`, the GitHub App
  `pohunek-kit-publisher` and the `plugin-kit-publish` environment with the
  `PLUGIN_KIT_APP_ID` variable and the private-key secret) exists, so the
  `plugin-kit-publish` job no longer skips. The first nightly prerelease
  `nightly-20261127-fb689975ea89` was created as a draft with
  `SHA256SUMS`, uploaded and published by publish run 45948025900 from the
  scheduled CI run 45944045960; both bundles verify with
  `gh attestation verify` against the `release-evidence.yml` signer
  workflow on `refs/heads/main`. Re-verified at this head: the scheduled
  CI run 46227831602 published the prerelease
  `nightly-20261129-99501c11b5b0` (publish run 46230179743), both
  bundles pass `gh attestation verify` against the same signer
  workflow on `refs/heads/main` with `--deny-self-hosted-runners`, and
  a deliberate wrong `--source-ref` fails the check.
- The kit-bundle section of
  [plugin repositories](guides/plugin-repositories.md) states the live gate
  (the job skips while `vars.PLUGIN_KIT_APP_ID` is empty) instead of the
  stale "publication stays gated until the setup" sentence.
