# Install pohunek manually

The [README](../README.md#install-with-an-agent) has a prompt that lets a
coding agent run these steps for you. This page is the manual path: release
archives, the login service, building from source, and a first session. The
[setup guide](knowledge/guides/setup.md) covers configuration and `pohunek
doctor` checks in depth; the [macOS runbook](knowledge/runbooks/install-on-macos.md)
covers Homebrew, Gatekeeper, upgrade, and removal on a Mac.

## Release archives

Each release publishes `pohunek-cli-*` and `pohunek-daemon-*` archives for
x86_64 and Arm64 Linux, each with glibc and MUSL. Every
archive contains its license, the README, the reference pages under `docs/`
(features, install, CLI, SDK, development), and the offline knowledge
documentation under `docs/offline/`.
Daemon archives contain `pohunekd`, `pohunek-sessiond`, `pohunek`, and the
`packaging/install-daemon.sh` wrapper around `pohunek service install`, plus
`runtime-catalog-anchor.json`, the runtime-catalog trust anchor that the daemon
reads from the directory of its executable. The CLI archive does not
contain it. x86_64 Linux daemon archives also contain `pohunek-sandbox` and
`pohunek-sandbox-guest`, statically linked programs of sandboxed sessions, which
no release starts yet. A release daemon archive also carries a `runtime/` directory with
the signed `runtime-catalog.json` and, for every Linux target and the
Apple Silicon target, `runtime/packages/<runtime>.tar.zst` and
`runtime/attestations/<runtime>-<target>.json`. The `MANIFEST` covers these files.
Every CLI and daemon archive is packed deterministically
(members sorted, root-owned, stamped with the tagged commit time) and carries a
`MANIFEST` with the SHA-256 of every member; the daemon installer verifies
it, the host OS and architecture, and member permissions before they run or
change anything.

macOS on Apple Silicon (macOS 14 or newer, tested on macOS 15) is a supported
platform. Each release publishes
`pohunek-cli-<v>-aarch64-apple-darwin.tar.gz` and
`pohunek-daemon-<v>-aarch64-apple-darwin.tar.gz`, each with a `.sha256`. They are
ad-hoc signed (the `MANIFEST` says `signing adhoc`), not notarized, and carry no
Developer ID. The daemon archive carries the signed runtime catalog and the
official runtime packages, as the Linux daemon archives do. A build made with `packaging/macos/package --development` is
unsigned, named `...-unsigned-development`, and never released. The install,
upgrade, rollback, uninstall, log, logout/reboot, and Gatekeeper procedures are
in the [macOS install runbook](knowledge/runbooks/install-on-macos.md).

Every release asset (Linux, macOS, and SDK archives and tarballs, the runtime
package archives, `runtime-catalog.json`, the attestation documents,
`release-inventory.sha256`, and the `.sha256` checksum files) has a GitHub
build-provenance attestation. `release-inventory.sha256` lists every other asset
of the release in `sha256sum -c` format. A release becomes visible only after all
of them were uploaded and verified. Verify a download with:

```bash
gh attestation verify <file> --repo zajca/pohunek
```

Install on macOS with Homebrew:

```bash
brew install zajca/pohunek/pohunek    # tap zajca/homebrew-pohunek, formula pohunek
pohunek setup
```

Run `pohunek service upgrade` after every `brew upgrade pohunek`, and
`pohunek service uninstall` before `brew uninstall pohunek`. The formula does not
touch launchd itself.
The formula installs the binaries, the catalog trust anchor and the release's
`runtime/` catalog, not the archive `MANIFEST` or `packaging/`; `pohunek setup` therefore does not verify the Homebrew layout, and the
formula checksum and `gh attestation verify` are what rule out tampering.

Or install from the archive: download the daemon archive with `curl -fLO` (curl
sets no quarantine attribute), check it with `shasum -a 256 -c` and
`gh attestation verify`, extract it, and run `./packaging/install-daemon.sh`.
A file downloaded through a browser gets `com.apple.quarantine`, and Gatekeeper
blocks it because it is not notarized; see the runbook before removing the
attribute.

On Linux, download from [Releases](https://github.com/zajca/pohunek/releases),
unpack, and install the daemon archive with `packaging/install-daemon.sh` (see
below). If you copy the binaries onto your `PATH` by hand instead, copy
`runtime-catalog-anchor.json` next to `pohunekd` as well: the daemon reads the
anchor only from the directory of its own executable, and without it official
runtime packages are refused with `official_trust_unavailable`.

Protocol v2 was a one-time coordinated pre-1.0 boundary. Before that M1
transition, every CLI, SDK, custom client, and local or remote
daemon had to cross together. The legacy integer-v1 envelope and fixed
`codex`/`claude` notification-policy fields have no compatibility shim (the notification policy itself is gone since protocol 5). Once a
fleet is on v2, peers negotiate their highest overlap: M2 and this M3 plugin do
not raise the public protocol version or require a second coordinated boundary.
Do not binary-downgrade a host after it has persisted Hermes enum values or the
provider-keyed notification policy; recover by upgrading forward instead.

A completed upgrade to 0.36 cannot be rolled back to 0.35.2 by installing the
older archive; the ordered procedure is in
[update after release](knowledge/runbooks/update-after-release.md#roll-back-after-a-completed-036-upgrade).

Before it changes anything, the wrapper verifies the archive with
`packaging/verify-archive`. The verifier runs `id` from a fixed list of system directories, never from
`PATH`: `/usr/bin`, `/bin` and, on NixOS, the system profile
`/run/current-system/sw/bin`. A directory counts only when the directory it
resolves to is closed to group and others and owned by root or by the installing
user. A host with no such `id` is refused with `no trusted id found in <list>`
before anything is changed.

For the daemon component, run the included `packaging/install-daemon.sh`. It
calls `pohunek service install` (or `pohunek service upgrade` when a service is
already installed and no interrupted install is pending), which:

- copies `pohunek`, `pohunekd`, `pohunek-sessiond`, the sandbox programs the
  archive has, the archive's
  `runtime-catalog-anchor.json` and its `plugin-index-channel.json` (both mode
  `0644`; a build without one installs without it, an anchor that is not valid
  is refused with `service_staged_anchor_invalid`, and a channel file that is
  not valid with `service_staged_index_channel_invalid`; a daemon without the
  channel file refuses installs by plugin id) into
  `<prefix>/libexec/pohunek/<version>/` and installs `<prefix>/bin/pohunek`; a
  fresh install uses `POHUNEK_INSTALL_PREFIX` (default `~/.local`), an upgrade
  keeps the prefix recorded in `service.toml` and refuses a different
  `POHUNEK_INSTALL_PREFIX`;
- writes `~/.config/pohunek/service.toml` (mode `0600`) with every deadline,
  the agent environment allowlist, and the installation namespace; keys it does
  not know are reported as warnings and kept, except in `[namespace]` and
  `[environment]`, where they are refused;
- registers the daemon as the only login service: the systemd user unit
  `pohunek-<ns>-daemon.service` and slice `pohunek-<ns>-sessions.slice` on Linux
  (systemd 255 or newer; the user manager must offer a session bus, which on
  Debian-family systems installed without recommended packages, for example the
  Debian genericcloud images, needs the `dbus-user-session` package; without it
  the install fails with `supervisor operation connect is unavailable`), or the launchd agent
  `~/Library/LaunchAgents/io.github.zajca.pohunek.<ns>.daemon.plist` on macOS;
- waits until the daemon job's own process answers on the socket, and journals
  every step in `~/.local/state/pohunek/service-install.json` so an interrupted
  run resumes or rolls back (an install that fails from the registration step on
  is kept pending for a rerun or `pohunek service uninstall` instead).

The daemon starts each session worker as its own native job per worker
generation (a systemd transient unit, or a launchd job whose definition stays in
`~/.local/state/pohunek/launchd/`), so an upgrade restarts only the daemon while
live workers keep running from their versioned directory. Agents receive only
an allowlisted base environment (`[environment] allowlist` in `service.toml`)
rather than the daemon's whole environment. `pohunek service uninstall` refuses
while sessions are live unless `--stop-sessions` is given, and keeps durable
metadata unless `--purge` is given. `pohunek service check`, `upgrade` and
`uninstall` also refuse with `service_workflow_units_installed` while units of the
removed workflow plugin feature remain in the unit directory (systemd
`pohunek-<namespace>-wf-*.service` and `.timer`, launchd
`io.github.zajca.pohunek.<namespace>.wf.*.plist`); the error names each one. Stop
and delete them (`systemctl --user disable --now <unit>` and
`systemctl --user daemon-reload`, or `launchctl bootout gui/$(id -u)/<label>`),
then retry.

Claude Code 2.1.309 is the supported floor. On a host whose `claude` is older,
upgrade Claude Code first, then run `pohunek service check` and
`pohunek service upgrade`; with an older Claude the upgrade refuses a session
that launches from it unless `--accept-runtime-loss` is given.

`pohunek service upgrade` first runs a read-only preflight with the new
binaries. It judges every live session and every stopped session that keeps
native resume, and refuses while one would lose its recovery or would
not be adopted by the new daemon (`service_upgrade_sessions_at_risk`, listing
each session with a reason code). The same preflight carries the release's
official runtime plan: the packages the upgrade installs and the profiles it
pins. The upgrade installs and pins them in the same run, so a host on an older
release needs no manual package migration: one `pohunek service upgrade` moves
its built-in Claude Code and Codex profiles to the packages, adopts its live
sessions, leaves its stopped sessions resumable (a resume relaunches them from
the package digest), and reinstalls the hooks. A host already on official
packages gets the release's versions: profiles pinned to an older version of the
same official package are repinned, and its stopped sessions move to the newer
version on their next resume, see the update runbook. An accepted risk is remembered:
after `--accept-runtime-loss` the completed upgrade records each verdict the daemon binds to a
scope, and the next upgrade lists the identical risk as previously accepted instead of refusing
(see the update runbook); no session is changed by that. `--accept-runtime-loss` is only
for a session the new daemon cannot adopt, after you have reviewed the session
list; it never overrides a plan the release cannot apply
(`service_upgrade_runtimes_refused`, before anything is stopped) or a store the
new daemon would refuse to start with. See the
[update runbook](knowledge/runbooks/update-after-release.md).

A host that still runs the pre-service install (a `pohunekd.service` unit with
`pohunek-session@` template workers) is refused by the installer before
anything changes: install release v0.40.1 first, which migrates it to the
service-managed daemon, then run this release's installer. A pending
`migrations/durable-session-workers.json` manifest, which only v0.40.1 imports,
is refused the same way. The whole run holds
the service transaction lock (`pohunek service lock`), and `pohunek service
check` first confirms that the final install or upgrade would accept `HOME`,
the XDG roots, the prefix, and every directory it writes. See the
[operations runbook](runbooks/durable-session-workers.md).

Or build from source (Rust 1.96+):

```bash
git clone https://github.com/zajca/pohunek.git
cd pohunek
cargo build --release --locked \
  --bin pohunek --bin pohunekd --bin pohunek-sessiond
```

## Quick start

```bash
# 1. Download the daemon archive for your platform from Releases, check it
#    with its .sha256 and `gh attestation verify` (see "Release archives"),
#    and extract it.
cd pohunek-daemon-<version>-<target>

# 2. Set up the host. Run the pohunek of the extracted archive: it installs the
#    login service from this directory, the official runtime packages and
#    hooks for the agents on the service PATH, and the missing config files.
#    It previews every change and asks once; --yes applies unattended.
./pohunek setup

# 3. Start an agent session and attach to it
pohunek session new --agent claude --name "fix-login-bug"
pohunek attach <session-id>        # Ctrl-] detaches, the agent keeps running
```

`pohunek setup` reports every requirement it cannot meet with one next step:
an agent that is not on the service `PATH`, a config home that does not exist
yet (Claude Code creates `~/.claude`, Codex `~/.codex`, on their first run), or
a platform whose release carries no package for a runtime. Run `pohunek setup`
again after you install an agent: it installs only what is missing, and on a
ready host it changes nothing. The [CLI reference](cli.md#host-setup) describes
each step, and the sections below cover the same steps one at a time
(`pohunek service install`, `pohunek plugin install`, `pohunek integration
install`).

For an isolated feature branch, let the daemon create a dedicated worktree. To
run Codex there, install its package; the Codex package injects its hooks into
every launch, so nothing is written into Codex's config home (`CODEX_HOME`, else
`~/.codex`):

```bash
pohunek plugin install runtime/packages/codex.tar.zst --catalog runtime/runtime-catalog.json --yes
pohunek session new --agent codex \
  --repo ~/Code/myapp --branch feat/retry-logic --base-branch main \
  --input "Add retry logic to the API client, then run the tests."
```

## Install official runtime packages from the release archive

Each Linux daemon archive carries the official runtime packages of its release
and the signed catalog that authorizes them:

```text
pohunek-daemon-<version>-<target>/
  runtime-catalog-anchor.json        trust anchor, installed beside pohunekd
  runtime/runtime-catalog.json       signed catalog of this release
  runtime/packages/pi.tar.zst        official Pi package
  runtime/packages/codex.tar.zst     official Codex package
  runtime/packages/claude.tar.zst    official Claude Code package
  runtime/packages/hermes.tar.zst    official Hermes Agent package
  runtime/attestations/<runtime>-<target>.json
```

The same catalog and package archives are also published as separate release
assets (`runtime-catalog.json`, `pohunek-runtime-<runtime>-<version>.tar.zst`).
Every catalog entry pins its package to exactly the core version of its release
(`core = "=<version>"`). Current releases list every Linux target (x86_64 and
Arm64, glibc and musl) and the Apple Silicon target.

1. Install or upgrade the daemon from this same archive with
   `./packaging/install-daemon.sh`. A catalog from a release other than the
   running daemon's is refused with `package_incompatible`, or with
   `package_untrusted` when it is older than a catalog this host has already
   accepted.
2. Run `pohunek doctor` and check that `catalog_trust_anchor` is `ok`. `warn`
   means the daemon has no anchor (`official_trust_unavailable`), `fail` means
   the anchor cannot be trusted (`official_trust_anchor_invalid`); see the
   [runtime package recovery runbook](knowledge/runbooks/runtime-package-recovery.md).
3. From the extracted archive directory, review what a package declares. The
   command prints the package id, version, digest, trust origin and the program
   and arguments the daemon will launch as you, then fails with
   `consent_required`; nothing is installed:

   ```bash
   cd pohunek-daemon-<version>-<target>
   pohunek plugin install runtime/packages/pi.tar.zst --catalog runtime/runtime-catalog.json
   ```

4. Install it by repeating the command with `--yes`, and check the result:

   ```bash
   pohunek plugin install runtime/packages/pi.tar.zst --catalog runtime/runtime-catalog.json --yes
   pohunek plugin list
   pohunek host inspect local --json
   ```

The CLI resolves both paths and the daemon on this machine reads them; the
command is local only and refuses a remote `--host`. The daemon verifies the
catalog signature against its anchor, refuses a catalog older than the newest
one it has accepted, and requires an entry that binds this package id, runtime
id, version and digest for this core version and platform. The package is
extracted into the owner-private package store and launches never read the
archive again; keep the archive and catalog (or the release assets): restoring a damaged
installation needs the same files, and an official archive can be restored only
while the daemon still runs the release whose catalog authorized it. The upstream agent itself is not part of the package: it
must be on the daemon's `PATH` in the range the package declares (see the
[Pi](knowledge/guides/pi-package.md), [Codex](knowledge/guides/codex-package.md),
[Claude Code](knowledge/guides/claude-package.md) and
[Hermes](knowledge/guides/hermes-package.md) package guides), or the
runtime reports itself unsupported.

`codex`, `claude` and `hermes` are reserved runtime ids that only a
catalog-authorized package may serve. The daemon compiles none of Codex, Claude
Code and Hermes in, so each is available only once its package is installed:

```bash
pohunek plugin install runtime/packages/claude.tar.zst --catalog runtime/runtime-catalog.json --yes
pohunek plugin install runtime/packages/codex.tar.zst --catalog runtime/runtime-catalog.json --yes
pohunek plugin install runtime/packages/hermes.tar.zst --catalog runtime/runtime-catalog.json --yes
```

The Claude and Codex packages inject their hooks into every launch and write
nothing into the Claude or Codex config home, so neither needs an
`integration install`
([Claude package: hook delivery](knowledge/guides/claude-package.md#hook-delivery),
[Codex package: hook delivery](knowledge/guides/codex-package.md#hook-delivery)).
A host whose Claude or Codex hooks an earlier release installed keeps using
them, and every launch of that runtime warns, until `pohunek integration
uninstall --agent claude` (or `codex`) runs once per config home
(`--all-profiles` covers the profile homes too). The package takes the native
session id from the hooks, so a session without them cannot be resumed. A bare
`pohunek integration install`
run before a package was installed did not cover its runtime. Until the package
is installed `pohunek session new --agent claude` (or `codex`) fails with
`agent_profile_not_found`, a host profile with `base = "claude"` (or `codex`)
and no package pin fails with `runtime_not_installed`, and `pohunek integration
install --agent claude` (or `codex`) fails with `runtime_not_installed`; each
recovery hint names the matching install command. Hooks pohunek installed
earlier stay visible and removable without the package (`pohunek integration
status|uninstall --agent claude`, or `--agent codex`). Without its package
`pohunek session new --agent hermes` fails with `agent_profile_not_found` and a
host profile with `base = "hermes"` and no package pin with
`runtime_not_installed`, with the same install hints. The Hermes operator plugin
lifecycle (`pohunek integration ... --agent hermes`) runs in the CLI against a
named Hermes profile; see the
[Hermes operator](knowledge/guides/hermes-operator.md) guide. The catalog lists
the official packages (`runtime-packages/*`) for every Linux target (x86_64
and Arm64, glibc and musl) and the Apple Silicon target.
A `claude`, `codex` or
`hermes` started in a shell session or outside pohunek is not recognized as that
agent without its package.

A session launched from the built-in Claude Code, Codex or Hermes of an earlier
release is not served by this daemon. Without the package every interaction with
it (input, attach, resize, rename, metadata) is refused too
(`runtime_builtin_removed`; only stop and remove work), so its work cannot be
finished until the package is installed. With the official package installed,
the package adopts the session, live or stopped, whatever its version, and
serves its input again. Resume then runs through the package, and the
relaunched run is pinned to the package digest. A session whose recovery the
package cannot honor (its native reference kind or a hook-reported reference), and a session record of v0.33.0 that names no package,
answer `runtime_served_by_package`, and its work continues in a new session. A host on an
earlier release that runs the built-in Claude Code or Codex needs no package
install before upgrading: the upgrade from a release with the official runtime
step installs and pins the packages itself, see the
[update runbook](knowledge/runbooks/update-after-release.md). No earlier release archive carries the Hermes package, so finish or
stop built-in Hermes sessions before upgrading; the upgrade preflight reports a
live one at risk, and after an upgrade with `--accept-runtime-loss` installing
the Hermes package from this release's archive lets you finish its work. On
a release without the upgrade's runtime step, the first installed version of a
package is enabled, selected and takes the id over from that release's built-in
runtime at once, and a host agent profile on that base must be pinned to the
package with `pohunek plugin profile migrate <name> --yes` (without `--yes` it
only previews the change); until then its launches fail with `invalid_profile`.
This manual migration is the fallback: the upgrade pins those profiles itself.
The same migration pins a profile over `claude`, `codex` or `hermes` on this
release once its package is installed.

The Hermes operator plugin comes only from the Hermes package as well: the CLI
carries no copy of its payload, so install the package before the plugin:

```bash
pohunek plugin install runtime/packages/hermes.tar.zst --catalog runtime/runtime-catalog.json --yes
pohunek integration install --agent hermes --hermes-profile default \
  --access-mode manage --allow-host local
```

Without the package, `pohunek integration install|update --agent hermes` fails
with `hermes_package_not_installed` and changes nothing; its recovery hint names
the package install. A plugin an earlier CLI installed from its compiled copy
(`provenance` `source=embedded`) is not migrated automatically: status and
doctor report the missing package, `integration uninstall` still removes it,
and `integration update` moves it to the package once the package is
installed.

To prepare first, install with `--no-enable` and run
`pohunek plugin enable <package-id>` when you are ready to switch. `pohunek
plugin disable` or `pohunek plugin uninstall` leaves `claude`, `codex` or
`hermes` unserved. The upgrade installs and selects the release's package for
every official runtime the host uses. It repins the host profiles pinned to an
older version of that package and lists the pinned profiles it keeps. An official
Pi package that is installed, selected and enabled is updated the same way; an
absent Pi package is never installed, a Pi package you deselected is left as it is
(the plan names the `pohunek plugin update` command), and a selected version newer
than the release's is kept, never downgraded. Outside
an upgrade, `pohunek plugin update <package> runtime/packages/<runtime>.tar.zst
--catalog runtime/runtime-catalog.json` installs and selects a newer release's
version. It refuses a version lower than the selected official one
(`plugin_update_downgrade`), and a version that cannot be ordered against it
(`plugin_update_version_unordered`); `pohunek plugin select` rolls back on
purpose. When
the selected version of `claude`, `codex` or `hermes` is newer than the release's,
for example after a `plugin update` from a later archive, the upgrade plan says
that the upgrade re-selects the release's version. Select the newer one again afterwards. A plain
`install` of another version leaves it installed but unselected. A selected version of any official runtime
that cannot be ordered against the release's is never replaced while it is enabled and loads:
it is kept and reported as the gap `plugin_update_version_unordered`. When the release's package has the same id and version as an installed one under another archive, the registry cannot hold both: the enabled selection is kept and the gap `plugin_update_same_version_other_digest` reports it; the fix is a release with a new version, and the gap names `pohunek plugin uninstall <package> --digest <digest> --yes` only for the selected package of a reserved runtime that a profile, session or hook makes the plain upgrade plan, that no session or host profile pins and that the upgrade does not bind to a profile. When no enabled selection serves beside such a package (nothing selected, or the recorded package itself is the selected one and does not load), the runtime is left with the gap `official_package_not_serving`, and for a reserved runtime that is used (always for Pi) the gap names the removal of the obstacle (the same uninstall, for a pinned package after the release of the pin, for Pi followed by `pohunek plugin install runtime/packages/pi.tar.zst --catalog runtime/runtime-catalog.json --yes`, or `plugin update` with the same arguments when another Pi version is installed); another selected version that does not load, or a non-official selection, gets `plugin install` or `plugin select`, next to that uninstall while nothing pins the recorded package; an altered root is refused with `plugin uninstall --remove-modified`. A selected package you disabled
is never replaced, selected or enabled by an upgrade, whatever its version is, even a newer
one: the runtime is left as you set it with the gap `official_package_not_serving`, whose
hint is `pohunek plugin enable <package> --digest <digest>`; the next upgrade then proceeds
as for any enabled package. The release's own package that you installed with `--no-enable`
or disabled, while another version is selected, is not enabled or selected by the upgrade
either; while an enabled selection loads, it keeps serving. [The case table](public-api.md#disabled-release-package-case-table)
gives the outcome for every state of the selection and of that package's root,
including when an altered root is refused with `plugin uninstall --remove-modified`. An enabled unordered one that cannot load is left as it is too,
with the same gap and a repair hint.
The trust model and the package classes are described
in [the architecture](architecture.md#runtime-packages-and-trust) and the
[runtime packages guide](knowledge/guides/runtime-packages.md).

## CLI-only host: the Hermes package without a daemon

A host that runs only the `pohunek` CLI against a remote daemon installs no
service. The Hermes operator plugin still needs the official
`pohunek.runtime.hermes` package in the local package registry, because the CLI
carries no copy of the payload. Install it from the extracted daemon archive of
the same version as the CLI, without `service install`:

```bash
tar -xf pohunek-daemon-<version>-<target>.tar.zst -C ~/pohunek-release
export PATH="$HOME/pohunek-release/pohunek-daemon-<version>-<target>:$PATH"
pohunek plugin install --release ~/pohunek-release/pohunek-daemon-<version>-<target> --runtime hermes --yes
pohunek integration install --agent hermes --hermes-profile default --access-mode manage --allow-host local
```

With no daemon answering, the command verifies the sealed archive, checks that
its `pohunekd` has this CLI's version, and runs that `pohunekd` once to verify
the signed catalog (anchor, revocations, freshness, digest) and record the
package. `pohunekd` and `pohunek-sessiond` stay on disk and are never run as a
service. `XDG_RUNTIME_DIR` must be set on Linux. If a daemon is installed on
the host later, it reads the same registry; the two never write it at once,
because the one-shot step and the daemon take the same locks.

To upgrade, extract the next archive, put its `pohunek` on `PATH`, run the same
`plugin install --release ... --yes`, then `pohunek integration update --agent
hermes`. The new version is selected and the old one stays installed for
`pohunek plugin select`.

## Install the assistant package

`pohunek assistant` reads its knowledge bundle from the context package
`pohunek.context.assistant`; the daemon binaries carry no copy. `pohunek setup`
installs the package that matches the release from the signed plugin index, so
a host set up with 0.42.0 or later has it (`pohunek setup --dry-run --json`
shows the package and its digest in `assistant`). A `pohunek assistant` launch
whose daemon reports the package missing installs it itself through the same
index path (preview, one confirmation unless `--yes`, then a single retried
launch): the index resolution matches the daemon's core version, and when the
official index lists no package that core can use the launch stops with a
message naming that core version and `pohunek assistant setup` to rerun after
admission. A remote launch names `pohunek assistant setup` for that host and
installs nothing remotely. When the package is a gap in a
setup run (the index is unreachable or does not list it yet, or the daemon
refuses it), run `pohunek assistant setup` (or `pohunek setup`) once per host
that runs assistant sessions (a remote assistant reads the package installed
on that remote host) after the official index admits the package for that
core release. Until the index lists it, the launch stops with a message
naming the daemon's core version and the same command to rerun. No archive
download, attestation check, or digest-pinned hand install is part of this
path: the signed plugin index is the only source, and the daemon verifies
the signature, revocations, freshness and digest at install.

`pohunek service upgrade` (and `packaging/install-daemon.sh`, which runs it)
installs the matching package itself, because the release archive does not carry
it: after a committed upgrade to a newer version it asks the signed plugin index
for the version listed for the new release, installs and selects it through the
daemon (which verifies the signature and the digest as `setup` does) and prints
an `assistant` line with the outcome. The package is published right after the
core release and listed by the official index once it is admitted, so an upgrade
made before that reports `not_published` and keeps the old package; run
`pohunek setup` later to install it. When the selected package already is
the highest admitted version for this core — including a forward-compatible
package on a later core minor, with no new package release — the step
reports `current`, never `not_published`. The step never fails the upgrade: an
unreachable index leaves a serving package `current` (not compared, never
`failed`) and the old package stays; only a selection that does not serve, or
a refused document, is reported `failed`. A package you disabled, or an installed one with no selected version, stays
as set (`held`, with the `plugin enable` and `plugin select` steps), and so
does a case where the version the index lists is already installed but not
selected, for example after you rolled back with `plugin select` (`held`, naming
`pohunek plugin select pohunek.context.assistant --digest <digest>`): the
upgrade changes no selection that way, as `setup` does not. An older version you
selected on purpose is otherwise replaced like `setup` replaces it, when the
listed version is not installed yet; the report names the
replaced digest, so `pohunek plugin select pohunek.context.assistant --digest
<replaced_digest>` selects it again. A rollback with `pohunek service upgrade
--from <previous>` keeps the newer package selected and serving; select the older
digest the same way if you want the older bundle. On a host without access to the
index pass `--no-assistant-package` to `pohunek service upgrade` or to
`install-daemon.sh`. A fresh `install-daemon.sh` install does not install the
package: `pohunek setup` does, and the installer names it. `pohunek assistant`
prints a note while the stored signed index copy lists a newer bundle
for this core than the selected one (the launch reads no network); a
forward-compatible package on a later core minor is current, not older,
even though its number is below the core's.
Only the official index installs `pohunek.context.assistant`. When the index
cannot be reached, rerun `pohunek assistant setup` (or `pohunek setup`) once it
can.

`pohunek plugin list` shows the installed versions and which one is selected;
`pohunek plugin select pohunek.context.assistant --digest <digest>` switches
between installed versions. A package that was disabled, left unselected or
modified is refused (`pohunek plugin doctor` names the cause). The
[runtime packages guide](knowledge/guides/runtime-packages.md#declaring-a-context-package)
describes the package format.

## Install the Pi runtime package from a checkout

Pi (`pi`, the Pi coding agent) is an optional runtime delivered as a runtime
package, not compiled into the daemon. The package declares launch, native
resume, input framing, and detection for Pi `1.x` from `1.0.0` (verified
on `1.4.0`, with the `1.0.2` captures kept as the previous release); the supported range and the verified release are in
`compat/pi/compatibility-lock.json`. It needs a
Pi on the daemon's `PATH` (`npm install --global
@earendil-works/pi-coding-agent@1.4.0`, Node 22.19 or newer). A release install
takes the official package from the daemon archive as above. A checkout builds
the same deterministic archive, so the release catalog authorizes the built
bytes too; a normal host refuses a `pohunek.*` package id by explicit digest
(`package_id_reserved`), so a modified checkout needs the plugin kit's isolated
`smoke`/`prove` root, which uses its own throwaway anchor.

```bash
# From a checkout and an extracted daemon archive of the same release:
cargo xtask package build runtime-packages/pi --output pi.tar.zst
pohunek plugin install ./pi.tar.zst --catalog runtime/runtime-catalog.json
pohunek plugin install ./pi.tar.zst --catalog runtime/runtime-catalog.json --yes

pohunek host inspect local --json     # the pi runtime reports its version and `supported`
pohunek session new --agent pi --name "refactor-parser" --input "Refactor the parser."
```

- Pi chooses its own conversation file from the session id the daemon passes
  at launch (`pi --session-id <id>`), so `pohunek session resume` runs
  `pi --session <id>`.
- Pi writes its session file only after the first model reply. A session that
  never got one has nothing to resume, and resume is refused with
  `agent_native_reference_missing` before anything launches. The same code
  answers a session file that was deleted.
- Recovery looks for the session file below `PI_CODING_AGENT_DIR` (default
  `~/.pi/agent`) in `sessions/`, or directly in `PI_CODING_AGENT_SESSION_DIR`
  when the profile `[env]` (or the daemon's environment) sets it to an absolute
  path. From Pi package 1.0.2 on, a launch whose Pi would keep its sessions
  elsewhere (`--session-dir` in the profile `args`, or a `sessionDir` setting
  while that variable is unset) is refused with `agent_native_store_relocated`;
  set `PI_CODING_AGENT_SESSION_DIR` to that directory instead.
- A Pi extension dialog, the project trust prompt and the login steps read as
  `blocked`; the model, session and other selectors are never read as `idle`.
- A Pi outside the supported range refuses to launch with
  `agent_runtime_unsupported`, whose message names the detected release and the
  range; install a Pi in the range, or update the package (`pohunek plugin
  update`) when a package with a new range is released.
