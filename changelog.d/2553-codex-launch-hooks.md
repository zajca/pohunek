---
kind: changed
---
Codex sessions get their hooks per launch: the Codex package 1.11.0 (handler
`codex-launch-hook-v1`, daemon 0.46.0 or newer) places the reporter scripts in
the session's private state directory and starts Codex with `--no-daemon -c
hooks=...`, which registers pohunek's hooks together with their trust records as
Codex's own session-flags config layer. A fresh host needs no `pohunek
integration install`, nothing is written into `~/.codex`, and your own hooks in
`hooks.json` or `config.toml` keep running beside pohunek's with your trust
records untouched. A `features.hooks = false` you set is never overridden, and
profile arguments that already set the `hooks` key through `-c` or `--config` are
refused with `integration_launch_arg_conflict`. **Upgrade note:** a host whose
Codex hooks were installed by an earlier release keeps using them, and every
launch warns, until you run `pohunek integration uninstall --agent codex` once
per config home (add `--profile <name>` or `--all-profiles` for profile homes)
once no session or profile still uses an earlier Codex package, whose sessions
report only through those hooks; the next launch then injects. Nothing is
uninstalled automatically.
([#2553](https://github.com/zajca/pohunek/issues/2553))
