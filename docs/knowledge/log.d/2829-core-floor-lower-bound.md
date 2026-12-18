## Unreleased (2026-12-18, admission refuses a core range with no lower bound, #2829)

- `cargo xtask index check-entry --stage core-floor` refuses a core range
  that has no lower bound (`<1.0`, `0.*`, `<=0.46.1`) with
  `predicate=core-lower-bound`, for runtime and context entries alike,
  before comparing the computed floor. The stage previously reported the
  compared bound as `0.0.0` under `predicate=core-floor` (or, when the
  computed floor was reachable only through that same sentinel, misattributed
  the refusal to the first-index-core guard of `core-range`), so the error a
  range without a stated floor produced named the wrong predicate. The guard
  mirrors the first-index-core rule of the `core-range` stage (0.40.0 for a
  runtime entry, 0.42.0 for a context entry); `core-range` is unchanged.
- The `[fork]` floor case is now also proven against the real loader: the
  scenario builds a vibe-shape descriptor (no `[fork]` table) and a
  0.40-shaped control, feeds both through `definition_from_archive` of a
  checked-out `v0.40.0` tree, and observes the 0.40.x loader refuse the first
  (`descriptor_invalid`: the required `[fork]` table is missing) and accept
  the second. The scenario is manual evidence (a checkout build cannot be a
  CI scenario); the CI-portable behaviour stays the `core-floor` refusal at
  `predicate=core-floor` with the computed floor 0.41.0.
