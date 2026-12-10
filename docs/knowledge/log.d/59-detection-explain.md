## Unreleased (2026-12-10, session.detection explain and manifest diagnostics, #59)

- `session.detection` returns an optional `explain` section (additive on
  protocol 5; no new request parameter, an older daemon sends none). It names
  the manifest in use (`origin` `package`, `profile_override` or `builtin`, the
  SHA-256 `digest` of its source and the `rule_count`), the `outcome`
  (`rule_matched`, `rule_suppressed`, `no_rule_matched`, `no_manifest`,
  `detection_disabled`), the `winner` with its priority, region, state and
  flags, the `suppression` reason when the winner did not decide the state
  (`skip_state_update`, `program_status_record`), the debounced `pending`
  candidate and one `rules` entry per rule with its outcome (`won`,
  `outranked`, `no_match`, `region_absent`, `composer_fact_unknown`,
  `needs_held_record`, `authority_open`). It holds rule ids, regions, numbers
  and enums only; a rule id is cut at 256 bytes. `pohunek session detection`
  prints it as an `explain:` block and `--json` passes it through; the
  TypeScript SDK has a `sessionDetection` method and generated types for it.
  See `docs/public-api.md` and the
  [session debugging runbook](runbooks/debug-session-runtime.md).
- A manifest that does not parse is now diagnosable: the package install and
  load refusal and the `daemon.doctor` checks for an override or an embedded
  manifest name the kind of failure, and the line and column of a TOML error (never the parser's message, which can quote a value or an unknown key). The text
  quotes no manifest content (no rule ids, patterns or source lines), because
  the doctor must never echo owner-authored manifest text; it is cut at 512
  bytes.
