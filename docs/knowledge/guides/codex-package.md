---
type: Guide
id: guide/codex-package
title: Codex runtime package
description: The official Codex runtime package source (Codex 0.x releases from 0.164.0, verified on 0.164.0), the only source of the codex runtime, what it declares and keeps equal to the built-in Codex runtime of release 0.34.2, what was verified against a real Codex, and the gaps found.
source_kind: manual
intents: [setup, update, debug, help]
---

# Codex runtime package

The Codex package (`runtime-packages/codex`: `runtime.toml`, `detect.toml`,
and `sandbox/config.toml`) is the only source of the Codex runtime: the daemon
compiles no Codex in. It is the package form of the built-in Codex runtime that releases up
to 0.34.x compiled in. Its compatibility lock and the screens captured from a real Codex
are in `compat/codex/`. See [runtime packages](runtime-packages.md) for the
generic commands and [Pi](pi-package.md) for the package this one mirrors.

Its `sandbox-recipe-v1` recipe (package `1.15.0`) requires
`codex-code-mode-host` beside `codex` and writes `sandbox/config.toml` with
`requires_openai_auth = false` and `supports_websockets = false`. It covers
both system native installs (`/usr/lib/openai-codex`,
`/usr/local/lib/openai-codex`, `/opt/openai-codex`,
`~/.codex/packages/standalone`) and the global npm install layouts verified
against `@openai/codex@0.164.0`
(`/usr/lib/node_modules/@openai/codex/node_modules/@openai/codex-linux-{x64,arm64}`
and `/usr/local/lib/node_modules/@openai/codex/node_modules/@openai/codex-linux-{x64,arm64}`,
invoking `vendor/{x86_64,aarch64}-unknown-linux-musl/bin/codex` directly
without requiring Node in the guest).
`gateway` logins declare optional `model_args = ["--model", "{model}"]`, which
are appended only when the login declares a model (model-free `gateway` logins
continue to work), while `api-key` logins remain model-free.

## Status: official package in the release catalog; no built-in

