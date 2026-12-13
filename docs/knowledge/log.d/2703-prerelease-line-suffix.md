## Unreleased (2026-12-13, version-probe line templates, #2703)

- A `line` template must not put a letter directly after `{version}`: a
  descriptor that declares one is refused when the package is validated,
  naming `runtime.version_probe.line`. Before, the pre-release token's greedy
  scan read `v1.0.0x` as `1.0.0` with the template `v{version}x` but could not
  read `v1.0.0-rc.1x` at all, so one template answered two banners differently.
  No shipped package declared such a template, and the descriptor's
  `version_probe` section in `docs/public-api.md` states the rule.
- The same section now says `line` is accepted by all three line parsers
  (`semver-line-v1`, `semver-revision-line-v1` and `semver-prerelease-line-v1`),
  not only by `semver-line-v1`, and states the exclusion of `below`'s
  pre-release line as a deliberate range rule, not as a consequence of
  pre-release precedence.
- [Agent profiles](concepts/agent-profiles.md) and
  [Declaring a version probe](guides/runtime-packages.md#declaring-a-version-probe)
  list `semver-prerelease-line-v1` when choosing a parser.
- [The Codex package guide](guides/codex-package.md) and the verification
  instructions name `crates/cli-daemon-tests/tests/codex_version_probe.rs` for
  the supported-range and banner tests, which no longer live in
  `codex_package.rs`.
