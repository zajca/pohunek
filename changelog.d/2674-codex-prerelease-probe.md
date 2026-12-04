---
kind: added
---
The Codex package 1.10.0 accepts the CLI build channel the ChatGPT desktop app
bundles, which reports a semver pre-release (`codex-cli 0.171.0-alpha.13.2`).
The new data-driven parser `semver-prerelease-line-v1` (runtime feature
`version-probe-prerelease-v1`, daemon 0.46.0 or newer) reads a
`MAJOR.MINOR.PATCH-<prerelease>` release token inside the same `line` template
and orders it by semver precedence, while `min` and `below` stay releases: the
pre-release of `min` and the whole pre-release line of `below` are refused. A
refusal that only the suffix causes now names it (`reports version
0.164.0-alpha.1, a pre-release of 0.164.0 that sorts below its runtime's
supported minimum 0.164.0`) instead of reading like a broken wrapper, with a
`recover` hint that the release itself is supported. `semver-v1`,
`semver-line-v1` and `semver-revision-line-v1` are unchanged.
([#2674](https://github.com/zajca/pohunek/issues/2674))
