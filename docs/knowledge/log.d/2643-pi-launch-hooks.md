## Unreleased (2026-12-01, Pi launch-time hooks, #2643)

- The `integration-pi-launch-hook-v1` runtime feature (since 0.46.0) adds the
  `pi-launch-hook-v1` handler, and the Pi package 1.5.0 names it with the
  `identity-prompt-v1` hook schema. Every create and resume places
  `launch-input.pi-pohunek.js` (0600) in the session's private state directory
  and launches Pi with `-e <extension>` after the profile arguments and before
  `--session-id`/`--session`. The extension is compiled into the daemon, so the
  package keeps its two descriptor files (`crates/daemon/src/integration/pi/`).
  Pi loads explicit `-e` paths beside discovered extensions and
  `--no-extensions` does not drop them, so the user's own extensions keep
  running (real Pi 1.4.0,
  `a_real_pi_loads_the_user_extension_beside_the_injected_one`). See
  [Pi package: hook delivery](guides/pi-package.md#hook-delivery).
- The extension reports from the Pi root process itself: `session_start` sends
  the native id, `input` from an interactive or RPC prompt (including the
  positional initial prompt) sends `prompt_accepted`, and `session_shutdown`
  releases the claim except on `/reload`. A `/reload` starts the extension
  runtime again and reports `session_start reload`; the old reload shutdown
  does not release, so the identity survives the reload. The worker
  verifies each report with `RootInProcess` (`identity-prompt-v1`): only the PTY
  root, only while it keeps the generation the worker started, and only when
  the kernel peer of the report is that root. The extension draws nothing and
  reports no activity, so Pi's program-status records and screen rules keep
  deciding `working`, `idle` and `blocked`.
- A repeated active-agent report that carries the same detector configuration
  no longer reconfigures the detector
  (`a_repeated_detector_config_does_not_reconfigure_the_detector`). Pi reports
  its first idle OSC 7501 record before its `session_start` identity report;
  the reconfigure that the identity report used to trigger dropped that record
  and left the session on the screen. A report that changes the agent or the
  configuration still reconfigures as before.
- For this handler `integration install` writes no hooks (`--skill` still
  installs the skill), `status` reports `current` with no asset paths,
  `uninstall` reports `not_installed`, and the doctor never reports
  `hooks_not_installed` or `install_drift`. Pi declarations add
  `[config_home] env = "PI_CODING_AGENT_DIR"`, `default = ".pi/agent"`. The
  launch handler never reads that home, so a missing or symlinked one is not a
  setup gap (`a_symlinked_launch_only_config_home_is_not_a_gap`) and a `~`
  value does not refuse a launch
  (`a_tilde_config_home_is_not_refused_at_launch`).
- A handler that injects at launch is compatible with a retained version that
  declares no integration
  (`a_pi_launch_hook_coexists_with_a_retained_version_without_an_integration`).
  A live 1.4.0 Pi session or profile pin therefore keeps its version while
  1.5.0 is selected for new sessions; `adding_or_dropping_an_integration` still
  holds for install handlers.
- Package 1.5.0 requires `integration-pi-launch-hook-v1`, so a 0.45 daemon
  refuses it through the existing feature gate; package 1.4.0 stays installable
  for pinned profiles.
