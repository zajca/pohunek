## Unreleased (2026-12-12, compiled handler/parser id domains snapshot-guarded and `since` checked against the release record, #2840, #2851)

- `host::descriptor_keys` derives one `variant:<id>` identity per compiled
  id at `integration.handler` (the union of the handlers its hook schemas
  drive, the set `is_known_hook_handler` accepts), `transcripts.parser`
  (every compiled `TranscriptParser`) and `runtime.version_probe.parser`
  (the four compiled semver parsers). The ids are validated strings, not
  serde enums, so no recorder drive could see the domain: a new id without
  a `Value` gate and its row now fires C1, a removed id fires C2, and a
  gated id's row naming a feature without a covering `Value` gate fires
  C5. Only the six ungated ids that predate the guard
  (`BASELINE_VARIANT_IDS`: `hermes-hook-v1`, `codex-hook-v1`,
  `claude-hook-v1`, `jsonl-head-v1`, `semver-v1`, `semver-line-v1`) may
  name `baseline` after the landing marker; a new compiled id needs a
  `Value` gate and a feature row, and every other post-marker `baseline`
  row is refused (C5).
- `cargo xtask snapshot-append-only` refuses a `features.txt` row a change
  appends whose `since` is not strictly greater than the highest released
  `v*` tag. Every `v<semver>` tag in the local repository counts,
  including a maintenance tag not on `main`; tags are read from local git
  and the check fails closed (a usage error) when none is present. The
  CI step fetches tags explicitly before running it. `plugin
  features-check` was verified first: it checks `requires` membership
  against the registry and does not compare `since` with tags.
