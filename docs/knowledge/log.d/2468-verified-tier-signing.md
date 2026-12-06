## Unreleased (2026-12-06, verified-tier signing for the plugin index, #2468)

- The index repository's `sign.yml` signs a verified tier beside the official
  one: `build-verified` builds the unsigned verified documents with
  `scripts/sign-build verified`, `sign-verified` runs in the environment
  `index-sign-verified` with `INDEX_SIGNING_KEY_VERIFIED` and refuses a seed
  whose derived public key differs from `keys/verified.record.json`, and
  `attach-verified` attaches and verifies the pair against the core's anchor
  and channel. `publish` uploads `verified-index-v1.json` and
  `verified-index-v2.json` into the same `index-<sequence>` release and lists
  them in `SHA256SUMS`; `verify-live` re-queries them. A failing verified chain
  never withholds a fresh official index, because `publish` is guarded on the
  official `attach` alone.
- The tier is inert by construction: `build-verified` prints `publish=false`
  and stops when `keys/verified.record.json` is not admitted, and
  `sign-verified` writes one notice and exits 0 when the environment holds no
  secret, so no run fails over the missing owner half (#2465 D1-D5).
- Until the verified scope lands (#1619) the verified tier signs the same
  `official/` entries as the official tier: a second signature by a second
  endorsed key, not a second package list. The verified tree needs the core's
  `index build` to read a second tier directory, so it lands with #1619 and a
  core release.
- [The key ceremony runbook](runbooks/plugin-index-keys.md) documents the
  verified environment and secret, and
  [plugin repositories](guides/plugin-repositories.md) states what the running
  job does while the tier is unconfigured.
