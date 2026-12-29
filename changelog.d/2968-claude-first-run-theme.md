---
kind: fixed
---
Added optional validated `defaults` to `[[sandbox.first_run]]` and updated the Claude runtime package (`2.6.1`) to default `hasCompletedOnboarding = true` and `theme = "dark"` in the guest `.claude.json` while preserving host values and copying only `theme` from `.claude/settings.json`, preventing the interactive first-run theme prompt in sandboxed Claude Code sessions when host onboarding state is missing or unreadable. ([#2968](https://github.com/zajca/pohunek/issues/2968))
