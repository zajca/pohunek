---
type: Concept
id: concept/agent-profiles
title: Agent profiles
description: Agent profiles resolve a user-facing agent name to a base runtime, program arguments, environment, and input rules on the daemon host.
source_kind: manual
intents: [setup, project, debug, help]
---

# Agent Profiles

An agent name can refer to a base runtime such as `shell`, or `codex`,
`claude` and `hermes` once their official packages are installed, or to a host
profile resolved by the daemon. A name that is neither is
`agent_profile_not_found`; for `codex`, `claude` or `hermes` without its
package the hint names the catalog install of the official package. Profiles define the program,
arguments, optional environment entries, input behavior, resume behavior, and
manifest metadata for that host.

`daemon.doctor` validates the daemon's embedded detection manifests and reports
host override manifests through the same bounded, contained loader used at
launch. A configured profile's valid override takes precedence over its base
runtime manifest; an empty override is valid and disables detection. A missing
or malformed referenced override fails its profile check, while an invalid
unreferenced override is a warning. A launch through a profile whose override
manifest does not parse is refused with `invalid_profile`, which names the
failure's line and column. Neither a doctor detail nor a refusal quotes a host
override's contents or its host path.

The assistant should run on a capable coding-agent runtime. The design ranking
prefers a user-defined `pohunek-assistant` profile when available, then `codex`,
then `claude`, then `hermes`, then other profiles based on those runtimes. The selected agent
must be reported to the user and remain overrideable.

A profile can also declare `secret_env = ["NAME", ...]`: variables whose values
come from the `session.new` request (`secret_env` map) instead of the file. The
profile owns the names, every declared name is required on every launch, and
the values reach only the agent process; they are never stored, listed or
logged, and `session.resume` and relay launches of such a
profile fail with `secret_env_missing`. A client checks
`HostCapabilities.session_new_secret_env_supported` before sending the map. The API contract is the "Secret session environment" section of the public API
reference.

Profile environment values are secret-bearing. They must not be copied into the
knowledge bundle, prompt, snapshot, logs, or documentation. See
[secrets](../safety/secrets.md).

Because the assistant reads knowledge from files, the launch path must verify
that the selected profile can read the materialized bundle and snapshot before
starting the session.

Profiles are not CLI-only. `host.inspect.runtimes` is the authoritative launch
inventory for any client, and launch pickers list its launchable base runtimes
and profiles. `supported_agents` remains a name-only compatibility summary and
is not sufficient for launch decisions. If runtime inventory is unavailable, a
client fails closed instead of inventing a fallback set.

`host.inspect.runtimes` is the availability and support decision point. Each
entry has a user-facing `agent`; optional `agent_base` is the `RuntimeRef` of the runtime
it launches. For Hermes, `version` and `supported` enforce the range its package declares (`[0.20.0, 1.0.0)`):
an unavailable executable omits them, while a detected unparseable or other
version reports `supported: false`. Launch a runtime only when `available` is true and `supported` is not
`false`; a present runtime with a version policy (Hermes) always reports
`supported`, so Hermes launches only on `supported: true`. The daemon re-runs that isolated, bounded version
probe for bare and profile-based Hermes immediately before `session.new` and
`session.resume`; an unparseable or out-of-range executable returns
`agent_runtime_unsupported` before it creates a worker, session, worktree, or
recovery write. That refusal, and the `pohunek doctor` check of the profile,
name the parsed release and the supported `[min, below)` for a release outside
the range (or a release below the minimum when the range has no upper bound), or say that the output does not match the runtime's declared format;
neither repeats the probe output. A probe that runs to its deadline says the
version check did not finish and suggests a launcher whose version command
answers offline; a failing probe keeps the generic message. A program that does not resolve to an executable, for Hermes
or any other runtime but a bare host shell, returns `agent_binary_missing` at the
same point, before any probe runs; that refusal names only the program's file
name. The probe clears ambient user state except the launch `PATH` and uses
private temporary HOME, XDG, temporary and working directories. Pohunek keeps
the lexical path the trusted resolver returned and launches that absolute path
without another PATH lookup, so a symlink stays a symlink and `argv[0]` keeps
the configured name. A same-owner replacement of the file between probe and exec
remains within the documented single-operator trust boundary. When the
resolved path is a version-manager shim (a symlink to the `mise` manager under
another name), the daemon first asks mise read-only, starting in `/`, which
installed executable the shim would run and probes that file in the private
sandbox, while the launch still goes through the shim link. Other `argv[0]` dispatchers
behind a symlink (Volta, snap, a busybox-style multicall binary) are probed
through their link in the private sandbox; they pass when they answer
hermetically and are refused with the wrapper guidance otherwise. A project
pin in any directory the lookup would otherwise walk through (including a
project-local mise pin in the session working directory) does not change the
probe: the lookup starts in `/` and reads the owner's global/system
selection, while the launch may run the project's release. A runtime package can declare its own supported range with a data-driven probe
(`version_probe = { parser = "semver-v1", args, min, below }`, or `semver-line-v1` with an extra
`line` template such as `codex-cli {version}` for a banner that wraps the release, or
`semver-prerelease-line-v1` for a semver pre-release such as `0.171.0-alpha.13.2`, or
`semver-revision-line-v1` for a `1.4.13-R2` release); the daemon applies the
same sandboxed, bounded probe and the same `version`/`supported`/`agent_runtime_unsupported`
behavior to it, with only `PATH` inherited so interpreter scripts resolve (the Pi
package uses this). Keep legacy custom profiles usable when `agent_base` is absent,
but treat a present unknown base as display-only.

