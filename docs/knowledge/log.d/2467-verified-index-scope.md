## Unreleased (2026-12-07, the verified plugin index tier, #2467)

- The plugin index has two tiers, `official` and `verified` (`IndexScope`,
  `OFFICIAL_SCOPE`, `VERIFIED_SCOPE` in `crates/package/src/plugin_index.rs`).
  `verify_index`, `verify_key_record_document` and `check_index_body` take the
  tier they expect as an explicit input instead of hard-coding `official`, and
  require the body's `scope` (`check_body`) and every key record's `scope`
  (`check_key_record`) to carry it. A verified key therefore cannot sign an
  official document and an official key cannot satisfy a verified one, and both
  scope fields sit inside the signature that covers them, so neither can be
  relabelled. The official documents, the stored `official-v1.json` /
  `official-v2.json` copies, the anchor and the channel stay byte-identical;
  the install path names `IndexScope::Official` and still refuses everything it
  refused before, proved by `the_install_path_reads_the_official_tier_only`:
  a document and key record of the verified tier are refused as untrusted and
  record nothing, while the same key and entry install under the official
  scope. `IndexError::ScopeMismatch` reports the tier the document names, or
  `None` when its `scope` names no tier, never the document's own text: the
  scope check runs before a key record's endorsement is verified, so echoing
  that string would put unauthenticated document text into the daemon log.
  `IndexVerifierState` (the high-water marks and the revoked ids) is
  tier-agnostic; if a host ever reads both tiers, it must keep one state per
  tier, or a verified sequence would gate the official one.
- `cargo xtask index endorse --scope` accepts `official` and `verified` and
  refuses any other name with the name it was given; `index build`,
  `index attach` and `index verify` take a `--scope` that defaults to
  `official`, and `index build` refuses a `--key-record` of the other tier.
  `index endorse` refuses a key id the other tier already endorses: one key
  signs one tier, which nothing in a document can show, because an official
  document carries only official records. The check is not optional and takes
  no flag: both records are published side by side in the index repository as
  `keys/official.record.json` and `keys/verified.record.json`, so the command
  reads the other tier's record beside its `--output` whatever the caller
  passes, and `--other-tier-record` only adds a record published elsewhere.
  The file name of `--output` is part of the rule the derivation relies on:
  `index endorse` refuses an output that is not named `<tier>.record.json`, or
  whose derived sibling would be the output itself, so no record can carry the
  other tier's name. The command cannot tell the index repository from another
  directory, so a record written outside it leaves the derived sibling absent
  and skips the cross-tier check; the key ceremony runbook therefore writes
  every record into `$index/keys/` and says so.
  This is what lets `pohunekd/pohunek-plugin-index` create and sign
  `keys/verified.record.json`, `verified-index-v1.json` and
  `verified-index-v2.json` in the `index-sign-verified` environment; the index
  repository side is tracked in #2468, which this change unblocks. The key
  ceremony runbook and the plugin index concept and admission guide state the
  tier model and which check enforces it.
