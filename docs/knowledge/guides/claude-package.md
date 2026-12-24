---
type: Guide
id: guide/claude-package
title: Claude Code runtime package
description: The official Claude Code runtime package source (Claude Code 2.x from 2.1.309, verified on 2.1.309), the only source of the claude runtime, what it declares, how its detection differs from the built-in Claude runtime of release 0.34.2, what was verified against a real Claude Code, and the detection limits that remain.
source_kind: manual
intents: [setup, update, debug, help]
---

# Claude Code runtime package

The Claude package (`runtime-packages/claude`: `runtime.toml`, `detect.toml`,
and the account tool `bin/claude-accounts` with its launch wrapper
`bin/claude-account-wrapper.sh`) is the only source of the Claude Code runtime: the daemon compiles
no Claude in. It is the package form of the built-in Claude runtime that
releases up to 0.34.x compiled in. Its compatibility lock and the screens captured from a
real Claude Code are in `compat/claude/`. See [runtime
packages](runtime-packages.md) for the generic commands and the [Codex
package](codex-package.md) for the package this one mirrors.

## Status: official package in the release catalog; no built-in

`claude` is a reserved runtime id. A package serves it only with official trust:
a `--catalog` install whose signed catalog entry binds the package id, runtime
id and digest, verified against the host's catalog trust anchor (see [runtime
packages](runtime-packages.md)). An install trusted by `--sha256`, or a
`plugin link` of `pohunek.runtime.claude`, is refused with
`package_id_reserved`: the official namespace installs only from the catalog or
the official index. Since release 0.34.2 every Linux daemon
archive ships the package as `runtime/packages/claude.tar.zst` with a signed
`runtime/runtime-catalog.json` whose signer matches the shipped trust anchor;
[installing official packages](runtime-packages.md#install-official-packages-from-a-release)
has the procedure. The Claude hook handlers (`claude-launch-hook-v1`, which
package 2.4.0 names, and `claude-hook-v1` for earlier package versions) and
their reporter templates stay compiled into core; the descriptor and detection
manifest come only from the package.

The release catalog lists the package for the Linux x86_64 and aarch64 glibc
and musl targets, and for Apple Silicon (aarch64-apple-darwin).

On a host without the package nothing serves `claude`:

- `pohunek session new --agent claude` fails with `agent_profile_not_found`,
  and `pohunek integration install --agent claude` with `runtime_not_installed`;
  both hints name `pohunek plugin install runtime/packages/claude.tar.zst
  --catalog runtime/runtime-catalog.json` (run from the extracted release
  archive). Install the package; every launch then injects the hooks
  ([Hook delivery](#hook-delivery)), so no `pohunek integration install` is
  needed, and the package takes the native session id from them.
- `pohunek integration status|doctor|uninstall --agent claude` still work: the
  core-owned Claude hook handler keeps the config home of the earlier built-in
  (`CLAUDE_CONFIG_DIR`, else `~/.claude`), so hooks pohunek installed there are
  reported and removed (only pohunek-owned entries) without the package. `--profile <name>` and
  `--all-profiles` reach the homes of host profiles over `claude` too, each
  through the profile's own `[env]` (`CLAUDE_CONFIG_DIR`), although such a
  profile does not resolve without the package. A bare `integration status` or
  `doctor` without `--agent` covers only served runtimes, so name `--agent
  claude` to see leftover Claude hooks.
- A host profile with `base = "claude"` and no `package`/`digest` keys fails
  with `runtime_not_installed`; its hint names the install and then `pohunek
  plugin profile migrate <name>`, which pins the profile to the installed
  package.
- A `claude` in the foreground of a shell session, or started outside pohunek,
  is not attributed to Claude Code: process recognition and transcript
  observation read the package's `detect.toml` and `[transcripts]` table.
- A session the built-in Claude of an earlier release launched is refused on
  resume and every interaction (input, attach, resize, rename, metadata)
  with `runtime_builtin_removed`, whose hint names the install; only stop and
  remove still work. With the package installed, the package adopts the session,
  live or stopped, and resume runs through it when it honors the
  session's recovery contract (same native reference kind, hook-reported
  reference). A session whose contract the package
  cannot honor answers `runtime_served_by_package`, and no command rebinds the
  session to another runtime source. `pohunekd upgrade-preflight` reports an adoptable
  session as `adoptable`, and a session that no package adopts as
  `would_lose_recovery` (`runtime_source_not_served`); without the package its
  detail says every interaction is refused until the package is installed.
- A package that declares `claude-hook-v1` and Claude's `[config_home]` under
  another runtime id reaches the same `~/.claude`. Requests that name no runtime
  attribute that home to neither runtime (`integration_home_ambiguous_owner`)
  and a bare install writes nothing; name the runtime with `--agent`.
- A bare `pohunek integration install` on a host without the package fails with
  `integration_no_managed_runtime`; its hint names the package install and then
  `pohunek integration install --agent claude`.
- A shell session hosting `claude` stays interactive without the package:
  input, attach and resize act on the shell, so a Claude identity its hooks
  report does not need to resolve.

## What the package declares

The package is version `2.5.0`. Every descriptor fact below equals the
built-in Claude descriptor release 0.34.2 shipped (package version `1.0.0`),
except the version probe, the transcript tree (`[transcripts]`), the input
readiness (`[input] ready`), the session name arguments (`[naming]`) and the
session transfer table (`[transfer]`), which
that descriptor does not declare, and the integration handler, which delivers
the same hooks per launch instead of installing them. The
detection manifest is the v0.34.2 built-in one
plus the rules of #613 and without the rules that the OSC 7501 records make
redundant ([below](#detection-beyond-the-built-in-manifest)). The package tests
compare the package with golden copies of that descriptor and its detection
manifest in `compat/claude/builtin-v0.34/` (`runtime.toml`, `detect.toml`):
the manifest may differ only by the enumerated #613 changes and the enumerated
dropped rules.

- Agent skill: `[agent_skill]` places the bundled Pohunek skill (`pohunek
  integration install --agent claude --skill`) at
  `$CLAUDE_CONFIG_DIR/skills/pohunek/SKILL.md` (default `~/.claude/...`), one
  per config home.
- Launch: `claude` with the first prompt as a trailing positional argument.
  Claude's Ink input takes text without bracketed paste; the submit key is a
  separate Enter written 150 ms later, and a submit delay the daemon is
  configured with for this runtime replaces the 150 ms
  (`submit_delay_configurable = true`).
- Readiness: `ready = "screen_idle"`. Claude enables bracketed paste before its
  prompt box accepts a paste, and pastes sent until the box renders are dropped
  (probe: a paste 0, 200 or 500 ms after the `ESC[?2004h` enable was lost, a
  paste right after the first `❯` render was accepted in 6 of 6 runs). Only the
  rendered prompt box, the `live_prompt_box` rule of the detection manifest,
  starts the initial input. A session whose prompt box does not render within
  the host's `initial_startup_grace_ms` fails `session.new` with
  `session_input_not_ready` and is rolled back; the initial input is not
  written. Daemons of release 0.34.x reject a descriptor that carries `ready`.
  A host profile whose override manifest has no idle rule on a screen region
  (such as `live_prompt_box`) launches with bracketed-paste readiness instead,
  and `pohunek doctor` warns about it.
- Version: `version_probe = { parser = "semver-line-v1", args = ["--version"],
  min = "2.1.309", below = "3.0.0", line = "{version} (Claude Code)" }`.
  `claude --version` prints `2.1.309 (Claude Code)` on standard output; any
  other wording, a pre-release or trailing text is unsupported. The lower bound
  is the first release that reports program-status records: an older Claude is
  refused at launch and resume with `agent_runtime_unsupported`, and a stopped
  session whose installed Claude is older is reported `WouldLoseRecovery` by the
  upgrade preflight. The upper
  bound is the next major release, as for the other packages, because hosts
  update Claude Code independently of pohunek. Claude Code ships patch releases
  almost daily, so only 2.1.309 was exercised; other 2.x releases
  are accepted by policy, not verified. Moving `min` is a lock and descriptor change made together after a
  real-Claude run of the new release.
- Session name: `requires = ["naming-launch-args-v1"]` and `[naming] launch_args
  = ["--name={session_name}"]`, so a launch or resume of a named session
  runs `claude … --name=<name>` ([below](#session-name)); a core older than 0.39
  refuses the package.
- Native reference: `strategy = "hook"`; resume is `claude --resume <id>`.
- Integration: handler `claude-launch-hook-v1` (runtime feature
  `integration-claude-launch-hook-v1`, daemon 0.46.0 or newer; an older daemon
  refuses the package as an unknown feature) with hook schema
  `identity-subagent-v1`. The package names the compiled handler and schema; the
  hook reporter scripts stay core-owned, so the archive carries no asset.
- Config home: `CLAUDE_CONFIG_DIR`, else `~/.claude`.
- Setup: `requires` lists `package-setup-v1`, and `[setup.accounts]` names
  `bin/claude-accounts`, the owner's account tool. `pohunek plugin run` is the
  only way it runs ([One Claude subscription per session](#one-claude-subscription-per-session)).
- Detection (`detect.toml`): process matchers are the kernel name `claude` or
  `claude.exe`, a command line whose first argument is `claude` or
  `claude.exe` (with or without a directory), or a command line whose first
  argument is `node` or `bun` followed by flag options (`-…`, no separate
  values) and a script named `claude` (also `.js`, `.mjs`, `.cjs`) or lying in
  the `@anthropic-ai/claude-code` package. A command that only names a Claude
  executable as a later argument (`ls -l …/claude.exe`, `tail -f /work/claude`)
  does not match. Rules read the
  screen: a status line above the prompt box (`✶ Billowing… (3s · ↓ 2 tokens)`)
  or the footer `esc to interrupt` below it means `working` and outranks the
  visible prompt box (a status line whose timer the terminal width cut,
  `✻ Billowing… (1…`, counts too; a parenthesis that opens with anything but a
  digit, a unit or the cut mark does not, so a Claude without records that
  shows such a line reads idle from the screen until the footer
  speaks); a visible prompt box means `idle`; the tool approval dialog
  (`Do you want to proceed?` with its options), the selection forms
  (`Enter to select · ↑/↓ to navigate · Esc to cancel`, also wrapped), the
  first-run theme picker, API-key approval and login method list, and the
  folder trust dialog mean `blocked`. The package declares no terminal title
  rules.

## Hook delivery

Every launch of the package's `claude`, create and resume alike, gets the
hooks without writing anything into the Claude config home:

- The daemon places three files in the session's private state directory
  (`<worker state>/<session>/`, mode 0700): the state and notify reporter
  scripts (`launch-input.claude-state.sh`, `launch-input.claude-notify.sh`,
  mode 0500) and `launch-input.claude-hooks.json` (mode 0600), a settings
  document whose only key is `hooks`, registering the eight managed hooks
  (`SessionStart`, `SessionEnd`, `SubagentStart`, `SubagentStop`, two `Stop`,
  `UserPromptSubmit`, `StopFailure`) against those private scripts. The files
  are rebuilt from the running daemon on every launch, a stale
  `launch-input.*` file is removed, and they are deleted with the session.
- Claude starts with `--settings <that document>` after the profile's own
  arguments and before `--resume`. Claude merges hook entries across its
  settings layers, so a hook the user defined in `settings.json` keeps running
  beside the injected ones (verified with 2.1.309 in an interactive, trusted
  session: `a_real_claude_runs_the_user_hooks_beside_the_injected_ones`).
- The document never sets `disableAllHooks` or any other key. A user's own
  `disableAllHooks: true` stays in charge: the launch carries a `hook` warning
  and the doctor reports `claude_hooks_disabled`.
- Profile arguments that already pass `--settings` (`--settings x` or
  `--settings=x`) refuse the launch with `integration_launch_arg_conflict`
  before a worker starts; `--setting-sources` is not affected. Put extra
  settings into the user's `settings.json` instead.
- Nothing secret is rendered: the files hold fixed code, the private paths and
  the hook timeouts; the hooks find the session through the daemon's
  `POHUNEK_*` handshake environment.

A `StopFailure` is a failed turn, not a finished one. Claude's payload carries a
typed `error`, and the managed notification hook maps it to the same closed
`agent_error` classes pohunek uses for Pi: `rate_limit` to `rate_limit`,
`overloaded` to `overloaded`, `authentication_failed` and `billing_error` to
`credential`, and every other value to `other`. A payload with no `error` sends
no class, so the session shows no condition; it does not guess `other`. A report
applies only to a turn the daemon still holds: a report that names no live turn
sets no condition and leaves its turn signal alone. The hook
never reads `error_details` or `last_assistant_message`, so the provider's text
and key material never reach the daemon, a log or the wire. This is integration
integration asset version 18 (`EXPECTED_INTEGRATION_VERSION` in
`crates/protocol/src/integration.rs` is the current value): `pohunek service
upgrade`, or `integration install` on a home with installed hooks, refreshes
an older reporter.

`pohunek integration install --agent claude` writes no hooks for this handler
and reports success; with `--skill` it installs only the agent skill. `status`
reports `current` with no asset paths, and the doctor reports neither
`hooks_not_installed` nor `install_drift`.

### Hooks an earlier install left behind

A host that ran `pohunek integration install --agent claude` before 0.46 still
has those hooks registered in `settings.json`. Because the injected commands
name session-private paths, Claude would run both sets and every event would
reach the daemon twice. So while `settings.json` of the launch's config home
(the profile's `CLAUDE_CONFIG_DIR` for a profile) registers any command the
earlier installer owned, current or outdated:

- the launch injects nothing, and the installed hooks are used instead
  (if their scripts are missing or broken, nothing reports);
- the session carries a `hook` warning naming `pohunek integration uninstall
  --agent claude` (with `--profile <name>` for a profile);
- the doctor reports `legacy_hooks_installed` (severity `warning`, `ok` stays
  true) with the same remedy.

Run the uninstall once per config home, once no session or host profile still
uses a Claude package version before 2.4.0: such a session reports only
through the installed hooks, so it would report nothing after the uninstall. It removes only the entries and
scripts the earlier installer owned (an owner-edited script is quarantined
under the existing rules) and keeps every other key and hook byte for byte;
the next launch injects. Nothing is uninstalled automatically.

A `settings.json` the bounded inspection cannot read or parse (a symlink, a
foreign owner, a group- or world-writable mode, malformed JSON) does not block
the launch, and the launch carries a `hook` warning naming the file to repair
(the doctor reports it as a `provider_config_invalid` warning). The hooks are
injected unless the earlier installer's scripts are still in `hooks/`: then the
file may still register them for Claude, so the launch injects nothing until
the file is repaired and `integration uninstall` has run.

## One Claude subscription per session

A session that must run under a given subscription starts from its own
profile. The owner registers each subscription once with the account tool the
package ships, in a plain terminal outside any session:

```sh
pohunek plugin run pohunek.runtime.claude accounts add work --login
pohunek plugin run pohunek.runtime.claude accounts add personal
pohunek plugin run pohunek.runtime.claude accounts add side
pohunek session new --agent claude-personal
```

`add <name>` without `--login` runs `claude setup-token` on the terminal: the
owner signs in in the browser that opens, and then pastes the token that
`setup-token` prints into a hidden prompt. The tool checks the length (40 to 512
characters) and the character set, refuses a token already stored for another
account, stores it in `<name>.token` and clears the screen. The token is printed
once, on screen, and the pasted value is read without echo.
`add <name> --login` records that the account is the one the shared Claude
config home is signed in to (`<name>.login`). Only one account may use the
stored login, because it is one shared file.

Storage and generated files:

- Accounts live in `${XDG_CONFIG_HOME:-$HOME/.config}/pohunek/claude-accounts`
  (`XDG_CONFIG_HOME` only when it is absolute), a directory of mode 0700 owned by
  the owner; each file is mode 0600. A path with spaces is refused.
- An account name is lower-case letters, digits and dashes, at most 32 bytes, and
  not `acct`, which names the parent profile.
- `add` writes the profile `claude-acct` through the daemon with `--program` set to
  the wrapper `claude-account` in the accounts directory, which `add` generates
  from `bin/claude-account-wrapper.sh`, and one locked preset `claude-<name>` per
  account (`--opt account=<name>`). The preset sets `CLAUDE_ACCOUNT=<name>`. A
  preset that already exists is kept as it is.
- The generated wrapper reads the account named by `CLAUDE_ACCOUNT`, and execs the real
  `claude` with the stored token in `CLAUDE_CODE_OAUTH_TOKEN` (token accounts). The
  token never goes into argv or a file, but the Claude process passes its
  environment on: Bash tool commands, hooks and stdio MCP servers of a token
  account inherit `CLAUDE_CODE_OAUTH_TOKEN`, so an agent in that session can read it
  with `env`. Setting `CLAUDE_CODE_SUBPROCESS_ENV_SCRUB=1` in the profile `[env]`
  strips credentials from those subprocesses; it is off by default because it also
  isolates Bash subprocesses in a PID namespace on Linux and removes other
  variables, and the wrapper does not set it. A login account launches with the stored login of the shared config home.
  `--version` passes straight through, so the version probe needs no account.

Precedence and refusals the wrapper enforces before it starts Claude:

- It unsets `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`,
  `CLAUDE_CODE_API_KEY_HELPER_TTL_MS`, `CLAUDE_CODE_USE_BEDROCK`,
  `CLAUDE_CODE_USE_VERTEX`, `CLAUDE_CODE_USE_FOUNDRY`, `ANTHROPIC_PROFILE`,
  `ANTHROPIC_FEDERATION_RULE_ID`, `ANTHROPIC_ORGANIZATION_ID` and any inherited
  `CLAUDE_CODE_OAUTH_TOKEN`, because each outranks the account's token or the
  stored login. `CLAUDE_CONFIG_DIR` is left as found, since the subscriptions share
  one home.
- It refuses `--bare`, and `CLAUDE_CODE_SIMPLE`, because bare mode ignores the
  environment token and the account would silently be unused.
- `add` warns, and does not fail, when the installed Claude is below 2.1.318: a
  work seat with `forceLoginOrgUUID` refuses `setup-token` tokens on older
  releases.

Rules for the owner and for agents:

- Never run `/login` or `claude auth login` as another account inside a session.
  The stored login is shared by every session of the config home, so it rewrites
  the login of the `work` account.
- Agents never run `plugin run`, and a session refuses to run it
  (`POHUNEK_SESSION_ID` is set there). The owner runs the setup in a plain terminal.
- A token account has no Remote Control and no claude.ai connectors.
- On a seat with `forceLoginOrgUUID`, use Claude 2.1.318 or later.
- Bare mode ignores the token of a token account, so use the normal launch.
- `resume` reuses the account the session was started with
  (`agent_options.account`), so a resumed session keeps its subscription.
- Terms: a subscription belongs to one person and serves that person's own work.
  Do not share an account, pool accounts, or switch accounts by quota, for example
  when a limit is hit. The sign-in completes through Anthropic's own flow
  (`setup-token`), and the package keeps the token only in the owner's account
  file. Source:
  [Claude Code legal and compliance](https://code.claude.com/docs/en/legal-and-compliance).

Commands of the tool:

- `add <name> [--login] [--replace]`: store an account. `--replace` is needed to
  change an existing one.
- `list`: every account, with its kind (`token` or `login`) and whether its file
  is mode 0600.
- `check-logs`: scans `${XDG_STATE_HOME:-$HOME/.local/state}/pohunek` for the
  stored token values and prints how many files contain one. It must print `0
  files contain a stored token`.
- `version`: the installed Claude version.

The scenario test `scripts/tests/claude-accounts-scenario.sh` (Linux only,
run by `scripts/tests/test_claude_accounts.py`) drives the tool with a fake
Claude and a fake `pohunek`. It proves the file modes, the name rules, the
wrapper's refusals and precedence, and the profile and preset writes; it does
not start a real Claude or contact Anthropic.

## Session name

Every launch of a named pohunek session passes the name as one joined argument,
`--name=<name>`, so a name that starts with a dash (`--help`) is a value and
never an option. The arguments follow the descriptor's own and precede the
resume arguments and the prompt; a session without a name passes none.
They are rendered at each launch and never stored, so a resume carries the name
the session has now.

Recorded on Claude Code 2.1.309 (the lock), a real binary from the npm package
in throwaway pohunek sessions (hermetic home, loopback Messages stub, dummy key;
scenario `a_real_claude_carries_the_pohunek_name_at_launch_and_resume`,
screens in `compat/claude/screens/named/`):

- Claude accepts the joined form for a plain name and for `--help`: the process
  runs `--name=alpha` / `--name=--help` and reaches the idle prompt box.
- Claude shows the name as the label of the rule above the prompt box
  (`──── alpha ─`) and in the terminal title. It sets the bare name (`alpha`) as
  the title, with no glyph, so the title carries no state; the program-status
  records and the screen carry it, as they do for the plain title `Claude Code`.
  `named_screens_are_classified_like_unnamed_ones` pins that a named screen reads
  as its unnamed counterpart (an idle prompt box, a working stream), whatever its
  title.
- Detection: Claude draws the name into the title, the rule label and the
  collision banner. The manifest has no title rule, so a name that starts with a
  turn glyph (`◐ deploy`) reads no state. The daemon keeps the name its launch
  gave Claude (`[naming]`) and withholds an OSC title that equals it, or starts
  with it followed by `-` (Claude's rename of a colliding name,
  `alpha-iterative-muffin`), from manifest evaluation for the runtimes whose
  manifests have title rules; the raw title stays in `session.detection`
  previews. A `session rename` does not relaunch Claude, so the
  daemon keeps the launch name until the next resume, which launches under the
  current name; a daemon restart takes the session's current name.
  `a_session_name_spelling_a_detection_marker_leaves_an_idle_session_idle`
  runs real Claude, also with an initial input.
- Detection limit: the screen regions are not filtered, because a name equal
  to a real dialog footer would hide the real dialog. A name that holds both
  `run a dynamic workflow?` and `esc to cancel` is drawn into the rule label
  and matches `dynamic_workflow_prompt`, so the session reads `blocked`, the
  same as prompt text typed into the box
  (`a_name_spelling_a_dialog_phrase_reads_blocked`). A Claude that truncates a
  long name in its title also falls back to reading the title.
- Resume: the name of the `--name` argument is the one shown. After a
  `session rename` to `beta`, a resume runs `--name=beta --resume <id>` and
  Claude shows `beta`, although the conversation started as `alpha`.
- Collision: a second live session started as `alpha` becomes
  `alpha-<adjective>-<noun>` (for example `alpha-iterative-muffin`), and Claude
  prints `Another live session on this machine goes by "alpha", so this session
  is now "alpha-…"` above the prompt box. The title and the rule label show the
  generated name; the session stays idle and detected. Claude's name is then not
  the pohunek name: a title report that reads Claude's name sees the generated
  one (`source: collision` in the title report of #980).

## Synchronized output for torn frames

A client that draws between two PTY reads (the Android companion is one) can
show a half-drawn frame, torn rows while scrolling, unless Claude Code wraps its
frames in synchronized output (DEC private mode 2026). Setting
`CLAUDE_CODE_FORCE_SYNC_OUTPUT` to `1` makes Claude wrap them when it runs
outside tmux (read from the binary of Claude Code 2.1.310, not run); what the
variable does inside tmux is not verified. A real-phone check with the
companion app showed no torn rows with it and torn rows without it
(pohunekd/pohunek-companion-android#193). The package does not set it:
enable it on the profile that launches Claude, in the profile `[env]`:

```toml
base = "claude"
# Keep the profile's existing package and digest binding.
env = { CLAUDE_CODE_FORCE_SYNC_OUTPUT = "1" }
```

The inline table is the profile's `[env]` table; add the pair to an `[env]`
table the profile already has instead of declaring the table twice.

The variable applies to every create and resume of that profile and
reaches only that profile's Claude. It is undocumented by Anthropic, so a Claude
Code release may rename or drop it, which turns the fix off without warning.
Editing a profile's `[env]` makes its existing sessions ask for
`--accept-profile-change` on the next resume (see [agent
profiles](../concepts/agent-profiles.md#resuming-a-profile-backed-session)).
Whether Claude enables synchronized output by itself when the terminal answers
a mode 2026 query is not verified here.

## Writing your own account wrapper

[One Claude subscription per session](#one-claude-subscription-per-session)
describes the account tool the package ships. This section is the pattern under
it, for an owner who writes the profile and the wrapper by hand. Two Claude
subscriptions (for example a work seat and a personal plan) can each back a
session and still share one `~/.claude`: one memory, one set of settings, skills,
plugins and history, and every transcript in `~/.claude/projects`. The pattern is
the neutral one in [choosing a credential
with a launch option](../concepts/agent-profiles.md#choosing-a-credential-with-a-launch-option):
a launch option `account` selects a token file that a wrapper program reads. A
hand-written setup needs no Pohunek code; Pohunek never creates the profile or
the wrapper for it, runs `claude setup-token` or `/login`, or reads a token file.

**Which account to pick.** Choose the account by whose work the session is, for
example work repositories on the work seat and private ones on the personal plan.
Never choose it by remaining quota. Pohunek reads Anthropic's terms as
excluding that: the [Usage Policy](https://www.anthropic.com/legal/aup)
prohibits services that "route requests through consumer subscriptions or
misrepresent the product or client being used", and the
[legal and compliance page](https://code.claude.com/docs/en/legal-and-compliance)
says plan limits "assume ordinary, individual usage" and that developers may not
"collect, store, or intermediate Claude.ai credentials". This is guidance built
on those sentences, not a quotation of a rule against switching. So there is no automatic switch when a limit is
hit, no round-robin or least-used strategy, and no routing of sessions across
subscriptions by headroom: none of these is supported. A session that hits a
limit waits for the reset or stops. A local proxy that swaps the token per
request is not supported either: it stores and intermediates the credential and
makes limit switching one setting away.

**The credential.** `claude setup-token` runs the browser authorization of
`/login`, prints a one-year OAuth token for a Pro, Max, Ultra, Team or Enterprise
plan and saves it nowhere; the owner stores it in a mode 0600 file, one per
account, in a mode 0700 directory outside `~/.claude` (create it with `chmod
00700`: a plain `chmod 700` keeps a setgid bit that a setgid parent gave the
directory, and the wrapper refuses that), and never pastes it into a chat, a
session, a profile or an issue. Claude reads it from `CLAUDE_CODE_OAUTH_TOKEN`
(see [authentication](https://code.claude.com/docs/en/authentication#generate-a-long-lived-token)).
The profile selects the file through a non-secret selector, here
`CLAUDE_ACCOUNT`:

```toml
# Keep the profile's existing base, package and digest binding.
program = "/home/owner/.local/bin/claude-account"
display_name = "Claude (choose account)"

[options.account]
label = "Account"
default = "work"
choices.work     = { label = "Work",     env = { CLAUDE_ACCOUNT = "work" } }
choices.personal = { label = "Personal", env = { CLAUDE_ACCOUNT = "personal" } }
```

The wrapper keeps the token out of the daemon entirely. It answers the
version-only probe without a token, refuses an unsafe account, directory or file, clears the
variables that would outrank the token, and ends in `exec` so the launched
process is Claude itself:

```sh
#!/bin/sh
set -eu
agent=/usr/bin/claude
accounts=/home/owner/.config/claude-accounts

if [ "$#" -eq 1 ] && [ "$1" = "--version" ] && [ -z "${CLAUDE_ACCOUNT:-}" ]; then
    exec "$agent" --version
fi

for arg in "$@"; do
    if [ "$arg" = "--bare" ]; then
        echo "claude-account: refusing --bare, it ignores the account token" >&2
        exit 64
    fi
done
if [ -n "${CLAUDE_CODE_SIMPLE:-}" ]; then
    echo "claude-account: refusing CLAUDE_CODE_SIMPLE, it ignores the account token" >&2
    exit 64
fi

case "${CLAUDE_ACCOUNT:-}" in
    ""|*[!a-z0-9-]*)
        echo "claude-account: CLAUDE_ACCOUNT must match [a-z0-9-]+" >&2
        exit 64
        ;;
esac

if [ ! -d "$accounts" ] || [ -L "$accounts" ] || [ ! -O "$accounts" ] \
    || [ "$(stat -c %a "$accounts")" != 700 ]; then
    echo "claude-account: $accounts must be a directory owned by you with mode 0700 and no setgid bit" >&2
    exit 66
fi

file="$accounts/$CLAUDE_ACCOUNT.token"
if [ ! -f "$file" ] || [ -L "$file" ] || [ ! -O "$file" ] || [ ! -s "$file" ] \
    || [ "$(stat -c %a "$file")" != 600 ]; then
    echo "claude-account: $file must be a non-empty regular file owned by you with mode 0600" >&2
    exit 66
fi

unset ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN ANTHROPIC_BASE_URL \
    CLAUDE_CODE_USE_BEDROCK CLAUDE_CODE_USE_VERTEX CLAUDE_CODE_USE_FOUNDRY \
    CLAUDE_CODE_USE_ANTHROPIC_AWS CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD \
    CLAUDE_CODE_USE_MANTLE
IFS= read -r CLAUDE_CODE_OAUTH_TOKEN < "$file" || true
case "$CLAUDE_CODE_OAUTH_TOKEN" in
    *[![:space:]]*) ;;
    *)
        echo "claude-account: $file has no token on its first line" >&2
        exit 66
        ;;
esac
export CLAUDE_CODE_OAUTH_TOKEN
unset CLAUDE_ACCOUNT
exec "$agent" "$@"
```

Save it as an executable. The launch is identified by the program the wrapper
`exec`s into, so keep the final `exec` and never add `set -x` or an `echo` of the token, and keep each account's file separate. The
`stat -c` form is GNU; on macOS use `stat -f %Lp`. `pohunek integration status
--agent claude --profile <profile>` should report the hooks of the config home
the session uses: `CLAUDE_CONFIG_DIR` as the wrapper finds it, else `~/.claude`.

**Credential precedence.** Claude picks the first credential present in this
order ([authentication
precedence](https://code.claude.com/docs/en/authentication#authentication-precedence)):
cloud provider variables (`CLAUDE_CODE_USE_BEDROCK`, `CLAUDE_CODE_USE_VERTEX`,
`CLAUDE_CODE_USE_FOUNDRY`), `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_API_KEY`, an
`apiKeyHelper` script, `CLAUDE_CODE_OAUTH_TOKEN`, Anthropic profile and
federation credentials, then the stored `/login`. Anything above the token wins
silently, which is why the wrapper unsets the variables of that list it can.
The default allowlist of Pohunek's base environment forwards no `ANTHROPIC_*` or
`CLAUDE_*` variable, so with it those can only come from a profile `[env]`, a
choice env, the wrapper or Claude's own settings; an owner-set `[environment]
allowlist` in the service config (see [environment
resolution](environment-resolution.md)) can forward more. An `apiKeyHelper`, or an `env` block in a user or project settings file that
names `ANTHROPIC_*`, `CLAUDE_CODE_USE_*` or `CLAUDE_CODE_OAUTH_TOKEN`, replaces
or outranks the wrapper's token and no environment check sees it: the owner
checks those files for those names, names only. A signed-in Claude apps gateway
session sits outside this list and outranks it. `/status` in the session
shows the login method and account in use. A hand-written profile `[env]` is not
refused for a credential name (only launch-option choices are), so the rule that
no token or key goes in `[env]` is the owner's, not an enforced one.

**What a setup-token session lacks.**

- `--bare` and `CLAUDE_CODE_SIMPLE=1` do not read `CLAUDE_CODE_OAUTH_TOKEN`
  ([bare mode](https://code.claude.com/docs/en/headless#start-faster-with-bare-mode)),
  so a session started that way is not on the chosen account. Pohunek never
  passes `--bare`; the wrapper refuses both.
- The token can only make model requests: no Remote Control session and no
  claude.ai connectors. Locally configured MCP servers still work. A session
  that needs either stays on a profile that uses the stored `/login`; existing
  profiles keep working unchanged.
- A work seat's organization can set managed settings such as `forceLoginMethod`.
  Whether they accept an env token is not verified; the owner sees it on the
  first launch of that account.

**What the token exposes.** The exported `CLAUDE_CODE_OAUTH_TOKEN` is inherited by
every Bash command, hook and stdio MCP server Claude starts, so a session that
runs `env` or `printenv` copies it into its transcript. Pohunek never records it:
the profile, the revision, `session inspect`, the logs and the hook trace carry
only the selector. `CLAUDE_CODE_SUBPROCESS_ENV_SCRUB=1` removes credentials from
those subprocesses; the [environment variable
reference](https://code.claude.com/docs/en/env-vars#what-the-subprocess-environment-scrub-removes)
says the scrub recognizes a credential "by its variable name or by the shape of
its value" and lists `NPM_TOKEN` as removed because of its name. It does not name
`CLAUDE_CODE_OAUTH_TOKEN`, so that the scrub removes it follows from the name rule
and is not confirmed by a run. On Linux the scrub also isolates Bash
subprocesses in their own PID namespace, so `ps`, `pgrep` and `kill` cannot see
host processes, and it may break a hook that inspects its parent process.
Whether the Pohunek hooks and CLI keep working under the scrub is not verified;
the wrapper does not enable it by default.

**Resume.** Keep one token file per account and never point a name at another
account's file; see the resume warning in [choosing a credential with a launch
option](../concepts/agent-profiles.md#choosing-a-credential-with-a-launch-option).

**Not verified (owner-pending).** Everything above that needs a real subscription
token has not been run: that `/status` shows the expected account in each
session, that skills, memory and transcripts are shared, that a resume keeps the
account, that the wrapper's `exec` leaves the launched process as Claude, that a
second concurrent account does not disturb the shared `~/.claude.json` or the
stored login, that the scrub removes the token without breaking the hooks, what
happens at the first usage limit of a setup-token session, and a report that
`setup-token` tokens were rejected outside Claude Code's own request shape
([anthropics/claude-code#28089](https://github.com/anthropics/claude-code/issues/28089),
a user report about third-party integrations, closed as not planned). The
wrapper's refusals and its probe path were exercised with a fake agent and dummy
token files only.

## First-run state of a Claude home

A fresh `CLAUDE_CONFIG_DIR` shows first-run screens. The state lives in two
files inside that directory, which a test seeds deliberately and which the
capture also records from a fresh home:

- `settings.json`: `{"theme": "dark"}` ends the theme picker.
- `.claude.json`: `hasCompletedOnboarding: true` ends the welcome flow;
  Pohunek never writes this file: the trust state belongs to Claude Code's own
  config directory, not to Pohunek. A session move only reads the trust value of
  the main checkout on the target (`[transfer.trust]`, see [runtime
  packages](runtime-packages.md)); while `CLAUDE_CONFIG_DIR` is unset the file is
  `$HOME/.claude.json`. A local `pohunek assistant` without
  `--project` or `--repo` therefore runs in its own dedicated `<data-dir>/assistant` directory (created 0700 by the
  launcher, refused with `assistant_workdir_unusable` when the path is not a
  user-owned directory), so the answer persists per host — and never for
  `$HOME`, which Claude Code deliberately does not trust as a directory.
  `customApiKeyResponses.approved` lists the last 20 characters of an API key
  the owner approved (the key in `ANTHROPIC_API_KEY` otherwise prompts `Detected
  a custom API key`, whose default answer `No` leads to the login screen);
  `projects.<cwd>.hasTrustDialogAccepted: true` ends the folder trust dialog.

A fresh home makes Claude's startup preflight send an unauthenticated `HEAD
/api/hello` to the configured `ANTHROPIC_BASE_URL` and to `api.anthropic.com`,
and Claude exits with `Unable to connect to Anthropic services` when
`api.anthropic.com` is unreachable (observed in a network namespace with only
loopback). With a seeded home Claude still sends the `HEAD /api/hello` to the
base URL (the stub answers 404) but keeps running without network access, so
every test except the first-run capture runs without egress.

## Verified against a real Claude Code 2.1.309

The locked release is 2.1.309, the oldest supported release; its captures are
the only screen set in `compat/claude/screens/`.

The screens in `compat/claude/screens/` (named screens at 100 columns, widths 20
to 200 in `widths/`, each with the OSC title Claude had set in a `.title` file)
were captured from a real interactive Claude Code in a PTY driven by a real
daemon (`capture_the_real_claude_first_run_screens` and
`capture_the_real_claude_screens` in `crates/cli-daemon-tests/tests/claude_package.rs`) with a
throwaway `HOME` and `CLAUDE_CONFIG_DIR`, a dummy API key
(`pohunek-stub-key-…`), a loopback Messages-API stub as the model
(`crates/cli-daemon-tests/tests/support/messages_stub.rs`) and no real credential. The first-run
capture needs egress for the preflight above; the seeded captures ran in a
network namespace with only loopback. They cover the theme picker, the API-key
approval, the login method list, the folder trust dialog, the idle screen, a turn
held before its first output, a streaming reply, the screen after a turn, a Bash
tool approval and a multiple-choice question. The binary was the linux-x64
native executable of 2.1.309 from the distribution package, byte-identical
(SHA-256 in the lock) to the one the npm package installs; the real-Claude tests
also ran against the npm install. The darwin-arm64 executable of the same release is pinned by its own SHA-256 and runs in the aarch64-apple-darwin release-evidence row; the screen captures were not repeated on macOS. `crates/cli-daemon-tests/tests/claude_package.rs` classifies every
captured screen through the package manifest.

- The working and idle states are read from the program-status records; the
  screen adds the dialogs (`blocked`, priority 840 and above), the status line
  and the turn footer (`working`, only while no record is held) and the prompt
  box, which reads idle.
- Claude runs a hook command as `/bin/sh -c <command>`. Where `/bin/sh` is dash
  (Debian, Ubuntu, so the hosted CI runner) the shell stays between Claude and
  the reporter script, so the script's `$PPID` is that shell and the worker
  rejected the SessionStart report: no native reference, no resume. The managed
  Claude scripts now propose the parent of a wrapper shell as the reporting
  process (the `agent-pid` block, which reads the untruncated command line with `ps -ww` and compares the script path quoted as the installer quotes it, so long paths and paths with an apostrophe match; tests in `crates/daemon/src/integration/hook_pid_tests.rs`),
  and the real-Claude tests were also run with dash as `/bin/sh`. The Codex
  scripts keep `$PPID`.
- The hook runs from the launched process: the SessionStart report names the
  launch process as the reporter, so the conversation id becomes the session's
  native reference and names Claude's transcript file
  (`projects/<folder>/<id>.jsonl`). Unlike Codex there is no nested reporter.
- Resume starts `claude --resume <id>`; this was checked on the process command line of a real run.
- A subagent the model starts through the `Task` tool is reported by the
  SubagentStart and SubagentStop hooks (`identity-subagent-v1`) as a Claude
  subagent that runs and then completes.
- Claude Code 2.1.295 fires SubagentStart again with the same `agent_id` when a
  finished background agent is resumed with `SendMessage` or wakes itself after
  its own background shell ends, and a SubagentStop at the end of that run; the
  worker reopens the terminal record as `running` and completes it again.
  About 1 to 3 seconds after every main-agent Stop, Claude fires a
  SubagentStop with a fresh `agent_id`, an empty `agent_type` and no preceding
  start for its prompt-suggestion helper; `identity-subagent-v1` admits a
  Claude stop only after a recorded start, so the helper adds no subagent row
  (evidence in [#883](https://github.com/zajca/pohunek/issues/883)).
- The main-agent Stop input carries `background_tasks`, the backgrounded tasks
  still running or pending (Claude Code 2.1.296). A background subagent's task
  id is its `agent_id`; teammates, synchronous children and workflow agents are
  not listed by agent id. The integration registers two Stop hooks: the
  notify hook (`turn_completed`, which the daemon turns into a wait event, not a record) and the state hook
  (`stop`), which sends each task's `id`, `type` and `status` as a
  `subagent_snapshot` claim to the worker, with three optional fields sanitized
  in the hook: `label` (from `description`, for every type; control and format
  characters removed, whitespace collapsed, cut to the configured byte limit),
  `program` (the basename of the command word, for `shell` tasks only; `NAME=value`
  assignments, `cd <dir> &&` and `env` options are skipped, and a name that does
  not match `[A-Za-z0-9][A-Za-z0-9._+-]*` is omitted) and `agent_type` (for
  `subagent` tasks only; a value containing a control, format, line or paragraph
  separator or surrogate character is dropped from its task). A command longer
  than 64 KiB gets no `program`, because shell tokenizing grows superlinearly
  with token length (about 32 ms at 64 KiB, 6 s at 1 MiB) and a cut command word could name another program. The command and its
  arguments are never forwarded.
  The label and program limits come from `POHUNEK_BACKGROUND_LABEL_MAX_BYTES` and
  `POHUNEK_BACKGROUND_PROGRAM_MAX_BYTES`, which the worker injects; a missing or
  invalid value forwards no label or program. An invalid optional field is
  dropped from its task only, while a missing or invalid `id`, `type` or
  `status` voids the list. The hook reads at most 1 MiB and sends nothing for a
  Stop with a non-empty `agent_id` or a missing, invalid or over-long list. Claude
  builds the list before the hook reads its clock and
  often still lists a fast background agent whose own SubagentStop already
  arrived, so the worker never reopens a listed row: it completes background
  agents of the same Claude process that an earlier list named and this one
  omits, and leaves listed rows to their own start and stop (see
  [sessions](../concepts/sessions.md); evidence in
  [#883](https://github.com/zajca/pohunek/issues/883)).
- The integration registers the state hook for `UserPromptSubmit` (action
  `prompt-submit`). The hook runs before every prompt, its standard output
  would be injected into the model context and its exit code can block the
  prompt, so it drains the prompt input without decoding it, prints nothing,
  exits 0 on every path and makes one worker attempt with no daemon fallback.
  The report (`prompt_accepted`) carries the provider, the agent's process
  identity and the hook's `CLOCK_MONOTONIC` start time; the worker applies it
  only from the launch identity process (a nested `claude -p` inherits the
  session's environment but not the launch's `--settings`, so it runs no
  injected hook and reports nothing), and the
  daemon uses it as delivery evidence for a waited `session.input` that opted
  in (see [sessions](../concepts/sessions.md)). It is never activity. Claude
  fires `UserPromptSubmit` for turns it starts itself too (scheduled work,
  `/loop`, background agents reporting back); such a report matches no input
  unless it lands between a waited input's Enter write and Claude reading Enter.
  The compatibility lock records the Claude Code runs that exercised the hook.
- The `session` action (Claude `SessionStart`) forwards the hook input `source`
  as `session_source` in its identity report only when it is `startup`,
  `resume`, `clear` or `compact`; any other value, or none, omits the key.
  A `SessionStart` from another
  process clears the snapshot; `startup` and `resume` of the same process clear
  it too, while `clear` and `compact` keep it.
- The `release` action (Claude `SessionEnd`) forwards the hook input `reason` as
  `release_reason` in its `identity_release` request only when it is `clear`,
  `resume`, `logout`, `prompt_input_exit` or `other`; any other value omits the
  key. The snapshot belongs to the reporting Claude process: any process in the
  managed PTY tree may report, the latest turn end wins, and the owner's release
  with a reason other than `clear` clears it. A `/clear` keeps it, because Claude
  follows that release with a `SessionStart` of the same process.
- A Claude state hook action (`session`, `release`, `subagent-start`,
  `subagent-stop`, `stop`, `prompt-submit`) that fails to deliver its report, including a `stop`
  that sends no snapshot, still exits 0 and appends one payload-free line per
  reason (`provider` `claude`, the action and a reason code) to the hook failure trace
  `pohunek-hooks.jsonl` in the pohunek log directory (see the
  [debug-session-runtime](../runbooks/debug-session-runtime.md) runbook).
- `claude --version` prints `2.1.309 (Claude Code)`; the inventory shows the
  package's probe accepted the real release.
- Environment that keeps a real Claude away from host state and services:
  `CLAUDE_CONFIG_DIR`, `ANTHROPIC_BASE_URL`, `ANTHROPIC_API_KEY` (dummy),
  `ANTHROPIC_MODEL`, `DISABLE_AUTOUPDATER`, `DISABLE_UPDATES`,
  `DISABLE_TELEMETRY`, `DISABLE_ERROR_REPORTING`,
  `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` and
  `CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL` (without the last one a
  first interactive launch registers the official plugin marketplace).

## Program status (OSC 7501)

Every supported Claude Code (2.1.309 and newer) reports its root state as OSC
7501 records (`ESC ] 7501 ; state=<state>:app=claude-code ST`) once the terminal
answers the probe `ESC ] 7501 ; ? ST` with the same bytes. The manifest opts in
with `[program_status] app = "claude-code"`, `answer_probe = true` and
`authority_from = "2.1.309"`, the package's floor: the session worker answers
the probe, and the daemon holds the root record of every supported release.
A session re-attached after a daemon restart has no stored release; the
daemon takes the package minimum (2.1.309) as its lower bound, so the gate is
open and the records stay authoritative
(`a_session_reattached_after_a_daemon_restart_keeps_reading_its_records`).

- Mapping: `working` reads working, `blocked` (`kind=permission`, `question`
  or `auth`) reads blocked, `done`, `idle` and `error` read idle. All are
  reported as `state_source = osc_progress`; a visible dialog over a `blocked`
  record is reported as `screen`. Records of background agents carry
  an `id=` and are ignored by the detector.
- Attention: the `kind` of the `blocked` record travels as
  `agent_state.blocked_kind` and as `SessionInfo.blocked_kind` in every session
  snapshot (also when a screen dialog is the reported source; a record with no
  kind reads `unspecified`)
  and picks the attention record: `permission` (a tool call, a plan approval, a
  safety check) is `approval_required`, `question` (an AskUserQuestion, an MCP
  elicitation; verified with Claude Code 2.1.322) and `auth` are
  `agent_blocked` with `reason=question` / `reason=auth`, and a dialog with no
  record (folder trust, theme, login method) is `agent_blocked` with
  `reason=blocked`. A record that goes from `blocked` to `idle` or `done` (Esc, a
  denial, the automatic denial of a safety check) resolves the attention
  record (`a_blocked_record_followed_by_an_idle_record_resolves_the_attention`).
  After a root `clear` dropped the `blocked` record, Claude's redraw of the
  prompt box is a repaint, whether it arrives in one write or several: the
  attention record stays open until the next `working` record or working
  screen rule
  (`a_split_redraw_after_a_cleared_record_leaves_the_approval_open`,
  `a_single_write_redraw_after_a_cleared_record_leaves_the_approval_open`).
  The integration registers no `Notification` hook; `pohunek integration
  install` strips the ones an earlier release wrote.
- A held record outranks the screen. Two working screen rules, `live_status_spinner`
  (the status line of a turn) and `live_turn_footer` (`esc to interrupt`), are
  marked `below_authority` and serve only while no record is held: before the
  first record and after a lag resync or a detector reconfigure dropped it. They
  keep a turn that is running at that moment working until the next record
  arrives (`a_lag_resync_mid_turn_keeps_the_turn_working`,
  `a_reconfigure_mid_turn_keeps_the_turn_working`). The prompt box rule
  (`live_prompt_box`) reads idle from the screen, also while a turn runs, because
  the prompt box stays visible; the working rules outrank it. The
  `osc_progress_idle` rule keeps reading an idle progress state. The manifest
  has no title rule.
- A visible dialog on the screen always wins over a record that is not
  `blocked`: the folder trust, theme, login, API-key and permission dialogs stay
  blocked, whatever a (forged or stale) record says. The API-key dialog is read
  by its own visible-blocker rule `api_key_approval_dialog`.
- A held record is authoritative while fresh. The manifest declares
  `stale_after_ms = 30000`: a record that disagrees with the screen for
  that long is stale and the screen decides until the next record. A healthy
  session's next record arrives within milliseconds of an answered prompt or
  a missed report, so the window never fires there; it bounds a stuck state
  (a crashed status writer, a dropped record) to half a minute. The
  disagreements are a `blocked` record over an idle or working screen with no
  dialog, a `working` record over a weak blocker, and an `idle` record over a
  working spinner. A visible dialog still wins at once, and a fresh record
  restores record authority at once. A held record ends with a root
  `state=clear`, with any detector
  reconfiguration (a nested agent exiting, a package refresh) and with the
  runtime. Initial-input readiness ignores the record: the prompt box decides.
- A usage limit cannot be triggered on demand, so the daemon journals it
  passively. When the visible screen names a usage limit, the detector records
  one sighting per screen and the session loop logs it at info under
  `session.program_status.limit_screen`, at most a bounded number of sightings
  per runtime launch for each marker class (the bare `usage limit` and `weekly
  limit` phrases, and the specific phrases): the matched marker, the held record in
  canonical form, its age and staleness, the latest unmapped 7501 tokens and the
  published activity. After a class budget the detector queues one suppression
  line naming the `marker_class` and writes no further sighting of that class, so
  a transcript that quotes a bare phrase cannot flood the log or spend the
  budget of the specific phrases. The unmapped journal that feeds it is written
  only for an opted-in runtime and once per distinct `(reason, state, kind, app)`
  tuple, up to a bounded set per runtime launch; after the set is full it writes one suppression
  line, so repeated or varied records do not flood the log. Claude's real limit screen has not been
  captured yet; the marker list and the journal line are how the next real hit
  leaves evidence (#2101). The journal changes no activity, attention or input
  readiness.
- With the probe answered Claude sets the plain title `Claude Code` in
  every state (the session name when the session is named, see
  [Session name](#session-name)), and the manifest reads no state from a title.
  Without a record (a probe that is not answered, or a profile that turns the
  records off) detection is screen-only: dialogs read blocked, the status line
  and the turn footer read working, and the prompt box reads idle.
- A Claude a person starts by hand inside a shell session gets the same
  records: the shell session's worker answers the probe while a process of the
  PTY foreground group matches this manifest's `[process]` matchers (the
  daemon passes the matchers of every installed runtime with `answer_probe` in
  `Initialize.probe_foreground_programs`), and the daemon's process scan swaps
  the detector to this manifest. The records Claude sends before that scan
  recognises it are dropped; the next one is held. A worker spawned by a daemon
  that predates the field answers nothing below a shell, so such a session
  reads a turn only from its status line and footer until it is relaunched
  (`a_claude_started_below_a_shell_is_answered_and_its_records_drive_the_activity`,
  `an_unlisted_program_started_below_a_shell_gets_no_probe_reply`).
- The captured record sequences are `compat/claude/screens/<state>.program-status`
  (one ordered root record per line), recorded from the real agent by the
  capture scenarios; `the_captured_program_status_sequences_follow_the_claude_turn_lifecycle`
  pins them, and `a_program_status_record_arbitrates_with_the_real_claude_screens`
  replays the arbitration over the real screens.
- A profile `[env]` entry `CLAUDE_CODE_DISABLE_TERMINAL_TITLE=1` is the owner's
  switch for Claude's terminal title and, per the binary, for the records; the
  session is then screen-only. The switch is not recorded on 2.1.309.
- Recorded on 2.1.309: no part of an attached terminal's reply to the probe
  reaches the model
  (`an_attached_clients_probe_reply_never_reaches_a_real_claude`). That scenario
  cannot detect an unstripped reply, because a real Claude consumes the stray
  reply (it passes with the worker's stripping disabled on 2.1.309 and 2.1.310);
  the guard that the worker drops the reply is the session-worker test
  `an_attached_terminal_reply_to_an_answered_probe_is_dropped`. A Claude
  killed while its `working` record is held leaves a session that is not live
  and not working (`a_held_working_record_does_not_outlive_a_killed_claude`).
- Recorded on 2.1.309, the Esc interrupt (a bare Esc written by an attached
  client, `a_real_claude_esc_interrupt_reads_idle_from_its_idle_record`): an
  interrupt ends the turn with a root `idle` record, not `done`, whether the
  request is still waiting for a reply or the reply has begun (Claude then draws
  `Interrupted · What should Claude do instead?`; before any reply it puts the
  prompt back into its input box and draws no marker). The session reads idle
  from the record (`osc_progress`), stays idle, and the screen alone reads idle
  too, so no `working` record outlives the interrupt.
- Recorded on 2.1.309, background agents
  (`a_real_claude_background_agent_records_never_drive_the_session_activity`):
  an agent reports with child records, `state=working:app=claude-code:id=<agent>:title=<base64>`
  when it starts and `state=clear:id=<agent>` when it ends. They never appear in
  the root sequence (`idle`, `working`, `done`). The launching turn's root record
  stays `working` while Claude shows `Waiting for 1 background agent to finish`
  over an idle-looking screen, and the session keeps reading working from it
  until the root `done` (measured: the agent's `clear` came first). The real-agent
  scenario cannot tell a dropped root record from one Claude re-sends. The
  session-boundary scenario
  `a_background_agents_child_records_never_change_the_session_activity`
  (`crates/daemon/tests/program_status_session.rs`, a stand-in agent emitting
  the same record shapes through a real worker and PTY) fails when a child
  record is read as a root record. That scenario does not observe a child record
  that drops the held root record: the idle reading the screen would then give
  is debounced and the held record is not on the wire. The detector scenario
  `a_child_record_never_changes_the_root_record` guards that direction.
- Not recorded on 2.1.309: `CLAUDE_CODE_SESSION_KIND=bg` and running under
  tmux.

The native installer runs `<root>/claude/versions/<release>`. The kernel name
of a process started from the resolved image is the release (`2.1.309`), one
started through the `claude` launcher symlink is named `claude`; either way the
command line names `claude` or the image, which the manifest's process matchers
accept. The worker designates such an image as the launch agent (a resolved
executable in a `claude/versions/` directory), which `SessionStart` binding
needs. The real-claude scenarios (SessionStart, resume, UserPromptSubmit,
program status) pass against 2.1.309 started from the npm layout
(`bin/claude.exe`) and from a local copy of the native layout built from the
locked native binary (`claude/versions/<release>` plus a launcher symlink).

## Detection beyond the built-in manifest

The package manifest adds these rules to the v0.34.2 built-in one (#613) and drops
the title rules and the completed-turn rule, which every supported Claude
replaces with its records; the status line and the turn footer stay as the
working rules for a session with no held record. Each addition is backed by
screens or process forms captured from a real Claude and by a package test that
fails without the rule.

- **Dropped rules.** `osc_title_working`, `osc_title_idle` and
  `completed_turn_status` are absent
  (`the_package_manifest_file_is_the_golden_manifest_with_the_613_rules`).
- **Turn footer.** `live_turn_footer` (`esc to interrupt`, below the prompt
  box) reads a streaming reply working, where Claude has removed the status
  line, while no record is held; a held record outranks it
  (`a_real_claude_reply_held_mid_stream_reads_working`).
- **Wrapped selection forms.** `live_blocked_form` separates the words of its
  hints by any whitespace, so the question form reads `blocked` at 30 and 40
  columns, where its footer wraps (`Enter to select · ↑/↓ to` /
  `navigate · Esc to cancel`).
- **First-run and trust dialogs.** `theme_picker` (`Choose the text style…`
  with the dark and light modes), `login_method_list` (`Select login method`
  with the subscription and Console options) and `folder_trust_dialog`
  (`Yes, I trust this folder`, `No, exit`, `Enter to confirm`) read `blocked`;
  the trust dialog at every captured width, its heading scrolled away at 20
  columns. These are the dialogs Claude waits on before it opens its prompt.
  The rules read only the text below the last horizontal rule on screen, where
  Claude draws these dialogs; a transcript that quotes them sits above the
  prompt box's rules, so the screen keeps reading idle or working
  (`quoted_dialog_text_in_the_transcript_is_not_a_dialog`).
- **Process forms.** The npm package's executable `bin/claude.exe` runs as kernel
  name `claude.exe` with a command line ending in `claude.exe`; both matchers
  accept it, and the real launch test requires the launched process to match
  with either install. Through `node` or `bun` the script must be named
  `claude` or lie in the `@anthropic-ai/claude-code` package, so a script that
  merely carries the word (`node /opt/claude-companion.mjs`) is not Claude,
  and a node option with a separate value (`node -r ./preload.js …/claude`)
  hides the script that follows it.
  A launcher that only names the package (`npx @anthropic-ai/claude-code`,
  `bun x @anthropic-ai/claude-code`) is not matched itself; the `claude.exe` it
  starts is (`the_process_matchers_accept_the_observed_claude_process_forms`).

Limits that remain:

- Without a held record a turn is read from the status line or the footer only.
  With the records off (`CLAUDE_CODE_DISABLE_TERMINAL_TITLE=1`), and below a
  shell whose worker predates the probe foreground list, that is the whole
  detection. At 30 columns and fewer the footer is cut before its hint and a
  turn without a record reads idle; between a lag resync or a reconfigure and
  the next record a narrow terminal can read idle in the same way.
- The theme picker and the login method list were captured at 100 columns
  only; the rules separate their words by any whitespace for narrower
  terminals, which no capture confirms.

## Not verified

Releases other than 2.1.309 (the range above the lock is a policy, not a
verification), the Homebrew and apt installs (the npm install and the distribution package ship the
same binary), macOS and Windows, a real login or a real model, plan mode,
compaction, MCP and other dialogs, the `PermissionRequest` hook, terminals
narrower than 20 columns, and a hosted CI run of the `claude-package` job. The
first-run capture needs egress; the absence of egress in every other run is
established by the network namespace, not by Claude's own switches.

The account tool was tested with a fake Claude and a fake daemon only. Three
owner checks need real subscription tokens and are not verified yet:

- O1: start `claude-work`, `claude-personal` and `claude-side`, and run `/status`
  in each; each shows the expected account email and a claude.ai login, and no API
  key.
- O2: stop a session of a token account and resume it; `/status` shows the same
  email.
- O3: `pohunek plugin run pohunek.runtime.claude accounts check-logs` prints `0
  files contain a stored token`.

## How the package is kept honest

- `crates/cli-daemon-tests/tests/claude_package.rs` always runs: it builds the directory
  twice and requires identical bytes, parses it with the daemon's install
  parser, compares every descriptor fact and the whole manifest with the
  v0.34.2 built-in Claude goldens in `compat/claude/builtin-v0.34/` (as parsed
  definitions, as TOML data, and by feeding both manifests every captured frame,
  title and synthetic dialog; the manifest differences and the frames they
  reclassify are enumerated, each with what the package reads), checks resume
  argv, requires the supported range to equal
  `compat/claude/compatibility-lock.json`, reads the version banner, runs the
  title, screen and process rules, and asserts the `--sha256` install refusal
  above.
- The daemon-backed tests install the built archive through `pohunek plugin
  install --catalog`, the way a host with a catalog trust anchor does: the test
  process generates a throwaway signing key, gives the daemon an anchor that
  trusts it (`crates/test-support/src/catalog.rs`, feature `catalog`), and
  signs a catalog entry binding the package id, the runtime id `claude` and the
  archive digest.
  The key never leaves the process and no real key or catalog is involved. The
  package then serves `claude` with official trust, profiles carry its
  `package`/`digest` pin, and a launch runs the package's version probe on the
  executable the profile names. An always-running test drives that probe with
  throwaway `claude` scripts: the older release, the next major, a pre-release,
  a different banner wording and unreadable output are refused with
  `agent_runtime_unsupported`, and the supported banner and a later 2.x
  release launch.
- Always-running clean-host tests start from a daemon without the package and
  a fake `claude` of the locked release on `PATH`: the bare runtime, its
  integration and an unpinned `base = "claude"` profile are refused with the
  install hint (and the migration for the profile), and after the catalog
  install the bare runtime launches pinned to the package and the migrated
  profile launches. Others seed the hooks an earlier release installed into the
  hermetic `~/.claude` (and into two host profiles' own `CLAUDE_CONFIG_DIR`)
  through the v1 installer, uninstall the package, and check that `integration status`, `doctor` and
  `uninstall --agent claude` (with `--profile` and `--all-profiles`) still
  report and remove them while `integration install` is refused, that a
  malformed profile is refused instead of being read with an empty
  environment, and that the assistant answers `no_capable_agent` on such a
  host. One more launches a recording `claude` and checks that the reporter
  scripts the launch places beside its `--settings` document equal the
  recorded renderings
  (`crates/daemon/src/integration/reporter_golden/claude-*.sh`) byte for byte.
- The test daemon observes the host through the test-host process view
  (`crates/daemon/src/procwatch/readable_host.rs`, via
  `SessionRegistry::new_production_with_inspector`), so a same-user process of
  the test host that started after a worker and hides its environment (another
  parallel test's fresh worker, a non-dumpable helper) does not make a session
  removal refuse with `runtime_supervision_ambiguous`. The hosted runner hit
  that refusal once in `a_real_claude_resumes_and_forks_with_the_descriptor_arguments`;
  `a_session_removal_ignores_an_unreadable_process_of_the_test_host` reproduces
  it with a non-dumpable helper. The production daemon keeps the fail-closed
  host view.
- The fixture owns a process guard (`crates/cli/tests/support/process_guard.rs`):
  on success and on unwind it kills every process whose executable, working
  directory or environment value lies below the fixture's root before the
  directories are removed. Two tests pin the guard.
- `#[ignore]`d tests drive a real `claude` through the installed package with a
  throwaway Claude home and the loopback Messages stub: the banner against the
  probe template, launch and detection (input framing, the held turn, the
  process matchers on the real process; the stub sends no text until its start
  gate opens, so the working screen is stable), a reply held mid-stream (it
  must not read idle for longer than two title changes), the SessionStart
  reference and its transcript,
  resume argv, the subagent hooks (the same subagent must reach
  `completed` while the parent runtime is live), and the approval dialog. The
  subagent tracking of #883 has three more:
  `a_resumed_real_claude_background_agent_keeps_one_row_through_both_runs`
  (a background agent resumed with `SendMessage` keeps one row, `running`
  during each run and `completed` after it),
  `a_real_claude_background_agent_without_its_stop_is_settled_by_the_main_stop`
  (pohunek's SubagentStop hook is removed; an earlier main Stop listed the
  running agent, and the first main Stop whose list omits the finished agent
  completes it, logged as `snapshot_absent`) and
  `real_claude_prompt_suggestion_stops_create_no_subagent_row` (the
  prompt-suggestion helper's stops create no row). The helper test sets
  `CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION=1` in the session profile, because
  without it Claude reads the helper's enablement from a remote feature flag
  that a hermetic run never fetches.
  Hooks are injected per launch; `pohunek integration install --agent claude
  --profile …` runs too and must leave the profile's `CLAUDE_CONFIG_DIR`
  byte-identical, so the real home is never touched. A test that needs an
  event without pohunek's hook launches Claude through a wrapper that drops it
  from a copy of the injected document. Run them with `cargo build -p pohunek-cli --bin pohunek --features pohunek-cli/test-util` first, then `POHUNEK_CLAUDE_E2E=1 cargo test -p pohunek-cli-daemon-tests --test all -- --include-ignored --test-threads 1 claude_package::`; without the variable and
  a `claude` on `PATH` they fail by name instead of skipping. Never point a
  manual run at `~/.claude`, and do not run it from inside a Claude Code session
  without removing every `ANTHROPIC_*` and `CLAUDE*` variable: the fixture gives
  Claude its own environment, but the surrounding shell must not carry a real
  key into the test process.
- To prove the absence of egress, run the test binary in a network namespace
  with only loopback (`unshare -rn --pid --fork --mount-proc`, then `ip link set
  lo up`). The daemon trusts an executable only when root or the effective user
  owns it, so under the namespace's user mapping put a user-owned copy of the
  `claude` binary first on `PATH`; the pid namespace keeps host processes out of
  the daemon's runtime-release scan.
- Refreshing the screens: `POHUNEK_CLAUDE_E2E=1 POHUNEK_CLAUDE_CAPTURE_DIR=<abs
  dir> cargo test -p pohunek-cli-daemon-tests --test all -- --ignored
  claude_package::capture_the_real_claude` records the first-run screens (needs egress) and the
  seeded screens (run it without egress); without the directory variable the
  capture tests do nothing.
- The `claude-package` CI job installs exactly the locked release from npm
  (`@anthropic-ai/claude-code@2.1.309`, with install scripts enabled because the
  postinstall links the native binary; `--ignore-scripts` leaves a launcher that
  refuses to run), compares the native binary with the lock's SHA-256, builds the
  archive with `cargo xtask package build` and runs that file.

Update procedure for a new Claude Code release: install it, rerun the
real-Claude tests (the SessionStart, resume and UserPromptSubmit scenarios
on both the npm and the native layout first), recapture the screens and the
`.program-status` sequences, replace the captures in `screens/`,
move the lock (release, SHA-256), raise the descriptor's `min` only when the
older release lost a fact the package relies on, and bump the package
`version` (a major bump when `min` rises).
