## Unreleased (2026-12-01, Claude launch-time hooks, #2553)

- The `integration-claude-launch-hook-v1` runtime feature (since 0.46.0) adds
  the `claude-launch-hook-v1` handler, and the Claude package 2.4.0 names it.
  Every create and resume places `launch-input.claude-state.sh`,
  `launch-input.claude-notify.sh` (0500) and `launch-input.claude-hooks.json`
  (0600, the only key is `hooks`) in the session's private state directory and
  launches Claude with `--settings <document>` after the profile arguments and
  before `--resume`. Claude merges hook entries across settings layers, so the
  user's own `settings.json` hooks keep running (row C3, real Claude 2.1.309,
  `a_real_claude_runs_the_user_hooks_beside_the_injected_ones`). See
  [Claude package: hook delivery](guides/claude-package.md#hook-delivery).
- For this handler `integration install` writes no hooks (with `--skill` only
  the skill), `status` reports `current` with no asset paths, and the doctor
  never reports `hooks_not_installed` or `install_drift`. `uninstall` removes
  the hooks an earlier install registered, through the v1 removal rules.
- While the launch's config home still registers a command the v1 installer
  owned, the launch injects nothing (the two sets would fire every event
  twice), carries a `hook` session warning naming `pohunek integration
  uninstall --agent claude` (`--profile <name>` for a profile home), and the
  doctor reports `legacy_hooks_installed` with the new severity `warning`,
  which never makes `ok` false. A user's `disableAllHooks: true` is never
  overridden: the launch warns and the doctor reports `claude_hooks_disabled`
  (warning: the user's choice to undo). A `settings.json` the bounded inspection cannot read or parse gets a
  warning naming the file (doctor: `provider_config_invalid`, severity
  `warning`) and the injection, unless the earlier installer's scripts are
  still in `hooks/`, in which case the launch injects nothing.
- `daemon.doctor` (`pohunek doctor`) reports those three states in
  `agent_integration_claude` as `warn` with their own remedy (the uninstall,
  removing `disableAllHooks`, repairing `settings.json`), never as `ok`
  "current" or with an `integration install` remedy.
- Profile arguments `--settings x` or `--settings=x` refuse the launch with the
  existing `runtime/integration_launch_arg_conflict` before a worker starts.
- `IntegrationFindingSeverity::Warning`, `IntegrationFindingCode::LegacyHooksInstalled`
  and `IntegrationFindingCode::ClaudeHooksDisabled` are additive; an older
  client reads them as `unknown`.
- Package versions that name `claude-hook-v1` (2.3.1 and older, pinned in a
  host profile) keep the install path and its outdated-asset warning.
