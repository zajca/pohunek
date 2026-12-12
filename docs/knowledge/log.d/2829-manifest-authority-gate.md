## Unreleased (2026-12-12, the loader enforces the program-status authority gate, #2829)

- `manifest_covered` now enforces `program-status-gate-v1`: a detection
  manifest that declares `[program_status] authority_from` or a rule with
  `below_authority = true` needs the feature in the descriptor's `requires`
  (an explicit `below_authority = false` is the same as absent),
  otherwise the package is refused with `runtime_feature_unsupported`
  naming `detect_manifest`. Before this change the feature owned the two
  keys only in the registry and the admission floor rules (ruling R3), so a
  package could use them without listing the feature and an older core
  never saw the refusal. The Phase 1 inventory of the signed plugin index
  (13 entries, digests verified) found no published archive using either
  key, so the enforcement breaks no published plugin; the core Pi, Claude
  and Codex packages already list the feature and still load. The two
  `manifest-key` rows of `fixtures/floor-rules.txt` stay: a 0.40.x core
  faults a manifest holding the keys as unknown fields before it can read
  `requires`, so admission must still raise such an entry's floor to
  0.41.0. The descriptor-keys snapshot gains the two rows under the
  feature as appends after the landing block (latest row wins); the
  landing rows stay `baseline` because the snapshot is append-only. See
  [Declaring program status](guides/runtime-packages.md#declaring-program-status).
