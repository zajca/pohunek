## Unreleased (2026-12-29, Claude sandbox first-run theme defaults, #2968)

Resolved item 4 of #2968 (Claude Code interactive TUI first-run theme prompt in
sandbox):

- **First-run defaults (`sandbox-recipe-v1`):** `[[sandbox.first_run]]` now
  accepts an optional `defaults` table of safe scalar fallbacks (booleans or
  plain printable ASCII strings of at most 64 bytes) restricted to keys listed
  in `keys`. When a declared key is absent on the host — or when the host file
  is missing, unreadable, a symlink, oversized, or not a JSON object — the
  default is written on session create; valid host values still win (see
  [Runtime packages](guides/runtime-packages.md)).
- **Claude package `2.6.1`:** verified against Claude Code `2.1.358` that
  interactive launches show `Choose the text style that looks best with your
  terminal` whenever `.claude.json` lacks `hasCompletedOnboarding: true`
  (even when `.claude/settings.json` has `theme`). The Claude sandbox recipe
  now sets `defaults = { hasCompletedOnboarding = true, theme = "dark" }` for
  `.claude.json` and copies only `theme` from `.claude/settings.json` so
  migrated non-default themes (`light`, `auto`, `dark-ansi`) are preserved
  without leaking hooks or credentials.