### Wrapper programs and version probes

A profile's `program` is also the executable the daemon probes before a new
launch or a resume. The probe supplies only the runtime package's probe
arguments, such as `--version`: it does not prepend the profile's fixed `args`.
It uses private HOME, XDG, temporary and working directories; only the effective
launch `PATH` is inherited, not the profile's other environment values. The
wrapper must answer that invocation in the underlying agent's declared format,
without loading user configuration, requiring credentials or contacting a service.
Forward the real agent's output rather than printing a made-up supported version.
The probe's deadline and output limits still apply. A version-manager shim is
not a wrapper under this contract: it keeps its link name, and the daemon
dispatches to the executable the manager names (starting in `/`) instead of
expecting the link itself to answer hermetically.

An unparseable answer and a failed probe include conditional wrapper recovery
guidance in the launch refusal and doctor detail. A parsed release outside the
supported range instead names the release and range. All retain
`agent_runtime_unsupported`; none echoes raw probe output. A wrapper that handles
ordinary launch arguments but cannot answer the version-only invocation is refused.

A bare `program = "/usr/bin/direnv"` with `args = ["exec", ...]` does not meet
this contract: its probe is `direnv --version`, which reports direnv's release.
Use an owner-controlled executable wrapper. For example, save this POSIX shell
wrapper as `/home/owner/bin/codex-direnv` and make it executable:

```sh
#!/bin/sh
set -eu
agent=/usr/bin/codex
if [ "$#" -eq 1 ] && [ "$1" = "--version" ]; then
    exec "$agent" --version
fi
exec /usr/bin/direnv "$@"
```

The profile keeps the dispatch arguments for ordinary launches and resumes:

```toml
# Keep the profile's existing base, package and digest binding.
program = "/home/owner/bin/codex-direnv"
args = ["exec", "/srv/project", "/usr/bin/codex"]
```

Replace the example paths with the host's actual paths. The wrapper's `agent`
and the executable in the profile's `args` must identify the same agent, so the
version being checked is the one being launched. The version branch deliberately
bypasses direnv: the probe does not have the project's ordinary environment.

A Python forwarding bridge has the same requirement. Save this executable script
as `/home/owner/bin/claude-bridge`, with absolute paths suitable for the host:

```python
#!/usr/bin/python3
import os
import sys

AGENT = "/usr/bin/claude"
if sys.argv[1:] == ["--version"]:
    os.execv(AGENT, [AGENT, "--version"])
if len(sys.argv) < 2 or sys.argv[1] != AGENT:
    raise SystemExit("expected the configured agent as the first argument")
os.execv(AGENT, [AGENT, *sys.argv[2:]])
```

Its profile supplies the normal forwarding argument:

```toml
# Keep the profile's existing base, package and digest binding.
program = "/home/owner/bin/claude-bridge"
args = ["/usr/bin/claude"]
```

The version-only branch works without the profile's fixed target argument. During
launch and resume, the bridge preserves the arguments that follow that target,
including the runtime's resume arguments. These examples handle the official
Codex and Claude packages' `--version` probe; a custom runtime's wrapper must
handle the probe arguments that its own package declares.

Hermes profiles use `base = "hermes"`. Their program and fixed arguments may
wrap the local terminal command. The
package's bare launch is exactly `hermes chat`; a valid native reference resumes
only as `hermes chat --resume <reference>`. The separately selected Hermes
operator plugin provides lifecycle hooks, typed tools, and a generated skill in
an isolated profile or custom absolute home; it never reads the profile's
`state.db`. See [Hermes operator](../guides/hermes-operator.md).

Resume comes from one native-session launch spec frozen into each
session at creation (see below). Clients read `SessionInfo.capabilities` rather
than branching on profile or base-kind names.
An unknown future base-kind string is presentation-only: it can be displayed
neutrally but cannot be launched, mutated, recovered, or persisted until the
daemon explicitly supports it.

