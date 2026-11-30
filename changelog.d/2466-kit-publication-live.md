---
kind: added
---
The nightly plugin kit bundle is now published: the `plugin-kit-publish` job, gated on `vars.PLUGIN_KIT_APP_ID`, stopped skipping once the owner-side setup (the `pohunekd/pohunek-plugin-kit` repository, the `pohunek-kit-publisher` GitHub App and the `plugin-kit-publish` environment) was finished. Every scheduled nightly CI run now creates the prerelease `nightly-YYYYMMDD-<sha12>` of the kit repository as a draft with `SHA256SUMS`, verifies the bundle provenance with `gh attestation verify` against the `release-evidence.yml` signer workflow, then publishes it; core releases follow as `core-vX.Y.Z`. ([#2466](https://github.com/zajca/pohunek/issues/2466))
