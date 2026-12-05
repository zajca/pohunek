## Unreleased (2026-12-05, vt100 fallback lane runs the worker and daemon scenarios, #2593)

- The `terminal vt100 fallback (--no-default-features)` CI job now also runs
  the session-worker `output_snapshot` rows and the daemon
  `session_screen_links` scenarios on the vt100 model, so the shipped fallback
  keeps its worker and daemon coverage while the default build runs on
  libghostty. `screen_model_and_format_version_reach_the_session_screen_reply`
  pins the model the daemon reply reports to the build's default (vt100
  without the `libghostty` feature) instead of accepting either.
