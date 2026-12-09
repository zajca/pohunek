## Unreleased (2026-12-09, plugin index on core v0.46.1 with the tier scope, #2468)

- The index repository's `CORE_TAG` is `v0.46.1` (it was `v0.45.0`), and its
  wrapper passes the tier to the core: `scripts/sign-build` gives its tier to
  both `index build` calls as `--scope`, `attach-verified` passes
  `--scope verified` to `index attach` and `index verify`, and `verify-live`
  passes the scope of the tier it re-queries
  (`pohunekd/pohunek-plugin-index` pull request 30, merged as `5b739241f`).
  The two had to land together: at `v0.45.0` `index build` has no `--scope`
  argument at all, and at `v0.46.1` the three commands default to `official`
  and `index build` refuses a verified key record built as `official`
  (`crates/xtask/src/plugin_index/build.rs:223`).
- From core `v0.46.0` on, the index builds the core's `xtask` with
  `cargo build --locked -p xtask --no-default-features`. `xtask` enables the
  `libghostty` feature by default since that release, the feature links the
  prebuilt library named by `LIBGHOSTTY_VT_DIR`, and a fresh core checkout has
  none, so the plain build fails. The index repository's daily `reprove` run,
  which builds the newest core release rather than `CORE_TAG`, failed on it
  once, on 2026-12-08 when that release was `v0.46.0`; the same build would
  have stopped `sign`, `admission` and step 5 of `scripts/admit` on any 0.46
  `CORE_TAG`. All ten build sites carry the flag (`sign.yml`, `admission.yml`,
  `reprove.yml`, `scripts/sign-build`, `scripts/admit`); at `v0.45.0` it
  changes nothing, the binary is byte-identical.
- The official chain did not change. For the same tree and sequence the
  `v0.46.1` `xtask` writes the same unsigned documents and the same signed
  messages as `v0.45.0`, byte for byte, and the signature of the published
  `index-1796739998` attaches to the `v0.46.1` build and reproduces the
  published files. The merge published `index-1796783778`, the first index
  built by the `v0.46.1` `xtask`.
- The verified tier is still inert: no `keys/verified.record.json` is
  committed and `index-sign-verified` holds no secret. With `CORE_TAG` and the
  scope flag in place, that owner half is all it waits for. The verified chain
  has run only as far as `index build` with a throwaway key record; no verified
  signature has been attached, published or re-verified yet. The second tier
  directory stays in #1619.
- [The key ceremony runbook](runbooks/plugin-index-keys.md) and
  [plugin repositories](guides/plugin-repositories.md) state the current
  `CORE_TAG`, the scope arguments and the `--no-default-features` build, and
  step 9b of the release skill says what a `CORE_TAG` pull request must show
  before the owner's GO.
