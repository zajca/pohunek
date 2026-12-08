## Unreleased (2026-12-08, upgrade test follows the Claude hook delivery, #2776)

- The release-upgrade E2E reads the hook delivery the previous release uses
  instead of assuming the static one. A release before `0.46.0` writes
  `pohunek-agent-state.sh` and `pohunek-agent-notify.sh` into the Claude config
  home, so `pohunek integration install --agent claude` leaves a home the
  upgrade reinstalls; from `0.46.0` on
  (`claude-launch-hook-v1`, [#2553](https://github.com/zajca/pohunek/issues/2553))
  the daemon writes nothing there, the install reports no hook path, and the
  home stays out of the upgrade plan because it holds no hooks.
- The fake `claude` of the scenario runs the hooks the launch delivered: it
  resolves `launch-input.claude-state.sh` and `launch-input.claude-notify.sh`
  beside the hook document the launch passes with `--settings`, and falls back
  to the scripts of the config home for a previous release that installs them.
  A launch that delivers no hook fails the agent instead of reporting nothing.
- `scripts/upgrade-test --previous v0.46.0` is the pair that exercises the
  per-launch delivery, because the release under test is then the previous
  release itself (only the `+upgrade.<commit>` build metadata differs) and the
  scenario is a self-upgrade. The failure this fixed was reported as
  `/home/runner/.claude/hooks/pohunek-agent-state.sh was not installed` in
  [run 48060176272](https://github.com/zajca/pohunek/actions/runs/48060176272),
  the first main run after `v0.46.0` became `latest`.
- No product behaviour changed: the upgrade test was the only place that
  assumed a single delivery.
