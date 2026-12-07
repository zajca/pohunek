## Unreleased (2026-12-06, verified-tier signing for the plugin index, #2468)

- The index repository's `sign.yml` gains the verified tier beside the official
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
- It has never published anything: no `keys/verified.record.json` is
  committed and `index-sign-verified` holds no secret. Completing the owner
  half alone still publishes nothing, because the workflow runs `xtask` at its
  `CORE_TAG` of `v0.45.0`, a release that knows one tier and whose `index
  build` has no scope check: `build-verified` succeeds and `sign-verified`
  really signs the verified documents with the verified key, but `attach-verified`
  then re-verifies the document through `verify_index` -> `check_key_record`
  (`crates/package/src/plugin_index.rs:796` at that tag), which rejects a key
  record whose scope is not `official`. A signature is produced and never
  published. The chain starts working when
  the index repository bumps `CORE_TAG` past `v0.45.0` to a core release that
  carries the tier-aware `index build`, and passes `--scope verified` to that
  tier's `index build`, `index attach` and `index verify`; on this core all
  three default to `official` and refuse the mismatch
  (`crates/xtask/src/plugin_index/build.rs:223`).
- Once it signs, the verified tier signs the same `official/` entries as the
  official tier: a second signature by a second endorsed key, not a second
  package list. The verified tree needs the core's `index build` to read a
  second tier directory, so it lands with #1619 and a core release.
- [The key ceremony runbook](runbooks/plugin-index-keys.md) documents the
  verified environment and secret, and
  [plugin repositories](guides/plugin-repositories.md) states what the running
  job does while the tier is unconfigured.
