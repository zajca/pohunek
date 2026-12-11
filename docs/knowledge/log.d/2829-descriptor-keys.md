## Unreleased (2026-12-11, descriptor key set snapshot-guarded, #2829)

- A daemon test (`host::descriptor_keys`, test-only) derives the key set
  every descriptor and detection-manifest `Raw*` type accepts by driving
  them through a recording `serde::Deserializer` and compares it with the
  append-only snapshot
  `crates/daemon/src/agent/host/fixtures/descriptor-keys.txt`: one row per
  key path with its document kind, value shape, requiredness and owning
  feature, plus a `variant:` row for every serde enum variant. Requiredness
  is decided inside the recorder by withhold drives (omitting one field at
  a time), cycles are cut by struct name, and no maximal fixture files are
  involved. The snapshot enforces C1-C7: every derived identity has a row,
  every row is derived, the latest row's status matches the derived status,
  flips to `required` are forbidden and relaxations need a `Missing` gate,
  an origin needs a covering gate, a new required key needs a newly gated
  optional parent table (a new identity, not a re-stated landing row; an
  array of tables is the parent of its item keys), and `FEATURE_REQUIRED_KEYS` paths stay `optional`
  at the serde level. The guard runs only under `#[cfg(test)]` and never
  refuses a published descriptor at load (#2835). See
  [Runtime packages](guides/runtime-packages.md) and
  [Plugin repositories](guides/plugin-repositories.md).
