## Unreleased (2026-12-28, sandbox switch-on, #2949)

- Enabled sandboxed sessions on `x86_64` Linux daemons by filling the sandbox
  slot from `[sandbox]` in `service.toml` (defaults when absent) and resolving
  `pohunek-sandbox` and `pohunek-sandbox-guest` beside `pohunekd`. Other
  targets (`aarch64` Linux, macOS) continue to answer `off` and refuse
  `--sandbox`.
- Removed `test-util` gating from runtime sandbox plumbing (`enable_sandbox`,
  `enable_sandbox_host`, `follow`, and `idle_export_interval`) so ended and
  idle sandboxed sessions export and import work in release builds.
- Unhid `pohunek sandbox`, `session new --sandbox`, `session new --login`, and
  `session rm --discard-work` in the CLI and generated shell completions.
- Added the [sandboxed sessions guide](guides/sandboxed-sessions.md) covering
  setup, logins, what remains possible, known limits, and the exact security
  claim.
