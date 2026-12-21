## Unreleased (2026-12-21, forward-compatible runtime version probe launches untested, #2917)

- A probed agent release at or beyond its declared `below` bound ("highest
  tested") but in the same major as the declared minimum now launches
  instead of being refused. `host.inspect` reports it with
  `supported: false` and `version_untested: true`
  (`AgentRuntime.version_untested`, only `true` travels on the wire), and
  the launched session carries exactly one `runtime_version_untested`
  session warning naming the probed release and the declared range.
  `pohunek doctor` reports the release as a warning instead of failing,
  and upgrade preflight treats it as supported. Below the declared
  minimum, a different major than the minimum, and a pre-release of
  `below` stay refused. The persisted warning kind bumps the store
  schema to 24 with a no-op migration.
- A runtime package can deny exact known-broken releases with
  `runtime.version_probe.deny`, gated by the `version-probe-deny-list-v1`
  runtime feature; a denied release is refused wherever it stands with
  an `agent_runtime_unsupported` error (the wire code; the constructor is
  `agent_runtime_version_denied`). `below` is now documented as
  the highest tested release rather than a hard future-release refusal
  bound; the declared range itself is unchanged and widened deliberately
  once the new release is verified. See
  [runtime packages](guides/runtime-packages.md) and
  `docs/public-api.md`.
