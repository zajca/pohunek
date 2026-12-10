## Unreleased (2026-12-10, detection manifest skip_state_update, #61)

- A detection manifest rule may set `skip_state_update = true` for a viewer
  overlay. The rule is chosen by priority and hides the lower-priority rules,
  but while it wins the detector publishes nothing: the previous state, a
  pending candidate and the evidence age stay as they are, the bytes are not a
  process fallback, the staleness clock does not run and the winner is no idle
  evidence for `manifest_idle` input readiness. A held OSC 7501 record still
  publishes its own state. The key cannot be combined with `visible_blocker` or
  `overrides_program_status` (`ConflictingRuleFlags`), and a package that uses
  it lists the runtime feature `detect-skip-state-v1` (since 0.47.0), which the
  host checks against the manifest the descriptor names. See
  [runtime packages](guides/runtime-packages.md) and the arbitration table in
  `docs/architecture.md`.
- `visible_working` and `visible_idle` are not added: `overrides_program_status`
  with a plain rule and a flagged copy already covers an authoritative visible
  working or idle state.
