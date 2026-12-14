## Unreleased (2026-12-13, override manifest refusals name a position, #2811)

- A launch through a host profile whose override detection manifest does not
  parse is refused with `invalid_profile`, which names the failure kind and, for
  a TOML error, its line and column, as `daemon.doctor` reports it. The refusal
  carries no TOML parser message, because that message echoes the offending
  manifest line with its rule id and matcher values. See
  [Agent profiles](concepts/agent-profiles.md).
