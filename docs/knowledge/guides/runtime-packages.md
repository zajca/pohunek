---
type: Guide
id: guide/runtime-packages
title: Runtime packages
description: Install, inspect, update, select, disable, and remove runtime packages with pohunek plugin, including the trust model, the consent step, and what disable and uninstall do to sessions.
source_kind: manual
intents: [setup, update, debug, help]
---

# Runtime packages

A runtime package adds an agent runtime (a program the daemon launches inside a
session) to the host. `pohunek plugin` manages the packages installed on the
machine the daemon runs on. See the
[runtime package archive](../concepts/runtime-package-archive.md) for the file
format and the [runtime catalog](../concepts/runtime-catalog.md) for official
trust. The official packages are [Pi](pi-package.md), [Codex](codex-package.md),
[Claude Code](claude-package.md) and [Hermes](hermes-package.md). Every Linux
daemon archive of a release carries them under `runtime/packages/`, with the
signed `runtime/runtime-catalog.json` that authorizes them (see
[Install official packages from a release](#install-official-packages-from-a-release)).
The Codex, Claude Code and Hermes packages serve the reserved `codex`, `claude`
and `hermes` ids only through that catalog. The daemon compiles none of Codex,
Claude Code and Hermes in: `codex`, `claude` and `hermes` are each served by
the official package or by nothing; `shell` is the only built-in runtime. Recovery steps for verification, trust and
profile pin failures are in the
[runtime package recovery runbook](../runbooks/runtime-package-recovery.md).

```bash
pohunek plugin list
pohunek plugin install ./acme-pi-1.0.0.tar.zst --sha256 sha256:<64 hex>
pohunek plugin install ./acme-pi-1.0.0.tar.zst --sha256 sha256:<64 hex> --yes
pohunek plugin inspect acme.pi
pohunek plugin update acme.pi ./acme-pi-1.1.0.tar.zst --sha256 sha256:<64 hex> --yes
pohunek plugin select acme.pi --version 1.0.0
pohunek plugin disable acme.pi --version 1.1.0
pohunek plugin uninstall acme.pi --version 1.1.0 --yes
pohunek plugin doctor
```

Every subcommand accepts `--json`: one envelope on stdout, digests in full.
Tables abbreviate a digest to its first 12 hex characters; that prefix is a
valid `--digest` selector.

## Install official packages from a release

Install from the extracted daemon archive of the release the daemon runs. The
catalog pins every entry to exactly that core version (`core = "=<version>"`),
so a catalog of another release is refused with `package_incompatible` (or
`package_untrusted` when it is older than a catalog the host already accepted):

```bash
cd pohunek-daemon-<version>-<target>
pohunek plugin install runtime/packages/pi.tar.zst --catalog runtime/runtime-catalog.json
pohunek plugin install runtime/packages/pi.tar.zst --catalog runtime/runtime-catalog.json --yes
```

Current releases list the Linux x86_64 and aarch64 glibc and musl targets, and Apple Silicon
(aarch64-apple-darwin). `pohunek doctor` must report the
`catalog_trust_anchor` check as `ok` first. Installing `codex.tar.zst`,
`claude.tar.zst` or `hermes.tar.zst` makes the package the only source of that
runtime (see [Official aliases](#official-aliases)); the Codex and Claude
packages inject their hooks into every launch, so they need no hook install (a
Codex package before 1.11.0 or a Claude package before 2.4.0 still installs its
hooks with `pohunek integration install --agent codex` or `--agent claude`).
Install the Hermes operator plugin as the
[Hermes operator](hermes-operator.md) guide describes.
`--no-enable` stages a package until `plugin enable`. `docs/install.md` has the complete procedure.
A `pohunek service upgrade` runs this install for the release's packages it needs
and pins the host profiles to them, so the manual install is the fallback for a
host that upgrades without that step.

## Runtime features

`runtime_api` stays the major number of the descriptor contract. A capability
added to the core within a major number is a named runtime feature, with an id
shaped `<name>-v<N>` such as `input-readiness-v2`. A descriptor that uses a
feature lists it in a top-level `requires` array, before the first table:

```toml
runtime_api = 1
requires = ["input-readiness-v2"]
```

`requires` needs core 0.38 or later: an older core does not know the key and
faults the package as `descriptor_invalid`. It holds at most 16 unique feature
ids. The core checks it before the
rest of the descriptor:

- An id this core does not implement is refused with
  `runtime_feature_unsupported`. The daemon log names the feature and the
  core's version; the wire message is fixed text, like every other
  package error. The refusal wins over `descriptor_invalid` for a key only
  that feature's core understands. An installed package that fails this check at
  load is left out and faulted as `descriptor_invalid`; other packages and
  built-ins still load.
- A descriptor key, or a compiled parser or handler id, that belongs to a
  feature is accepted only when `requires` lists that feature. Using it
  without the entry is refused with `runtime_feature_unsupported`, and the
  log names the key path.
- A `requires` entry the descriptor does not use is accepted.
- An entry that is not a feature id, a repeated entry or more than 16 entries
  is `descriptor_invalid`.

The features this core implements:

| Feature | Since | Gated descriptor key or value |
|---|---|---|
| `config-home-subdir-v1` | 0.38.0 | `[config_home] subdir` |
| `version-probe-revision-v1` | 0.38.0 | `version_probe.parser = "semver-revision-line-v1"` |
| `launch-env-v1` | 0.38.0 | `[launch_env]` |
| `transcripts-data-root-v1` | 0.38.0 | `[transcripts] root_env`, `root_home`, `max_depth`; `parser = "muse-session-v1"`; `[native_reference.existence] dir_name` |
| `integration-muse-hook-v1` | 0.38.0 | `integration.handler = "muse-hook-v1"` |
| `package-commands-v1` | 0.38.0 | `[commands.<name>]` |
| `input-refuse-while-blocked-v1` | 0.39.0 | `[input] refuse_while_blocked` |
| `transcripts-head-paths-v1` | 0.39.0 | `[transcripts] id_path`, `cwd_path` |
| `naming-launch-args-v1` | 0.39.0 | `[naming]` |
| `placement-v1` | 0.40.0 | `[placement]` |
| `checkout-trust-args-v1` | 0.40.0 | `[runtime] trusted_checkout_args`, `trusted_checkout_paths` |
| `integration-cline-hook-v1` | 0.40.0 | `integration.handler = "cline-hook-v1"` |
| `program-status-gate-v1` | 0.41.0 | detection manifest `[program_status] authority_from` and a rule with `below_authority = true` (no descriptor key; the package lists it so an older core refuses it) |
| `program-status-staleness-v1` | 0.43.0 | detection manifest `[program_status] stale_after_ms` (no descriptor key; the package lists it so an older core refuses it) |
| `package-context-v1` | 0.41.0 | `[context]` |
| `version-probe-open-range-v1` | 0.42.0 | `version_probe` with `min` and no `below` |
| `detect-composer-absent-v1` | 0.42.0 | detection manifest rule matcher `composer_absent` (no descriptor key; enforced against the manifest the descriptor names) |
| `agent-skill-v1` | 0.42.0 | `[agent_skill]` |
| `prompt-arg-dash-paste-v1` | 0.44.0 | `[runtime] prompt_arg` (no new key; a package that needs the dash rule below before it sets `prompt_arg = true` lists the feature so an older core refuses it) |
| `prompt-arg-word-paste-v1` | 0.44.0 | `[runtime] prompt_arg` (no new key; a package that needs the bare-word rule below before it sets `prompt_arg = true` lists the feature so an older core refuses it) |
| `package-setup-v1` | 0.45.0 | `[setup.<name>]` (see [Declaring package setup entries](#declaring-package-setup-entries)) |
| `transcripts-cline-session-v1` | 0.45.0 | `[transcripts] parser = "cline-session-v1"` (see [Cline session manifests](#cline-session-manifests)) |
| `integration-claude-launch-hook-v1` | 0.46.0 | `integration.handler = "claude-launch-hook-v1"` |
| `integration-codex-launch-hook-v1` | 0.46.0 | `integration.handler = "codex-launch-hook-v1"` |
| `integration-pi-launch-hook-v1` | 0.46.0 | `integration.handler = "pi-launch-hook-v1"` |
| `placement-owned-helper-v1` | 0.46.0 | `[placement] owned_helpers` |
| `assigned-reference-prefix-v1` | 0.46.0 | `[native_reference] assigned_prefix` |
| `version-probe-prerelease-v1` | 0.46.0 | `version_probe.parser = "semver-prerelease-line-v1"` |
| `detect-skip-state-v1` | 0.47.0 | detection manifest rule key `skip_state_update` (no descriptor key; enforced against the manifest the descriptor names) |
| `version-probe-deny-list-v1` | 0.48.0 | `version_probe` with `deny` (see [Version probe](#version-probe)) |
| `transfer-v1` | 0.50.0 | `[transfer]` (see [Session transfer](#session-transfer)) |
| `sandbox-recipe-v1` | 0.51.0 | `[sandbox]` (see [Sandbox recipe](#sandbox-recipe)) |

The core owns an append-only table of its features. A row is never removed or
renamed, because a published descriptor may require it; the table equals a
snapshot file that a test compares. Which core version first has a feature is
not part of the refusal, because an older core cannot know it.

The descriptor key set is snapshot-guarded the same way. A daemon test
(`host::descriptor_keys`, test-only) drives every descriptor and
detection-manifest `Raw*` type through a recording deserializer and
compares the derived key paths, value shapes, enum variants and
requiredness with `crates/daemon/src/agent/host/fixtures/descriptor-keys.txt`.
Three descriptor paths accept validated strings rather than serde enums,
so no drive can see their domains: `integration.handler` (the handlers
the compiled hook schemas drive), `transcripts.parser` (every compiled
`TranscriptParser`) and `runtime.version_probe.parser` (the four compiled
semver parsers). The guard feeds one `variant:<id>` identity per
compiled id into the derived set, so a new id without a `Value` gate and
its row, or a removed id, is red under the same C1/C2/C5 rules as a serde
enum variant. Only the six ungated ids that predate the guard
(`BASELINE_VARIANT_IDS` in `descriptor_keys.rs`: `hermes-hook-v1`,
`codex-hook-v1`, `claude-hook-v1`, `jsonl-head-v1`, `semver-v1` and
`semver-line-v1`) may name `baseline` after the landing marker; a new
compiled id needs a `Value` gate and a feature row.
Requiredness is decided inside the recorder by withhold drives, not by
fixture files, and the manifest gate recursion is cut by struct name.
The snapshot is append-only like the feature table: an identity exists
once, no row is removed, a status relaxation appends a justified flip
row, and an optional key made required at the serde level is always
red, because `FEATURE_REQUIRED_KEYS` never changes a key's serde status.
A brand-new required key needs a newly gated optional parent table: the
parent row must be the first row at its path (any earlier row — a landing
row re-stated after the block, a new shape identity on a landing path,
or an earlier post-landing row — means the table already exists), an
array of tables counts as the parent of its item keys, and the parent
table must be appended in the same change (decided against the merge
base, below), so a table an earlier change appended cannot pose as the
new parent. The three snapshots (`features.txt`, `floor-rules.txt`,
`descriptor-keys.txt`) are also append-only against the merge base:
`cargo xtask snapshot-append-only` in the `docs` CI job requires the
body of each file — the raw lines from the first data line to the last
non-empty line — to be exactly the merge-base body, so editing a
row together with its source, moving a landing row, or inserting above
one fails even though the in-tree guards compare the edited tree. The
same check decides C6 against the merge base: every appended required
row needs an optional ancestor row appended in the same change, of the
same kind and origin, at a path the merge base holds no row for. The same check also judges the `since` of every `features.txt` row a
change appends (#2851): it must be strictly greater than the highest
released `v*` tag — every `v<semver>` tag in the local repository counts,
including a maintenance tag that is not on `main`, because `since` is
floor data the plugin index derives admission floors from. With no `v*`
tag present the check refuses the invocation rather than passing open;
the CI step that runs it fetches tags explicitly. The
guard is a compile-time/test-time schema snapshot in the style of the
feature table; it never refuses a published descriptor at load.

### Choosing the core floor of an index entry

An index entry's `core` range runs from its lower bound to the next
major, never to the next minor, and carries no "last proved core" cap
beyond that (see
[Plugin repositories](plugin-repositories.md#compatibility-declaration));
its lower bound is the oldest core the package is proved to load and run
on, so a published package stays installable on later core releases of
the same major until a plugin release is required by an API, schema or
protocol change.
Choose that floor as the highest of three facts, never from the core the
package happened to be built with:

- the `since` version of every runtime feature in the descriptor's
  `requires` (the table above) and of every feature its detection manifest
  needs;
- the first core whose supported `runtime_api` generation accepts the
  descriptor's `runtime_api`;
- the first core whose descriptor schema parses this descriptor: a key or
  table the descriptor omits may be required by an older core's schema
  (the `[fork]` table is required by cores 0.40.x and optional from
  0.41.0). A floor below that core admits an entry whose descriptor the
  host faults as `descriptor_invalid`.

`built_with` in an entry's `[source]` table names the core tag the archive
was rebuilt and attested with at admission; for a runtime entry it records
provenance, not support, and copying it as the floor excludes older cores
that load the package fine, so those hosts silently resolve the older
entry. Name the floor from the three facts above and keep `built_with`
only as the admission rebuild tag. A context entry is the exception: it
has no descriptor whose facts could set a floor, and its bundle is
markdown content written for one core minor, so its `built_with` states
which core the content describes (below).

Admission proves the floor from the archive: the `core-floor` stage of
`index check-entry` (in `crates/xtask/src/plugin_index/admit.rs`) verifies
the archive against the entry's digest, reads the descriptor and its
detection manifest as raw TOML, and computes the floor as the highest of
the first index core, the `since` of every feature in `requires`, the
first core accepting the descriptor's `runtime_api`, and every row of
`crates/daemon/src/agent/host/fixtures/floor-rules.txt` whose condition the
descriptor or manifest meets. An entry whose range admits a core below
that computed floor is refused with `predicate=core-floor`; a floor above
the computed one passes and prints both bounds, so the gap is visible
instead of silent. A range with no lower bound at all (`<1.0`, `0.*`) is
refused before that comparison with `predicate=core-lower-bound`, the
same first-index-core guard the `core-range` stage applies, so the stage
never compares a computed floor against a bound the range does not state.
Because the snapshot spells each schema shape without emulating an older
loader, the `[fork]` case is also proven against the v0.40.0 definition
loader from an extracted `v0.40.0` tree: it refuses the descriptor without
the table and accepts the 0.40-shaped one. The check is the necessary conditions recorded as data,
not the floor core's loader: semantic validation changes between cores
(template bounds, value ranges, cross-field rules) are not emulated, and
the pinned core's prove step stays the only real loader that runs.

A context entry has no runtime descriptor and its archive is not opened by
the stage. Its content floor is the higher of the first core that reads
schema 2 (0.42.0) and the minor of its `[source] built_with`: the signed
`core` range is `>=M.m.0, <(M+1).0.0` for `built_with = vM.m.p`, so the
range states which core the bundle's content describes and reaches to
the next major and no further. The stage refuses, under the same
`core-floor` predicate, a context entry whose package version's
major.minor differs from `built_with`'s and a range that admits
`(M+1).0.0`. Selection is unchanged (the highest admitted entry a host
supports), so every host gets the bundle built for its core minor or the
nearest older one, and a host older than every build gets none. The
`built_with` of a runtime entry still sets nothing.

### Compatibility report

`pohunek plugin compat [--json]` asks the local daemon what its core accepts
from a runtime package, so you can check a package against this host before an
install. It prints the core version (the daemon's `daemon_version`, the same
string `pohunekd --version` prints), the protocol version negotiated for the
connection, the `runtime_api` generation the core accepts and every feature id
of the table above, in the core's registry order. With `--json` the document
is `{core_version, protocol_version, runtime_api, features}`. Compare it with
the package's `runtime_api` and `requires`: a package whose `runtime_api` the
core does not accept, or whose `requires` names a feature the report does not
list, is refused at install.

The same two fields, `runtime_api` and `runtime_features`, are part of every
`host.inspect` answer, also one made with `skip_runtime_probes`, so a client
can read them without the command. A daemon that predates them omits both.
The command then fails with `plugin_compat_unsupported` (exit 1) instead of
printing an empty feature list: absent means unknown, not "supports nothing".
The command runs against the local daemon only; `--host` is rejected.

## Agent skill location

A runtime whose agent reads user-level skills declares where, in an optional
`[agent_skill]` table, behind the runtime feature `agent-skill-v1`:

```toml
requires = ["agent-skill-v1"]

[agent_skill]
root = "config_home"   # closed set: "config_home" | "user_home"
dir  = "skills"        # relative path of plain components
```

`root = "config_home"` is the runtime's `[config_home]` (the table is required
with it) and `dir` is a plain relative path whose last component is `skills`.
`root = "user_home"` is the user's home directory and accepts only
`dir = ".agents/skills"`, a location every home and profile of the agent
shares. The descriptor only names the location: core owns the content, the
file layout (`<root>/<dir>/pohunek/SKILL.md` and the ownership marker
`.pohunek-managed` beside it), the modes and every write, which
`pohunek integration install --skill` performs for the homes it selects. The
Claude package declares `config_home` and `skills`, the Codex package
`user_home` and `.agents/skills`; a runtime without the table, or without a daemon-run hook handler such as Pi,
answers `integration_agent_skill_unsupported` to `--skill`. The official packages that
declare it are Claude 2.1.0 and Codex 1.9.0, which reach a host with the
release that ships the feature.

The lifecycle is marker-owned. `integration install --skill` creates the skill
or refreshes a `stale` one (marker and file agree, another Pohunek version
wrote them); a `modified` skill (edited since,
`integration_agent_skill_modified`), a `foreign` one (no valid marker,
`integration_agent_skill_foreign`) and an `unsafe` path (a link or a group- or
world-writable directory, `integration_agent_skill_unsafe`) are left as found
and make the command exit non-zero while the hooks are installed. A plain
`integration uninstall` removes the hooks and a marked skill; `uninstall
--skill` removes only the skill, and is also how a `modified` skill is reset
(then install it again). A skill in the shared Codex location survives the
removal of one profile (`kept_shared`) and goes with the bare runtime or
`--all-profiles`. `integration status` reports `skill` per home without
changing the hook state. A removal that fails on an owned skill is an error,
never reported as foreign.

## Session placement

A session's agent must run only in its worker generation's own process tree,
never in a shared host daemon that outlives the session. A runtime declares how
it keeps that true with `[placement]` (`requires = ["placement-v1"]`):

```toml
requires = ["placement-v1"]

[placement]
mode = "in_process"
keep_local_args = ["--no-daemon"]
```

`mode` is required and is `in_process`; `owned_server` is refused
(`descriptor_invalid`) until the core has a backend for it. An `in_process`
runtime declares at most one of:

- `keep_local_args`: 1 to 8 literal tokens, validated like `[runtime] args`
  (no `{session_name}` placeholder). The core adds them on every create and resume
  launch after the contributor's arguments and before `[naming]`'s,
  skips them when the frozen arguments already hold all of them, and never
  freezes them into the resume snapshot, so a session created before the
  descriptor gained them is covered on its next resume.
- `keep_local_handler = true`: the runtime's compiled `[integration] handler`
  contributes the launch input that keeps the agent local (Codex's
  `codex-hook-v1` adds `--no-daemon`, Cline's `cline-hook-v1` sets
  `CLINE_SANDBOX=1` and `CLINE_SANDBOX_DATA_DIR`). A descriptor whose handler contributes
  none is `descriptor_invalid`.
- neither: the agent has no daemon to keep out (Claude Code, Pi, Hermes).

`owned_helpers` declares helper processes the agent starts that leave the PTY's
POSIX session on their own, behind the feature `placement-owned-helper-v1`:

```toml
requires = ["placement-v1", "placement-owned-helper-v1"]

[placement]
mode = "in_process"
owned_helpers = [{ executable = "opencode-pty", argv1 = "daemon" }]
```

The list holds 1 to 4 entries, each the exact file name of the program the
runtime starts (`[A-Za-z0-9._-]`, 1 to 64 bytes, not `.` or `..`) and the
exact argument that program receives at `argv[1]` (1 to 256 bytes without
control characters, not a pattern and not a prefix). The worker matches a
process only when the kernel started it as that program — the file name of its
`argv[0]` or its kernel task name — and put that argument at `argv[1]`. A
helper the runtime runs through an interpreter shows
`[interpreter, script, argument, ...]`, so its `argv[1]` is the script: the
declaration never matches it, the process stays reported, and the descriptor
has to declare the program that actually runs. A descriptor that
repeats an entry is `descriptor_invalid`, as is the key without its feature's
entry in `requires` (`runtime_feature_unsupported`).

A descriptor that lists `placement-v1` must declare the table; a descriptor
that does not list the feature is unaffected, and a `[placement]` table without
the feature is `runtime_feature_unsupported`.

The worker checks a runtime that declares `[placement]`: a process of the
generation that left the PTY's POSIX session and is named for the provider or
listens is reported as `placement_escape` in `session inspect` and
`pohunek doctor`. The check kills nothing. A declared `owned_helpers` entry is
not reported while its parent chain still reaches the PTY's session, and
neither is a process below it; a helper whose owner ended is reparented away
from the generation and is then reported. Every other process of the
generation is judged as before, and the check re-reads the start identity of the
candidate, the matched helper and the process that anchored the chain in the
session, so a reused process id never excuses a process. The
report is `unobservable`, never
clean, when the host withholds the PTY child's session or the process table, when
the parent chain of a marked process cannot be read, or
when a process that carries the generation's marker cannot be classified (its
listening sockets cannot be read); a process whose facts the host withholds
cannot be attributed to the generation and is skipped.

## Config home

A runtime that keeps its settings, hook registration or conversations in a
directory of its own declares it in an optional `[config_home]` table, separate
from `[integration]` because the home concerns every runtime:

```toml
[config_home]
env = "ACME_HOME"          # variable the agent reads to relocate its home
default = ".config/acme"   # directory below the user's home used otherwise
```

`env` is an upper-case variable name outside the reserved `POHUNEK_` namespace;
`default` is a relative path of plain components (no `..`, no absolute path, no
glob or shell character, bounded in length and depth). Both keys are required
and unknown keys are refused (`descriptor_invalid`) before anything is recorded.
The daemon resolves the home the way a launch does (the variable from the
environment the launched agent sees, a host profile's `[env]` overriding the
daemon's base environment, else the default below that environment's `HOME`) and
never expands a `~`. A runtime that names a daemon-run integration handler
needs the table, or `integration install` answers `agent_config_home_undeclared`
for it. A runtime without an integration (Pi) may omit it; Pi keeps declaring
its conversation root under `[native_reference.existence]`. A launch handler
that never reads the home makes the table informational: a missing or
symlinked home is not a setup gap, and a `~` path for the variable does not
refuse the launch.

A runtime whose variable holds a parent of its home declares `subdir`
(`requires = ["config-home-subdir-v1"]`): with `env = "XDG_CONFIG_HOME"`,
`subdir = "muse"` and `default = ".config/muse"` the home is
`$XDG_CONFIG_HOME/muse` while the variable is set and `~/.config/muse`
otherwise. `subdir` joins the variable's value only; `default` stays the
complete path. A relative or non-UTF-8 value is an error and never falls back
to `default`, unlike the XDG specification. Two runtimes are ambiguous owners of
a home by its resolved path, so the same variable with different `subdir` values
is not.

## Generated session references

A runtime that accepts a caller-chosen session id resumes through
`[native_reference] strategy = "assigned"`: core generates the reference before
the launch and passes it through the declared `launch_args`. An agent that only
accepts its own id shape needs the generated value to start with its own
literal, which `assigned_prefix` declares (`requires =
["assigned-reference-prefix-v1"]`):

```toml
requires = ["assigned-reference-prefix-v1"]

[native_reference]
strategy = "assigned"
assigned_prefix = "ses_"          # 1 to 8 bytes of [a-z_]
launch_args = ["--session-id", "{reference}"]

[native_reference.existence]
check = "none"                   # an agent without a per-session file
```

Core generates `<prefix><hyphenated uuid>`, for example
`ses_0199d0a2-7f3a-7c1e-9b02-1c2d3e4f5a6b`, stores the whole value, and passes
it as one argv token on create and on resume. An empty prefix, one longer than
eight bytes or one with a byte outside `[a-z_]` is `descriptor_invalid`, as is
the key next to a strategy that generates nothing (`hook`, `none`); without the
feature in `requires` it is `runtime_feature_unsupported`. `check = "none"`
skips verification before a resume, so a conversation the agent dropped is
relaunched as a fresh one under the same id: degraded, and never destructive.

## Launch environment
A descriptor sets flag environment variables for its launches and its
version probe with `[launch_env]` (`requires = ["launch-env-v1"]`):

```toml
requires = ["launch-env-v1"]

[launch_env]
ACME_NO_AUTO_UPDATE = "1"        # in a runtime with id `acme`; stops a self-updating launcher
```

Use it for behaviour flags the agent reads at start. At most 16 entries; a value
is exactly `0`, `1`, `true` or `false`, never expanded (widening the set needs a
new feature id). A name must start with the runtime's own
namespace: the `runtime.id` in upper case with `-` and `.` as `_`, then `_`
(`muse` gives `MUSE_`, so `MUSE_NO_AUTO_UPDATE`), with something after it. The
core allowlist outside the namespace is empty. A runtime whose namespace
collides with a variable family of the loader or the owner's tools (`SSH_`,
`AWS_`, `GIT_`, `HTTPS_`, `NO_`, `XDG_`, `POHUNEK_`, interpreter, package-manager,
privilege and network tools such as `BASH_`, `NODE_`, `PYTHON`, `SUDO_` and
`CURL_`, and the rest listed in `docs/public-api.md`) has no usable table. Inside the namespace, service-manager
variables, the variable the descriptor reads its config home from, secret-shaped
names (a `KEY`, `KEYS`, `TOKEN`, `TOKENS`, `SECRET`, `SECRETS`, `PASSWORD`, `PASSWD`,
`PASSPHRASE`, `PASSPHRASES`, `CREDENTIAL`, `CREDENTIALS` or `AUTH` word in any
position) and location, identity or code-shaped names (any `_`-separated word after the
namespace in the list in `docs/public-api.md`: `PATH`, `DIR`, `HOME`, `ROOT`,
`FILE`, `URL`, `HOST`, `PROXY`, `CMD`, `BIN`, `OPTS`, `ARGS`, `FLAGS`, `EXEC`,
`SHELL`, `EDITOR`, `HOOK`, `PLUGIN`, `LIB`, `PRELOAD`, `CERT`, `CA`, `KEYRING`,
`CONFIG`, `ID`, ...; a second layer behind the value rule, not a complete
vocabulary) are
refused at install (`descriptor_invalid`). A host profile's `[env]` entry of the same name overrides a declared
pair on a launch. A program the user starts by hand inside a shell session
gets no descriptor environment, so it keeps its own defaults.

## Session name arguments

A runtime whose agent takes a session name on its command line hands it the
pohunek session name with `[naming] launch_args` (`requires =
["naming-launch-args-v1"]`):

```toml
requires = ["naming-launch-args-v1"]

[naming]
launch_args = ["--name={session_name}"]
```

The table holds 1 to 8 tokens. Exactly one token holds the `{session_name}`
placeholder, in one of two shapes:

- Joined: it ends a `-<flag>=` token (`--name={session_name}`). The name is
  joined into that one element, so a name that starts with a dash is never
  parsed as an option.
- Pair: it is the whole token directly after a flag token
  (`["--name", "{session_name}"]`, the flag matching `^--?[A-Za-z0-9][A-Za-z0-9-]*$`),
  for an agent that reads the flag's value from the next element only. The name
  is a separate element there, so core omits the whole group for a name that
  starts with `-` and logs a WARN with the session id (never the name); the
  agent never sees a name it could read as an option, and the detector's launch
  name is unset for that launch.

A bare placeholder as the first token or after `--`, `-`, a joined flag or a
non-flag token, text after the placeholder, a second placeholder, `{reference}`
and any other brace are `descriptor_invalid`, as is the placeholder in
`runtime.args` or the resume template. The diagnostic never reflects a
token.

A package that declares the pair form must show, for the lock minimum and the
locked release, that the flag consumes the next element whatever it holds, that
no argument scan outside the parser matches a value that does not start with a
dash, that the flag exists at the lock minimum (the version probe enforces the
minimum on create and resume), where the agent persists or shows the name,
and that its detection manifest holds with a marker-like name wherever the name
is drawn. [Pi package](pi-package.md#session-name) records this for Pi.

The arguments are rendered at every launch from the name that launch uses and
are never frozen into the resume snapshot: a new session uses its `name` and
resume the name the session has now (a `session.rename` since the last launch
shows). They follow the frozen
arguments and the runtime contributor's arguments, and precede the native
reference arguments and the prompt argument. A session without a name, or with a
stored name that fails the session-name rule, launches without the group. A
host-profile launch gets the group too, so a profile must not pass the same flag.

The daemon keeps the name each launch handed the agent. An agent that echoes it
as its whole terminal title (or a title that starts with that name followed by `-`, as an
agent does for a colliding name) reports no state through that title, so the title region is
withheld from manifest evaluation; screen regions are never filtered, and
`session.detection` previews keep the raw title. A rename does not relaunch the
agent, so the kept name changes at the next resume.

The table joins the digest of a built-in descriptor, so the package that adopts
it changes its digest. A session pinned to the earlier digest resumes
without the name until it is adopted. A core older than 0.39 refuses the
descriptor with `runtime_feature_unsupported` (0.38) or `descriptor_invalid`
(0.37).

## First prompt delivery

With `[runtime] prompt_arg = true`, the first prompt of `session.new` is
appended to the launch arguments as the last argv element, unless the prompt
starts with `-` or is a single bare word: non-empty and made only of ASCII
letters, digits, `-`, `_`, `.` and `:`. Such a prompt is never put in the
argv. The core launches the agent without it and pastes it after readiness,
the same way it delivers the first prompt of a runtime with
`prompt_arg = false`, so an agent that parses options after positionals
cannot read it as a flag, and one that dispatches a trailing bare word
cannot run it as a subcommand (for example codex `logout`). Every other
text keeps its argv delivery; a composer-special word such as `/compact`,
`!make` or `@file` stays in the argv because it holds a character outside
the set. A session launched through a profile always pastes its first
prompt.

A package that sets `prompt_arg = true` and relies on these rules lists
`prompt-arg-dash-paste-v1` and `prompt-arg-word-paste-v1` in its top-level `requires` array,
so a core without the rules refuses
the package instead of passing a dash prompt as a flag or a bare word as a
subcommand. A package that does not
list them still gets the rules on this core.

The pasted prompt is written once the runtime shows readiness (see
[Declaring input readiness](#declaring-input-readiness)). Under the default
`bracketed_paste` readiness, a silent agent gets the prompt when the startup
grace ends, whether or not it reads input yet. For a client that sends
`extended_input_ready_wait` (the current CLI and SDK) the non-strict wait
lasts up to the longer of the host grace and the runtime's `[input]`
`startup_grace_ms`, and a client without it keeps the compat bound
(500 ms). So a runtime with `prompt_arg = true` declares a strict readiness
rule (`[input] ready = "screen_idle"` or `"manifest_idle"`), under which
`session.new` fails with `session_input_not_ready` and rolls back when
readiness does not show. The exception is the kept blocked case: a strict
readiness timeout while the agent reads `blocked` keeps the session of a
hook-handshake runtime declaring the native existence check, succeeds with
`prompt_delivered: false` and a pending initial input, and delivers the
prompt once the operator answers and readiness shows.

## Trusted checkout arguments

A runtime that loads project configuration (hooks, rules, plugin settings) from
the checkout it starts in can ask for an argument that trusts that checkout only
when the checkout is the operator's own (`requires =
["checkout-trust-args-v1"]`):

```toml
requires = ["checkout-trust-args-v1"]

[runtime]
trusted_checkout_args = ["--trust-workspace"]
trusted_checkout_paths = [".muse", ".agents"]
```

`trusted_checkout_args` holds 1 to 8 literal tokens (no `{session_name}`
placeholder). `trusted_checkout_paths` is required with it and names what the
runtime loads once it trusts a checkout: 1 to 16 paths, each relative to the
checkout root, `/`-separated and normalized (no empty, `.`, `..` or `.git`
component, no leading or trailing `/`, backslash, colon or control character,
at most 256 bytes), none equal to or inside another (per component, ignoring
ASCII letter case). Either key without the other, or a violation, is
`descriptor_invalid`.

At every create and resume the daemon appends the arguments to the root
arguments (after the frozen, contributor and `[naming]` arguments, before the
native reference and prompt arguments) only when all of these hold; any error,
timeout, ambiguity or missing fact means they are not appended:

0. A resume evaluates the directory and project the session was created in
   (recorded once at create, store schema 16, never refreshed by a
   cwd change or a resume), not its current ones, and only when the relaunch directory
   is byte-equal to the create-time directory. A session that moved (OSC 7, the focus
   process) or one stored before schema 16 relaunches without the arguments and logs
   one `checkout_trust.failed` warning.
1. The project record's `origin_url` is exactly `https://github.com/<owner>/<repo>[.git]`
   or `git@github.com:<owner>/<repo>[.git]` (scheme, host and owner compared without
   regard to letter case, a `.git` suffix stripped), that lower-cased `owner/repo` is
   listed in the host's `[checkout_trust] trusted_repositories` (`service.toml`; an
   absent or empty list trusts no repository), and the launch directory holds a `.git`
   entry.
2. The daemon fetches `HEAD` of `https://github.com/<owner>/<repo>.git` (one commit,
   trees only, every object verified) into a private bare repository it creates for the
   evaluation below the worker state root (never in a directory a session can write) and
   removes it when the evaluation ends; daemon start removes any such repository a daemon
   that stopped during a stalled evaluation left behind. The fetch uses https only, no configuration, no credential helper and no
   redirect, so only a public repository can be trusted, and a host that cannot reach
   GitHub (or needs a proxy variable the daemon does not pass) trusts nothing.
3. For each declared path, the files on disk are exactly the blobs that commit's tree
   holds there, compared by object id of the file contents (hashed without filters in
   the private repository), with the same executable bits. A symbolic link, a
   submodule, a special file, a nested `.git` entry, an untracked or ignored file, a
   non-directory ancestor, more than 2048 files, a tree entry that differs from a path
   component only by ASCII letter case, an entry on disk that differs from a declared
   component only by letter case (Unicode case folding included, for example `.muſe` next
   to `.muse`), or a declared path that the file system opens under another spelling (case
   or normalization folding, for example NFD on APFS) refuses.

No git command runs against the checkout: its refs, index, objects and configuration
are never read, so a process that can write the checkout's git directory cannot forge
the answer or make the daemon run a program. A working-tree file that differs from the
committed bytes (for example through `core.autocrlf` or a content filter) is not
trusted. The files can change between the evaluation and the moment the runtime reads
them, so the guarantee holds for a launch whose agent (or another session in the same
checkout) is not writing the declared paths at that moment; it is not a defence against
a process that can write them concurrently.

All git commands of one evaluation share one 30 second deadline, each also bounded to
10 seconds and a fixed output size, and run with a cleared environment, no user or
system configuration, no hooks, no pager, no lazy fetch and literal pathspecs. The
evaluation runs again at every launch, so a resume after a declared path changed
launches without the arguments, and again with them once the path matches again. The
arguments are never frozen into the resume snapshot. A failure (an unreachable remote,
an unreadable path, the deadline) logs one `checkout_trust.failed` warning naming the
checkout and the reason, never a URL, and launches without the arguments. A run of
fixed arguments equal to the `trusted_checkout_args`, in the descriptor's `args` or a host
profile's `args`, is dropped from a create or resume command, so only the predicate
adds them and a session whose frozen arguments hold them does not carry them into an
untrusted checkout. The launch directory is opened once and every component below it is
opened relative to its parent directory without following a symbolic link, so a declared
directory or file that is replaced by a link, or by another kind of file, while the
evaluation runs refuses instead of redirecting a read. Each declared file is checked on
the opened descriptor (a regular file of at most 4 MiB) and read through that descriptor
up to the bound, so a file that grows after the check refuses without being read further;
all declared files together may hold at most 64 MiB. The contents of every file are
hashed by one git process. A larger file, a special file or a symbolic link refuses.
A launch stops waiting for an evaluation that has not finished at the 30 second deadline, for
example one stalled in a file system call on a hung mount: it logs one
`checkout_trust.failed` warning and launches without the arguments.
While that evaluation is still blocked, a launch in the same directory is withheld at once with a
`checkout_trust.failed` warning naming the stalled evaluation.

The keys join the digest of a built-in descriptor only while declared. A core
older than 0.40 refuses the descriptor with `runtime_feature_unsupported`.

## Transcripts

A runtime whose agent writes JSON Lines conversation transcripts below its
config home may declare them in an optional `[transcripts]` table, so external
observation (`POHUNEK_OBSERVE_EXTERNAL_AGENTS=1`) can enrich agents started
outside pohunek:

```toml
[transcripts]
parser = "jsonl-head-v1"   # compiled parser core provides
dir = "sessions"           # transcript tree below [config_home]
```

`parser` names a parser compiled into core: `jsonl-head-v1`, `muse-session-v1` or
`cline-session-v1` (both below). It
reads at most the first 32 records (64 KiB) of each `*.jsonl` file (a line that
is not JSON, invalid UTF-8 included, is skipped and never fails the file) and takes the
first `session_id`, `sessionId`, `conversation_id` or `conversationId` (in that
order within the first record that has one), `transcript_path` or
`transcriptPath`, and an absolute `cwd`, `working_directory` or
`workingDirectory`. `dir` is a relative path of plain components (no `..`, no
`.`, no empty segment, no absolute path, no glob or shell character, at most
128 bytes and 8 components). The table requires `[config_home]`; an unknown
parser id, an unsafe `dir`, a missing key, an unknown key or a table without
`[config_home]` is refused (`descriptor_invalid`) before anything is recorded.
A runtime without the table (Pi) is served as usual; its config home
contributes no transcript root. When the transcript trees of two different
runtimes are the same directory or one lies inside the other (a shared config
home with the same or a nested `dir`, or a symlink into another runtime's
tree), the observer attributes both trees to neither and logs a warning
`external.transcript_roots.ambiguous` with code `transcripts_ambiguous_owner`
for each home; the other roots stay watched. The official `codex` package
declares `sessions` and the official `claude` package declares `projects`.

### Nested ids in the first line

`jsonl-head-v1` reads the session id and the working directory from top-level
keys. A transcript whose first line wraps them (Codex rollouts start with
`{"timestamp", "type", "payload": {"id", "cwd", ...}}`) names the key paths
(runtime feature `transcripts-head-paths-v1`, listed in `requires`):

```toml
requires = ["transcripts-head-paths-v1"]

[transcripts]
parser = "jsonl-head-v1"
dir = "sessions"
id_path = ["payload", "id"]      # native session id, a string
cwd_path = ["payload", "cwd"]    # absolute working directory, a string
```

Each path is a list of one to three object keys of at most 32 bytes made of
`A-Z`, `a-z`, `0-9` and `_`; there is no separator, index, wildcard or
expression. Either key may be given alone, and both need `parser =
"jsonl-head-v1"`. The paths apply to the first line of the file only, and only
when it parses as JSON: later records carry ids of their own. A top-level key
of any record wins over the value at a path, and a path value that
is not a string (or, for `cwd_path`, not an absolute path) is ignored. An empty
list, a longer list, an unsafe key, a non-list value or a parser other than
`jsonl-head-v1` is refused (`descriptor_invalid`); a path without the feature in
`requires` is refused with `runtime_feature_unsupported`, and an older core
refuses the package the same way instead of ignoring the keys.

### Transcripts outside the config home

An agent that keeps its session logs elsewhere, under `XDG_DATA_HOME` for
instance, names the root itself (runtime feature `transcripts-data-root-v1`,
listed in `requires`) and bounds the walk of a deep tree:

```toml
requires = ["transcripts-data-root-v1"]

[transcripts]
parser = "muse-session-v1"
root_env = "XDG_DATA_HOME"   # variable that relocates the root
root_home = ".local/share"   # root below the user's home while it is unset
dir = "muse/sessions"        # log tree below the root
max_depth = 4                # directory levels below dir the observer lists
```

`root_env` and `root_home` come together and resolve like `env` and `default`
of a `[config_home]` (a host profile's `[env]` over the daemon's base
environment, else the default below `HOME`; a relative value is a typed error,
never a fallback). With them the table needs no `[config_home]`, and the
variable cannot be a `[launch_env]` name. `max_depth` is 1 to 6; the observer
lists no directory below it and registers no watch there. A dated tree is
never walked below its session directories (level 4), whatever `max_depth` says.

`muse-session-v1` reads a session log at exactly
`YYYY/MM/DD/<uuid>/session.jsonl` below `dir`. A line is a framed transaction
(`children[].record_json`) or a bare record, and a line that is not JSON
(invalid UTF-8 included) is skipped; within the first 32 lines (64 KiB)
the first record whose `payload_type` is `runtime.session.metadata` gives the
session id (`stream.id`, which must equal the `<uuid>` directory name) and the
working directory (`payload.record.workspace_root`, used only when absolute).
A log nested below a session (a subagent log), at another depth or in a
directory that is not a UUID is not a session. The walk visits the highest
directory names first, so a tree that outgrows the per-pass entry bound has its
newest sessions indexed. On Linux the watcher keeps a live watch on every date
directory and on the newest 1024 session directories of each dated root,
registered newest first;
a new session directory evicts the watch registered longest ago, and older sessions are reached
by the periodic pass, so a large store never takes watches from other runtimes.
On both backends (inotify on Linux, the recursive FSEvents watch on macOS) a change
event the backend reports for a session log indexes it, wherever the pass stopped.
An agent started outside any Pohunek session is
attributed through this root; the agent's session log is the only evidence. An agent
started inside a shell session is not: the session reports its own active agent, and
the rescan skips every process a Pohunek session owns.

A hook runtime whose conversation is a directory named after its id declares
that next to its `hook` strategy:

```toml
[native_reference.existence]
check = "file"
root_env = "XDG_DATA_HOME"
root_home = ".local/share"
dir = "muse/sessions"
dir_name = "{reference}"
file_name = "session.jsonl"   # a plain name, no placeholder
max_depth = 3                 # levels the scan descends below dir (YYYY/MM/DD)
```

Recovery refuses (`agent_native_reference_missing`) a reference without a
regular `<dir_name>/<file_name>` there. The scan never follows a symlink, goes
through the highest names first and is bounded like the other existence checks.
`dir_name` must be `{reference}`; it is not accepted with `strategy =
"assigned"`, `name_match`, `store_env`, `store_max_depth` or `relocating_*`.

### Cline session manifests

Cline keeps one directory per session, `<id>/<id>.json`, below `data/sessions`
of its config home. A descriptor reads it with the existing `dir` key and the
feature `transcripts-cline-session-v1` (listed in `requires`); the parser adds no
descriptor key:

```toml
requires = ["transcripts-cline-session-v1"]

[config_home]
env = "CLINE_DIR"
default = ".cline"

[transcripts]
parser = "cline-session-v1"
dir = "data/sessions"
```

`cline-session-v1` reads a file at exactly `<id>/<id>.json` below `dir`: one
pretty-printed JSON object that must fit within 64 KiB (a larger manifest, a
non-object and invalid JSON are not sessions). Its `session_id` must equal the
`<id>` directory name, and an id with `__` (a subagent) is never a session. The
working directory is `cwd`, used only when absolute. `<id>.messages.json` and the
`<agent>.messages.json` files of subagents are never opened. The walk lists the
highest directory names first, so a store that outgrows the per-pass entry bound
has its newest sessions indexed; that equals age order only for ids Cline
generates (`<13-digit millisecond time>_<5 characters>`), not for the UUIDs Pohunek
assigns with `--id`, which the observer finds through the periodic pass. A
`cline` started outside any Pohunek session is attributed through this root; one
started inside a shell session is not, because that session reports its own active
agent. The parser id is refused
without the feature (`runtime_feature_unsupported`) and takes no `id_path` or `cwd_path`
(`descriptor_invalid`).

The root follows `[config_home]` (`CLINE_DIR`). A profile that sets only
`CLINE_DATA_DIR` moves the store without moving the config home, so its
sessions are not followed. The `project.candidates` history source reads
`jsonl-head-v1` files only and lists no Cline session.

## Session transfer

The optional `[transfer]` table (feature `transfer-v1`) says what of one
conversation a session move carries and where it goes on the other host. It
needs a `[config_home]` table, which names the root. A runtime without it
cannot move its sessions.

```toml
requires = ["transfer-v1"]

[transfer]
handler = "jsonl-file-v1"
dir = "projects"
file_name = "{reference}.jsonl"
folder = "claude-cwd-v1"
companions = ["{reference}/"]
id_path = ["sessionId"]
login_check = ["auth", "status"]
```

| Key | Meaning |
|---|---|
| `handler` | `jsonl-file-v1`: one JSON Lines file and its companion directory |
| `dir` | conversation tree below the config home; plain relative components |
| `file_name` | a `.jsonl` name holding `{reference}`, optionally `{timestamp}` |
| `folder` | `claude-cwd-v1`, `date-v1` (`YYYY/MM/DD`) or `pi-cwd-v1` |
| `companions` | empty, or `["{reference}/"]` |
| `id_path` | key path of the native reference inside a record |
| `cwd_header` | key path of the first record's `cwd`, replaced by the target worktree; absent keeps the content byte for byte |
| `timestamp_path` | key path of the start time; required with `date-v1` or `{timestamp}` |
| `resume_cwd_args` | arguments a resume appends, `{cwd}` replaced by the worktree |
| `login_check` | arguments of a login check; only the exit code counts |
| `login_check_conclusive` | a failed check proves there is no login; leave it out when a key or provider of the configuration can log in unseen |

An agent that asks about an unknown folder is declared in `[transfer.trust]`,
so a move can tell whether it would ask:

```toml
[transfer.trust]
file = ".claude.json"
default_file = ".claude.json"
path = ["projects", "{folder}", "hasTrustDialogAccepted"]
trusted = true
```

| Key | Meaning |
|---|---|
| `file` | a `.json` or `.toml` file below the config home |
| `default_file` | optional file below the user's home that applies while the config home variable is unset or empty |
| `path` | keys down to the recorded value, holding `{folder}` once; the daemon asks for the main checkout of the repository |
| `trusted` | the value that means trusted, a boolean or a text |

The daemon only reads the file. It takes the one value and keeps, logs and
sends nothing else of it. An absent file, folder or key means not trusted
(`folder_trust_missing`); a file that cannot be read or has another shape, and
a package without the table, give `folder_trust_unknown`. The Claude Code and
Codex packages declare it. Pi asks per worktree, so it declares none: a move that
nobody can answer for (a session moving itself, a closing lid, `--all`) is
refused, and a move its owner waits for only warns. The way on for a Pi session
is to move it on its own and answer the question after attaching.

A key path is the list of object keys, as in `[transcripts] id_path`. The
handler reads only files named after the session's reference, so no
declaration can select a login file. An install is refused while the target
holds any copy of the reference, in any folder.

The packages in this repository declare: Claude Code keeps the records as they
are and moves the `{reference}/` directory; Codex moves one rollout file and
resumes with `--cd`; Pi moves one session file and gets the header `cwd`
replaced. A package in another repository adds `transfer-v1` to `requires`,
declares `[config_home]` and `[transfer]`, and needs no core change when its
runtime keeps one JSON Lines file per conversation in one of the three folder
layouts.

## Sandbox recipe

The optional `[sandbox]` table (feature `sandbox-recipe-v1`) declares how a
runtime runs inside an isolated VM guest. It is pure data:

```toml
requires = ["sandbox-recipe-v1"]

[sandbox]
args = []

[[sandbox.program]]
root = "/opt/claude-code"
exec = "bin/claude"

[[sandbox.login]]
source = "claude-subscription"
env = { ANTHROPIC_BASE_URL = "{base_url}", EXAMPLE_LOGIN_VALUE = "{placeholder}" }

[[sandbox.login]]
source = "gateway"
protocol = "anthropic"
base = "origin"
env = { ANTHROPIC_BASE_URL = "{base_url}", EXAMPLE_LOGIN_VALUE = "{placeholder}" }

[[sandbox.file]]
path = ".example/config.toml"
source = "sandbox/config.toml"

[[sandbox.first_run]]
file = ".claude.json"
keys = ["hasCompletedOnboarding", "theme"]
defaults = { hasCompletedOnboarding = true, theme = "dark" }

[[sandbox.proposal]]
name = "example"
origin = "https://api.example.com"
protocol = "chat"
paths = []

[[sandbox.refused]]
login = "Personal browser sign-in"
reason = "Not available in this release."
```

Install-time validation rejects anything outside these closed sets: unknown
keys (such as origins, paths, headers or queries on `[[sandbox.login]]`, or
host commands, ports and network names), placeholders other than `{base_url}`,
`{placeholder}`, `{model}` and `{workdir}`, environment names reserved by the
host or guest (`POHUNEK_*`, `LD_*`, `PATH`, `HOME`, `SHELL`, `USER`, `LOGNAME`,
`TMPDIR`), files outside the guest home, missing or oversized `[[sandbox.file]]`
sources (limit 64 KiB), and `first_run` key names containing `token`, `key`,
`secret`, `auth`, `account` or `mail`. `first_run` entries may declare an optional `defaults` table of safe scalar
fallbacks (booleans or plain printable ASCII strings of at most 64 bytes) for
keys listed in `keys`; defaults apply on session create when a key is absent on
the host or the host file is missing, unreadable, a symlink, oversized, or not a
JSON object, while valid host values always win. `[[sandbox.program]]` roots must lie
strictly below `/usr/lib`, `/usr/local/lib`, `/opt`, a known tool folder, or
one of core's fixed home program roots (`.local/share/claude`,
`.codex/packages/standalone`, `.hermes/hermes-agent`), and are checked again
against symlink escapes and credential paths when the program disk is built.
`[[sandbox.program]]` may declare `siblings` (plain relative files required
beside `exec`'s parent directory, such as `codex-code-mode-host`), and a
Python virtualenv executable (`<root>/.../venv/bin/...` beside `pyvenv.cfg`)
must resolve both its interpreter and `pyvenv.cfg` `home` inside the program
root. `[[sandbox.login]]` may declare per-login `args` (rendered with the same
placeholders as `env`) and optional `model_args` (excluded from the required
`{model}` check and appended only when the selected login declares a model), and
`[[sandbox.file]]` may declare an optional
`protocol` so a runtime supporting multiple wire protocols ships one guest
config file per protocol. Bare `{<ident>}` placeholders inside static guest
files are checked against the allowed four while structural braces in JSON,
YAML and source files are accepted.

## Hook schemas and integration handlers

A package whose agent reports lifecycle hooks names its compiled integration
handler and the hook schema its reports follow in the descriptor:

```toml
[integration]
handler = "codex-hook-v1"
hook_schema = "identity-subagent-v1"
```

Core owns the schemas: `identity-v1` (identity, release, notification; only the
PTY root itself, reporting in process while it runs the frozen launch
entrypoint, may set or update the launch identity; only Hermes names it, and
its worker verifies the claim against the entrypoint frozen at `Initialize`)
and `identity-subagent-v1`
(the same plus subagent start and stop, the subagent snapshot and, for Claude
only, the prompt-accepted report; the launch identity comes from the earliest
process named for the provider, or running a native-installer release image
`<provider>/versions/<release>`). Under `identity-subagent-v1` a hook, which
runs as a descendant of the launch process, files that process's report, so any
process the launch process starts can file it: the agent's process tree runs as
the owner and is not an identity boundary. On the worker path only `identity-v1`
binds the root's report to the root's own kernel peer; the public
`session.report_native_id` fallback admits only the PTY root's own process and
refuses `identity-v1` sessions. A package only names one; it cannot carry schema
contents, add actions, or relax validation. The `identity-v1` launch rule
requires the entrypoint's shebang interpreter to run the script itself. An
interpreter that re-executes another image, such as a macOS framework Python
stub or an `xcrun` shim like `/usr/bin/python3`, leaves the session without a
launch identity: every claim is refused as `image_mismatch` or
`cmdline_mismatch` (a `worker.launch_identity.rejected` warning in the worker
log). The runtime still runs, but native resume is unavailable for that session.
`plugin install` and `plugin install --yes` refuse a descriptor whose schema id
or handler id core does not provide, or whose handler does not drive the schema
(`descriptor_invalid`), before anything is recorded. A package without
`[integration]` (Pi) has no schema, and its sessions accept no hook report. The
worker orders identity claims and releases per reported process (pid and kernel
start identity): a claim or release must carry a sequence newer than every claim
and release the worker accepted for that same process. Reports of different
processes are never compared, so a nested agent's claim, even at `u64::MAX`,
never makes the launch agent's later claim stale; the latest accepted claim is
the active identity. A release answered `ok: false` because its process is not
active still orders that process's later claims. The worker keeps every live
reporter's sequence and never evicts it; when live reporting processes other
than the PTY root and the launch process fill its bound (16), a further
process's report is refused with reason `identity_reporters_exhausted` until one
of them exits (an exited process its parent has not reaped no longer counts).
The launch process's own report with a native reference is verified as a launch
claim even at the bound, and kept when it establishes the launch identity (a
deferred verification keeps only the pending launch claim, which the retry can
still establish). A claim's sequence must therefore be strictly increasing
across every hook event that reports the same process. The core Codex and Claude
hooks run a short-lived interpreter per event, so they read the host's
system-wide monotonic clock in nanoseconds (`CLOCK_MONOTONIC`) with Python's
`time.clock_gettime_ns(time.CLOCK_MONOTONIC)`, because `time.monotonic_ns()` is
defined only within one process (Apple's Python 3.9 on macOS counts it from
interpreter start). The Hermes reporter stamps its claims in its long-lived
plugin process from `time.monotonic_ns()`, kept strictly increasing by a
counter. A package whose reference is `assigned` and that also declares an
integration can report its conversation: a validated report replaces the
assigned reference and labels it `reported` (a `/clear` or in-session resume is
followed), while a package without an integration keeps its `assigned`
reference. The package's `[native_reference.existence]` check applies to the
reported id as well: resume refuses with `agent_native_reference_missing` when
the reported conversation's file is gone.

The handler is compiled core code selected by the descriptor's
`integration.handler`: `pohunek integration install`, `status`, `doctor`, and
`uninstall` resolve the runtime definition and run the handler it names, never a
branch on the runtime id. A handler owns exactly one active asset set, the paths
and modes it may write, conflict detection, rollback, and the commands it may
run; a package cannot ship shell installers, JSON patch programs, or filesystem
targets. Re-installing is an update transaction: the handler stages the new
assets against the active ones without changing them, checks that the hook
schema admits everything the new set reports, derived from the staged
registration and the embedded scripts' action tables rather than from a
declaration (`integration_update_incompatible` otherwise), activates atomically, and
restores the exact prior tree if any step fails, so the old set stays active
until activation succeeds. The check covers the hook schema of every package
version that a live, lost or resumable session or a host profile pin still
references for that handler, not only the schema of the selected version, and an
update of any handler is refused while such a version cannot be read.
The reporter scripts a handler installs, the Claude and the Codex ones alike,
are core-owned templates: the handler
renders them from the runtime's id and display name before staging, a value
outside a conservative character set is refused with a typed error, and the
rendered bytes are what is installed and what drift is compared against. A
package never supplies script bytes.
`hermes-hook-v1` is registered but its lifecycle runs
in the CLI; the daemon answers `agent_not_installable` for it.
`muse-hook-v1` (feature `integration-muse-hook-v1`, hook schema
`identity-subagent-v1`, reference kind `id`) installs nothing persistent: Muse
runs hooks with a cleared environment, so every launch contributes a
session-private managed hooks overlay (selected through
`TBH_MANAGED_HOOKS_PATH`) and the arguments `-c managed_hooks_env_vars=[...]`
as per-launch input, and `integration install`, `status` and `uninstall` only
inspect the Muse config home. The overlay keeps every hook of a managed hooks
file the launch selects (`TBH_MANAGED_HOOKS_PATH` in the launch environment, that is a
profile `[env]` entry or a variable the service environment allowlist passes, else
`managed_hooks_path` in the Muse `settings.json`) verbatim and appends the reporter for
`SessionStart`, `SubagentStart` and `SubagentStop`; a selected file that is
unreadable, larger than 64 KiB or not a JSON object refuses the launch with
`integration_overlay_unavailable`, because dropping it would drop policy hooks.
The variable list is the names the reporter reads and the user's own
`managed_hooks_env_vars`; a launch argument that contains `managed_hooks_env_vars`
or `managed_hooks_path` anywhere is refused
with `integration_launch_arg_conflict`, because the accepted `-c` spellings are
unverified; a Muse config home that does not resolve refuses the launch with
`launch_input_unavailable`, and a descriptor that names `muse-hook-v1` without a
`[config_home]` refuses it with `integration_overlay_unavailable`, because the settings
file that may name a policy hooks file could not be found. The overlay copies the
managed hooks file at each create and resume, so an edit of the policy file applies
from the next launch, not to a running session. `integration status` builds the
overlay the config home would produce and reports a file a launch would refuse as
`outdated` with `repair_configuration`, and `install` refuses it with
`integration_overlay_unavailable`; a managed hooks file named only by
`TBH_MANAGED_HOOKS_PATH` in a profile `[env]` or the service environment is checked
at launch, not there. The reporter rebuilds its search path from the absolute entries
of the `PATH` Muse leaves it, else a fixed system path, so a `python3` that only the
daemon's `PATH` finds (Homebrew or Nix, say) is found by `integration doctor` but not
by the hook. The reporter writes no file but the hook trace, reports the
root session only (`session_id` equal to `MUSE_SESSION_ID`, `-reminder` threads
dropped), reports subagents without a role, and reaches the worker only. A
foreground `muse` started inside a shell session gets no overlay and no
identity. Muse starts the hooks of the conversation `/clear` creates without the
`POHUNEK_*` variables, so the overlay also passes the reporter the session id, a
handshake file path and the hook trace location as arguments, and the session
worker writes that file (`launch-input.muse-handshake.json`, mode `0600`, in the
session's launch-input directory) after it chose its instance id and before it
starts Muse; each launch removes the earlier copy and the file goes with the
session. The reporter reads it only when `POHUNEK_ENV` or `POHUNEK_SESSION_ID` is
missing, and refuses a file that is missing, a symlink, not a regular file, owned
by another user, readable by group or other, hard-linked, larger than 8 KiB, not
the expected JSON or written for another session; every refusal reports nothing
and appends one `handshake_*` line to the hook trace the overlay named. A session
launched before the upgrade keeps the overlay and reporter of its launch, which read
no handshake, so after `/clear` it reports nothing and traces nothing until it is
resumed or relaunched. A worker binary that predates the handshake ignores the
`Initialize.handshake_file` field and writes no file, so a session it runs under a
newer daemon traces `handshake_missing` after each `/clear`, and a relaunch on that
same worker binary does not change it. The payload fields, the hooks file layout and the `-c` spelling are
unverified against a real Muse run.
`claude-launch-hook-v1` (feature `integration-claude-launch-hook-v1`, hook
schema `identity-subagent-v1`) delivers the hooks of `claude-hook-v1` per
launch instead of installing them: every create and resume places the two
Claude reporter scripts and a hooks-only settings document as launch-input
files and passes the document with `--settings`, which Claude merges with the
user's own settings layers. `install` writes no hooks (`--skill` still
installs the skill), `status` reports `current` with no asset paths, and
`uninstall` removes a `claude-hook-v1` install through its own removal rules.
While the launch's config home still registers a command the `claude-hook-v1`
installer owns, the launch injects nothing and carries a `hook` warning naming
that uninstall, and the doctor reports `legacy_hooks_installed` (severity
`warning`). Profile arguments that already set `--settings` are refused with
`integration_launch_arg_conflict`. The details are in
[Claude package: hook delivery](claude-package.md#hook-delivery).
`codex-launch-hook-v1` (feature `integration-codex-launch-hook-v1`, hook
schema `identity-subagent-v1`) does the same for Codex: every create and resume
places the two Codex reporter scripts as launch-input files and passes
`--no-daemon` and one `-c hooks=<inline table>` override that registers the
seven managed hooks against them and carries their trust records under
`hooks.state."/<session-flags>/config.toml:<event>:0:0"`, so the hooks run
trusted as Codex's `SessionFlags` config layer beside the user's own hooks. It
injects no `notify` and never bypasses hook trust. `install` writes no hooks,
`status` reports `current` with no asset paths, and `uninstall` removes a
`codex-hook-v1` install through its own removal rules. While the launch's
`hooks.json` still registers a command the `codex-hook-v1` installer owns, the
launch injects only `--no-daemon` and carries a `hook` warning naming that
uninstall (doctor: `legacy_hooks_installed`). Profile arguments that already
set the `hooks` key through `-c` or `--config` are refused with
`integration_launch_arg_conflict`. The details are in
[Codex package: hook delivery](codex-package.md#hook-delivery).
`pi-launch-hook-v1` (feature `integration-pi-launch-hook-v1`, hook schema
`identity-prompt-v1`) writes one session-private extension and passes it with
`-e`, beside the user's own Pi extensions and without touching the config
home. `install` writes no hooks, `status` reports `current` with no asset
paths, and `uninstall` reports `not_installed`. Its report comes from the Pi
root process and is verified by the schema's `RootInProcess` launch rule. The
details are in [Pi package: hook delivery](pi-package.md#hook-delivery).
`cline-hook-v1` (feature `integration-cline-hook-v1`, hook schema
`identity-subagent-v1`, reference kind `id`) keeps a Cline session in the TUI's
process tree and reports its identity and subagents. Without sandbox mode Cline
attaches a session to a shared per-machine hub daemon, or starts one that
outlives the session, and the hooks of a hub-run session carry neither the
session's environment nor its process tree. Every create and resume launch
therefore carries `CLINE_SANDBOX=1` and `CLINE_SANDBOX_DATA_DIR=<data root>` as
per-launch input, where the data root is `CLINE_DATA_DIR` (an absolute path in a
profile `[env]`) or else `<config home>/data`, so the session keeps the user's
store. The launch is refused, before any worker starts, when the frozen
arguments hold `--data-dir` or `--config` (`cline_launch_arg_refused`), when the
launch environment sets `CLINE_SANDBOX`, `CLINE_SANDBOX_DATA_DIR`,
`CLINE_SESSION_DATA_DIR`, `CLINE_DB_DATA_DIR` or `CLINE_PROVIDER_SETTINGS_PATH`
(`cline_launch_env_refused`, naming the variable and never its value), when
`CLINE_DATA_DIR` is empty or relative (`cline_data_root_invalid`), or when the
descriptor declares no `[config_home]` (`cline_config_home_missing`). The handler
adds no `--auto-approve` argument, so Cline's own approval setting applies.

The handler installs one reporter under six file names in `<CLINE_DIR>/hooks/`
(`TaskStart.sh`, `TaskResume.sh`, `TaskComplete.sh`, `TaskError.sh`,
`TaskCancel.sh`, `SessionShutdown.sh`), because Cline runs the files named after
an event for every turn on the host and offers no flag to select another
directory. All six carry the same bytes and the ownership marker
`# POHUNEK_INTEGRATION_ID=cline`. An install refuses with
`integration_hook_path_conflict`, naming the paths and writing nothing, when any
of the six holds a file without the marker (a user hook of the same name, a
symlink or a directory is refused the same way, while any other unreadable entry fails the install with its own error); a file of the same event under
another name (`TaskResume.py`, `TaskResume`) is not a collision because Cline
runs both. Uninstall removes only the files that carry the marker and reports
the others as preserved; the `hooks/` directory stays. `install` reports the
`hooks/` directory as `hook_path` and the six files as `config_paths`. `status`
and `doctor` report `current`, `not_installed`, or `outdated` for a missing,
edited or older file, and `outdated` with `repair_configuration` for a path a
foreign entry holds. `--profile` and `--all-profiles` act on each `CLINE_DIR` a
profile names, one transaction per home.

The reporter is stateless and prints nothing, because Cline reads a hook's
stdout as control output. Outside a Pohunek session (`POHUNEK_ENV` unset) it
exits 0 without reading its input or touching any file. In a Pohunek session it
requires `CLINE_SANDBOX=1`; a hook that lacks it was run by a shared hub, so the
reporter sends nothing and traces `hub_hosted` (the worker's ancestry check
refuses such a hook as well). It reads the event from the payload's `hookName`.
A turn start (`agent_start`, `agent_resume`) of the lead (`parent_agent_id`
null) reports `sessionContext.rootSessionId` as the native reference, every
turn, so a `/clear` or `/fork` is followed at the next turn; of a subagent it
reports a subagent start keyed by `agent_id`, without a role. `agent_end`,
`agent_error`, `agent_abort` and `session_shutdown` of a subagent report a stop
with the outcome `completed`, `failed`, `cancelled` and `cancelled`. The same
events of the lead report nothing, because Cline keeps running after an aborted
turn. Cline's `PreToolUse` and `PostToolUse` are never installed. A subagent
stop that arrives without a recorded start is recorded as terminal.
Input that is empty, not JSON, over 64 KiB or without a valid id is traced
(`input_invalid`, `input_too_large`) and ignored.
A daemon without the handler (a rollback) reads the session directories of earlier
launches as unknown entries: garbage collection keeps them, which leaks a few
small files until the session is removed, and a relaunch served without a
contributor does not unlink the files an earlier launch wrote.
The `--agent` flag of `pohunek integration` takes the runtime id of a package runtime that
names a daemon-run handler, and the recovery commands in status and doctor name
that id. Several runtimes may name one handler; a home that several of them reach
through that handler (a package declaring `claude-hook-v1` with Claude's
`[config_home]`, say) is attributed to none of them by an `integration`
request that names no runtime: each reports `integration_home_ambiguous_owner`
for it (the doctor as a `config_root_invalid` finding naming `--agent`), a bare
`install` fails before writing any home, and `--agent <runtime>` addresses one
of them explicitly. A bare `install` on a host where no served runtime has
daemon-managed hooks fails with `integration_no_managed_runtime`, whose hint
names the official package install and then `--agent <runtime>`.
`--all-profiles` covers the host profiles over a runtime that do not resolve as
well: status, doctor and uninstall reach the home their own `[env]` names, and
install lists them as failing.

### Per-launch input

A compiled handler can contribute input to each launch of its runtimes: the
environment pairs, root-position arguments and private files that depend on the
session (a hook overlay and the reporter it names, say). A descriptor never
carries this; only the handler's compiled code does. Core writes the files as
`launch-input.<name>` (owner-only) in the session's worker state directory,
outside the paths the runtime's sandbox lets the agent write, resolves `{file:<name>}` placeholders to their
absolute paths, applies the result to every create and resume, and never
stores it in the resume snapshot. A contribution core cannot accept refuses the
launch with `launch_input_invalid`; one it cannot write, or a declared
config home that does not resolve (for example a relative `XDG_CONFIG_HOME`),
refuses it with `launch_input_unavailable`.

## Local only

Package commands act on the daemon on this machine through its local control
socket. A remote `--host` is rejected before anything runs (code
`plugin_local_only`), and the daemon refuses package methods on remote overlay
connections too. Installing a package extends what the owner's account may
launch on that machine, so it is never a remote operation.

## Response budget

`install` and `update` wait up to 30 s for one daemon response, where the other
commands use the SDK's 5 s default: validating and unpacking a whole archive
can take longer than 5 s on a slow host or for a large archive. The budget is
the CLI's own tolerance for a slower install, not a daemon install deadline —
the daemon applies no per-install wall-clock deadline of its own. A command
that hits the budget fails with `request_timeout` while the daemon may still
have installed or updated server-side, so check `pohunek plugin list` before
repeating the command; the CLI never retries an install on its own.

## Trust model

- `--sha256 <digest>` authorizes a third-party archive by the digest the owner
  supplies (`sha256:<64 hex>` or the bare hex `sha256sum` prints). The archive
  carries no signature; the owner vouches for these exact bytes. This trust can
  never authorize an official runtime id such as `codex`, `claude`, or `hermes`.
  It is refused (with `package_runtime_not_claimable`) when the declared
  runtime id belongs to a runtime id that a verified stored official index
  has reserved (`pohunek plugin index refresh` records it).
- A local install (`--sha256` or `plugin link`) refuses every package id inside
  the `pohunek.` namespace with `package_id_reserved`, a package without a
  runtime (a context or commands package) included: that namespace installs
  only from the signed release catalog or the signed official plugin index. The
  check runs before anything is written, so a dry run is refused too. The
  release's own archive (`runtime/packages/<runtime>.tar.zst`) installs with
  `--catalog runtime/runtime-catalog.json`; naming that same archive with
  `--sha256` is local trust and is refused. A local
  install additionally refuses reserved runtime ids (`package_runtime_not_claimable`).
  The kit's isolated `smoke` and `prove` roots use their own throwaway anchor,
  read only from beside the daemon executable, so plugin CI tests a
  `pohunek.*` archive before admission without an override on a normal host.
  The `origin` field of `pohunek plugin list --json` and `pohunek plugin
  inspect --json` tells a local package from an official one: `explicit_digest`
  or `link` for a local install, `official` only for a package the signed
  catalog or the signed official index authorized. A local package installed
  before a runtime id was reserved keeps serving, and `pohunek doctor` warns
  with `runtime_id_reserved_by_official`. While such a local package holds the
  runtime id, `pohunek plugin install <official id>` is refused with
  `package_runtime_conflict`, whose `details.holder` names the local package;
  nothing is replaced, so remove or replace the local package first. Serving
  refuses only the four compiled ids `shell`, `codex`, `claude` and `hermes`.
- `--catalog <file>` authorizes an official package through the signed catalog,
  verified against the trust anchor file shipped beside the daemon (see the
  [runtime catalog](../concepts/runtime-catalog.md#trust-anchor-file)). A host
  without an anchor refuses it (`official_trust_unavailable`); a host whose
  anchor exists but cannot be trusted refuses it with
  `official_trust_anchor_invalid`, and `pohunek doctor` reports the
  `catalog_trust_anchor` check as `warn` or `fail` respectively. Only a package
  whose catalog entry binds its package id, runtime id and digest may serve
  `codex`, `claude` or `hermes`; a catalog that authorizes a different id,
  package or digest for the archive is refused (`package_untrusted`). The
  daemon looks the archive's digest up in the verified catalog before it
  decompresses anything, so bytes the catalog does not list, a corrupted copy
  of a listed archive included, are refused with `package_untrusted` without
  being decoded. Installs trusted by `--sha256` are unaffected.
- Installs by plugin index use the daemon only: `package.install` with the
  `index` trust kind verifies a signed index document against the endorser root
  named by `plugin-index-channel.json` beside the trust anchor, persists the
  index and revocation marks before the install, looks the archive digest up
  before decompressing, and refuses the runtime ids `shell`, `codex`, `claude`,
  `hermes` and `pi` (`package_runtime_not_claimable`) and any package that
  declares commands (`package_untrusted`). The signed entry carries only the
  package id, kind, `runtime_id`, version, digest, URL, platforms and core
  range; the source repository, `repo_id`, tag, commit, `built_with`,
  `runtime_api` and required features are admission-only (`IndexEntry`,
  `crates/package/src/plugin_index.rs:150`). A host without the channel file
  refuses it (`official_trust_unavailable`) and `pohunek doctor` reports the
  `plugin_index_channel` check as `warn`; catalog installs are unaffected.
- `pohunek plugin install --index <file>` sends a local signed index to the
  daemon with a local archive. `pohunek plugin install <package-id>[@<version>]`
  fetches the official plugin index and the archive it lists first, over
  `https` (or `http` to the local machine, which tests use), and then does the
  same: the transport carries no trust, the daemon verifies the index
  signature, the revocations and the archive digest. The CLI checks
  `host.inspect` for `package_install_index_supported` before it fetches
  anything and fails with `plugin_index_unsupported` when it is absent, which
  means a daemon older than 0.40 or a host without the channel file. A
  `pohunek.context.*` reference also needs `package_install_index_context_supported`
  (`plugin_index_context_unsupported` when absent) and is resolved from the
  schema 2 document `official-index-v2.json` only; a runtime reference reads
  `official-index-v1.json`, which every daemon accepts. It parses
  the index with the same strict parser the daemon uses, skips entries that do
  not list this platform or whose `core` range excludes this core version, takes
  the highest semantic version (a pre-release core such as `0.41.0-rc.1` does
  not match `>=0.40.0`), and compares the download with the listed digest
  before anything reaches the daemon. The review prints the resolved
  `<package-id>@<version>` and digest, and the command to repeat names that
  exact version.
  The by-id install reads the daemon's stored copy when it is younger than 24h,
  refreshes once when it is older, and with `--index-url` always fetches from that
  URL and ignores the stored copy; `--index-url` with a different URL is a
  transport replacement, not a trust root — the daemon still verifies it. A
  mirror is available only through `--index-url`; there is no configured
  mirror. The official URLs the CLI fetches by default are compiled in
  (`OFFICIAL_INDEX_URL`, `OFFICIAL_INDEX_URL_V2`,
  `crates/cli/src/commands/plugin_index.rs:32`, `:52`), and `--index-url`
  only swaps that fetch address. Both are the accepted design (see the
  [accepted index design](plugin-repositories.md#accepted-index-design)).
  `pohunek plugin update <package> <archive> --index <file>` applies the same
  checks and refuses an index older than the stored one
  (`package_index_rollback`), an index that omits the archive's digest
  (`package_untrusted`) and a digest a recorded catalog revoked
  (`package_revoked`); the installed version stays selected and keeps
  launching.
- `link <dir>` copies a developer directory. The copy is installed disabled and
  unselected, and is recorded with the `link` origin.

Packages are trusted local software, not a sandbox: the digest and the catalog
signature establish integrity and provenance, and an installed package can name
any program your account could run. Daemon, overlay, session worker and GUI extensions are
not packages at all; see "Runtime packages and trust" in `docs/architecture.md`.

### Fork data is ignored

A descriptor, host profile or stored record can carry fork data: `[fork]`,
`native_reference.assign_fork`, `forkable`, `fork_args`, `fork_launch_args`, or a
profile's `[resume] fork_args`. The daemon accepts it and ignores the fork data. For a
descriptor or host profile it also writes a warning to the daemon log. Official descriptors do not carry it.

## Consent

`install`, `link`, `update`, and `uninstall` change what the host may launch, so
they need `--yes`.

- Without `--yes`, the CLI asks the daemon to validate the package in a dry run
  (nothing is installed), prints what the package declares (package id,
  version, digest, trust origin, runtime id, display name, the program and fixed
  arguments the daemon will launch as the owner, the arguments it appends at
  launch to pass the session reference, the resume argument template
  (`{reference}` marks the reference slot), whether the first prompt is
  appended to the arguments, the version probe and the integration handler; the
  hook schema is part of the same descriptor), lists every exported
  [command](#declaring-package-commands) with its program, fixed arguments and
  exposure, and fails with code `consent_required`. Nothing changed.
- With `--yes`, the CLI repeats the dry run and then performs the change.
- Under `--json` without `--yes` only the error envelope is printed; its
  message names the package, so omit `--json` to see the full review.

## Declaring package commands

A package can export named commands: fixed programs the daemon runs as the
owner when a command is called. `command.run` is the method that calls them
(see [Calling a command](#calling-a-command)). A descriptor exports a runtime (`[runtime]`, `[input]`, `[resume]` and
`[native_reference]`, all or none), commands, or both, and at
least one of the two. A package that exports commands only serves no runtime:
it never appears among the supported agents and no session can be started
under its id. It installs, enables, disables, selects, updates and uninstalls
like any package, and `plugin doctor` reports nothing for it.

```toml
schema = 1
id = "means.fleet-state"
version = "1.0.0"
runtime_api = 1
requires = ["package-commands-v1"]

[commands.host-state]
program = "bin/fleet-state"   # a package file the manifest marks executable
args = ["--json"]             # fixed literals, no placeholders
expose = "peers"              # "local" (default) or "peers"
```

- `requires = ["package-commands-v1"]` is mandatory. A core without the
  feature refuses the archive with `runtime_feature_unsupported`; a
  `[commands]` table without the entry is refused the same way.
- A command name is `[a-z][a-z0-9-]{0,31}`, and a package exports at most 16.
- `program` is a normalized package-relative path (no leading `/`, no `..`)
  that names a file of the package whose manifest entry carries the executable
  bit. A path the manifest does not list, or lists without the bit, is
  `descriptor_invalid`; an archive cannot contain a symbolic link.
- `args` holds at most 64 arguments of 1 to 1024 bytes without control
  characters, passed literally: there are no placeholders, and a call supplies
  no argument, environment variable or input of its own. Unicode format
  characters (bidirectional controls, zero-width characters) are accepted, so a
  client that shows the arguments for consent must escape them; the CLI prints
  each argument in its debug form.
- `expose` says who may call the command. `local` (the default) means the
  owner's local control socket only. `peers` means every overlay peer the
  overlay policy admits, which can already launch any approved profile on the
  host. The exposure is part of the descriptor, so a new version is a new
  digest and the owner consents to a changed exposure again at install.
- A catalog (`--catalog`) authorizes a package for the runtime it serves, so a
  package that exports commands only is refused with `package_untrusted` and
  installs with `--sha256` or `link`. An official package may not declare
  commands yet.
- The daemon refuses a package that declares commands unless the request opts
  in (`accept_commands`), with `package_commands_client_unsupported`, so a
  client that cannot show a command for consent never installs one unseen. The
  CLI sends the opt-in when the host advertises
  `package_install_commands_supported`; an older CLI does not send it and gets
  the refusal, and an older daemon never sees the field.
- A runtime-only table (`[integration]`, `[launch_env]`, `[naming]`,
  `[placement]`, `[config_home]`, `[transcripts]`) next to commands without the runtime group is
  `descriptor_invalid`.

## Declaring package setup entries

A descriptor can export setup entries: interactive programs of the package that
the owner runs from a terminal with `pohunek plugin run <package> <setup>`, for
example a sign-in flow. A setup entry is a package file the owner runs, not an
installer: the daemon never runs it, and nothing runs it unless the owner
invokes `plugin run`. Install, update and session start never run a setup
entry, and a setup entry cannot change an integration's hook assets, so a
package still cannot ship an installer through it.

```toml
requires = ["package-setup-v1"]

[setup.accounts]
program = "bin/accounts"          # a package file the manifest marks executable
args = ["--store", "default"]     # fixed literals, no placeholders
description = "Add and list the accounts of this package"
```

- `requires = ["package-setup-v1"]` is mandatory. A core without the feature
  refuses the archive with `runtime_feature_unsupported`; a `[setup]` table
  without the entry is refused the same way.
- A setup entry is valid only beside a runtime group. A package that exports
  setup entries and no runtime is refused with `package_descriptor_invalid`.
- The entry name follows the command name grammar, and a package exports at most
  8 setup entries.
- `program` is a normalized package-relative path that names a file of the
  package whose manifest entry carries the executable bit, with the same rule as
  a command's `program`.
- `args` holds at most 64 arguments of 1 to 1024 bytes without control
  characters, passed literally before the owner's own arguments.
- `description` is 1 to 200 bytes without control characters. The install review
  and `plugin inspect` show it, with `args` in debug form.
- Install: a setup entry of a package installed with `--sha256` or `link` (local
  authority) needs the same `accept_commands` opt-in as a command, so the client
  must show it for consent, and the refusal is `package_commands_client_unsupported`
  even for a dry run. An official package installed from the catalog or the
  plugin index exports its setup entries without the opt-in, because its digest
  is signed. An official `[commands]` table is still refused with `package_untrusted`.
- `package.setup_resolve` returns the verified program path, the package root,
  the digest and the fixed arguments of the selected, enabled version. It is
  served on the local socket only, to the owner; a session's caller is refused
  by the rights check, and a remote or relayed connection is refused with
  `command_setup_not_local`. Resolution reports `command_package_not_installed`,
  `command_not_selected`, `command_setup_not_declared`, `command_package_disabled`
  and `command_unavailable`. Each resolution writes one INFO line, `package setup
  resolved` or `package setup refused`, with the package, version, digest, entry
  name and outcome.
- `pohunek plugin run` does the rest on the owner's terminal: it refuses unless
  stdin and stderr are terminals, and refuses inside a pohunek session (a guard
  against accidents, not a boundary). It starts the program with a clear
  environment that holds only an allowlist of the caller's variables (`HOME`,
  `PATH`, `USER`, `LOGNAME`, `SHELL`, `TERM`, `LANG`, `TZ`, `TMPDIR`, `DISPLAY`,
  `WAYLAND_DISPLAY`, `BROWSER`, `DBUS_SESSION_BUS_ADDRESS`, and the `LC_*` and
  `XDG_*` names), without any `POHUNEK_*` or credential-shaped name, and adds
  `POHUNEK_SETUP_PACKAGE`, `POHUNEK_SETUP_PACKAGE_ROOT` and
  `POHUNEK_SETUP_DIGEST`. The owner passes at most 16 arguments of at most 256
  bytes, without control characters, after the entry's fixed ones. The exit
  status of the program is the command's exit status (128 plus the signal number
  when a signal ends it). A nested `pohunek` call finds the same local daemon
  through `XDG_RUNTIME_DIR`, which the allowlist keeps.

## Declaring a context package

A package can export a directory of files and nothing else. The daemon serves
the directory to the one feature that names the package; the built-in assistant
reads its knowledge bundle this way (`pohunek assistant`, package id
`pohunek.context.assistant`).

```toml
schema = 1
id = "pohunek.context.assistant"
version = "1.0.0"
runtime_api = 1
requires = ["package-context-v1"]

[context]
dir = "bundle"   # package-relative directory that holds the files
```

- `requires = ["package-context-v1"]` is mandatory, as for commands.
- `dir` is a normalized package-relative directory (no leading or trailing `/`,
  no `.` or `..` component) that the manifest lists at least one file below.
  A descriptor that combines `[context]` with a runtime group or `[commands]`
  is `package_descriptor_invalid`.
- The package serves no runtime and declares no command, needs no command
  opt-in, and never appears among the supported agents. A `pohunek.context.*`
  id installs from the signed official plugin index (schema 2) only, because
  the whole `pohunek.` namespace is refused to a local install
  (`package_id_reserved`); the catalog authorizes a runtime and cannot
  authorize a context package. A context package outside `pohunek.` installs by
  digest (`--sha256`) or `link`.
- The daemon verifies the package root against its archive digest each time it
  resolves the files for a request, and uses only the selected, enabled package
  of the id. The files are then read by path, so a launch pins the digest it
  was served: `session.new` takes it as `context_package_digest`, checks that it
  is an installed, enabled package of the id whose root verifies, and records it
  in the session's resume binding. While the session is live, lost or
  resumable, `plugin uninstall` of that digest is refused with
  `package_referenced`, also after a newer release was installed and selected
  and after a daemon restart, and `session rm` or a retention sweep releases it.
  A host whose daemon does not advertise `session_new_context_pin_supported`
  launches the assistant unpinned, and an uninstall there removes the files
  under a running session. A daemon replaced by an older release between the
  launch's capability check and its `session.new` is refused with
  `session_new_context_pin_unsupported` before anything is sent. Rolling the daemon back past the release that
  introduced the pin needs the store copy `metadata.jsonl.pre-schema-<old>`,
  because the older daemon refuses a store of a newer schema; `<old>` is the
  oldest schema the migration found (`-17` from 0.41, `-15` from 0.40.x).
  Sessions created after the upgrade are lost on that rollback.
- For the assistant, `dir` holds `index.md`, `assistant/system.md` (the prompt
  contract) and the concept files; the daemon answers `assistant.materialize`
  with the directory, its concept index and the contract text, and
  `assistant_package_missing` while no package is installed, selected and
  enabled; its recovery names the step that fits the cause (install, select,
  enable, or reinstall after a modified root).
- The index entry's signed `core` range carries the content statement: for
  `built_with = vM.m.p` it is `>=M.m.0, <(M+1).0.0`, and the package
  version's major.minor equals `M.m`, so a client that sees only the
  installed version knows which core minor the bundle describes. Admission
  refuses a context entry that breaks either half (`predicate=core-floor`;
  see [Choosing the core floor of an index entry](#choosing-the-core-floor-of-an-index-entry)).

## Declaring a version probe

A descriptor names the supported release range with `version_probe` in
`[runtime]` (full reference in `docs/public-api.md`). The probed release is
also what a profile option choice's `min_runtime` floor is compared with
([Agent profiles](../concepts/agent-profiles.md#launch-options)): a runtime
without a version probe reports no version, so every floored choice of a
profile over it is unavailable. Pick the parser by what
`<program> <args>` prints on its first line:

- `semver-v1` when it prints exactly `MAJOR.MINOR.PATCH` (Pi).
- `semver-line-v1` with a `line` template when the release sits inside fixed
  text: `line = "codex-cli {version}"` for `codex-cli 0.160.0`,
  `line = "{version} (Claude Code)"` for `2.1.309 (Claude Code)`,
  `line = "Hermes Agent v{version} {annotation}"` for
  `Hermes Agent v0.20.0 (2026.8.3)`.
- `semver-prerelease-line-v1` with a `line` template when the release carries a
  semver pre-release, such as a build channel (`codex-cli 0.171.0-alpha.13.2`);
  `min` and `below` stay releases.

The template is literal text, not a regular expression, and an invalid or
over-broad one (no literal next to `{version}`, an unknown placeholder, a
repeated `{version}`) fails package validation. A pre-release banner such as
`codex-cli 0.161.0-rc.1` never matches `semver-line-v1`, so the runtime
reports unsupported; declare `semver-prerelease-line-v1` for a runtime that
reports one (below). Verify the real banner of the runtime before declaring
the template.

A banner that prints a semver pre-release, such as the build channel the
ChatGPT desktop app bundles (`codex-cli 0.171.0-alpha.13.2`), declares
`parser = "semver-prerelease-line-v1"` with a `line` template and
`requires = ["version-probe-prerelease-v1"]`. It orders the release token by
ordinary semver precedence: a pre-release sorts before the release it leads
to, so `0.164.0-alpha.1` is below `min = "0.164.0"` while
`0.171.0-alpha.13.2` lies inside `[0.164.0, 1.0.0)`. `min` and `below` stay
releases: the whole pre-release line of `below` is unsupported, so
`1.0.0-alpha.1` is refused because `1.0.0` is. A pre-release refused only
because it precedes `min` is reported as such
(`reports version 0.164.0-alpha.1, a pre-release of 0.164.0 that sorts below
its runtime's supported minimum 0.164.0`), not as a broken program.

A release printed as `MAJOR.MINOR.PATCH-R<n>[.<m>]` (`1.4.13-R2`) is a numeric
revision, not a pre-release. Declare `parser = "semver-revision-line-v1"` with
a `line` template and `requires = ["version-probe-revision-v1"]`: it orders
`(MAJOR, MINOR, PATCH, n, m)` with an absent part as 0 (`1.4.13` equals
`1.4.13-R0`), and `min` and `below` accept both forms. `semver-v1` and
`semver-line-v1` keep refusing any suffix.

A runtime that is supported from a release on, with no upper bound, omits
`below` and lists `requires = ["version-probe-open-range-v1"]`:

```toml
requires = ["version-probe-open-range-v1"]

[runtime]
version_probe = { parser = "semver-v1", args = ["--version"], min = "3.0.74" }
```

Every release from `min` on is admitted, so a new major release of the agent
launches without a package update; a release below `min` is refused with the
minimum named. The feature id is what makes an older core refuse the package
cleanly (`runtime_feature_unsupported`) instead of reading a half-declared
probe; without the entry the omission is refused on this core too. `below`
without `min` is not a policy. Prefer a closed range unless the owner of the
package accepted that drift is caught by periodic capture of the agent, not by
the daemon.

A closed range runs to the next major release of `min`, never to the next
minor: `below` is the major version after `min` (`[0.164.0, 1.0.0)`,
`[2.1.309, 3.0.0)`). Every future minor and patch of the same major is inside
the range, because hosts update the agent CLI independently of Pohunek and a
minor bump must not strand a working host. A missing `below` is not allowed
for an official package: the open range above admits a new major too, and a
new major is the one change a package must review before it admits it, so
declare `below` and widen it deliberately in a package release. State the
rule next to the range when a document or comment describes it; a comment
that names the next minor as the bound is wrong.

`below` means the highest tested release, not the highest allowed one
(#2917): a release at or beyond `below` in the same major as `min` is
forward-compatible and launches untested. `host.inspect` reports
`supported: false` with `version_untested: true`, and the launched session
carries one `runtime_version_untested` warning. Below `min`, a different major
than `min`, and a pre-release of `below` stay refused. The declared range
itself is unchanged; the package owner still widens it deliberately when the
new release is verified. For a range whose `min` major is 0 (`[0.164.0,
1.0.0)`), `1.0.0` is a different major than `min` and stays refused.

A package can mark exact releases it knows are broken in a `deny` list:

```toml
requires = ["version-probe-deny-list-v1"]

[runtime]
version_probe = { parser = "semver-line-v1", args = ["--version"], min = "1.5.13", below = "1.6.0", deny = ["1.6.1"], line = "fixture {version}" }
```

A denied release is refused as `agent_runtime_unsupported` wherever it
stands — inside the declared range, or at or beyond `below` where it would
otherwise launch untested — and the refusal names the deny list. The list is
an exact-version refusal, never an upper bound: `1.6.2` still launches.
Entries parse under the parser's grammar, duplicates are rejected, and at
most 16 entries are allowed. Declaring `deny` without the feature entry is
refused, so an older core refuses the package instead of ignoring the list.

### Version probe environment and deadline

The probe runs the declared `args` in a cleared environment with a private
`HOME` and a 2 second deadline, with only the launch `PATH` and the runtime's
`[launch_env]` pairs. A program whose version command is slow unless a launch
flag is set can therefore declare that flag in `[launch_env]` and be probed
fast. The deadline is the daemon's; a package cannot declare another. A probe
that runs to the deadline is refused as `agent_runtime_unsupported` with its own
message and a `recover` hint, so the cause (a version command that waits for the
network, say) is visible and not mistaken for an unsupported release. An agent
that has no environment switch for the slow step, and reads it from a settings
file under a home the probe does not see, needs a launcher program whose
version command answers without it; set the profile's `program` to that
launcher.

### Version managers

A profile `program` may be a version-manager shim: a symlink to the `mise`
manager under the agent's name (as `mise` writes them). The daemon keeps the
lexical link path so the manager dispatches on the link name, asks the manager
read-only which installed executable the shim would run (`mise which`, offline
with no auto-install, starting in `/` under its own deadline), and probes that
executable in the private sandbox; the launch still execs the shim link. An
`identity-v1` runtime (Hermes) behind a shim fails closed with `ImageMismatch`:
mise execs a different file than the frozen launch entrypoint, so the root's
report cannot bind to it (see `identity-v1` above); Codex and Claude are
unaffected because `identity-subagent-v1` binds reports to the launch process
tree, not to the entrypoint file. A shim
with no installed release is refused with `agent_runtime_unsupported` and a
`recover` hint to run the agent once in a login shell; the version check never
installs or updates a tool. This covers the owner's global/system selection
only: a project pin in any directory the lookup would otherwise walk through
(including a project-local pin in the session working directory) does not
change the probed release, while the launch may run the project's release. Other `argv[0]`
dispatchers behind a symlink are probed through their link in the private
sandbox and pass when they answer hermetically there.

## Declaring input readiness

The `[input]` table may declare `ready`, the signal that shows the agent reads
initial input. `session.new` writes its initial input only after that signal, or
after the host's startup grace ends for a silent agent
(`input.initial_startup_grace_ms` in `service.toml`).

- `ready = "bracketed_paste"`, the default when the key is absent: the agent
  enabled bracketed paste, or its screen shows an editable prompt or idle
  evidence from the detection manifest.
- `ready = "screen_idle"`: only the screen-sourced idle evidence of the
  detection manifest counts. Declare it when the agent enables bracketed paste
  before its input accepts a paste, or discards input queued during its start,
  so the enable signal or the grace would release the input too early.
- `ready = "manifest_idle"`: the manifest's current winning evidence must be
  idle, from a screen region or the terminal title (idle read from OSC
  progress never counts). This is as strict as `screen_idle` — full grace, and
  `session_input_not_ready` plus a rollback when the deadline passes without
  that evidence — but a title-reporting runtime such as Codex can satisfy it.
  After a visible blocker, cached idle evidence stays ineligible across
  clears and redraws. Only a fresh winning screen or title idle signal after
  the blocker disappears releases the prompt; receiving the same title value
  again counts as fresh, while ticks and OSC progress do not.
  Declare it when bracketed paste precedes input readiness, and provide
  precise visible blockers for startup dialogs. A recognized blocker outranks
  an idle title; this policy does not positively require an initialized
  composer and can accept a title before any blocker has appeared. The
  [Codex guide](codex-package.md) lists its captured dialog coverage and limits.

The official packages declare:

The `[input]` table may also declare `startup_grace_ms`, the shortest wait for
that readiness the runtime needs to start, in whole milliseconds from 1 to the
longest grace the host accepts. For a client that sends
`extended_input_ready_wait` (the current CLI and SDK), the wait then lasts up to
the longer of it and the host's `input.initial_startup_grace_ms` (in
`service.toml`, 5000 ms on a fresh install), so a host raises it for a slower
machine but cannot shorten it below what the runtime declares. The grace is an
upper bound, not a delay: the input is written as soon as readiness shows, and
the full wait passes only when it never does. A client without that option
keeps the host's grace (`screen_idle` and `manifest_idle`) or the 500 ms
silent-reader bound.

The `[input]` table may also declare `refuse_while_blocked = true`
(`requires = ["input-refuse-while-blocked-v1"]`). Fire-and-forget
`session.input` then fails with `session_input_blocked` while the session reads
`blocked`, and the error's hint names `session.attach` as the way to answer the
dialog (input with `wait` is refused for every runtime with
`session_agent_blocked`). A runtime with `text_policy = "hermes_safe_text"`
always refuses; `refuse_while_blocked = false` does not lift that. Declare it for a
runtime whose `blocked` rules are dialog-exact and whose dialogs take the place
of its prompt, so plain text cannot answer a dialog the operator never saw. The
Pi package does; Claude and Codex keep delivering text while `blocked`, because
Claude's `legacy_no_prompt_blocker` and Codex's `weak_blocker` match text
anywhere in the recent screen and can read `blocked` outside a dialog.

The official packages declare:

| Runtime | `ready` | `startup_grace_ms` | Evidence |
|---|---|---|---|
| Claude | `screen_idle` | absent (host grace) | `live_prompt_box`: Claude drops pastes sent before its prompt box renders |
| Pi | `screen_idle` | absent (host grace) | `idle_editor_rule`: Pi enables bracketed paste before it draws any screen |
| Hermes | `screen_idle` | 30000 | `idle_prompt` or `tui_idle_status`: Hermes discards queued terminal input during its start, and its first start after install compiles its Python modules first |
| Codex | `manifest_idle` | absent (host grace) | `osc_title_idle`: Codex enables bracketed paste before its prompt reads input, and visible startup dialogs outrank stale titles (#1114, #1267) |

A `screen_idle` or `manifest_idle` session whose screen and title show no
readiness by the end of that wait fails `session.new` with
`session_input_not_ready`, nothing is written, and the session is rolled back.
A strict-readiness runtime gets the host's whole grace even from a client
without `extended_input_ready_wait`. The `[input]` table is parsed strictly: a
daemon of release 0.34.x rejects a descriptor that carries `ready` or
`startup_grace_ms`, so a package with either key needs a daemon that knows it.

A runtime definition declaring `screen_idle` requires a screen idle rule
(for example `live_prompt_box`); `manifest_idle` requires an idle rule on the
screen or terminal title (for example Codex's `osc_title_idle`). Profile
overrides follow different policies: a host profile over a
`screen_idle` base whose override manifest has no such rule, such as
`rules = []` or only working and blocked rules, loads, and its sessions use
`bracketed_paste` readiness; `pohunek doctor` reports that profile as a
warning (`agent_profile_<name>`), and adding an idle rule on a screen region
to the override restores screen readiness. A `manifest_idle` base never
downgrades this way: an override manifest without an eligible idle rule keeps
the strict readiness, so the input is refused instead of released by a signal
the runtime did not declare.

## Dialog rules that fail closed

A dialog that replaces the composer is told apart from quoted model text by
text alone unless the rule also requires the composer to be gone. A detection
manifest rule may add the matcher `composer_absent = true` to its text matchers
(`requires = ["detect-composer-absent-v1"]`):

```toml
[[rules]]
id = "question"
state = "blocked"
priority = 980
region = "bottom_non_empty_lines(12)"
contains = "which option"
composer_absent = true
```

The rule reads `blocked` only while the screen shows no prompt box, so a
clipped dialog whose question text quotes a horizontal-rule line still reads
`blocked`, and a runtime that declares `refuse_while_blocked` refuses typed
input instead of answering the dialog. The matcher is a screen-wide fact, not
text of the rule's region. It sits in the rule's own table or in a nested gate
table (`all`, `any`, `not`, `gates`) next to a text matcher, counts as one
matcher against the manifest budget, and accepts only `true`; there is no
"composer present" form. Every gate table, nested ones included, needs a text
matcher, so a table that holds nothing but `composer_absent` is refused like
any table without one. At the top of a rule the matcher therefore only narrows
what the rule matches; under `not` it negates together with its siblings.

The fact is the same heuristic as the `prompt_box_body` region: a prompt box
exists when the visible grid holds at least two horizontal-rule lines (the
second counted from the bottom is its top border). It counts every rule line on
the visible grid: the dialog's own frame, transcript lines above the dialog, and
quoted model text alike. A rule that uses the matcher is skipped while the
screen is not part of the detection context, so a stale screen never reads as
"no composer".

The matcher therefore only narrows well for a dialog that draws no rule line of
its own, and even then two quoted rule lines on the screen defeat it. A dialog
that draws one rule (Claude's approval dialog draws one full-width rule) is
defeated by a single quoted rule line anywhere on the screen: the rule stops firing, the session reads unblocked, and
`refuse_while_blocked` no longer applies. Check the recorded screen of the
dialog before relying on the matcher, and keep the text matchers of such a
dialog sufficient on their own.

The matcher lives in the detection manifest, which the descriptor key gates
cannot see. A descriptor whose manifest uses it without listing the feature is
refused with `runtime_feature_unsupported` naming `detect_manifest`, and a core
that predates the feature refuses a package that lists it for the same reason
before it reads the manifest. The official packages do not use the matcher yet.

## Declaring program status

A detection manifest opts in to OSC 7501 program-status evidence with a table:

```toml
[program_status]
app = "my-agent"      # 1-32 characters of [A-Za-z0-9_.+-]
answer_probe = true   # optional, default false
authority_from = "1.2.0"   # optional MAJOR.MINOR.PATCH
stale_after_ms = 30000   # optional 1..=3600000, milliseconds
```

`authority_from` makes the records authoritative only for a runtime release at
or above it, as probed by the launch's `version_probe`; below it, or with the
release unknown, the worker answers no probe, records are ignored and the
screen decides. Without the key the records are authoritative for every
release. The feature `program-status-gate-v1` owns the key and a rule's
`below_authority = true`: a package whose detection manifest declares
`authority_from`, or has a rule with `below_authority = true`, without
listing the feature in `requires` is refused with
`runtime_feature_unsupported` naming `detect_manifest` (the same refusal an
older core gives a package that lists the feature). An explicit
`below_authority = false` is the same as absent and needs no feature.

`stale_after_ms` bounds how long a held record may disagree with the screen
before the screen decides: a `blocked` record over an idle or working screen
with no dialog, a `working` record over a weak blocker, an `idle`/`done`/`error`
record over a working spinner. While stale the detector arbitrates as if no
record were held, until the next root record. Every transition and
`agent_state` event published under the fallback carries the frozen fallback
(`record_state`, `record_age_ms`, `rule_id`, `screen_state`), and
`session.detection` reports it in its status; only their presence matters,
program text never travels in them. Only the manifests that need it
declare the key; the feature `program-status-staleness-v1` owns it, so a
package that declares it must require the feature.

A rule may set `below_authority = true` (only with `authority_from`, and only
in a package that lists `program-status-gate-v1`): it serves
releases below the gate and is skipped for activity while the gate is open and a record is held, so
the record decides working and idle there; with no record held the rule applies as without the gate. Dialog and blocked rules never set
it. Input readiness still evaluates the rule, so a prompt box that releases the
first input keeps doing so.

`app` names the program whose root records the detector holds; records of any
other app, records without an app and records of children (an `id=` pair) are
ignored. `answer_probe = true` makes the session worker answer the program's
`ESC ] 7501 ; ? ESC \` probe, which programs such as Claude Code and Pi wait
for before they report, also when a person starts the program by hand below a
shell session (the worker answers only while a process of the PTY foreground
group matches the runtime's `[process]` matchers); leave it off for a program
that reports without a probe (Codex). A rule may set `overrides_program_status = true`: while a record is held
it is evaluated like any other rule and, as the screen winner, beats a
non-blocked record (for a state the program reports misleadingly); with no
record held it is skipped, so the screen reads as it would without the rule
(since 0.39.0; earlier cores evaluate the rule whether or not a record is held,
so a package that ranks such a rule above a blocker also lists a 0.39.0 feature
in `requires`, as the official Codex package does). The table and the flag are rejected when malformed, and a rule
flag without the table is an error.

A rule may set `skip_state_update = true` (since 0.47.0, feature
`detect-skip-state-v1`, which a package that uses the key must list in
`requires`) to mark a viewer overlay such as a transcript pager. It is chosen by
priority like any rule and hides the lower-priority rules while it wins, but the
detector then keeps the previous state: streaming output behind the viewer
publishes no `working` from the byte fallback, a pending candidate survives
unconfirmed and unreset, the evidence age is not refreshed, the staleness clock
does not run, and the winner is no idle evidence for `manifest_idle` readiness.
A held record still publishes its own state. `state` stays required; it names
what the overlay shows, for diagnostics. The key cannot be combined with
`visible_blocker` or `overrides_program_status` (a rule cannot both withhold and
assert state), and an explicit `false` is the same as absent. "Authoritative
visible working or idle" over a held record is `overrides_program_status` with
the two-rule pattern (one plain rule, one copy with the flag), not a new key.

A blocked rule that sets `visible_blocker = true` names a dialog the user must
answer, drawn on the screen. It outranks a held record, and it holds `blocked`
while the agent keeps writing output that changes no screen text (cursor
moves, cursor show/hide, a redraw of the same frame), with or without a record
held. A blocked rule without the flag (loose transcript text) and a
title-sourced blocker alone do not: bytes over them read as working. A
`visible_blocker` title or progress rule that outranks a dialog rule still holds
`blocked` while the screen alone names a `visible_blocker` dialog; the state's
source is then `osc_title` or `osc_progress`, the winning rule's. Set the flag on every rule that matches a
real dialog.

The record is arbitrated with the screen rules (a visible dialog always wins
over a non-blocked record; a `blocked` record always wins; `working` reads
working; `done`, `idle` and `error` read idle), reported as `state_source =
osc_progress`, never used for input readiness, and dropped on `clear`, on a
detector reconfigure and after a lag resync. See "Agent state detection" in
`docs/architecture.md`. A host profile can switch the feature off for a
program that has an own switch (`PI_PROGRAM_STATUS=0`,
`CLAUDE_CODE_DISABLE_TERMINAL_TITLE=1`); detection is then screen-only. The
official Pi, Codex and Claude packages declare the table; the other official packages do not yet.

## Versioning official packages

The `version` of an official package's `runtime.toml` names its archive. Two
different archives under one `package_id@version` cannot be told apart by
version, so any change to the archive of an official package (its descriptor,
manifests, hooks, or any other file in `runtime-packages/<p>/`) needs a
version above every version the last published release shipped for that
runtime. The pull request job `package version bump` enforces the rule with
`cargo xtask package bump`: it fails when the archive differs from every
released archive and the version is not strictly greater than the released
versions by semver precedence, so `1.0.0` after a released `1.0.0` fails, and
so do `0.9.9` and `1.0.0+build.1` (build metadata does not count).

- Bump the patch number for a fix, the minor number for an additive change such
  as a newly declared section, and the major number for a change that breaks
  installed sessions or hosts. Any bump above the released version satisfies
  the check.
- A package that is new to the release has no released version to exceed and
  passes. A package whose archive equals a released one needs no bump.
- The gate compares with the last published release at or below the workspace
  version, so it keeps working while the next version is being prepared. When
  the release catalog cannot be fetched, the job warns and the gate is
  undecided; a catalog that is present but does not verify fails it. A signed
  catalog carries an expiry, so once the last release's catalog has expired
  the gate fails every pull request until a newer release is published.

## Selecting a package version

`<package>` is a package id. Several versions of one id can be installed side by
side; narrow with `--digest <full digest or hex prefix of at least 12
characters>` and `--version <v>`.

- `inspect` with no narrowing shows the selected version, or errors listing the
  candidates when none is selected.
- `select`, `enable`, `disable`, and `uninstall` never guess: an ambiguous
  selection is the error `plugin_selector_ambiguous`, listing the candidates.
- A new version installed with `install` becomes selected only when it is the
  first version of its id. `update` installs enabled and selected and keeps the
  old version installed; `select` rolls back or forward. Profiles keep the
  digest they pinned, so an update never changes a pinned profile.
- `update` requires the id to be installed and the archive to declare the same
  package id.

### Incompatible updates stay installed but unselected

Sessions launched from an older version keep reporting through that version's
integration handler and hook schema until they end, so a version whose
integration differs cannot become the selected one while something still
references the old version. The integration of a version is the pair of its
`[integration]` handler id and hook schema id, or none; versions of one package
are compatible only when the pairs are equal (adding or dropping an integration
is a difference too), with two exceptions: `claude-hook-v1` and
`claude-launch-hook-v1`, and `codex-hook-v1` and `codex-launch-hook-v1`, with
the same hook schema are compatible, because a launch of the launch delivery
injects nothing while the install delivery's hooks are registered, so a session
of either version reports exactly once; and a
handler that injects its hooks at launch is compatible with a version that
declares no integration, because that older version installed nothing and the
launch hook writes only session-private input. A retained version whose
descriptor or root cannot be read counts as incompatible.

- A version is *held back* while a live, lost or resumable session or a host
  profile pin (the references that block `uninstall`) uses another version of
  the same package with a different integration. `plugin select` then fails with
  `package_integration_incompatible` and changes nothing. `plugin install` and
  `plugin update` still install the archive (enabled), report it as not
  selected, and name the digest it waits on; `update` exits with the select
  error because it promises a selected version. `plugin list` shows
  `selection blocked`, `plugin inspect` shows the `Selection:` line and the
  hook schema, and `plugin doctor` reports a `selection blocked by <digest>`
  finding.
- The selected version keeps serving fresh launches and nothing falls back to
  another package. A pinned profile or session still resolves from exactly its
  digest.
- **Revoked digests.** When a later signed catalog revokes the digest of an
  installed official package (the catalog is recorded by `plugin install
  --release`, `plugin update --catalog`, setup or upgrade), the package is
  refused for fresh launches (a pinned profile included), resume and relaunch of
  stored sessions, `plugin select`, enabling and `plugin profile bind` with
  `package_revoked`. The selection is never moved on its own: run `pohunek
  plugin select` for another installed version, or install a release that
  carries a new package. A session already running from the digest keeps
  running; `session list` flags it with a `hook` warning (`detail` `package_revoked digest=<digest>`) and `plugin
  doctor` reports the package as `revoked`. A command of a revoked
  catalog-authorized package is not run: `command.run` fails
  `command_unavailable`. Packages installed by explicit
  digest or linked are not affected. `integration doctor --agent hermes`
  reports the revoked Hermes package in its `asset_source` check. `plugin doctor`
  lists the sessions that still run from a revoked digest, and an unreadable
  `revoked-digests.json` fails it with `package_revocations_unreadable` (fix the
  file's mode or owner, or restore a copy; a damaged file, or one a newer
  release wrote, is cleared by removing it and installing the latest release
  catalog again with `plugin install --release`, which records its revocations
  anew, while a revocation that no later catalog repeats is lost). The upgrade preflight reports a stopped or live
  session on a revoked digest as `already_not_resumable` (`package_revoked`).
- The state is derived at each call from the registry and the sessions, never
  stored, so a daemon restart recomputes it. It clears when the last reference
  to the old version is gone (stop and remove the sessions, unpin or rebind the
  profiles, or uninstall the old version); the package is then selectable, but
  nothing selects it for you: run `plugin select` (or `plugin update` again).
  While a `metadata.jsonl` line that may pin a package cannot be read, every
  installed version counts as referenced, so a version stays held back with no
  session or profile naming it and `uninstall` fails with
  `package_retention_uncertain`. The line is moved by hand: see the runtime
  package recovery runbook. The
  offline `ensure` step reads the store the same way: it never searches such a
  line for a digest, judges every installed version while one exists and names
  the command in the refusal it causes.
- `package.bind_profile` (the wire method behind `plugin profile migrate`)
  refuses to pin a version whose integration is not compatible with the selected version
  of its package or from another referenced version (the pin being replaced does not count), with the same error, because the pin would be a retained
  reference next to an incompatible selected version.
- A launch that resolved the previously selected version just before a select
  committed is refused with `runtime_package_changed`; retry it.

## Official aliases

An official package serves `codex`, `claude` or `hermes` as soon as it is
installed, enabled and selected; `plugin disable` or `plugin uninstall` leaves
the alias unserved. `plugin list` shows the serving package: the selected,
enabled `official` package whose runtime is the alias; without one nothing
serves it.

`codex`, `claude` and `hermes` have no built-in. Without its package, `session
new --agent codex` (or `claude`, `hermes`) is `agent_profile_not_found`, a host
profile with `base = "codex"` (or `"claude"`, `"hermes"`) and no
`package`/`digest` keys is `runtime_not_installed`, and `integration install
--agent codex` (or `claude`) is `runtime_not_installed`; each recovery hint names
`pohunek plugin install runtime/packages/<runtime>.tar.zst --catalog
runtime/runtime-catalog.json` (the profile hint then names `plugin profile
migrate <name>`). When the official package of that runtime (package id
`pohunek.runtime.<runtime>`) is installed but cannot be loaded,
the unpinned profile's launch is `runtime_incompatible` instead, and its
recovery names `pohunek plugin doctor` and then the migration, never the
install: a reinstall of the same archive is refused. `integration status`, `doctor` and `uninstall --agent codex`
(or `claude`) still reach the config home of the earlier built-in, so hooks
pohunek installed there can be reported and removed without the package. A
foreground `codex`, `claude` or `hermes` in a shell session and one started
outside pohunek are recognized only through the package's detection manifest
(and the Codex and Claude `[transcripts]` table), so without the package they
are not observed as that agent. A session launched from the built-in Codex,
Claude or Hermes of an earlier release is refused with
`runtime_builtin_removed` on resume and every interaction (input,
attach, resize, rename, metadata) while nothing serves its runtime id; once the
package is installed, the official package adopts the session, live or stopped,
when the session's launch pin names the package id; the package version may
differ. The live session accepts input again, and its hook reports and processes
are attributed through the package. Resume runs through the package when
it honors the session's recovery contract: the same native reference kind and a
hook-reported (not core-assigned) reference. The relaunched run is pinned to the package
digest. A session whose contract the package cannot honor, and a
session record that names no package (v0.33.0), answer `runtime_served_by_package`;
the migration is a new session: `pohunek session new --agent <alias>`, which the
package serves. No command rebinds a session to another runtime source. Stop and
remove still work. The upgrade's runtime step installs the release's packages
and pins the profiles to them in the same run, so the manual `plugin install`
and `plugin profile migrate` steps are the fallback (see the
[update runbook](../runbooks/update-after-release.md#official-runtime-packages-during-an-upgrade)).
`pohunekd upgrade-preflight` reports an adoptable built-in
session as `adoptable`. A session that no package adopts is reported as
`would_lose_recovery` with code `runtime_source_not_served`, so `pohunek service
upgrade` refuses until `--accept-runtime-loss` is given. A session whose worker
runs a release before 0.34.0 journals no hook schema; if that worker journaled
an active identity, the identity cannot be verified, so the session is not
reattached: the preflight reports `would_not_be_adopted` with
`worker_identity_unverified`, and startup reports the runtime as a `conflict`
(`active_identity_provider_invalid`). Stop such a session with the running
release before the upgrade, or accept losing its runtime. A host profile on
that base can be pinned with `plugin profile migrate` once the package serves
the base (`package_profile_target_invalid` before). A migrated schema-1 binding
stays unpinned, so it is refused the same way.

## Disable

`disable` blocks fresh launches of the package, including launches through a
profile that pins the digest and relay-approved profiles. It does not stop live
sessions, and an existing session pinned to the package can still be resumed.
`enable` allows fresh launches again.

## Uninstall

The daemon refuses to uninstall a digest a live, lost, or resumable session or a
host profile pins (`package_referenced`). A package whose root fails
verification is removed only with `--remove-modified`; a root that verifies is
refused on that path (`package_root_intact`), so uninstall it without the flag.

## Doctor

`doctor [<package>]` verifies every installed package root and reports faults,
package roots on disk without a registry record, and pins of digests that are
not installed. It exits with status 1 when any finding exists and 0 otherwise.

## Profile migration

A host agent profile (`<config dir>/agents/<name>.toml`) keeps `base =
"<runtime id>"`. When an installed package serves that runtime, the profile
must also carry an explicit pin: `package = "<package id>"` and `digest =
"sha256:<64 hex>"`. A profile whose base is served by no installed package
carries neither. A profile moves to another digest only through
`pohunek plugin profile migrate`, never through `plugin update` or `plugin
select`.

`pohunek plugin profile list [--json]` shows every `agents/*.toml` with its
base, pinned package, and digest (abbreviated in the table, whole in JSON) and
one state:

- `builtin`: the base is `shell`, the one runtime built into the daemon;
  nothing to do.
- `pinned`: the pinned digest is installed and serves the base.
- `needs_migration`: an installed package serves the base but the pin is
  missing, incomplete, or names a package that does not serve the base.
- `package_not_installed`: the profile pins nothing, its base is not built in,
  and no installed package serves it, so its launches fail with
  `runtime_not_installed`. The detail names the recovery: for `codex`,
  `claude` or `hermes` the install of the official package from the release
  archive, for any other base a package that serves it, then
  `pohunek plugin profile migrate <name>`.
- `package_unavailable`: either the pinned digest is installed but its root or
  descriptor fails verification, so the daemon reports no runtime for it; or
  the profile pins nothing, no installed package serves its base, and an
  installed package that may serve it cannot be loaded. For `codex`, `claude`
  or `hermes` only an official package counts, because only one can serve an
  official alias. The repair depends on the fault (a missing root is restored
  by reinstalling the same archive, a modified one refuses that reinstall), so
  the detail names `pohunek plugin doctor`. A pinned profile needs only the
  repair, because it already names the digest; an unpinned one is then
  migrated.
- `pin_not_installed`: the pinned digest is not installed.
- `preset`: a preset of another profile, which carries no pin of its own.
- `unreadable`: the file is a symlink or special file, is not owned by you, is
  group- or world-writable, is not valid TOML, or has an invalid `base`,
  `package`, or `digest`.

`pohunek plugin profile create <name> --base <runtime> [--home <abs-path>]
[--arg <a>]... [--secret-env <NAME>]... [--replace <sha256:...>] [--dry-run]
[--json]` creates a profile through the daemon's `package.create_profile`
method, under the same lifecycle authority, so a concurrent uninstall of the
target either runs first (`package_profile_target_invalid`) or is refused with
`package_referenced`. `--home` is written to the `[config_home]` `env` variable
the package descriptor declares, so a base without that table takes no home
(`package_profile_home_unsupported`) and one with a `subdir` is refused
(`package_profile_home_invalid`). The file is written at mode 0600; the other
refusals are `package_profile_exists`, `package_profile_digest_mismatch`,
`package_profile_credential_literal` and `package_profile_dir_unsafe`. A daemon
without the method (`package_create_profile_supported`) is sent nothing.
`--options-file <path>` adds `[options]` tables (sent as `options_toml`, behind
`package_create_profile_options_supported`), and `--preset-of <parent> [--opt
OPTION=CHOICE]... [--locked]` writes a preset of an existing profile through
`package.create_preset` (behind `package_create_preset_supported`) instead; a
preset carries no pin, so `plugin profile migrate` refuses it and its parent
is migrated.
`pohunek plugin profile rm <name> --digest <file digest>` removes a profile
through `package.remove_profile` (behind `package_remove_profile_supported`)
under the same exclusive authority, so removing a profile that pinned a
package releases that pin; a package-served runtime name itself has no file
and is refused with `package_profile_package_runtime` (use `plugin disable` or
`plugin uninstall`).

`pohunek plugin profile migrate <name> [--digest <d>] [--yes] [--json]` pins
the profile through the daemon's `package.bind_profile` method; the command
never writes the file. The daemon applies the pin under the same exclusive
package lifecycle authority as install, select and uninstall, so a concurrent
uninstall of the target either runs first (the bind then fails with
`package_profile_target_invalid`) or is refused with `package_referenced`.
The target is the installed package with the given digest (the full
`sha256:<64 hex>` or a unique prefix of at least 12 hex characters), which must
serve the profile's base and load without a fault. Without `--digest` it is the
one selected, enabled package serving the base; none or several is an error,
never a guess. The command first asks the daemon for a dry run, prints the
profile, base, package version, digest, and current pin, and changes nothing
until repeated with `--yes` (`consent_required` otherwise); the consented call
names the digest and the current pin the preview showed. A profile pinned
differently since is refused (`package_profile_pin_changed`, nothing written) and
the command is run again to review it. A daemon that predates this check
(`package_bind_profile_expected_supported`) is not sent the pin: the bind is
unconditional, as before, and the command prints a note on stderr that a pin
made since the preview is overwritten. A base served by a built-in (`shell`) is
refused (`package_profile_base_builtin`), as are a missing profile
(`package_profile_not_found`), one the daemon cannot accept as a profile file
(`package_profile_unusable`: symlink, hard link, wrong owner, group- or
world-writable, too large, not valid TOML) and one edited while the bind ran
(`package_profile_changed`). A profile that already pins the target is reported
as `unchanged` with exit status 0 and is not written.

Only the `package` and `digest` keys are rewritten: existing ones are updated in
place, missing ones are inserted directly after `base`, and every other byte of
the file (comments, `[env]` values, ordering) is kept. The daemon reads the
profile with the same loader that serves launches and the retention scan, writes
the new text to a temporary file in the agents directory (mode narrowed to at
most `0600`), and renames it over `<name>.toml`: the name resolves to either the
old or the new complete file at every instant, with no interval in which the
profile is missing. Immediately before the rename the file is compared with what
was read and a changed profile is left as found. A temporary left by an
interrupted run never ends in `.toml`, is never loaded, and is removed by the
next bind. Profiles can hold secret `[env]` values, so nothing prints file
content or values; a parse failure is reported as a line number and message
only.

The commands work on this machine only (`--host` is rejected) and need the
agents directory to be owned by you and not group- or world-writable. A
migration changes the profile's revision on the daemon side, so a relay approval
of the previous revision goes stale.

## Shell completion

Dynamic completion (`pohunek completions <shell> --dynamic`) completes package
ids and `--digest` values from the local daemon within a short deadline, and
`plugin profile migrate` completes profile names from the agents directory
(names only, no daemon). Completion never starts the daemon and stays silent
when the daemon is unreachable. Archive and catalog arguments complete as files,
`link` as a directory.

## Calling a command

`command.run` takes a package id and a command name and returns the program's
stdout, verbatim, once the program exits with status 0. A call carries no
argument, environment variable, working directory or input, so it can run
nothing but the fixed argv the owner reviewed at install. The daemon resolves
the id to the selected, enabled version, verifies its package root against the
archive digest again and runs the declared program with a cleared environment
(`PATH` of the agent launches, a private `HOME`, the `XDG_*` directories,
`TMPDIR`, `LANG=C`, `LC_ALL=C`), a private scratch directory as the working
directory and a closed stdin.

- **Limits.** `timeout_ms` (at most 60 s) and `max_output_bytes` (at most
  128 KiB) lower the ceilings and default to them. One run per command and four
  per host at once; a call over a limit fails with `command_busy` and does not
  queue. The program's process group is killed on timeout, on too much output,
  after it exits and on daemon shutdown.
- **Who may call.** The local socket may call every declared command. An overlay
  peer may call only a command declared `expose = "peers"`; a `local` command
  fails with `command_not_exposed`. The method is not served on a relay path.
- **Errors.** `command_package_not_installed`, `command_not_selected`,
  `command_not_declared`, `command_not_exposed`, `command_package_disabled`,
  `command_busy`, `command_failed` (with `details.process_exit` holding
  `exit_code` or `signal`), `command_timed_out`, `command_output_too_large`,
  `command_output_not_utf8` and `command_unavailable`. A daemon that does not
  implement the method, one of an older release included, makes a client report
  `command_unsupported`.
- **Limits of the isolation.** The program runs as the owner, like an agent. A
  program that calls `setsid()` or double-forks leaves the process group the
  daemon kills and lives until the daemon's unit stops.

`plugin inspect` lists a package's commands with their exposure, so an owner can
review them after install.

From a shell, `pohunek host command run <host> <package> <command>` makes the
call on a named host (`local` or an overlay peer), with `--timeout-ms` and
`--max-output-bytes` for the two caps and `--json` for the full reply. The CLI
offers no way to pass an argument, environment variable, working directory or
input. It prints the program's stdout verbatim and exits 0; each error class
exits with a status of its own, so a script can branch without parsing text:
40 `command_unsupported`, 41 `command_package_not_installed`, 42
`command_not_selected`, 43 `command_package_disabled`, 44
`command_not_declared`, 45 `command_not_exposed`, 46 `command_busy`, 47
`command_failed`, 48 `command_timed_out`, 49 `command_output_too_large`, 50
`command_output_not_utf8`, 51 `command_unavailable`, 52 any other `command_*`
code (a newer daemon's error this CLI does not know). The program's own exit
status or signal is in the `--json` error's `details.process_exit`, not in the
exit status. Any other failure exits 1 and a usage error 2.
