## Unreleased (2026-12-02, Codex pre-release probe, #2674)

- The Codex package 1.10.0 declares `parser = "semver-prerelease-line-v1"` and
  lists `version-probe-prerelease-v1` in `requires`, so the build channel the
  ChatGPT desktop app bundles (`codex-cli 0.171.0-alpha.13.2`) passes the
  version check of `[0.164.0, 1.0.0)`. The parser reads the same `line`
  templates as `semver-line-v1` with a release token of
  `MAJOR.MINOR.PATCH-<prerelease>` and orders it by ordinary semver precedence:
  a pre-release sorts before the release it leads to, so `0.164.0-alpha.1` is
  below `min = "0.164.0"` and `1.0.0-alpha.1` is outside the range because
  `1.0.0` is, while the range is never widened for a pre-release of an older
  release. `min` and `below` are releases: a pre-release bound is rejected as
  an invalid descriptor. A pre-release of a supported release that sorts below
  `min` is refused with `agent_runtime_unsupported` and a message that names
  the suffix, the release it leads to and the minimum
  (`VersionRefusal::PrereleaseBelowMin`, reported by `pohunek doctor` with the
  same wording), so the operator is not sent after a broken wrapper; the
  `recover` hint says the release itself is supported. A pre-release that
  `host.inspect` reports is also read by a profile option choice's
  `min_runtime` floor, which stays a release or a revision.
  `semver-v1`, `semver-line-v1` and `semver-revision-line-v1` keep refusing
  every suffix, and `AgentRuntime.version` still reports the version as
  printed. See [the runtime package guide](guides/runtime-packages.md) and the
  version probe sections of `docs/public-api.md`.
