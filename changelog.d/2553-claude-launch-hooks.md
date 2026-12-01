---
kind: changed
---
Claude Code sessions get their hooks per launch: the Claude package 2.4.0
(handler `claude-launch-hook-v1`, daemon 0.46.0 or newer) places the reporter
scripts and a hooks-only settings document in the session's private state
directory and starts Claude with `--settings <document>`, so a fresh host needs
no `pohunek integration install` and nothing is written into `~/.claude`. Your
own hooks in Claude's `settings.json` keep running beside pohunek's, and a
`disableAllHooks` you set is never overridden. Profile arguments that already
pass `--settings` are refused with `integration_launch_arg_conflict`. The doctor
gains the `warning` severity and the tolerant codes `legacy_hooks_installed` and
`claude_hooks_disabled`. **Upgrade note:** a host whose Claude hooks were
installed by an earlier release keeps using them, and every launch warns, until
you run `pohunek integration uninstall --agent claude` once per config home
(add `--profile <name>` or `--all-profiles` for profile homes) once no session
or profile still uses an earlier Claude package, whose sessions report only
through those hooks; the next launch then injects. Nothing is uninstalled
automatically, and the earlier package version stays installed while a session
or profile uses it.
([#2553](https://github.com/zajca/pohunek/issues/2553))