`codex` is a reserved runtime id. A package serves it only with official trust:
a `--catalog` install whose signed catalog entry binds the package id, runtime
id and digest, verified against the host's catalog trust anchor (see [runtime
packages](runtime-packages.md)). An install trusted by `--sha256`, or a
`plugin link` of `pohunek.runtime.codex`, is refused with
`package_id_reserved`: the official namespace installs only from the catalog or
the official index. Since release 0.34.2 every Linux daemon
archive ships the package as `runtime/packages/codex.tar.zst` with a signed
`runtime/runtime-catalog.json` whose signer matches the shipped trust anchor;
[installing official packages](runtime-packages.md#install-official-packages-from-a-release)
has the procedure. The Codex hook handlers (`codex-launch-hook-v1`, which the
package names, and `codex-hook-v1`) and their reporter template stay compiled
into core; the descriptor and detection manifest come
only from the package.

The release catalog lists the package for the Linux x86_64 and aarch64 glibc
and musl targets, and for Apple Silicon (aarch64-apple-darwin).

On a host without the package nothing serves `codex`:

- `pohunek session new --agent codex` fails with `agent_profile_not_found`, and
  `pohunek integration install --agent codex` with `runtime_not_installed`; both
  hints name `pohunek plugin install runtime/packages/codex.tar.zst --catalog
  runtime/runtime-catalog.json` (run from the extracted release archive).
- `pohunek integration status|doctor|uninstall --agent codex` still work: the
  core-owned Codex hook handler keeps the config home of the earlier built-in
  (`CODEX_HOME`, else `~/.codex`), so hooks pohunek installed there are reported
  and removed (only pohunek-owned entries) without the package. `--profile <name>` and `--all-profiles`
  reach the homes of host profiles over `codex` too, each through the
  profile's own `[env]` (`CODEX_HOME`), although such a profile does not
  resolve without the package. A bare `integration status` or `doctor`
  without `--agent` covers only served runtimes, so name `--agent codex` to see
  leftover Codex hooks.
- A host profile with `base = "codex"` and no `package`/`digest` keys fails with
  `runtime_not_installed`; its hint names the install and then `pohunek plugin
  profile migrate <name>`, which pins the profile to the installed package.
- A `codex` in the foreground of a shell session, or started outside pohunek, is
  not attributed to Codex: process recognition and transcript observation read
  the package's `detect.toml` and `[transcripts]` table.
- A session the built-in Codex of an earlier release launched is refused on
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

## What the package declares

Every fact below equals the built-in Codex descriptor release 0.34.2 shipped,
except the version probe and the transcript tree (`[transcripts]`), which that
descriptor does not declare. The package tests compare the package with golden
copies of that descriptor and its detection manifest in
`compat/codex/builtin-v0.34/` (`runtime.toml`, `detect.toml`).

- Agent skill: `[agent_skill]` places the bundled Pohunek skill (`pohunek
  integration install --agent codex --skill`) at
  `~/.agents/skills/pohunek/SKILL.md`, where Codex reads user skills. The
  location is below the user's home, not the Codex home, so every Codex home
  and profile shares one skill: `--all-profiles` writes it once, and removing
  one profile's integration keeps it.
- Launch: `codex` with the first prompt as a trailing positional argument;
  bracketed paste followed by a separate Enter 150 ms later for later input.
- Readiness: `ready = "manifest_idle"`. Codex enables bracketed paste long
  before its composer reads input, and its startup update popup (#1114) would
  take a prompt released by the paste signal or by a stale idle title, so the
  initial prompt waits for the manifest's winning evidence to be idle from the
  terminal title or the screen. See
  [runtime packages](runtime-packages.md#declaring-input-readiness).
- Version: `version_probe = { parser = "semver-prerelease-line-v1", args =
  ["--version"], min = "0.164.0", below = "1.0.0", line = "codex-cli
  {version}" }`, with `version-probe-prerelease-v1` in `requires`. `codex
  --version` prints `codex-cli 0.164.0` on standard output; the probe reads only
  that first line, so the `WARNING: proceeding, even though we could not create
  PATH aliases` line Codex writes to standard error when its home is under a
  temporary directory is ignored. The grammar also reads the build channel the
  ChatGPT desktop app bundles, a semver pre-release such as
  `codex-cli 0.171.0-alpha.13.2`; it sorts by semver precedence, so it lies
  inside the range, a pre-release of `min` (`0.164.0-alpha.1`) is refused with
  the suffix named, and `1.0.0-alpha.1` is refused because `1.0.0` is. Any
  other wording, and build metadata, is unsupported. The range is a lower
  bound: `min` is
  the first release verified with `--no-daemon` (0.164.0; the captures of 0.160.0
  stay in `compat/codex/screens/n-1` as screen regressions for releases below
  `min`), and `below` is the next major, because hosts update the Codex CLI
  independently of pohunek and a refused launch breaks every Codex session.
  Releases above 0.164.0 are accepted by policy, not verified.
- Launch arguments: `args = []`; the `codex-launch-hook-v1` handler adds
  `--no-daemon` to every launch as per-launch input (create and resume), after
  the frozen arguments and before the native resume arguments, so a relaunch
  runs `codex <frozen args> --no-daemon -c hooks=<...> resume <id>`
  ([hook delivery](#hook-delivery)). A frozen argument list that
  already holds `--no-daemon` gets no second copy. Every Codex release in the
  range auto-starts a managed app-server daemon per `CODEX_HOME` and attaches
  later TUIs to it (measured on 0.164.0). A second Pohunek Codex session on the
  same home would then run its hooks under the first session's daemon: they
  carry the first session's `POHUNEK_WORKER_SOCKET_PATH`, the second session
  gets no native reference, and stopping the first session ends the daemon and
  strands the second at "Reconnecting to server...". With `--no-daemon` each
  session's app-server runs inside its own TUI process and no `--managed-daemon`
  process exists. The input is never stored in the launch snapshot, so every launch
  of every session, profile sessions included, carries the flag. A launch whose
  config home cannot be resolved (a relative or `~` `CODEX_HOME`, or no `HOME`)
  is refused with `launch_input_unavailable`. A profile whose program is a
  wrapper that treats the first argument as its own (`/bin/sh -c ...`) receives
  the flag in that position, so the wrapper has to pass it on to `codex`. Needs a core release; the descriptor carries no
  argument.
- Native reference: `strategy = "hook"`; resume is `codex resume <id>`.
- Integration: handler `codex-launch-hook-v1` (runtime feature
  `integration-codex-launch-hook-v1`, since 0.46.0) with hook schema
  `identity-subagent-v1`. The package names the compiled handler and schema;
  the hook reporter scripts stay core-owned, so the archive carries no asset.
  Package versions before 1.11.0 name `codex-hook-v1`, which installs the hooks
  into the config home.
- Config home: `CODEX_HOME`, else `~/.codex`.
- Detection (`detect.toml`): process matchers are the kernel name `codex` or a
  command line whose program is `codex`. Codex reports its state through the
  terminal title, so the idle, working and blocked rules read the title:
  a title that starts with a braille spinner and a space, followed by a thread
  or project name rather than the `|` separator, means `working` (the
  `<spinner> | <project>` title of an idle unnamed thread's title generation
  asserts no state: the idle rule skips every spinner title); a title that
  contains `Action Required` (Codex writes `[ ! ] Action Required | <dir>`,
  alternating `[ . ]`) means `blocked` and outranks `working`; any other
  non-blank title means `idle`, read from the absence of a spinner and of
  `Action Required` rather than from a title of its own. Screen rules cover
  prompts that block the turn: the folder trust dialog at the top of the
  screen, the startup update popup (`startup_update_prompt`, below), the hook
  review prompt (`hooks_review_prompt`, 30 columns and wider) and the resume
  directory question (`resume_directory_prompt`, 20 columns and wider, both
  captured on Codex 0.180.0 in `compat/codex/screens/regressions/`),
  the confirmation lines Codex prints after its last prompt
  marker (`press enter to confirm or esc to cancel`, `enter to submit answer`,
  `enter to submit all`) and the weaker `[y/n]`-style prompts
  anywhere in the recent screen.
- Program status: the manifest declares `[program_status] app = "codex"` with
  `authority_from = "0.163.0"` (the supported minimum, 0.164.0, is always at or
  above it).
  Codex 0.163.0 and later write OSC 7501 root records
  (`state=idle|working|blocked|done|error`, `app=codex`, `kind` with
  `blocked`) whenever stdout is a terminal, so the package never answers a
  probe (no `answer_probe`) and a session needs no setup. The detector holds
  the latest record and arbitrates it with the title and screen rules (see
  [runtime packages](runtime-packages.md)): a visible dialog beats a
  `working`, `done`, `idle` or `error` record, a `blocked` record blocks, a
  held `done` or `idle` beats a stale spinner title, and the record's
  `working` stands over an idle title. `done` turns into `idle` on the next
  key press; both read idle, so that change is no transition. `error` reads
  idle. The `kind` of a `blocked` record travels as `agent_state.blocked_kind` and as `SessionInfo.blocked_kind` in session snapshots (`session list` shows `blocked/<kind>`):
  `permission` makes the projector's attention record `approval_required`, on
  the same key as the `PermissionRequest` hook's record, and a record that
  returns to `idle` or `done` resolves it. Codex 0.160.0 (recorded: no records) and 0.161.x to 0.162.x (not run; no
  records according to the Codex source) read from the title and the screen
  alone. A record never releases the initial prompt: `manifest_idle`
  still waits for the title or the screen.
- **Background terminals.** Codex reports `working` while a background
  terminal runs, also after the turn ended. The rule `background_terminals_idle`
  (priority 650, above `weak_blocker`; `overrides_program_status`, evaluated only while a record is held) reads idle for the footer
  `N background terminal(s) running · /ps to view · /stop to close` when the
  working row of a running turn is not on screen, so a dev server left running
  does not keep the turn open. The footer is truncated, not wrapped, at narrow
  widths (`1 background termi` at 20 and 30 columns); the rule matches
  `N background term`. While a turn runs the footer joins the working row and
  the row's `(Ns • esc to interrupt)` group gates the rule off. A screen
  with an idle title, no row and no footer reads `working` from the record
  (synthetic scenario). A turn that is sent while the server has not acknowledged
  it yet (the stub holds the response before `response.created`) reads
  `working` from the first moment on 0.164.0
  (`a_real_codex_reads_working_before_the_server_acknowledges_the_turn`). A goal
  that continues between turns would look like the synthetic screen from the
  Codex source; it was not recorded on 0.164.0.
- **MCP startup.** The Codex source treats MCP startup as running work
  (title spinner, `Starting MCP servers` row, `working` record) before any
  turn; the recorded startup sequence of 0.164.0 shows `idle`, `working`,
  `idle`, but no MCP server was configured, so the window is not recorded.
  Readiness is unaffected: a record never releases the initial prompt, and
  `manifest_idle` reads the title and the screen.
- **Known limits.** A forged record can set working or idle when no dialog is
  visible, as forged titles and screen text can. After a daemon adoption whose
  output ring was evicted the record is lost until Codex writes the next one;
  a same-owner manifest refresh drops the held record the same way. Under GNU
  Screen (`STY` set) the Codex 0.164 source writes ASCII spinner glyphs in the
  title (not recorded); the record is unaffected.

## Verified against a real Codex 0.164.0

The screens in `compat/codex/screens/` (named screens at 100 columns, widths 20
to 200 in `widths/`, each with the OSC title Codex had set in a `.title` file)
were captured from a real interactive Codex 0.164.0 in a PTY with a fresh
`CODEX_HOME`, a loopback Responses stub as the model provider and no credential
(the 0.164.0 runs recorded in `compat/codex/compatibility-lock.json` used a network
namespace with only loopback; the recapture check below did not). They cover the idle
screen, a turn held before its first output (`Working (0s • esc to
interrupt)`), a streaming reply, the screen after a turn, a tool approval
prompt (`Would you like to run the following command?`) and, in
`background/`, a background terminal that outlives its turn. The
`*.program-status` files beside them are the ordered, de-duplicated OSC 7501
root records of the same runs (`capture_the_real_codex_screens` and
`capture_the_real_codex_background_terminal_screens` write the screens and the
sequences; `POHUNEK_CODEX_CAPTURE_DIR` names the output directory, and the
second test writes its screens to `background/` below it). The capture run
saw Codex enter the alternate screen (`ESC [ ? 1049 h`); the committed fact is
`alternate-screen.fact`, which `codex_enters_the_alternate_screen` pins; only a
recapture refreshes it. The question prompt (`askuser`) is the capture of
0.160.0, as is the whole previous set in `compat/codex/screens/n-1` (idle,
working, the screen after a turn, tool approval, the question prompt, the login
and folder-trust dialogs and the update popup), kept as screen regressions for
releases below `min`.

The startup surfaces of the pinned release come from the same harness, each
launched by the package and therefore with `--no-daemon`:
`capture_the_real_codex_first_run_dialogs` writes
`startup-dialogs/login-80.json` and `login-160.json` from a home Codex has never
run in, then `api-entry-80.json` and `api-entry-160.json` after the arrow keys
and Enter on choice 3; `capture_the_real_codex_folder_trust_dialogs` writes
`startup-dialogs/trust-20.json`, `trust-30.json`, `trust-80.json` and
`trust-160.json` from a working directory with a project-local
`.codex/config.toml`; and `capture_the_real_codex_update_popup` writes
`update-popup/popup_w80.txt`, `popup_w100.txt` and `popup_w160.txt` from the
newer release Codex's own `version.json` cache names, written fresh so the
capture makes no network request. A startup-dialog fixture holds the raw PTY
bytes behind its rows (`raw_hex`) and names the release it was captured from
(`codex_version`), and the daemon's `codex_captured_*` scenarios replay those
bytes through a real PTY.

The incompatible-settings dialog is the one surface a Pohunek launch cannot
reach: Codex draws it only when it attaches to a managed daemon whose feature
settings differ from its own, and every package launch carries `--no-daemon`.
`capture_the_real_codex_run_without_daemon_dialog` therefore drives the real
binary directly and records both sides of the answer. The same launch with
`--no-daemon` and a mismatched `features.api_key_model_discovery` override goes
straight to the composer and never draws the dialog; without the flag it
attaches to the managed daemon and draws it, which is
`startup-dialogs/settings-80.json` and `settings-160.json`. So the
`startup_incompatible_settings_prompt` rule stays: a Codex started without the
flag, such as one launched by a core release before 0.46.0 or started outside
pohunek, still shows that dialog. `crates/cli-daemon-tests/tests/codex_package.rs`
classifies every one of these captures, of both releases, through the package
manifest. After a turn Codex 0.164.0 shows no selection popup with the hermetic
configuration, and the next input reaches the composer.

- Startup dialogs: 0.164.0 changed the wording the rules must accept. Its login
  list offers `1. Sign in with ChatGPT`, `2. Sign in with Device Code`,
  `3. Use an OpenAI API key` and a new `4. Use Amazon Bedrock` under `Choose how
  you want to use Codex.`; 0.160.0 said `3. Provide your own API key`, so the
  third choice accepts both and no rule requires the fourth. The API-key entry
  of 0.164.0 dropped the storage sentence 0.160.0 printed after `Paste or type
  your API key below.`, so that hint is optional. The way out of the folder
  dialog is 0.160.0's `2. Back to Agent Command Center` or 0.164.0's `2. Quit`.
  The incompatible-settings dialog marks its second choice `(recommended)` on
  0.164.0. The update popup keeps its heading and its three choices in both
  releases.
- Title rules: idle, working and blocked are read from the title at every
  captured width; the screen text has no working or idle rule, apart from the
  background-terminal footer above.
- Screen rules: the 0.164.0 approval prompt is blocked from the screen text
  alone at every captured width except 30, where the question and the
  confirmation line wrap over several rows, so no single-line phrase matches;
  there only the title and the record say blocked. The 0.160.0 approval and question prompts are blocked
  from the screen text alone at 30 columns and wider.
- `codex resume <id>` against a fresh home restores the conversation from
  Codex's own session store (checked by hand; the id is the one in
  `sessions/YYYY/MM/DD/rollout-<time>-<id>.jsonl`).
- Hook trust (`codex-hook-v1`): the records pohunek's integration installer
  writes (`[hooks.state."<hooks.json>:<event>:0:0"] trusted_hash`) are
  accepted, and the SessionStart hook reports the conversation id to the daemon.
- Hook trust (`codex-launch-hook-v1`): the trust records the launch carries in
  its own `-c hooks=...` override (`hooks.state."/<session-flags>/config.toml:<event>:0:0"`)
  are accepted for the hooks of that override, a hook whose record is absent or
  carries a different hash is not run, and the user's own hooks in
  `hooks.json` keep running beside the injected ones with the trust records the
  user holds in `config.toml`, which the launch never touches
  (`a_real_codex_runs_the_users_trusted_hooks_beside_the_injected_ones`). With
  one injected record's hash corrupted, Codex stops at its "Hooks need review"
  prompt for that one hook and does not run it
  (`a_real_codex_holds_back_an_injected_hook_with_a_corrupted_trust_record`).

## Hook delivery

Every launch of the package's `codex`, create and resume alike, gets the hooks
without writing anything into the Codex config home:

- The daemon places two files in the session's private state directory
  (`<worker state>/<session>/`, mode 0700): the state and notify reporter
  scripts (`launch-input.codex-state.sh`, `launch-input.codex-notify.sh`, mode
  0500). They are rebuilt from the running daemon on every launch, a stale
  `launch-input.*` file is removed, and they are deleted with the session.
- Codex starts with `--no-daemon -c hooks=<inline table>` after the profile's
  own arguments and before the native resume arguments. The table registers the
  seven managed hooks (`SessionStart`, `SubagentStart`, `SubagentStop`,
  `PermissionRequest`, `Stop`, and the asynchronous `PreModelRequest` and
  `PostModelRequest`) against the private scripts, one group with one handler
  per event.
- The `-c` override forms Codex's own `SessionFlags` config layer. Codex
  discovers hooks per layer and runs all of them, so a hook in the user's
  `hooks.json` or `config.toml` keeps running beside the injected ones.
- A hook that is not managed must be trusted before it runs, and trust is read
  from the user layer and the `SessionFlags` layer. The same override therefore
  carries `hooks.state."/<session-flags>/config.toml:<event>:0:0"` with the
  `trusted_hash` of each injected handler, computed by the code that computes
  the v1 installer's records. The user's own `hooks.state` records and
  `hooks.json` are never read for trust and never written. The launch never
  passes `--dangerously-bypass-hook-trust`, which would also run the untrusted
  `.codex/hooks.json` of a cloned repository, and injects no `notify`, because
  `-c notify` would replace the user's own array.
- The override is one launch argument and must stay below the launch-input
  bound of 4096 bytes; each of the seven commands names the private directory
  once, and a scenario asserts the room for a private directory path of 150
  bytes with 100 bytes to spare per command.
- Profile arguments that already set the `hooks` key (`-c hooks=...`, `-c
  hooks.Stop=...`, `--config hooks=...`, `--config=hooks...`, `-chooks=...`, `-c=hooks...`)
  refuse the launch with `integration_launch_arg_conflict` before a worker
  starts; other `-c` overrides pass. Put extra hooks into the user's
  `hooks.json` or `config.toml` instead.
- Codex runs hooks unless the user's `config.toml` sets `features.hooks =
  false`, which the launch never overrides: it carries a `hook` warning and the
  doctor reports `codex_hooks_feature_disabled` (severity `warning`).
- Nothing secret is rendered: the files hold fixed code, the private paths and
  the hook timeouts; the hooks find the session through the daemon's
  `POHUNEK_*` handshake environment.

`pohunek integration install --agent codex` writes no hooks for this handler and
reports success; with `--skill` it installs only the agent skill. `status`
reports `current` with no asset paths, and the doctor reports neither
`hooks_not_installed` nor `install_drift`.

### Hooks an earlier install left behind

A host that ran `pohunek integration install --agent codex` before 0.46 still
has those hooks registered in `hooks.json`. Because the injected commands name
session-private paths, Codex would run both sets and every event would reach the
daemon twice. So while `hooks.json` of the launch's config home (the profile's
`CODEX_HOME` for a profile) registers any command the earlier installer owned,
current or outdated:

- the launch injects only `--no-daemon`, and the installed hooks are used
  instead (if their scripts are missing or broken, nothing reports);
- the session carries a `hook` warning naming `pohunek integration uninstall
  --agent codex` (with `--profile <name>` for a profile);
- the doctor reports `legacy_hooks_installed` (severity `warning`, `ok` stays
  true) with the same remedy.

Run the uninstall once per config home, once no session or host profile still
uses a Codex package version before 1.11.0: such a session reports only
through the installed hooks. It removes only the entries, scripts and trust
records the earlier installer owned and keeps every other key, hook and trust
record byte for byte; the next launch injects. Nothing is uninstalled
automatically.

A `hooks.json` or `config.toml` the bounded inspection cannot read or parse (a
symlink, a foreign owner, a group- or world-writable mode, malformed content)
does not block the launch, and the launch carries a `hook` warning naming the
file to repair (the doctor reports it as a `provider_config_invalid` warning).
The hooks are injected unless the earlier installer's scripts are still in the
home: then the file may still register them for Codex, so the launch injects
only `--no-daemon` until the file is repaired and `integration uninstall` has
run.

## Gaps found

- **The startup update popup holds the screen at startup.** When Codex (0.160.0
  and 0.164.0 alike) finds a newer release at startup, it draws `Update
  available · <old> → <new>`, the release-notes line, `› 1. Update now (runs
  npm install -g @openai/codex)`, `2. Skip` and `3. Skip until next version`
  over the whole screen, roughly a second after the provisional composer
  appeared. The popup
  sets no terminal title. Because Codex enables bracketed paste long before,
  `bracketed_paste` readiness released the initial prompt into the popup,
  where the paste is ignored and the separate Enter can select the
  highlighted update action while the composer never sees the prompt. The
  package declares `ready = "manifest_idle"`. Its `startup_update_prompt` rule
  reads the popup as a visible blocker from the top sixteen non-empty screen lines, above the
  title's idle rule, so a prompt is refused (nothing written, the session
  rolled back) while the popup holds. After observing the blocker, cached
  idle evidence cannot release input during a clear or partial redraw. A
  fresh idle title received after the popup disappears can release it, even
  if the value repeats; title arrival is ordered against screen updates
  within each PTY chunk. The rule is verified against captures at 80, 100
  and 160 columns of both releases (`compat/codex/screens/update-popup/` for
  0.164.0, `compat/codex/screens/n-1/update-popup/` for 0.160.0); a title left
  over from before the popup is only ever synthetic — the measured popup set no
  title. The additional visible startup dialogs below use the same strict
  blocker/freshness behavior.
- **Visible login and incompatible-settings dialogs hold initial input.**
  Package 1.2.2 introduced the rule that recognizes the captured login
  selection at 80/160 columns by its welcome heading, all three
  sign-in/API-key choices and continue hint; 1.12.0 recaptured it on 0.164.0,
  whose third choice is `Use an OpenAI API key` and whose list adds `4. Use
  Amazon Bedrock`, so the rule accepts both wordings and requires neither the
  new choice nor the storage hint 0.164.0 dropped from API-key entry (that
  surface still requires the welcome and entry headings, the input-box heading
  and both save/back hints). The incompatible background-server-settings dialog
  requires its heading, shared-settings hint and all three
  run/restart/cancel choices, with or without 0.164.0's `(recommended)` suffix.
  These visible blockers outrank an idle title; no credentials or model calls
  are needed to test them.
- **The folder dialog is blocked from 20 columns.** Codex 0.160.0 and 0.164.0
  show `Folder access` and `Trust this folder? Codex can read, edit, and run
  files here…` when the working directory carries a project-local
  `.codex/config.toml`; 0.160.0 offers `1. Trust and continue` and `2. Back to
  Agent Command Center`, 0.164.0 `1. Trust and continue` and `2. Quit`. The
  `folder_trust_prompt` rule requires `Folder access` at the beginning of the top 32 nonempty lines,
  the question and both complete choices, allowing line wrapping. Real
  captures cover 20/30/80/160 columns of both releases. The older `Do you trust the contents of
  this directory?` wording, `allow command?` and `yes (y)` appear in no release
  since 0.160.0 and have no rule. Quoted transcripts and incomplete dialogs do
  not establish these blockers.
- **The `Run without daemon this time` dialog belongs to a launch without
  `--no-daemon`.** 0.164.0 still draws `Background server has incompatible
  feature settings` with `1. Run without daemon this time`, `2. Restart with
  these settings (recommended)` and `3. Cancel`, but only for a launch that
  attaches to a managed daemon whose feature list differs from its own; every
  package launch carries `--no-daemon`, attaches to no daemon and goes straight
  to the composer. Measured both ways on 0.164.0 by
  `capture_the_real_codex_run_without_daemon_dialog`. The
  `startup_incompatible_settings_prompt` rule is kept for a Codex started
  without the flag, such as one launched by a core release before 0.46.0 or
  started outside pohunek.
- **These rules recognize visible dialogs, not completed startup.** The held
  dialogs set no title; a stale idle title in regressions is synthetic.
  `manifest_idle` still permits title evidence without a positive initialized
  composer. Provisional version/CWD/placeholder frames cannot prove startup
  completion; the separate strict screen-policy proposal is
  [#1298](https://github.com/zajca/pohunek/issues/1298), awaiting owner scheduling.
  This package update changes the `pohunek.runtime.codex` digest; after release,
  host profiles pinned to the old digest are repinned during upgrade.
- **Hooks run in a descendant process.** Codex runs its hooks from a
  `codex app-server --listen unix:// --managed-daemon` process below the
  launched `codex` when its managed daemon is on (a launch by a core release that
  does not add `--no-daemon`); with the flag the hooks run from the TUI itself. The
  rest of this item describes the daemon case: a direct child of the native binary, which is itself a child
  of the Node launcher an npm install starts. The session worker accepts a launch
  claim from the launch process itself and from the `codex app-server` helper
  (a process named for the provider, started directly by the launch process,
  whose second argument is `app-server`; an independent `codex` child never
  qualifies; see "Which process may report the
  conversation id" in [sessions](../concepts/sessions.md)), so the app-server's
  conversation id becomes `native_session_id` and `session resume` runs `codex
  resume <id>`. A real-Codex test pins this
  (`a_real_codex_reports_hooks_from_a_descendant_of_the_launched_process_and_resume_has_its_reference`):
  it waits for `native_session_id`, checks the reporter descends from the launch
  process, stops the session, resumes it and checks the reference is unchanged.
  Codex reports a subagent through its own `SubagentStart` hook, which the
  reporter sends as a subagent claim and never as a reference, so a subagent id
  is not promoted; the first reference stays, and a later different id from the
  app-server does not replace it. A resumed or reloaded Codex child sends
  `SubagentStop` without a preceding `SubagentStart`, so for Codex a stop with
  no recorded start records a completed subagent. Codex fires `SubagentStop`
  once per completed child turn, so a stop on a finished child is another
  completed turn: the row takes a new revision and finish time (follow-up
  tasks and resumed children show up when their turn ends; the rule is in
  [sessions](../concepts/sessions.md)).
  The subagent hook inputs and sequences of 0.164.0 are committed as fixtures:
  `compat/codex/subagent-hooks.json` holds a start and a stop input with their
  transcript labels (the start names the child's own transcript; the stop names
  the parent's, and the child's in `agent_transcript_path`; no path or message
  crosses the hook boundary), and `compat/codex/subagent-hook-sequences.json`
  holds, per flow (spawn, follow-up through `send_input` and `followup_task`,
  resume after close, an interrupted turn, a close of a running child), the hook
  events in order and their key sets. A resumed child fires no `SubagentStart`,
  an interrupted or closed child fires no `SubagentStop`, and a `multi_agent_v2`
  child fires no `UserPromptSubmit`. The model-request hooks fill that gap
  (`PreModelRequest` and `PostModelRequest` exist from 0.164.0, the package
  minimum): every request of a child carries its `agent_id`, so a follow-up or
  resumed turn reopens the row as `running`, and an interrupt that lands while a
  request streams ends that request with a `PostModelRequest` of status
  `cancelled`, which ends the row as `cancelled`, and a request that failed (`PostModelRequest` of status `failed`)
  ends it as `failed` until the retry's `PreModelRequest` reopens it. Codex fires
  nothing for an interrupt that lands while a tool runs (the turn's last request
  completed), and a closed running child delivers its
  cancelled request only when its async hook starts before the process exits, so
  those rows stay `running` until a later stop or the end of the runtime. The
  same holds when the hook script's clock read puts a request's `PostModelRequest`
  before its own `PreModelRequest` (a request that fails within about 15 ms, as a
  stream that fails to open does): the row ends and is reopened as `running`.
  Ordering the hooks exactly needs `turn_id` on the subagent claim, which is not
  taken. Both
  hooks are registered `async: true` (the trusted hash carries it): Codex awaits a
  synchronous `PreModelRequest` hook before the request and holds tool dispatch
  (`defer_tool_dispatch`) for a synchronous `PostModelRequest` hook. They fire
  for the root's requests too, which carry no `agent_id`; each hook exits without
  a claim or a trace line, at the cost of one `sh` and one interpreter start.
  Measured on the development host, that is 15.4 ms of wall time for a
  `PreModelRequest` and 15.5 ms for a `PostModelRequest` (a bare `python3 -I`
  start is 6.8 ms), so about 31 ms of host time per root request, taken beside
  the request because the hooks are async. The sequences file records each
  child's requests as `child_model_requests`, counts and not an order, as the
  async hooks are ordered against nothing. The opt-in test
  `a_real_codex_produces_the_committed_subagent_hook_sequences` records the
  flows again from the real `codex` through the loopback Responses stub and
  compares them with the file; it refuses a `codex` that is not the locked
  release, and the `codex-package` CI job runs it. Run it alone with
  `POHUNEK_CODEX_E2E=1 cargo test -p pohunek-cli --test all -- --include-ignored
  --test-threads 1 --nocapture codex_subagent_sequences::`; after a deliberate
  change of the release or the flows, merge the observed recording it prints
  into the file (its `format`, `tools` and `description` fields are
  hand-written). The app-server also outlives the TUI when it is
  detached; the fixture's process guard stops every process of the fixture,
  including after a failed assertion. A Codex state hook action (`session`,
  `subagent-start`, `subagent-stop`) that fails to deliver its report still
  exits 0 and appends one payload-free line per reason (`provider` `codex`, the
  action and a reason code) to the hook failure trace `pohunek-hooks.jsonl` in
  the pohunek log directory (see the
  [debug-session-runtime](../runbooks/debug-session-runtime.md) runbook).
- **Process forms.** The helper process has kernel name `codex` too, so the
  matchers accept it. An npm install (`@openai/codex@0.164.0`) launches the tree
  `node …/@openai/codex/bin/codex.js` (the launched process), the native
  `…/vendor/x86_64-unknown-linux-musl/bin/codex` below it, and the `codex
  app-server` below that; a native package install has no launcher. The
  launcher matches neither process pattern, the native binary and the
  app-server match both, and a test pins these forms. Launch, detection and the
  reported conversation id behave the same with both installs.

## Not verified

The compaction and retry screens, the `PermissionRequest`, `Stop` and subagent
hooks, a Codex with `tui.animations = false` or a `tui.terminal_title` without
`activity` (the record still reports), terminals narrower than 20
columns, macOS and Windows, a real-network run (the real-Codex tests switch off
update checks, analytics, plugin sync and connectors but do not prove the
absence of egress).

## How the package is kept honest

- `crates/cli-daemon-tests/tests/codex_package.rs` always runs: it builds the directory
  twice and requires identical bytes, parses it with the daemon's install
  parser, compares every descriptor fact and the manifest with the v0.34.2
  built-in Codex goldens in `compat/codex/builtin-v0.34/` (as parsed
  definitions, as TOML data, and by feeding both manifests every captured frame,
  title and synthetic dialog). Those comparisons leave out the package's
  package-only folder, update, login, API-key and settings rules and the
  corresponding captures; separate tests read every captured
  folder dialog frame, and every popup capture of both recorded releases with
  and without a synthetic stale idle title, with the package manifest. The
  startup-dialog JSON fixtures retain the raw hexadecimal PTY bytes and 40
  rendered rows of the release they name (`codex_version`), from isolated
  real-Codex captures (`codex_package/captures.rs`, which also writes them);
  API-key entry is empty. Daemon API scenarios replay
  those bytes through a real PTY, require refusal/rollback with zero task
  bytes while held (with and without a stale title), then explicitly dismiss
  the dialog and require exactly one delivery after fresh idle evidence.
  It runs the title, screen and process rules, and asserts the
  `--sha256` install refusal above.
- `crates/cli-daemon-tests/tests/codex_version_probe.rs` always runs next to
  it: it requires the supported range to equal
  `compat/codex/compatibility-lock.json` and reads the version banner, and
  nothing else. A package descriptor whose `line` template puts a letter
  directly after `{version}` is refused when the install parser validates it.
- The daemon-backed tests install the built archive through `pohunek plugin
  install --catalog`, the way a host with a catalog trust anchor does: the test
  process generates a throwaway signing key, gives the daemon an anchor that
  trusts it (`crates/test-support/src/catalog.rs`, feature `catalog`), and
  signs a catalog entry binding the package id, the runtime id `codex` and the
  archive digest.
  The key never leaves the process and no real key or catalog is involved. The
  package then serves `codex` with official trust, profiles carry its
  `package`/`digest` pin, and a launch runs the package's version probe on the
  executable the profile names. An always-running test drives that probe with
  throwaway `codex` scripts: the older minor, the next major, a pre-release, a
  different banner wording, unreadable output and a failing probe are refused
  with `agent_runtime_unsupported`, whose message and `pohunek doctor` detail
  name the parsed release and the supported range, or that the output did not
  parse; the locked banner and a later 0.x release (`codex-cli 0.162.1`)
  launch. Two more
  always-running tests start from a host without the package and a fake `codex`
  of the locked release on `PATH`: the bare runtime, its integration and an
  unpinned `base = "codex"` profile are refused with the install hint (and the
  migration for the profile), and after the catalog install the bare runtime
  launches pinned to the package and the migrated profile launches. A third
  seeds the hooks an earlier release installed into the hermetic `~/.codex`
  through the v1 installer, uninstalls the package, and checks that
  `integration status`, `doctor` and `uninstall --agent codex` still report and
  remove them while `integration install` is refused. A fourth does the same for two host profiles over
  `codex` with their own `CODEX_HOME`, first pinned and then rewritten
  without a pin as an earlier release wrote them: `--profile` removes one
  profile's hooks and `--all-profiles` the rest, with no home left behind.
- The fixture owns a process guard: on success and on unwind it kills every
  process whose executable, working directory or environment value lies below
  the fixture's root (the session worker, Codex and the detached app-server)
  before the directories are removed. Two tests pin the guard, including a panic
  after a detached process started.
- `#[ignore]`d tests drive a real `codex` through the installed package
  with a fresh `CODEX_HOME` and the loopback Responses stub
  (`crates/cli/tests/support/responses_stub.rs`): the banner against the probe
  template, launch and detection through the daemon (the inventory shows the
  package's probe accepted the real release; screens and titles are read through
  the package manifest as well), the approval prompt, and the hook delivery.
  The hooks and their trust come from the launch's own `-c hooks=...` override,
  so the real home is never touched. Run them with `cargo build -p pohunek-cli --bin pohunek --features pohunek-cli/test-util` first, then
  `POHUNEK_CODEX_E2E=1 cargo test -p pohunek-cli-daemon-tests --test all --
  --include-ignored --test-threads 1 codex_package::`; without the variable and a `codex` on
  `PATH` they fail by name instead of skipping.
- The `codex-package` CI job installs exactly the locked release from npm
  (`@openai/codex@0.164.0`), builds the archive with `cargo xtask package build`
  and runs that file.

Update procedure for a new Codex release: install it from the locked npm tree
and put it first on `PATH`, move the current captures to
`compat/codex/screens/n-1` (replacing the older set, its `startup-dialogs/` and
`update-popup/` included), rerun the real-Codex tests, then recapture with
`POHUNEK_CODEX_CAPTURE_DIR` set to the absolute path of `compat/codex/screens`:

```bash
cargo build -p pohunek-cli --bin pohunek --features pohunek-cli/test-util
cargo build -p pohunek-session-worker --bin pohunek-sessiond
PATH=<npm prefix>/bin:$PATH POHUNEK_CODEX_E2E=1 \
  POHUNEK_CODEX_CAPTURE_DIR=$PWD/compat/codex/screens \
  POHUNEK_WORKER_BIN=$PWD/target/debug/pohunek-sessiond \
  cargo test -p pohunek-cli-daemon-tests --test all -- --include-ignored --test-threads 1 \
  codex_package::captures::capture_the_real
```

`POHUNEK_WORKER_BIN` is what the CI job sets and what the agent tests need:
`cargo test --test all` runs a binary the `pohunek-cli` build script writes, not
one under a Cargo profile `deps` directory, so the test support cannot derive
the worker beside it.

That runs the six capture tests, all in
`crates/cli-daemon-tests/tests/codex_package/captures.rs`:
`capture_the_real_codex_screens` (idle, a held
turn, a streaming reply, the screen after a turn, a tool approval, each at every
width, with the program-status sequences and `alternate-screen.fact`),
`..._background_terminal_screens` (`background/`),
`..._first_run_dialogs` (`startup-dialogs/login-*.json` and `api-entry-*.json`),
`..._folder_trust_dialogs` (`startup-dialogs/trust-*.json`),
`..._update_popup` (`update-popup/popup_w*.txt`) and
`..._run_without_daemon_dialog` (`startup-dialogs/settings-*.json`). The first
five launch through the package and therefore with `--no-daemon`; the last one
drives the real binary directly because that dialog is reachable only without
the flag, and it asserts both outcomes before it records the frame. The
recordings serialise on a lock beside their fixed recording root
`/dev/shm/ph-codex`, so they run one at a time. A recapture of 0.164.0
reproduced the committed layout (including `background/` and
`alternate-screen.fact`); the clock times, elapsed seconds and the spinner glyph
of the captured rows and titles differ, and so can the OSC 7501 record sequence
of a startup that happens to catch the MCP-startup window. Move the lock and the
descriptor's `below` together, update `verified_with` and the
`PREVIOUS_RELEASE` the test names, and bump the package `version`.
