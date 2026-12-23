---
type: Guide
id: guide/setup
title: Local setup
description: Configure a local Pohunek host enough to run daemon-backed sessions.
source_kind: manual
intents: [setup, help]
---

# Local Setup

On a new host, run `pohunek setup` from the extracted daemon archive (or after
`brew install`). It installs the login service, the official runtime packages
and hooks for the agents on the service `PATH`, and the missing config files,
and reports each gap with its next step; `docs/cli.md`, "Host setup", lists
every step.
Run it again after you install an agent; on a ready host it changes nothing.

To inspect a host, start with structured inspection:

1. Run `pohunek doctor --json` to check local binaries, socket paths, and
   writable state directories. The check list depends on the platform; see
   [Doctor checks by platform](#doctor-checks-by-platform).
2. Run `pohunek service status --json` to see whether the daemon is installed
   as a login service. If `installed` is false, run `pohunek setup`, or install
   only the service with `pohunek service install` (see below). For development only,
   `pohunek daemon start --dev-subprocess --detach` runs a daemon with plain
   subprocess workers and no service configuration.
3. Run `pohunek health --json` or `pohunek status --json` to confirm the daemon
   responds.
4. Run `pohunek host inspect local --json` to inspect local capabilities and
   available runtimes.
5. Run `pohunek host governance inspect local --json` to inspect the stable
   host ID and safe local governance state. A fresh host is valid with explicit
   null enrollment, owner, owner revision, and quarantine fields; it still has
   a public approval-key reference.

Pohunek resolves one owner-private application runtime root for the daemon and
worker sockets. A valid absolute `XDG_RUNTIME_DIR` selects its `pohunek` child on
Linux and macOS. Linux requires that variable. On macOS, when it is absent, the
root is `/private/tmp/pohunek-<effective-uid>`; `TMPDIR` is not consulted. An
explicit empty or relative value is a configuration error, not a request for the
macOS default. Do not repair a rejected root with broad `chmod` or recursive
deletion: Pohunek fails closed on symlinks, foreign ownership, wrong types, and
incorrect private modes.

Only live runtime sockets and locks use that root. Config, data, state, logs,
worker journals, the stable HostId, approval key, and governance records retain
their XDG or home-relative durable locations. Runtime cleanup must never remove
those durable records.

`pohunek service install [--from DIR] [--prefix DIR]` installs the daemon as a
native login service. It copies `pohunek`, `pohunekd`, and `pohunek-sessiond`,
plus the build's `runtime-catalog-anchor.json` and `plugin-index-channel.json`
when it ships them (an invalid anchor is refused with
`service_staged_anchor_invalid`, an invalid channel file with
`service_staged_index_channel_invalid`; re-installing an existing version with a
different or missing anchor fails with `service_version_conflict`, and with a
missing channel file that the build ships with
`service_version_lacks_index_channel`), into `<prefix>/libexec/pohunek/<version>/` (prefix
default `$HOME/.local`),
installs `<prefix>/bin/pohunek`, writes `<config>/pohunek/service.toml`, and
registers one daemon job: the systemd user unit
`pohunek-<ns>-daemon.service` plus the slice `pohunek-<ns>-sessions.slice` on
Linux, or the launchd agent
`~/Library/LaunchAgents/io.github.zajca.pohunek.<ns>.daemon.plist` on macOS.
The owner-private `service.toml` (schema 8) records `[input]`
`initial_startup_grace_ms = 5000`, `submit_delay_ms = 150` and
`write_stall_timeout_ms = 3000` on a fresh
install. These host-wide values control the maximum wait for an input-ready
agent at `session new`, the delay between the prompt body and its separate
submit write, and the longest time one `session.input` or initial input write
may wait without the agent reading a byte (attached terminal input is not
bounded). The submit delay names no runtime: it applies exactly
to the runtimes whose own runtime descriptor marks that delay configurable
(Claude opts in; its descriptor value 150 is replaced; the others keep their
descriptor value). All three keys are whole milliseconds in `1..=600000`; a
missing key, a value outside the range, or an unknown key makes the daemon
refuse startup with the named configuration error. The startup grace ends
early when the agent signals an editable prompt or enables bracketed paste; it
only delays silent startups. For
a runtime that declares `ready = "screen_idle"` (Claude, Pi, Hermes) only the
rendered prompt ends it, and a session still unready at the end of the grace fails
with `session_input_not_ready`; Codex declares the equally strict
`ready = "manifest_idle"`, where the manifest's winning idle evidence from the
screen or the terminal title ends it.
The write stall bound restarts after every byte the PTY accepts, so it bounds a
stalled reader, not a long input. A write that exceeds it fails with
`session_input_stalled`, possibly after part of the input was written; a
`session new` with initial input then removes the session. The 3000 ms default
stays below the client's 5 s request deadline, so a fire-and-forget caller gets
the typed error instead of `request_timeout`; a reading agent drains its input
in microseconds, so 3 s without one accepted byte means the reader is stuck.
The daemon reads edits when it starts, so restart the service to apply them.
The file also records `[waits] turn_default_ms = 300000` and `turn_max_ms =
1800000` on a fresh install: the timeout of a `session.wait_turn` call that
names none (5 min) and the ceiling a requested timeout may not exceed (30 min);
a request above the ceiling is an error, never clamped. Both keys are whole
milliseconds in `5000..=3600000`, and the default must not exceed the
ceiling; a violation makes the daemon refuse startup with the named
configuration error. A daemon started without `service.toml` uses the same
5 min and 30 min.
Three optional `[waits]` keys set the TCP keepalive of every connection the
daemon accepts on an overlay (NetBird or Tailscale) address: `keepalive_idle_ms = 30000`,
`keepalive_interval_ms = 10000` and `keepalive_count = 3`. A client host that
vanishes without closing its connection (network loss, suspend) then frees the
waiter slot of its in-flight `session.wait_turn` within
`idle + interval x count`, 60 s by default, instead of at the wait's deadline.
The two times are whole seconds written in milliseconds, each in
`1000..=600000`, and the count is in `1..=10`; a violation makes the daemon
refuse startup with the named configuration error. Every accepted overlay
connection also has `TCP_NODELAY` set, so small daemon replies leave
without waiting for the previous ACK. The installer omits a key
that equals its default, and the same defaults apply to a daemon started
without `service.toml`. The Unix control socket is unaffected.
The `[hooks] stderr_tail_bytes = 4096` key is the number of bytes of a failing
`pre-create` or `post-create` hook's stderr kept for the `session.new` warning.
It is a whole number in `0..=32768`; `0` disables the capture, and a value
above the ceiling makes the daemon refuse startup with the named configuration
error.
The optional `[hooks] required = ["post-create"]` key lists the hook events whose
failure aborts the operation instead of becoming a warning. Only `post-create`
can be required in this release; another known event, an unknown name or a
repeated entry makes the configuration load fail with the named key, and
`pohunek service check` reports it. The installer omits the key while it is
empty, so a previous release still reads the file. A previous release that reads
a file with the key reports it as an unknown key and does not enforce it. A
session started with `session new --no-repo-hooks` runs only the host's hook
scripts, so a required event needs a host script under `hooks/` in the config
directory: without one that start fails with `hook_required_skipped` before
anything runs. A repository's own hooks run only after the owner allows their
content, which a start in a terminal asks about; scripts in use before an
upgrade stay allowed. Where `post-create` is required and the repository's one
may not run, the start fails with `hook_required_not_allowed`. See the hooks
guide in [worktrees](../concepts/worktrees.md).
The optional `[checkout_trust] trusted_repositories = ["owner/repo"]` key lists the
GitHub repositories whose checkouts a runtime may launch with its
`trusted_checkout_args` (see [runtime packages](runtime-packages.md#trusted-checkout-arguments)).
Each entry is `owner/repo` (compared in lower case), at most 256 entries, none twice; an
invalid or repeated entry makes the configuration load fail with the named key and
position. An absent table or an empty list trusts no repository, which is also the state of
a daemon started without `service.toml`. The installer omits the table while the list is
empty, and a previous release reports it as an unknown table.
The optional `[attach] ownership = "last_wins"` key is the role a client asks
for on its first attach of a session (see [sessions](../concepts/sessions.md)):
`last_wins`, the default, has the newest attach take the session from the client
that holds it, and `sticky` has it ask for `auto`, so it owns the session only
when nobody else does. Any other value, or a non-string, makes the daemon refuse
startup with the named configuration error. An automatic reconnect after a
network drop always asks for `auto`, whatever the policy, so a waking client
never takes the role back from a terminal that took it on purpose. The installer
omits the table while the value equals its default, a daemon started without
`service.toml` uses `last_wins`, and a previous release reports the table as an
unknown table and keeps it.
`namespace.session_tmp_root` is the directory below which each session's private
`TMPDIR` lives (`<root>/<store key>/<session id>`). A fresh install and an upgrade of
a schema-7 file record `<cache_dir>/session-tmp` explicitly, so nothing moves until you
edit the key (changing it does not move or clean up the directories of existing sessions under the old root: delete that tree yourself once no session uses it); point it at a short absolute path on another disk (for example `/t/st`)
to keep session scratch off the cache filesystem, then restart the daemon. The
installer creates the default root only, below the real path of the cache directory
(a symlinked `~/.cache` is resolved, and an untrusted real path is refused naming it);
a root you configured elsewhere is neither created nor judged by the installer. The daemon never creates the configured root,
so create a root you chose yourself (mode 0700, owned by you, no symlink in the path)
before the daemon needs it: while it is missing or unsafe a session launch fails with
`session_tmpdir_failed` or `session_tmpdir_unsafe` naming it, the daemon keeps serving,
and it logs one `session.tmp_root_unusable` warning at start.
The `[events]` table bounds the event journal `<data>/events/events.jsonl`:
`max_file_bytes = 33554432` (one file, `1048576..=1073741824`),
`max_files = 8` (files kept including the active one, `2..=64`) and
`max_age_days = 14` (`1..=3650`). A file rotates to `events.jsonl.1` (and so on)
before a write would cross `max_file_bytes`; the oldest file is deleted beyond
`max_files`; a rotated file whose last write is older than `max_age_days` is
deleted when the daemon starts and after each rotation, and an `events.jsonl`
last written longer ago than `max_age_days` is removed when the daemon starts. The journal therefore
never exceeds `max_file_bytes * max_files`. The journal does not record
`agent_state` events that restate a session's last journaled activity and
source. The first start with these bounds removes, without reading it, an
`events.jsonl` above `max_file_bytes` (an earlier release let it grow without
limit) and logs one WARN with its path and size to `pohunekd.jsonl` (the same
WARN covers an age-expired active file); the
history it held is not kept. A daemon started without `service.toml` uses the
values above.
The optional `[inventory]` table bounds the version-probe cache behind
`host.inspect`: `probe_cache_ttl_ms = 120000` (how long a successful probe
stays valid, `1..=600000`), `probe_failure_ttl_ms = 10000` (how long a failed
probe is remembered, `1..=600000`), `probe_cache_max_entries = 256`
(`1..=4096`) and `probe_parallelism = 32` (most probes one inventory runs at
once, `1..=256`). Every key is optional, a value outside its range makes the
daemon refuse startup with the named configuration error, and the writer omits
the table while every key equals its default, so a previous release still reads
the file unless the operator set a key. Concurrent inventories probe each
program once. The daemon reads edits when it starts.
The optional `[recovery]` table holds `loss_group_window_ms = 120000` (`1..=600000`):
the window within which runtime losses detected while the daemon runs join one
loss group (`session lost`, `session recover --group`). A loss found by the
startup reconcile pass always forms one group, whatever the window. The writer
omits the table while the key equals its default, so a previous release still
reads the file unless the operator set it. Lowering the window splits one
incident into several groups; raising it can merge unrelated losses. The daemon
reads edits when it starts.
The optional `[recovery_note]` table configures the note that a recovery of a
lost runtime writes into the relaunched agent's prompt (see
[agent profiles](../concepts/agent-profiles.md#crash-recovery-note)). A session
resumed after a clean exit gets no note.
`mode = "submit"` is the default: `off` writes no note, `prefill` types it
without submitting it, and `submit` types and submits it. The optional
`template` (at most 4096 bytes) is the note text, rendered with the closed
variable set the public API reference documents (its "Crash-recovery note"
section); without it the core default one-line note is used. The optional
`ready_grace_ms = 5000` (`1..=600000`) is how long the note waits for the resumed
agent to show an editable prompt before it is dropped; the resume itself never
waits, so a long grace delays only the note. An unknown `mode` value, a
`template` that is not a string or is above the bound, or a `ready_grace_ms`
outside its range makes the daemon refuse startup with the named configuration
error; a template naming an unknown variable is accepted, writes nothing
(`template_invalid`), and is reported by `pohunek doctor`, because a recovery
must never be blocked by its note. The doctor check reads both this table and
the `[recovery_note]` table of every installed agent profile, since a profile
template overrides the host one for its sessions. A session's profile overrides
`mode` and
`template` key by key. The installer omits the table while every value equals
its default, so a previous release still reads the file.
The optional `[move]` table bounds what a session move stages under the
daemon's state directory: `max_part_bytes = 1073741824` (one bundle or
conversation file), `max_move_bytes = 4294967296` (one move),
`max_staging_bytes = 17179869184` (all moves together), `max_age_days = 7`
(`1..=365`, after which staged data expires), `max_prepared_bytes = 8589934592`
(what one end holds of captures sent ahead of moves; at the limit preparation
pauses and moves send in full), `prepared_max_age_days = 7` (`1..=365`, after
which a host drops what was sent ahead to it), `git_timeout_ms = 600000`
(one git command of a move), `retry_initial_ms = 5000` and
`retry_max_ms = 300000` (`100..=86400000`, the waits between asking the other
host of a move for an answer it owes, doubling from the first to the second) and
`stream_idle_timeout_ms = 30000` (`1000..=3600000`, silence that ends a part
stream), `record_max_age_days = 90` (`1..=3650`, how long a settled move stays
recorded once the other host is known to hold its outcome; an unacknowledged one
is never forgotten) `take_over_probes = 3` (`2..=20`; how often the owner of a session is asked, `retry_initial_ms` apart, before `session take-over` counts it silent) `max_records = 1000` (`10..=100000`; above it the oldest
revoked and rolled back moves are forgotten early), `turn_settle_ms = 10000`, `first_screen_wait_ms = 15000` (longest
wait for a moved agent's first screen)
(`100..=600000`, how long an agent that asked to move itself has to stay idle
before its turn counts as ended) and `request_max_age_ms = 86400000`
(`1000..=604800000`, after which such a request that was not approved or whose
turn did not end lapses). A byte limit is `1048576..=1099511627776`, and
each of the three is at least the one before it. The writer omits a key while
it equals its default, so a previous release still reads the file.
The optional `[worker_journals]` table holds `max_age_days = 7` (`1..=365`): how
long the journal directory `<state>/workers/<session>/` of a session that no
longer exists must be untouched before the daemon's startup collection may
delete it, once every worker its journals name is gone. The writer omits the
table while the key equals its default, so a previous release still reads the
file; a previous release that reads the table reports it as an unknown table
and keeps the journals. Removing a session deletes its journal directory right
after its record.
The optional `[memory_bounds]` table (Linux only; launchd enforces no per-job
memory bound and the daemon ignores the table on macOS) sets the systemd memory
limits of the workers and the session slice. `session_high`, `session_max` and
`session_swap_max` apply as `MemoryHigh`, `MemoryMax` and `MemorySwapMax` of each
worker generation's transient unit; `slice_high`, `slice_max` and
`slice_swap_max` apply the same properties to `pohunek-<ns>-sessions.slice`.
Each key is optional and an unset key leaves that limit off. A value is a byte
count with an optional `K`, `M`, `G` or `T` suffix (base 1024), or `N%` (`1..=100`)
of physical RAM, resolved from `MemTotal` when the bound is applied. Every byte
bound but a swap bound (which may be `0` to forbid swap) is at least 256 MiB,
`high` must not exceed `max`, and `session_max` must
not exceed `slice_max` when both are set. The daemon applies the slice bounds at
every start, so edit the file and restart the daemon. The live workers already sit
in the slice, so a slice bound below the memory or swap the slice holds at that
moment is held back: the daemon logs a warning, keeps the slice's current value
for that property, and `pohunek doctor` reports `memory_bounds` as `warn` until a
later restart finds the sessions below the bound. Worker bounds apply to new
worker generations only; a live worker keeps the bounds it started with, and
`pohunek doctor` reports the difference. Enforcement needs the memory controller
delegated to `user@<uid>.service`: `cgroup.controllers` in its cgroup directory
must list `memory`, otherwise systemd accepts the bounds and enforces nothing.
Set `session_high` below `session_max` so the kernel throttles a worker before it
kills it. After a rollback to the previous release the table is ignored and new
worker generations start unbounded.
The optional `[memory_watch]` table configures the daemon's Linux memory-pressure
watcher. It samples `/proc/meminfo`, `/proc/pressure/memory` and each live
session's cgroup `memory.current` and `memory.swap.current` every
`sample_interval_ms = 30000` (`5000..=600000`). The levels are Normal, Warning and
Critical. `available_warn_percent = 15` and `available_critical_percent = 5` set
the `MemAvailable` thresholds (critical must sit below warn), and
`swap_free_warn_percent = 25` and `swap_free_critical_percent = 10` set the free
swap thresholds, which are ignored on a host without swap.
`psi_some_avg60_warn_percent = 20` and `psi_full_avg60_critical_percent = 10`
set the PSI `avg60` thresholds, ignored without `/proc/pressure/memory`; each
must lie strictly above `clear_margin_percent`.
`clear_margin_percent = 5` is the hysteresis a signal must clear before its level
ends, `confirm_samples = 2` (`1..=10`) is the number of consecutive samples that
debounce a level change, and `top_sessions = 3` (`1..=10`) is how many sessions
the notification names. `enabled = true` turns the watcher off when `false`. The
daemon reads both tables when it starts.
`<ns>` is a 12-hex-digit namespace derived from the user ID and the state and
runtime roots, so separate installations never touch each other's jobs.
They never share a prefix either: the first install claims it in
`<prefix>/libexec/pohunek/installation_owner`, and an install from another
namespace (different XDG state or runtime roots) into the same prefix fails
with `service_prefix_owned`; pick another `--prefix`, or uninstall the owning
installation first, which releases the prefix. An existing version directory
is reused only when it and its binaries are exactly what the installer creates
(owned by you, mode `0755`, no symbolic links, no extra hard links); otherwise
the install fails with `service_version_untrusted`. The same check runs again
before any command executes or copies content from an installed version directory
(the source of an install or upgrade, including `service check`, the rollback and
runtime steps, and `pohunek setup` on an installed host). It covers the binaries,
the catalog trust anchor and the `runtime/` tree, so a directory that became
group-writable after the install is refused instead of run;
`pohunek service upgrade --repair --from <release archive>` is the recovery (it
renames the refused directory aside as `.pohunek_refused-<version>-<random>`,
publishes the release's copy and restarts only the daemon). On macOS the install also
resolves the daemon's `PATH` (login-shell discovery plus a trusted fallback
directory list) and prints a `path` line, with a `warning:` line for a failed
login shell or a refused directory; see
[environment resolution](environment-resolution.md).
Session workers are not installed: the daemon starts one systemd transient unit
or one launchd job per worker generation, and the daemon and workers are
siblings, so restarting the daemon never stops a worker. The release archive's
`packaging/install-daemon.sh` wraps this command and first verifies the archive:
the `MANIFEST` must describe a daemon archive built for this host (Linux x86_64
or Linux aarch64, or native macOS arm64; never an Intel Mac or a Rosetta shell), the host must meet
the archive's minimum macOS version, and every listed member must be present,
unmodified, and not writable by another account; otherwise it exits before
running any archive binary, with nothing changed. The verifier runs `id` from
`/usr/bin`, `/bin` or, on NixOS, `/run/current-system/sw/bin`, never from `PATH`,
and trusts a directory only when the directory it resolves to is closed to group
and others and owned by root or the installing user; a host with none is refused
with `no trusted id found in <list>`. The install is ready only
when the daemon job's own main process answers `daemon.health` on the socket;
an install that fails from the registration step on keeps its record and fails
with `service_install_incomplete`, and rerunning `pohunek service install` with
the same version and prefix finishes it (`pohunek service uninstall` removes it
after checking for live sessions instead, even when its `service.toml` is
already gone). Upgrades use
`pohunek service upgrade`; `pohunek service status` shows the daemon job,
versions, and workers. When the installed `service.toml` is a previous
release's schema (schema 2, which predates the `[input]` and `[waits]`
tables, schema 3, which predates `[waits]`, schema 4, which predates
`input.write_stall_timeout_ms`, or schema 5, which predates `[hooks]`), the upgrade
is a configuration migration: the upgrade first saves the exact pre-upgrade
bytes owner-private next to its transaction record and journals their
digest, stops the daemon job before it rewrites `service.toml` (a previous
daemon's strict reader would refuse a restart against the new schema), then
registers the new daemon; the migration assigns the documented
defaults of the missing tables explicitly, keeps every recorded value, and
the `--json` report names the source schema with `config_schema_migration`. A crash resumes from the record after re-verifying
the backup and the file on disk against that digest while the transaction has
not rewritten it yet; a failing step
rolls the migration back by restoring the exact pre-upgrade bytes before
starting the previous daemon. A missing or altered backup refuses the resume
and the rollback closed with `service_config_backup_invalid` — nothing is
written, no daemon restarts, and the record stays for a repaired retry.
`pohunek service check [--prefix DIR]` runs every check
the install or upgrade would make before changing anything, and changes
nothing (an upgrade also runs a read-only live-session preflight that
`--accept-runtime-loss` can override, except for an unusable store; on a
schema-2, schema-3, schema-4 or schema-5 installation it names the migration it would perform); `pohunek service lock -- <command>` runs a command that no other
service transaction can interleave with (the archive installer uses both). For
upgrades, removal, and runtime diagnosis, see
[update after release](../runbooks/update-after-release.md) and
[durable session workers](../runbooks/debug-session-runtime.md).

The installer refuses a unit or `LaunchAgents` directory that is group- or
world-writable and names the fix (`chmod go-w <path>`); it never changes
permissions itself.

`pohunek setup` is the host setup. Without a subcommand it previews the service
install or the kept service, the official runtime packages, profile pins, hooks
and gaps of this host, asks once (`--yes` applies unattended; without a
terminal and without `--yes`, or with `--json` and no `--yes`, it refuses;
`--dry-run` prints the plan and changes nothing), and then installs the service and
the packages, pins the profiles, installs the hooks of the homes that exist, and
writes the missing config files. A fresh install from a directory without a
`MANIFEST` and without `packaging/` (a development build, or Homebrew's
layout) is not verified by setup: such a directory cannot be told from an
archive stripped of both, and the download's attestation or the package
manager's checksum is what rules out tampering. It never upgrades an installed service: a
different installed version is a gap, and `pohunek service upgrade` runs first.
It also installs the assistant package `pohunek.context.assistant` that
matches this release from the signed plugin index, under the same consent: the
daemon verifies the index and the archive digest, and every outcome without that
verification (index unreachable or without the package, a document the daemon
refuses, a daemon without the index channel) is a gap that ends the run with
`setup_incomplete` and the manual command of `docs/install.md`. A package whose
selected version you disabled, or an installed one with no selected version, is
a hold too: the run ends `setup_incomplete`, leaves your choice as it is and
names the `plugin enable` and `plugin select` steps, the same hold
`pohunek service upgrade` reports.
The disable wins even when the selected version is revoked or faulted:
nothing installs enabled and selected over it, and the hold names an install
and select of the healthy listed version instead of an `plugin enable` the
daemon refuses. A listed digest the daemon holds revoked is still refused,
and a faulted one still installed again, even under such a hold: a revoked
digest is never something to enable and a faulted install is repaired, not
held.
`pohunek service
upgrade` installs the package itself after a committed upgrade to a newer version
(`--no-assistant-package` skips it) and reports the outcome as `assistant.install`,
with `not_published` and `pohunek setup` while the index does not list it yet,
and `current` when the selected package already is the highest admitted
version for the upgraded core — a forward-compatible package on a later
core minor is current, never `not_published` or outdated;
`pohunek assistant` prints a note only while the serving daemon's
verified stored signed index copy lists a newer bundle for its core
than the selected one (or the bundle names a newer core minor than the
daemon's); the listing travels in the `assistant.materialize` result,
and the launch itself reads no network.
`--hooks none|all|<agent[:profile]>,...` (default `all`) limits the hooks to
none or to the listed agent homes: the preview, the result and `--dry-run
--json` then list only the selected homes (and the gaps about their profile
homes), `--hooks none` leaves every agent home untouched, and a home the host
does not have is a usage error (`setup_hooks_unknown`); see "Host setup" in
`docs/cli.md`. Every Hermes home the run acts on is listed in the preview. A marked home
whose plugin is already current is kept as it is, and setup runs the
`hermes` found on the daemon job's `PATH`. A home without the
pohunek marker is a gap that names the
Hermes install command (`pohunek integration install --agent hermes`); setup never chooses its access
policy and never writes into it. If the plan read after the service install
differs from the preview in a way the install engine does not account for,
setup stops with the service installed, names the install's changes, and
changes nothing else; a re-run converges. A pending interrupted install stops
setup before any change, and so does a gap the install's own runtime step
would refuse (a used runtime without a package for this platform). On an
installed host the plan is read again after the consent, and a host that
changed while the preview was shown stops the run before any change.
The subcommands are:

- `pohunek setup config` writes a default `attach.conf` (the `pohunek attach`
  reconnect settings, the remote liveness bounds, the
  `attach_program_status` switch for its OSC 7501 records and the
  `attach_ownership` role for the first attach, every key commented
  at its default) and the
  `prompts/issue.tmpl` and `prompts/pr.tmpl` templates the daemon resolves for
  project actions. Existing files are never overwritten unless `--force` is
  given.
- `pohunek setup completions <bash|zsh|fish>` installs shell completion.

`pohunek setup config` returns the `created` and `skipped` file lists with
`--json`; the bare `pohunek setup` reports them among its results. Desktop
launchers (rofi, sway) and the issue/PR pickers are not part of core; they live in `zajca/pohunek-work`
and call the public `pohunek` CLI. Upgrading from a release that installed
launchers: remove `<data_dir>/bin/{lib.sh,pohunek-rofi,pohunek-rofi-issue,pohunek-launch-issue,pohunek-launch-pr}`
and `<config_home>/sway/config.d/pohunek.conf` as described in the
[update-after-release runbook](../runbooks/update-after-release.md), or let the
`pohunek-work` setup own them.

## Doctor checks by platform

`pohunek doctor` and the `daemon.doctor` RPC share one probe list (crate
`hostcheck`). Each check has a stable `name` (the code) and a `detail` that
carries the remediation. When `pohunek doctor` reaches the daemon, a check both report is merged into one entry: the worse status wins and the detail reads `local: ...; daemon: ...` unless identical, because a terminal-launched CLI and a launchd-launched daemon can differ in `PATH` and privacy grants. Overall status is `fail` only when a required check
fails; optional capabilities are at most `warn`.

Linux: `bin:git` (required), `bin:codex`, `bin:claude`, the socket, state and
log directory writability checks, one `<overlay>_cli` check per configured
overlay (`netbird_cli` for the default NetBird overlay), `overlay_coexistence`
(a warning, only when `overlays.toml` lists both `netbird` and `tailscale`: the
Tailscale client's firewall rule drops NetBird traffic until it is removed, see
[Run NetBird and Tailscale together](tailscale.md#run-netbird-and-tailscale-together);
macOS never reports it), `schema_version`, and the daemon-side `memory_bounds` and
`memory_pressure` checks (both platforms; see the table below).
The provider and port the remote listener uses come from the optional
`overlays.toml`; see [Remote hosts](remote-hosts.md#overlay-configuration).
A provider CLI that is missing or untrusted fails its check when
`overlays.toml` lists the provider and only warns for the NetBird default of an
absent file. `pohunek doctor` adds `overlay_config`, which warns "restart the
daemon to apply" when the running daemon serves another overlay or port than the
file configures, and the daemon adds `overlay_<overlay>_listener` with its port
and the listener address its provider reports.
Executables count only when they are regular files the effective user can execute according to the kernel (`faccessat` with `X_OK`); a file it cannot execute is skipped and the `PATH` search continues. The writability probes create a randomly named file exclusively (never following a planted symlink) and remove it.

macOS adds the following checks. The daemon report also includes redacted
Codex and Claude hook integration readiness. A local request checks each
distinct configured profile home; a remote request checks only runtime homes.
Current hooks are `ok`, missing or outdated hooks are `warn`, and malformed or
unsafe provider state is `fail`. A status that a newer daemon adds reads as
`unknown` in `pohunek doctor`, ranks like `warn` and never makes a merged check
`ok`; the daemon's other checks stay listed. Configured Hermes profiles are explicitly
reported as unverified because the daemon has no inspection policy for their
CLI-managed hooks. No provider home or profile environment value is returned.
For detailed hook findings, including Python interpreter readiness, run
`pohunek integration doctor` on the daemon host:

| Check | Failure status | Meaning and remediation |
| --- | --- | --- |
| `runtime_dir_private` | `fail` | The runtime root (default `/private/tmp/pohunek-<uid>`) fails the same owner-private validation the daemon applies at startup: it must be a real directory you own with mode exactly `0700`, no ACL beyond the mode, and no symlinked path component. Remove it or point `XDG_RUNTIME_DIR` at a valid directory. An absent directory is `ok`. A directory that fails this check is never written to: `socket_dir_writable` reports `fail` without probing it. |
| `socket_dir_writable`, `state_dir_writable`, `log_dir_writable` | `fail` | On macOS the doctor never creates a directory (a default-umask `0755` directory would be refused at startup). An existing runtime or data directory must pass the daemon's owner-private validation and is then write-probed; the log directory needs a real directory owned by you below a valid state root (startup resets its mode to 0700, so a mode such as 0500 is `ok`); a missing directory is `ok` when startup could create it below a trusted, writable ancestor. |
| `worker_runtime_root`, `worker_state_root`, `launchd_definitions_dir`, `launchd_log_dir` | `fail` | `<runtime>/workers`, `<state>/workers`, `<state>/launchd` and `<logs>/launchd` are the directories startup and the launchd worker supervisor open owner-private (`0700`). Same rule as the runtime root: real directory, yours, mode `0700`, no symlinked component, or absent below a trusted writable ancestor. |
| `launchd_agents_dir` | `warn` | `~/Library/LaunchAgents`, opened by `pohunek service install`: an existing directory must be a real directory you own that group and others cannot write (`chmod go-w`); a missing one is created. |
| `socket_path_length` | `fail` | The daemon socket, or the longest worker socket including staged bind names, exceeds Darwin's 103-byte `sockaddr_un` limit. Set a shorter `XDG_RUNTIME_DIR`. |
| `filesystem_access` | `fail` | A required directory is denied. The probe runs in the privacy context of the process that runs it and says so (`readable by this process`): the CLI covers the config and data roots plus its current directory in the terminal's context, the daemon covers only its config and data roots in the launchd context. Neither proves that the other context can open your project directories. `EPERM`, or any denial below Documents, Desktop, Downloads, iCloud Drive, `Library/CloudStorage` or `/Volumes`, is a Privacy & Security (TCC) denial: grant the app that started the process (your terminal app, or the `pohunekd`/`pohunek-sessiond` executables when launchd runs them) access under System Settings > Privacy & Security > Files and Folders, or keep projects outside protected folders. Full Disk Access is not required and not recommended by default. Other denials point at ownership and mode. |
| `service_config_unknown_keys` | `warn` | CLI doctor only, with an installed and loadable `service.toml`: it holds keys or tables this version does not know (a typo, or a setting of a newer release). They are ignored and kept when the installer rewrites the file; the detail lists key paths and lines with a "did you mean" hint, never values. `ok` when there are none. An unknown key in `[namespace]` or `[environment]` is not a warning: the file does not load. |
| `service_config_shutdown_budget` | `warn` | CLI doctor only, with an installed and loadable `service.toml`: the daemon shutdown phase bounds (`create_drain_ms`, `driver_shutdown_ms`, `registry_shutdown_ms`, `event_log_flush_ms`) plus a 2000 ms margin exceed `daemon_exit_timeout_ms`. The file stays valid: the daemon warns at start and shortens the bounds in proportion. The detail names the least exit timeout that fits. Raise `daemon_exit_timeout_ms` or lower the phase bounds. `ok` when they fit. |
| `service_search_path_agents` | `warn` | CLI doctor only, macOS, with an installed `service.toml` that records a search path: `claude` or `codex` resolves through the search path your login shell reports now but not through the one recorded in `service.toml`, so the daemon, which runs with the recorded path, does not find it (an agent profile with an absolute `program` still starts). The detail names the program and where the login shell finds it; compare with `pohunek service refresh-path --dry-run`, then record the path with `pohunek service refresh-path`. The probe runs the same bounded login-shell discovery as `refresh-path`, takes no transaction lock and reports nothing when the shell fails or hangs, on a host that records no path, without an installation that loads and verifies (for example a runtime root that does not exist yet), or while a transaction record is pending (`pohunek service status` names it). `ok` when every program the login shell resolves also resolves through the recorded path. |
| `working_directory` | `fail` | CLI doctor only: the current directory cannot be determined (removed or unreadable), so `filesystem_access` cannot probe it. Run doctor from an existing readable directory. |
| `worker_executable` | `fail` (or `warn` for an older worker without capability reporting) | The daemon probes the worker executable used by its active supervision with a bounded, scrubbed `--protocol-info` call. Missing or unsafe executables, malformed capability data, unreadable journal schemas, and non-overlapping private protocol ranges fail with fixed redacted remediation. A worker that exits unsuccessfully for `--protocol-info` but returns a valid `pohunek-sessiond <version>` from bounded `--version` is reported as unverified (`warn`); malformed successful capability output is an error. `pohunek doctor` prefers the daemon's result. Without a reachable daemon the CLI derives the candidate like `pohunek daemon start`: installed `service.toml`, then `POHUNEK_WORKER_BIN` (any present value is used, an empty one included, and rejected unless absolute), then next to the located `pohunekd` (made absolute). |
| `memory_bounds` | `warn` | Daemon-side. Compares the effective `MemoryHigh`, `MemoryMax` and `MemorySwapMax` of the session slice and of each live worker with `[memory_bounds]`. Warns when the memory controller is not delegated to `user@<uid>.service` (the bounds are accepted but not enforced), when the slice differs from the config (restart the daemon), or when a live worker runs under older bounds. `ok` with "no bounds configured" when the table is absent; on macOS `ok` with "launchd enforces no per-job memory bound". |
| `memory_pressure` | `warn` | Daemon-side. Reports the watcher level, `MemAvailable`, free swap and PSI `avg60`. Warns at Warning or Critical, when PSI is unavailable, or when the last sample failed. `ok` with "disabled" when `[memory_watch] enabled = false`; on macOS the check reports "not sampled on this platform". |
| launchd checks (`launchd_domain`, `launchd_definitions_dir`, `launchd_log_dir`, `launchd_agents_dir`, `launchd_job`) | see below | Required only for a native launchd service (`--service-config`). A `--dev-subprocess` daemon (for example over SSH, with no `gui/<uid>` domain) omits them. When a daemon answers, `pohunek doctor` takes the launchd checks from its own report: a subprocess daemon reports none, so the CLI drops its local copies even when a `service.toml` is installed, and a native daemon's are merged with the local ones. Only when no daemon answers does the CLI infer the mode from `service.toml` (installed means native, otherwise unknown); an unknown mode reports them but a failure is at most a `warn`. |
| `launchd_domain` | `fail` when absent, `warn` when inconclusive | `launchctl print gui/<uid>` (fixed `/bin/launchctl`, argv only, 10 s deadline) reports whether the graphical domain exists. `pohunek doctor` calls `daemon.doctor` with a request timeout derived from that deadline plus reply headroom, so a wedged `launchctl` is reported by the daemon instead of the client giving up first. A bare SSH session without a console login has none. |
| `launchd_job` | `fail` for a failed job, or a loaded job without a process while no daemon answers; else `warn` | CLI doctor only: the installed daemon job's state from `pohunek service status`. launchd reports a loaded job as `running` or `unknown` (no process) and records no exit, so an `unknown` job is fatal only when the doctor also cannot reach the daemon. Not installed is a `warn`; a manually started daemon is valid. A pending install or upgrade is reported alongside the job state, never instead of it. |
| `bin:codex`, `bin:claude` | `warn` | Optional agents. A daemon started by launchd does not read shell startup files, so use an absolute agent profile `program` or fix the service PATH. |
| `login_shell` | `warn` | `$SHELL` must be an absolute executable listed in `/etc/shells`. |
| `desktop_notifications` | `warn` only when `osascript` is missing | Reports `/usr/bin/osascript`; delivery and user denial cannot be confirmed for an unbundled binary. If banners do not appear, allow notifications for the sending app in System Settings > Notifications. |
| `keychain` | `warn` | Presence of `/usr/bin/security` and the login keychain file only. No secret is read and lock state is not probed; a locked keychain is reported when a provider credential is first requested. |

Completion installation is idempotent and does not edit shell startup files.
The default script is static and performs no runtime lookup. Add `--dynamic`
only when host, session-target and package candidates are
wanted; those lookups are deadline-bounded, do not start a daemon, and fail
silently. Zsh installation
prints the `fpath` line that must appear before `compinit`.

Do not overwrite existing user config unless the user asks for that behavior and
the command supports it. For
profile and secret boundaries, see [agent profiles](../concepts/agent-profiles.md)
and [secrets](../safety/secrets.md). For the governance storage and lifecycle
boundary, see [host identity and local governance](../concepts/host-governance.md).

For the separately managed Hermes operator integration, use its typed install,
status, doctor, update, and uninstall commands. Do not edit Hermes YAML, a
database, credentials, or a real profile by hand; the install uses an isolated
profile or custom absolute home. See [Hermes operator](hermes-operator.md).