A profile over `claude` can also set `CLAUDE_CODE_FORCE_SYNC_OUTPUT = "1"` in
its `[env]` so clients that draw between PTY reads do not show torn frames; see
[Synchronized output for torn frames](../guides/claude-package.md#synchronized-output-for-torn-frames).

## Switching between subscriptions

Several accounts of one agent (for example a work and a personal Claude
subscription) are several host profiles that point the agent at different config
homes. A runtime declares which variable relocates its home (`CLAUDE_CONFIG_DIR`
for Claude, `CODEX_HOME` for Codex); a profile with `base = "claude"` sets that
variable to an absolute path in its environment entries (a `~` is refused, not
expanded). The pieces fit together like this:

- **Readiness.** `pohunek doctor` reports each configured profile as an
  `agent_profile_<name>` check after applying the same secure resolution,
  installed-package, executable and provider-version rules used by launch.
  Malformed or unsafe profiles remain visible as failures even when ordinary
  profile enumeration skips them. Missing optional Codex, Claude or Hermes
  executables warn only when no profile explicitly configures that provider.
  Doctor details never include profile contents, arguments or environment values.
- **Launch.** The agent starts with the daemon's base environment (an allowlist
  of session variables) overridden by the profile's `[env]`, so the profile's
  variable decides which home the agent reads. A variable that only the daemon's
  own process has reaches no agent, unless the daemon's environment allowlist
  forwards it.
