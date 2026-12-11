## Unreleased (2026-12-11, admission proves the core floor, #2829)

- `cargo xtask index check-entry --stage core-floor --archive <FILE>` proves
  an added entry's core floor against its archive. The stage verifies the
  archive against the entry's digest before parsing, then computes the
  floor as the highest of the first index core (0.42.0 for a context entry),
  the `since` of every feature in the descriptor's `requires`, the first
  core accepting the descriptor's `runtime_api`, and every row of the new
  daemon snapshot `crates/daemon/src/agent/host/fixtures/floor-rules.txt`
  whose condition the descriptor or its detection manifest meets. A range
  that admits a core below the computed floor is refused with
  `predicate=core-floor`; a floor above the computed one passes and prints
  both `lower_bound=` and `computed_floor=`, so a floor copied from
  `built_with` (the agy 0.1.1 case) or below the true minimum (the vibe
  0.2.0 `[fork]` case) is visible at admission instead of silent. The three
  initial floor rules all raise the floor to 0.41.0: the `[fork]` table
  0.40.x required, a non-bool `native_reference.assign_fork`, and the
  detection-manifest `authority_from` / rule `below_authority` keys. See
  [Choosing the core floor of an index entry](guides/runtime-packages.md#choosing-the-core-floor-of-an-index-entry).
