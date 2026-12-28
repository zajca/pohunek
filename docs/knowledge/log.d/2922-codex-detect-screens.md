## Unreleased (2026-12-28, Codex hook review and resume directory blockers, #2922)

Added `hooks_review_prompt` and `resume_directory_prompt` (`state = "blocked"`,
`priority = 1000`, `visible_blocker = true`) to
`runtime-packages/codex/detect.toml`, with sanitized Codex 0.180.0 PTY captures
in `compat/codex/screens/regressions/`. Neither screen sets an OSC title:
the hook review screen emits OSC 7501 with `id=startup/hooks` (parsed as a
child record and ignored for root state), and the resume directory question
emits no OSC 7501 record. At 20 columns Codex truncates the hook review
heading to `Hooks need revie`, so `hooks_review_prompt` covers 30 columns and
wider; `resume_directory_prompt` covers 20 columns and wider. See
[guides/codex-package.md](guides/codex-package.md).
