## Unreleased (2026-12-05, Codex launch-time hooks, #2553)

- The `integration-codex-launch-hook-v1` runtime feature (since 0.46.0) adds
  the `codex-launch-hook-v1` handler, and the Codex package 1.11.0 names it.
  Every create and resume places `launch-input.codex-state.sh` and
  `launch-input.codex-notify.sh` (0500) in the session's private state
  directory and launches Codex with `--no-daemon -c hooks=<inline table>` after
  the profile arguments and before the native resume arguments. The table
  registers the seven managed hooks against those private scripts and carries
  their trust records under `hooks.state."/<session-flags>/config.toml:<event>:0:0"`,
  so they run trusted as Codex's own `SessionFlags` config layer, beside the
  user's `hooks.json` and `config.toml` hooks and without touching the user's
  trust records (row X3, real Codex 0.164.0,
  `a_real_codex_runs_the_users_trusted_hooks_beside_the_injected_ones`). The
  launch injects no `notify` and never uses `--dangerously-bypass-hook-trust`.
  See [Codex package: hook delivery](guides/codex-package.md#hook-delivery).
- For this handler `integration install` writes no hooks (with `--skill` only
  the skill), `status` reports `current` with no asset paths, and the doctor
  never reports `hooks_not_installed` or `install_drift`. `uninstall` removes
  the hooks, scripts and trust records an earlier install wrote, through the v1
  removal rules.
- While the launch's `hooks.json` still registers a command the v1 installer
  owned, the launch injects only `--no-daemon` (the two sets would fire every
  event twice), carries a `hook` session warning naming `pohunek integration
  uninstall --agent codex` (`--profile <name>` for a profile home), and the
  doctor reports `legacy_hooks_installed`. A user's `features.hooks = false` is
  never overridden: the launch warns and the doctor reports
  `codex_hooks_feature_disabled` as a warning. A `hooks.json` or `config.toml`
  the bounded inspection cannot read or parse gets a warning naming the file
  (doctor: `provider_config_invalid`, severity `warning`) and the injection,
  unless the earlier installer's scripts are still in the home, in which case
  the launch injects only `--no-daemon`.
- Profile arguments that set the `hooks` key through `-c` or `--config` (pair,
  `--config=`, `-c<value>`, dotted `hooks.<x>` forms) refuse the launch with the
  existing `runtime/integration_launch_arg_conflict` before a worker starts;
  other `-c` overrides pass, and a profile that carries `--no-daemon` itself is
  not given a second copy.
- `codex-hook-v1` and `codex-launch-hook-v1` with the same hook schema are
  compatible package versions, like the Claude pair. Package versions that name
  `codex-hook-v1` (1.10.0 and older, pinned in a host profile) keep the install
  path and its outdated-asset warning.