- **Hooks.** Native session ids, subagent lifecycle and notifications reach the
  daemon through hooks. The Claude and Codex packages inject them into every
  launch, so their homes need no install
  ([Claude](../guides/claude-package.md#hook-delivery),
  [Codex](../guides/codex-package.md#hook-delivery)); hooks of an older package
  live in the agent's config home, so every such home an agent can run with
  needs them. `pohunek integration install --agent codex
  --profile work` installs into the home that profile launches with, and
  `--all-profiles` into every distinct home of the runtime (its own and each
  profile's). `integration status` and `doctor` take the same selectors, and
  their recovery commands name the profile of the home they describe. The
  installer resolves the home exactly as a launch does, so install, status and
  the launched agent always agree on the directory. Each home is its own
  transaction: a failure rolls that home back to its prior tree and leaves the
  others alone, and `--all-profiles` exits non-zero when any home failed.
- **Safety.** The profile selection is served by the local daemon only, because
  reports name directories derived from secret-bearing environment values, and
  a profile value that is not an absolute path is refused instead of expanded.
  Reports show directories, never environment values.

- **Grouping profiles by account.** `host.inspect` reports `config_home_id` on
  every runtime entry whose runtime declares a config home (the bare runtime and
  each profile). Entries with the same value launch against the same directory,
  for example two profile names for one subscription, or a profile that names
  the ambient home; entries with different values use different directories. The
  value identifies a config directory, not an account: profiles that share a home
  but select different accounts through their environment, such as the Claude
  account presets of [One Claude subscription per session](../guides/claude-package.md#one-claude-subscription-per-session),
  report the same value (see [Choosing a credential with a launch
  option](#choosing-a-credential-with-a-launch-option)). A client shows
  `display_name` and the session's recorded `agent_options` for the account, and
  uses `config_home_id` only to group directories. The
  value is an opaque keyed digest of the directory: stable on one host, different
  on another, and it carries no path or environment value. A client groups by it
  and never tries to decode it. The entry is absent when the home cannot be
  resolved or the host cannot key the digest.
- **External observer.** With external observation enabled the daemon watches
  the transcript tree a runtime declares in `[transcripts]` (`projects` for
  Claude, `sessions` for Codex) of every distinct config home of the host: each runtime's own home and the home of each
  profile. The set is re-read on every pass, so a profile that is added, edited
  or removed is followed without a restart, and a profile whose home does not
  exist yet is skipped until it does. An external session is still matched by
  agent base and not attributed to a profile.

Resume freezing of the profile follows in a later change of the same work; this
page grows with it.

### Choosing a credential with a launch option

Accounts that must share one config home (one memory, settings, skills, plugins
and history) differ only in the credential the agent reads. A profile can offer
that choice as a launch option over a wrapper program:

- The option's choices set a non-secret selector in their `env`, such as
  `AGENT_ACCOUNT = "work"`. A choice env whose name carries a credential segment
  (`TOKEN`, `KEY`, `AUTH` and the others the profile checks refuse) is refused,
  so the selector names an account, never a secret.
- The profile's `program` is a wrapper that follows the
  [wrapper contract](#wrapper-programs-and-version-probes): it answers the
  version-only probe without a credential, validates the selector, reads the
  credential from an owner file that only it opens, exports it for the agent and
  ends in `exec` so the launched process is the agent itself.

```toml
# Keep the profile's existing base, package and digest binding.
program = "/home/owner/bin/agent-account"

[options.account]
label = "Account"
default = "work"
choices.work     = { label = "Work",     env = { AGENT_ACCOUNT = "work" } }
choices.personal = { label = "Personal", env = { AGENT_ACCOUNT = "personal" } }
```

`pohunek session new --opt account=personal` records the choice in the session,
and a resume relaunches with it, with no flag. Pohunek stores, logs and freezes
only the selector, never what the wrapper reads: the daemon never sees the
credential, and `secret_env` is not needed (it would make every resume fail with
`secret_env_missing`).

The profile revision covers the program path and the selected choice env but not
the files the wrapper reads, so a resume re-reads whatever the wrapper reads
now. Replacing the credential file of one account with another account's
credential, or repointing a choice inside the wrapper, switches the identity of
every later resume without `agent_profile_changed`. Keep one credential file per
choice and never reuse or rename a choice for another account; rotating the
credential of the same account is safe. Which variable a runtime reads, and the
rules for choosing an account, belong to the runtime's own guide: for Claude
Code see [one Claude subscription per
session](../guides/claude-package.md#one-claude-subscription-per-session). A
generic launch-time credential reference in the core is tracked in
[#2504](https://github.com/zajca/pohunek/issues/2504); until it exists the
wrapper is the supported way.

## Launch sources

A launch names its agent through a launch source. `session.new` on the owner's
host resolves an owner-local name: a host profile, else an installed runtime
id. A relay-selected launch resolves only a locally approved host profile by
name and approved revision; it can never name a runtime id, package, program or
argv. A bare runtime id fails with `agent_profile_not_found`, and a profile
edited after approval fails with `agent_profile_revision_stale`. The
revision is a keyed MAC under a host-local secret and covers the profile, its
manifest, its base runtime binding and the effective program and arguments; it
reveals no environment value, and an unreadable key fails closed with
`agent_profile_revision_unavailable`. No relay
caller exists yet; it depends on the locally approved host share of
[#82](https://github.com/zajca/pohunek/issues/82).

## Resuming a profile-backed session

A session launched from a host profile freezes the profile's keyed revision
into its resume binding when it is created. Resume resolves the profile
once, compares its current revision with the frozen one, and relaunches under that
single resolution only while they match:

- an edited profile (its text, `[env]`, detection manifest, runtime binding,
  program or arguments) fails with `agent_profile_changed`, except the migration
  pin described below;
- a legacy session that never froze a revision fails with the same code;
- a profile that no longer resolves fails with `agent_profile_missing`;
- a host that cannot read its revision key fails closed with
  `agent_profile_revision_unavailable`, for `session.new` of a profile-backed
  session too. A session without a profile needs no key and is never compared.

The migration pin is not an edit. When an official package adopts a built-in
session, `plugin profile migrate` (or `package.bind_profile`) adds the `package`
and `digest` keys to its profile. The revision is keyed over the profile text
without those two keys, so a session whose frozen revision was keyed over the profile
without the pin resumes without the decision when the profile differs
only by the pin. The rule applies only to a built-in binding the package serves, and never to
a session whose frozen revision is absent or whose pin is a package pin. Any other
change to the profile still needs the decision.

This is what keeps a switch of account from taking effect silently: editing a
profile's `[env]` (for example the config home of a second subscription) makes
every existing session of that profile refuse to resume until the owner decides.
`pohunek session resume <id> --accept-profile-change` is
that decision. It relaunches under the current profile's env and detection
manifest and freezes its revision, so the next resume needs no flag. The launch
shape frozen at creation (program, arguments, resume spec, runtime pin) stays
as it was, and a deleted profile is refused even with the flag. The decision is
honored only on the local control socket; a remote caller gets
`agent_profile_change_local_only`. `plugin profile migrate` and
`package.bind_profile` rewrite the profile text, so existing sessions of that
profile need the flag once. Profile values never appear in these errors.

## Crash-recovery note

A resume of a lost runtime writes one note into the relaunched agent's prompt, so
an agent that was relaunched into the conversation it already had learns that its
runtime died there and that the background shells, subagents and monitors of that
runtime ended with it. A resume after a clean exit recovers no crash and gets no
note. The host default lives in the `[recovery_note]` table of `service.toml`
(see [setup](../guides/setup.md)); a profile may override it with its own
optional table:

```toml
[recovery_note]
mode = "prefill"
template = "Pohunek recovered this session after its runtime was lost at ${loss_detected_at}. Background shells and subagents of that runtime are gone."
```

`mode` is `off`, `prefill` (typed at the prompt, not submitted) or `submit`
(typed and submitted). `template` holds the text; the variable set is closed and
is documented in the "Crash-recovery note" section of the public API reference.
Each key the table names overrides the host's value in either direction, so a
profile can turn off a note the host writes, while a key it omits keeps the
host's value.
The caller's opt-out (`recovery_note: false` on `session.resume`,
`--no-recovery-note` on the CLI) turns the note off whatever these tables say.

`[recovery_note]` is deliberately not part of the profile revision: editing it,
or adding it to a profile that had none, takes effect on the next resume of an
already launched session without `--accept-profile-change`. The revision covers
the launch shape, and the note only changes what a relaunch is told. The
exclusion is a byte cut, so it holds only for the layouts the cut claims: a
standard `[recovery_note]` table, an inline table, or dotted
`recovery_note.…` lines on consecutive lines leave no trace in the revision.
A dotted table scattered among other keys still moves the revision, and so
does any other edit to the file around the table (a comment or blank line
added as its own line). Moving the table together with the blank-line
separator directly above its header does not move the revision: the cut
takes the whitespace-only lines directly above the header with the table.
A preset
may carry the table too and merges it key by key over its parent's.

## Creating a profile

`pohunek plugin profile create <name> --base <runtime>` (the wire method
`package.create_profile`) writes a profile instead of a hand-written file. The
daemon composes the text, validates it as a launch would, pins a package-served
base to the selected, enabled package, and writes the file atomically at mode
0600 under the package lifecycle authority. The profile `[env]` holds only the
base runtime's config home variable (the `config_home.env` of its package
descriptor, for example `CLAUDE_CONFIG_DIR` or `CODEX_HOME`), set from `--home`,
which must be an absolute path. Secrets are never values in a profile: pass
their names with `--secret-env`, and the values arrive with `session.new`. An
argument or home that looks like a credential literal is refused
(`package_profile_credential_literal`) and nothing is written. An existing name
is replaced only with `--replace <file digest>`, the `file_digest` that
`plugin profile list --json` reports; replacing a profile that sessions already
use changes its revision, so a resume then needs `--accept-profile-change`.
`--dry-run` prints the profile and its digest and writes nothing. The command is
local only.

`--program <abs-path>` writes the profile's `program`, the executable a launch
runs in place of the base's program. That is how a wrapper program is attached:
an owner-written executable that reads its selector from the environment (for
example `CLAUDE_ACCOUNT`), prepares the environment and then execs the real agent
with the arguments it receives. The daemon accepts the path only when it names
a regular executable file, not a symbolic link, owned by the effective user or
root and not writable by its group or others; a launch then runs the wrapper,
and the base's version probe answers through it (see
[Wrapper programs](#wrapper-programs-and-version-probes)). A daemon without the
`package_create_profile_program_supported` capability is not sent the field.

`--options-file <path>` adds launch options: the path must name a regular
file (not a symbolic link, FIFO or device), the file's only root key is
`options`, and its `[options.<id>]` tables are written after `secret_env` and
validated with the load rules of [Launch options](#launch-options); a refused
table is `package_profile_unusable` and nothing is written.
`pohunek plugin profile create <name> --preset-of <parent> [--opt
OPTION=CHOICE]... [--locked]` (the wire method `package.create_preset`) writes
a [preset](#presets) instead, validated as a launch resolves it, with the same
`--replace` and `--dry-run` rules. `plugin profile list` shows a preset with
the state `preset` and the detail `preset of <parent>`.

`pohunek plugin profile rm <name> --digest <file digest> [--json]` (the wire
method `package.remove_profile`) removes a profile or preset file through the
daemon, only while the file still has the `file_digest` that
`plugin profile list --json --all` reports; a file edited since is refused with
`package_profile_digest_mismatch` and kept. A tool that created profiles, such
as an onboarding Undo, records each name with its digest and passes both back.
A built-in runtime such as `shell` (`package_profile_builtin`) and a runtime a
package serves (`package_profile_package_runtime`) have no file to remove. A
profile that a running session uses is refused (`package_profile_in_use`), and
so is a parent that a preset names (`package_profile_has_presets`): remove the
presets first, then the parent. Both refusals follow the file a name opens, so
a session or preset that reaches the profile through an in-tree symbolic link
or another spelling of the name holds it too, and the name passed to `rm` must
be the stored one, exactly as `plugin profile list` shows it. A stopped session of a removed profile resumes
only after the same profile is restored (`agent_profile_missing` until then).

## Presentation labels

A profile may carry two optional top-level keys that only change how it is
shown, never what it launches:

```toml
base = "claude"
display_name = "Night Shift" # trimmed free text, at most 128 bytes
audience = "owner" # "owner", "agent" or "hidden"; absent means "owner"
```

Both keys live at the top level, before any `[table]`: a key with the same
name written under `[env]` is an environment variable, not a label. Only
the file stem is the agent identity — `--agent` and `session.new` accept no
lookup by display name.

`display_name` is the human label pickers, `session list` and
`session inspect` show instead of the agent name. It must be non-empty after
trimming, fit in 128 bytes, and contain no hidden or separator characters; an
invalid value is `invalid_profile` at launch, like any other bad key. `audience`
marks who the profile is for: `owner` (the default) keeps it in owner pickers,
`agent` marks a profile meant for agent-driven launches, and `hidden` hides it
everywhere. Neither key enters the profile revision, so adding, editing or
removing a label never triggers `agent_profile_changed`, never makes a
relay approval stale, and never needs `--accept-profile-change`.

`host.inspect` reports the labels on each resolvable profile's `runtimes`
entry (`display_name` only when set, `audience` only when the file sets it —
absent on the wire means `owner`; bare runtimes carry neither), and `session list`/`session inspect` report the session's current
label live as `agent_display_name` (absent when the profile sets none, or no
longer resolves). See the public API reference for the wire shape.

## Session rights

A profile may carry a `[rights]` table that says what the sessions launched
from it may do to other sessions (see the [trust model](../safety/trust-model.md)):

```toml
base = "claude"

[rights]
owner_equivalent = true               # the tree has the rights of the owner's shell
spawn_profiles = ["worker", "review"] # the profiles it may launch
```

`owner_equivalent` is meant for manager profiles: the sessions run with the
owner's rights, so a manager session reaches sessions it did not spawn.
`spawn_profiles` lists exact profile names; an empty list forbids spawning and
an absent key leaves it unrestricted, except that a profile with
`owner_equivalent = true` is launched from a plain session only when that
session's list names it. An owner-equivalent session keeps its own list: with
the example above it launches `worker` and `review` and nothing else, and
`session.resume` of one of its descendants relaunches only a listed profile. A
request that names a profile outside the list is refused with
`session_right_denied` (`reason=spawn_profile_not_allowed`). A preset has the
rights of its parent profile. `session.retention.sweep` from a session sweeps
only its own subtree: a record outside it survives even when the policy
selects it, and a named id outside it is not examined and not reported.

A list also limits the session's rights on the host (a session launched from a
bare runtime name has no profile and no list, also while its runtime's package
is disabled): a session of a profile that
sets `spawn_profiles` (or whose profile the daemon cannot read) is refused
package, integration, project, command and assistant-bundle changes with
`reason=profile_limited` (the method list is under "Caller rules" in the public
API reference, `docs/public-api.md`). Without the key the session keeps them. An `owner_equivalent` session keeps them with or without a list. This is a
guard rail within one operator's trust boundary, not a sandbox.

The table is read from the profile file, never from a request, and an unknown
key or an entry that is not a profile name is `invalid_profile`. A session
holds the rights its profile had when it was launched or resumed, narrowed by
the file as it reads when the daemon places a caller (once per connection) and
when it checks a spawn. An edit that takes rights away applies to the running
sessions from their next connection; an edit that adds rights applies to the
sessions launched after it. A file the daemon cannot read, including one with
unsafe permissions, grants nothing and forbids spawning. The launch rights are
stored in the session record, so a session restored after a daemon restart
holds the rights it was launched with, never more than the file allows now. A
session recorded before the rights were stored takes the file as it reads at
its first use. The
table is part of the profile revision, so a change also asks for
`--accept-profile-change` on the next resume.

The package methods that write profile files (`package.create_profile`,
`package.create_preset`, `package.remove_profile`, `package.bind_profile`) are
owner only: a call from inside a session's process tree is refused with
`reason=owner_only`. `plugin profile create <name> --base ... --replace`
keeps the `[rights]` table of the file it replaces, because a profile
definition carries none, and a preset cannot replace a profile that has one
(`package_profile_unusable`). The profile files are still the owner's lever and,
like every file of the same user, within reach of a same-user process that
edits them directly. `plugin profile fold` reads `[rights]` like any other
launch key: inputs whose tables differ cannot share a parent. A profile
without the table has neither key.

## Launch options

A profile may offer a few closed choices a launch picks from, for example the
model, the effort level or a permission mode. Each `[options.<id>]` table has a
label, a default and its choices; a choice adds launch arguments, environment
entries and an optional `min_runtime` floor:

```toml
base = "claude"
args = ["--shared"]

[options.model]
label = "Model"
default = "opus"
choices.opus   = { label = "Opus",   args = ["--model", "opus"] }
choices.sonnet = { label = "Sonnet", args = ["--model", "sonnet"] }
choices.next   = { label = "Next",   args = ["--model", "next"], min_runtime = "2.2.0" }

[options.subagents]
label = "Subagent model"
default = "haiku"
choices.haiku   = { label = "Haiku", env = { CLAUDE_CODE_SUBAGENT_MODEL = "haiku" } }
choices.inherit = { label = "Same as main" }
```

A launch selects one choice per option: `pohunek session new --opt
model=sonnet` (or `agent_options` on `session.new`) names the choices, and
every option it does not name takes its default. The selected choices' args
follow the profile `args` in option-id order (here `subagents` after `model`),
and their env joins the profile `[env]`, so every rule a launch applies to
profile args and env applies to them too (the trusted-checkout arguments, the
integration launch-argument checks, the secret-slot collision check).
`pohunek plugin profile show <name>` lists the options and which choices are
available.

The load rules (`invalid_profile` names the option, choice, env key or argument
index, never a value or label text):

- option and choice ids use the agent-name characters (letters, digits, `.`,
  `_`, `-`, no leading `.` or `-`, no `..`), at most 64 bytes;
- at most 16 options, and 1 to 32 choices per option;
- labels are 1 to 64 bytes after trimming, without hidden or separator
  characters, and `default` names one of the option's choices;
- a choice env key is an upper-case variable name that is not `POHUNEK_*`
  (refused, never stripped), a service-manager variable, a dynamic-loader
  variable (`LD_*`, `DYLD_*`), a variable the launch sets itself (`PATH`,
  `HOME`, `TERM`, `TMPDIR`, `USER`, `LOGNAME`, `SHELL`, `LANG`), the runtime's
  config home variable, a `[launch_env]` name of the runtime, one of the
  profile's `secret_env` slots, a key of its `[env]`, or a credential-style name
  (`*_TOKEN`, `*_KEY`, `*_SECRET`, ...). Two choices of one option may set the
  same key (they are alternatives); choices of different options may not;
- a choice env value and a choice argument must not look like a credential
  literal (vendor token, JWT, PEM block, authorization header, URL password);
- `min_runtime` is a version the runtime's version probe can report.

A choice with `min_runtime` is available only when the runtime's probed version
is at least that floor. A runtime without a version (no version probe, the
host shell, a probe that gave none) makes every floored choice unavailable:
the check fails closed. `session.new` refuses an unavailable choice with
`agent_option_choice_unavailable`; floors are checked when a session is
created, not when it resumes.

A session records the choice of every option it launched with, defaults
included (`agent_options` on `session list` and `session inspect`), and
resumes with exactly those choices. The profile revision covers the selected
choices, not the whole `[options]` table: relabelling, changing a default,
adding a choice or editing a choice the session did not select resumes
without a decision, while editing a selected choice is `agent_profile_changed`
(with `--accept-profile-change` the relaunch keeps the frozen arguments and
takes the choice's current env). Adding an option is a change as well: with
`--accept-profile-change` the relaunch records the new option's default in
`agent_options` and applies that choice's env, but not its arguments: the
relaunch keeps the frozen arguments, and the choice's arguments apply only to
a fresh session. A later change of that default resumes without a decision. A recorded choice the profile no longer
declares fails with `agent_option_choice_missing`, also with the flag: start a
new session instead.

The profile bounds which choices exist, not who may pick them: any client
allowed to start a session of the profile may select its most permissive
choice (a permission mode included). Declare the least-privileged choice as
the default, and leave out a choice you do not want any caller to have.

## Presets

A preset is a profile file that names a parent profile and a selection of its
options, so an old profile name can keep working as a choice of one parent
instead of a full copy of its launch keys:

```toml
display_name = "Claude Sonnet (review)"   # optional
audience = "hidden"                        # optional
[preset]
parent = "claude"
locked = true                              # optional, default false
[preset.options]
model = "sonnet"
effort = "med"
```

A file whose root holds a `[preset]` table is a preset. It may hold only
`[preset]`, `display_name`, `audience` and `recovery_note`; any launch key (`base`, `args`,
`env`, `program`, `secret_env`, `options`, `package`, `digest`, `manifest`,
`resume`, `input_rules`) is `invalid_profile`. `parent` must name a full host
profile file: a bare runtime, a missing file or another preset is refused,
and so is an option or choice the parent does not declare. Presets do not
nest.

A preset launches exactly as its parent with the merged selection: the
parent's defaults, then the preset's choices, then what `session new --opt`
selects. A `locked` preset refuses any selection (`agent_options_locked`) and
shows no options in `host.inspect` or `plugin profile show`; an unlocked one
shows the parent's options with its own choices as defaults. The session's
agent is the preset's name, and `display_name` and `audience` are the preset's
own. A preset carries no package pin: its sessions launch from the parent's,
`plugin profile migrate` refuses a preset (migrate its parent), and a release
step that repins the parent judges the preset's sessions too.

A preset session records every option's choice like any other and resumes
with them, so changing the preset's choices affects new sessions only.
Editing the preset's labels or `locked` resumes without a decision; editing
the parent's selected choice, or pointing the preset at another parent, is a
profile change (`agent_profile_changed`).

Turning an existing full profile into a preset of the same name also changes
its sessions' revision: a preset's revision never equals one frozen from a
full profile, so each session of that name needs one `session resume
--accept-profile-change`. Keep an old profile file until its sessions are
gone, and give a name that live sessions still use to a preset only when none
holds it.

### Folding a profile family

`pohunek plugin profile fold <name> <name>... --into <parent> --dry-run`
proposes such a family from existing profiles and writes nothing. The inputs
must agree on every launch key but `args` and `[env]`, `[rights]` included,
and must not be presets or declare options. An equal `[rights]` table is
carried to the proposed parent, because a preset takes its parent's rights. Each flag group of `args` that differs between them
becomes an option named after the flag, with one choice per variant and
`none` where an input lacks the flag; an `[env]` key whose value differs
becomes an `env-<key>` option. The output is the parent profile text, one
preset text per input that reproduces it, and a check per input (`args equal`,
or `args reordered` when a varying flag stood before a shared one). Env values
never appear: each is a `"<value of KEY from PROFILE>"` placeholder to fill in
by hand, and an argument that looks like a credential refuses the fold.

## Native recovery spec

A native-session launch spec states how an agent CLI resumes one of its own
conversations: the kind of native reference it consumes (`id` or `path`) and
the resume argv. The argv has exactly one reference slot. The daemon runs the argv directly and never invokes
a shell, so a reference containing spaces or shell metacharacters stays one
argument. A `path` reference must still be an absolute path and an `id`
reference must not begin with `-`; both checks run where the reference is
recorded and again when it is used.

Specs of the official runtimes (all `id` references; `claude`, `codex` and
`hermes` come from their official packages, `shell` is built in):

| Base | Resume |
|------|--------|
| `claude` | `--resume <reference>` |
| `codex` | `resume <reference>` |
| `hermes` | `--resume <reference>` |
| `shell` | none |

A profile without a `[resume]` table inherits its base spec. A `[resume]` table
is either `resumable = false` (no native recovery) or a
complete spec; nothing is merged with the base:

```toml
base = "claude"
[resume]
reference_kind = "path"                 # "id" or "path"
args = ["--session", "{reference}"]     # resume argv, required
```

A runtime that declares `[native_reference] strategy = "assigned"` passes a
core-generated reference to the agent at launch, so a profile on that base
inherits the assignment (launch template and existence check) without a `[resume]` table. A profile that restates `[resume]` on such a base is rejected
with `invalid_profile`; `resumable = false` switches recovery off and no
reference is generated. See the sessions concept page for the strategy and its
limits.

`{reference}` must be a whole argv token, appear exactly once per list, and is
never part of a larger string. The daemon rejects, with `invalid_profile` naming
the profile and the field, an unknown `reference_kind`, a missing `reference_kind`
or `args`, an empty list, a list without or with more than one `{reference}`, an
embedded form such as `--session={reference}`, any other brace in a token, an
empty or control-character token, and any
`[resume]` table on a `shell` base. A malformed profile fails before any worker,
session record, or worktree exists. Parse errors report the message and line
only, never profile environment values. The resolved spec is stored in the
session's recovery binding as `native_launch`; recovery uses that frozen
copy even after the profile changes. The binding also records the base runtime's
launch binding (runtime id plus where its definition came from). A profile whose
`base` is a valid runtime id that is not installed fails with
`runtime_not_installed`; a `base` that is not a runtime id fails with
`invalid_profile`. A recovery binding whose runtime is not installed stays in the
store, refuses resume with `runtime_not_installed`, and works again once
the runtime is installed. The exception is a session launched from the built-in
runtime of an official alias this daemon does not compile in (the built-in Codex,
Claude Code or Hermes of an earlier release): it is refused with `runtime_builtin_removed` while no
package serves the alias. Once the official package serves it, the package adopts the session, live or
stopped, and resume runs through it when the session's recovery contract is honored;
otherwise they answer `runtime_served_by_package`. `session stop` and `session rm` still work on such
a session (or one whose recorded kind is a historical label): they release the
worker and the session's worktrees and never launch, resume or write
input, so they need no runtime definition. Removal keeps its fail-closed
supervision rules.

A runtime can also come from an installed runtime package (see
`concept/runtime-package-archive`, "Daemon host"). A session launched from a
package pins its archive digest; resume resolves exactly that digest, verified
again, never the currently selected version, a built-in or another package. A
pinned package whose root is modified or damaged refuses resume with
`runtime_incompatible` and keeps its binding.

## Package-bound profiles

A profile whose `base` is served by an installed runtime package binds that
package explicitly with two more top-level keys, set together or not at all:

```toml
base = "acme"                                   # the runtime id the package serves
package = "acme.runtime"                        # the package id
digest = "sha256:<64 lowercase hex digits>"     # the archive digest to launch from
```

- A profile over the built-in base `shell` has
  neither key; supplying them is `invalid_profile`, as is supplying only one.
- A profile over `codex`, `claude` or `hermes` needs the keys of its official
  package, because the daemon compiles none of them in. While nothing serves the base, a
  profile without them is `runtime_not_installed`, and the hint names the
  catalog install and then `pohunek plugin profile migrate <name>`.
- A profile over a package-served base without the keys is `invalid_profile`.
  Its message names the migration command
  `pohunek plugin profile migrate <name>`, which the daemon applies under the
  package lifecycle authority (`package.bind_profile`), writing the keys for the
  package version selected now with an atomic replace.
- With both keys the profile resolves from exactly that digest, never from the
  registry's current selection. `plugin update`, `plugin select` and a newer
  installed version do not change what the profile launches, while a bare
  runtime name keeps following the selection. `service upgrade` is the one step
  that moves a pin by itself: it repins a profile pinned to an older version of
  the release's official package, and leaves every other pin as it is.
- A stopped session launched from such a profile moves to a strictly newer
  official version of its package on resume only when the profile pins
  that version. The upgrade's repin is such a change, and resume does not count
  it as a profile change.
- A digest that is not installed is `runtime_not_installed`; a digest that
  belongs to another package or runtime, or whose root fails verification, is
  `runtime_incompatible`.
- A profile pin keeps its digest installed: `plugin uninstall` and the removal
  of a modified root are refused (`package_referenced`) while a host profile
  pins the digest, and `package.list`/`package.inspect` report it as
  `referenced`. A profile file that fails the owner-security checks, escapes the
  agents directory or does not parse pins nothing.

The profile revision covers the file text and the resolved launch binding, so a
migration (a changed `digest`) changes the revision and a relay-approved
revision fails with `agent_profile_revision_stale`, while an update of the
package does not touch the digest and leaves the approved revision valid.

Disabling a package stops fresh launches only. `session.new` through a pinned
profile, owner-local or relay-approved, fails with `runtime_not_installed`
because every fresh launch verifies that its package is enabled and its root
intact; a session already pinned to that digest still resumes.
`host.inspect.runtimes` describes a pinned profile from its pinned definition
and reports `available: false` while its package is disabled, uninstalled or
fails verification.
