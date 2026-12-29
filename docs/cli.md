# CLI guide

Reference for the `pohunek` command line: every command, multihost targeting,
shell completion, automation and bounded observation, notifications, the
assistant, and the Hermes Agent runtime. `pohunek agent-skill` prints the
agent-facing operating guide for the same commands.

## Commands

Every command accepts `--host <name>` (default `local`), and nearly all of
them `--json` for machine-readable output.

The commands without `--json` are `attach`, `bridge`, `completions`, `daemon start`, `move allow-from`, `move allow-to`, `plugin run`, `prompt render`, `service lock`, `session keep` and `session take-back`.

Session targets are `<session-id>` or
`<host>/<session-id>`. A discovered route uses
`<overlay>:<canonical-identity>@<port>`. Canonical identities are typed
`peer~<base64url>` or `fqdn~<base64url>` selectors without padding, so provider
keys containing `/`, `+`, `=`, or the route separator `@` remain safe inside
session targets and URLs. The selector is decoded and re-resolved through
current provider state before every new connection while the discovered daemon
port is retained.

A host name resolves in this order:

1. `local` or an empty name: this machine's daemon, with no overlay lookup.
2. A host the owner configured as SSH in `hosts.toml` (see [SSH
   hosts](#ssh-hosts)): the configured SSH destination, never an overlay
   lookup. Such a name is also excluded from the own-overlay-name check below,
   so a peer that carries the same name cannot claim it.
3. This machine's own overlay identity, which the overlay client reports in its
   own status (for `NetBird`, the root `fqdn` and `netbirdIp`; never the OS
   hostname). It matches by exact fqdn, own overlay IP, or short name (first
   DNS label), and `<overlay>:<name>` matches on that overlay only. Such a name
   selects the local daemon exactly like `local`: the same socket, no mesh
   dial, and local behaviour in every command, so one host name works on the
   machine itself and from its peers. A short name that this machine and a
   peer both carry is `overlay_host_ambiguous`, never a silent choice; its
   message lists the matching hosts (`this machine (<fqdn>)`, `peer <fqdn>`) and
   its hint the selector that names each (`<overlay>:<selector>`, or `local` for this machine). A
   `@<port>` route and a typed `peer~` or `fqdn~` selector always name a peer.
4. A peer of a configured overlay, dialed over its route.
5. Anything else: `host_unknown`. When the overlay status cannot be read, steps
   3 and 4 are skipped and the error is the one the connection reports.

Only the hosts a command selects are resolved: each target's host, a
positional host such as `host inspect <host>`, and `--host` where the command
reads it. A `--host` that the command ignores, or that an explicit
`<host>/<session-id>` overrides, is never looked up, so it cannot fail the
command.

`pohunek host list` and `host discover` print the columns NAME, OVERLAY, FQDN,
ROUTE, STATUS and VERSION. This machine's rows come first; the peers follow
sorted by name (ASCII case-insensitive), so a machine that is on two overlays
shows as two adjacent rows that differ in OVERLAY, FQDN and ROUTE. The rows are
never merged. When a configured overlay is unavailable, its peers are not listed
and one line `note: overlay <id> is unavailable (<reason>); its peers are not
listed; run `pohunek doctor`` goes to stderr (`--json` keeps stdout a bare
array); such a partial listing is never cached. A `--host` name that resolved
while another overlay failed prints the same kind of note after the command's
output. This machine's own record is named by its
own overlay name, with route `local`. In `--json` it is one record per overlay
that reports the machine's identity, marked `"local": true`, with `peer_id`
`null`; peer records carry no `local` key. Its classification comes from the
same health probe the peers get, sent to the machine's own overlay address and
daemon port: a daemon that does not answer there reads `unreachable` with a
bounded reason code in the record's `reason` — `local_probe_timeout` (no answer
within the probe timeout), `local_probe_failed` (the probe errored; the error
detail itself is logged at WARN by the daemon) or `local_daemon_error` (the
daemon answered with an error) — and the VERSION column shows
`probe failed: <reason>`; an overlay that reports no address leaves a `candidate`.
A peer whose address the overlay lists for another peer or for this machine is also a
`candidate` without an address: its `reason` is `address_ambiguous` (shown in the
VERSION column as the bare reason, since no probe ran), and selecting it by name, node
identity or address fails as `overlay_host_ambiguous` until the overlay lists the
address for one node only.
The status column shows `local` for a reachable daemon and `local:<status>`
otherwise. When the overlay does not report the machine's identity within the 5 s
connect timeout, no local record is listed and the peers still print. `--all-hosts`
fan-out skips the local record, because the explicit `local` target already
covers this machine.

A single-shot read-only call (`session list`, `session inspect`, `session screen`,
`session detection`, `host inspect`, `host governance inspect`, `notifications
list`, `health`/`status`, `project list`) uses the short read budget from
`overlays.toml`: `read_connect_timeout_ms` (default 1500) for connection setup and
remote resolution, and `read_deadline_ms` (default 3000) per daemon request. A peer
that accepts the connection and never answers therefore ends with
`request_timeout` at the read deadline instead of the 5 s connect plus 5 s
response default. The whole read is on that budget, including the session-name
lookup `session inspect`, `session screen` and `session detection` run before
the read itself. The deadline is per request, never a total across a command:
`session list` and `notifications list` page with it per page, so a large history
over a slow link keeps the same per-page budget it had before.

The budget belongs to that command class only. Every other command that names a
host keeps the 5 s client defaults and is never cut at the read budget: a
mutation (`session stop`, `rm`, `input`, `resume`, `resize`, `metadata`, `rename`,
`adopt`, `session new --host`, `host command run`), a waiting or streaming call
(`session output`/`session read` with `--wait`, `session wait`, `session
wait-turn`, `attach`, `events`/`notifications watch`) and the own-overlay-name
check before dispatch. A local command, read or mutation, never loads
`overlays.toml`: an invalid file cannot break it. A provider that outlasts
`read_connect_timeout_ms` during the resolution of a read fails with that
provider's own `<provider>_state_unavailable` code (aggregated as
`overlay_discovery_failed` when several are configured), not with a daemon
response timeout that would name the wrong side of the connection. A peer whose
overlay state is `Disconnected`, or `Connecting` for longer than
`connecting_stale_secs` (default 10, never `Idle`), fails before dialing with
`host_unreachable` and the observed state in the message. One invocation reads
the provider status once (`netbird status` runs directly, shared by every host
the invocation resolves), so resolving several hosts costs one provider read. The
snapshot is stamped when it is taken and the `Connecting` age is measured against
that stamp, so a fresh peer stays dialable for the life of the snapshot; an
operation that outlives `connecting_stale_secs` (a long `attach` or `wait`)
reads the provider again instead of holding a frozen view. That refresh is judged
on a monotonic clock, so a wall clock that steps backwards cannot freeze the
snapshot. The daemon builds no snapshot: it observes every provider read, as the
SDK does.

A remote host is resolved once per operation when the operation opens more than
one connection: `attach` (including its automatic re-attach, the live status
line and the menu actions), `assistant`, `session output`, `session wait` and
every `session <action> <name>` command that looks the session name up before it
acts (`inspect`, `stop`, `rm`, `input`, `screen`, `detection`, `read`,
`resume`, `resize`, `metadata`, `rename`, `diff`).
Every connection of the operation then looks the peer up by its stable identity
(`<overlay>:peer~<id>@<port>`, or `fqdn~` when the provider reports no peer id),
so a short name that starts selecting another peer midway is never followed; the
address may still change. A peer that reports neither a peer id nor an FQDN
cannot be pinned: the operation fails before its first connection with
`host_identity_unpinnable`. For a NetBird static peer (`overlays.toml`
`[netbird.static_peers.<name>]`), the client resolves the name through the
owner-configured static table only while the NetBird overview is restricted
(NetBird 0.83+, daemon status `Connected`) and verifies the pinned `host_id`
with `host.governance.inspect` before any other request; a mismatch fails
with `host_identity_mismatch`. The trust anchor is the owner-chosen pinned
host id alone. When a full status is available it wins and the static table
is cross-checked (`overlay_configuration_invalid` on a contradiction).
`host discover` and `host list` never name
static peers. Errors and output keep the name you typed.

| Command | What it does |
|---|---|
| `pohunek doctor` | Environment health: binaries, socket, state dirs, the overlay CLI, agents. The `session_rights` check states that a process that leaves a session tree keeps owner rights and names the placement mode (`ancestry+cgroup` where each worker runs as a systemd user unit, otherwise `ancestry`). The `metadata_store_rejected_lines` check counts `metadata.jsonl` lines no loader accepts; while such a line may pin a runtime package, package removal and selection fail closed (`package_retention_uncertain`). The [runtime package recovery runbook](knowledge/runbooks/runtime-package-recovery.md) has the manual remedy. |
| `pohunek service install [--from <dir>] [--prefix <dir>] [--repair] [--json]` | Install the daemon as a native login service (systemd user unit or launchd agent) from staged binaries into a versioned `libexec` directory and write `service.toml`, creating the default session temporary root `<cache>/pohunek/session-tmp` (mode 0700), which the daemon never creates itself. `--repair` sets a refused version directory of the version being installed aside and publishes the release's copy in its place, which is how an interrupted install whose directory was refused (`service_version_untrusted`) is resumed; the refused entry is renamed to `.pohunek_refused-<version>-<random>` in the versions directory, never followed, and kept for you to inspect and delete. The flag does not let `install` run over an existing `service.toml` (`service_already_installed`). |
| `pohunek service upgrade [--from <dir>] [--accept-runtime-loss] [--repair] [--preflight-budget <SECONDS>] [--no-assistant-package] [--json]` | Switch to the staged version, restarting only the daemon; live workers keep their PID and PTY, and unreferenced old versions are removed. A schema-7 `service.toml` is migrated: `namespace.session_tmp_root` is recorded as `<cache>/pohunek/session-tmp` (mode 0700, created when missing) and its unknown keys are kept. The cache directory is resolved through its symlinks first, so a `~/.cache` that points at another disk records the real path; when that path, or a missing part of it, is not owner-private (group- or world-writable, another owner), `service check` and the upgrade refuse with `service_untrusted_directory` naming it before anything changes, and the way forward is to make that directory owner-private and rerun. A session temporary root you configured yourself is not judged by the upgrade. First runs a read-only preflight with the new binaries and refuses (`service_upgrade_sessions_at_risk`) while a live or stopped session would lose recovery or not be adopted, counting live and stopped risks separately and labelling each row with its kind and reason code; `--accept-runtime-loss` accepts that loss. Accepting records each verdict the daemon binds to an acceptance scope in `service-accepted-risks.json` once the upgrade completes, so the identical risk (same session, list, verdict, code and scope) is reported as previously accepted and no longer blocks the next upgrade; it changes no session, and a new session, a changed scope or a verdict without a scope still needs the flag. An owner-requested stop or removal is not itself a runtime-adoption loss, even while the runtime is alive; retained native recovery of a stop is still judged and identity checks remain conservative. A store the new daemon would refuse is never overridable (`service_upgrade_store_unusable`), nor is a preflight that cannot run (`service_upgrade_preflight_failed`), nor a service manager (systemd user manager or launchd) whose `PATH` cannot be read (`service_manager_environment_unavailable`). A service manager whose variables cannot be read for a job that records its `PATH` refuses an upgrade whose preflight judged a stopped session (`service_manager_variables_unread`) unless `--accept-runtime-loss` is given. The official runtime step adds five codes, none overridden by `--accept-runtime-loss`: `service_upgrade_runtimes_refused` (the release's plan cannot be applied; nothing was stopped), `service_upgrade_runtimes_failed` (the release's runtime step did not produce a finished report), `service_runtime_backup_invalid` (a registry, catalog state or host profile cannot be backed up exactly), `service_staged_runtime_invalid` (the release's `runtime/` tree is not the layout the release assembles, or a sealed release lists a `runtime/` file it does not carry), and `service_upgrade_runtimes_unconfirmed` (the step's daemon run could not be ended and its exit confirmed, so the upgrade is kept and not rolled back). Cancelling an upgrade at or after daemon registration checks whether the previous release can read the current store before changing the service, stops the new daemon, then checks again before starting the previous one. A refused rollback keeps its transaction (`service_rollback_store_unusable`, `service_rollback_sessions_at_risk`, or `service_rollback_preflight_failed`); store refusal is never overridable, while `--accept-runtime-loss` can accept unverified live or stopped-session recovery. The runtime plan also updates an installed, selected and enabled official Pi package (never installing an absent one) and reports a gap with the `plugin update` command for one that is installed but not selected. A selected package you disabled (any runtime, any version) is never replaced, selected or enabled by the runtime plan: it is left as set with a gap whose hint is `plugin enable <package> --digest <digest>`. The runtime plan repins host profiles pinned to an older version of the release's official package (`repin`, applied as `repinned`), lists the pinned profiles it keeps with a reason (`kept`), and says when it re-selects the release's package over a newer selected version. A stopped session that a newer official package version adopts is judged `adoptable_by_newer_package`. `service check` previews the refusal. While units of the removed workflow plugin feature remain in the unit directory it refuses with `service_workflow_units_installed`, naming each unit; [install](install.md) gives the removal steps. `--json` carries the rollback preflight and `accepted_runtime_loss` in `rolled_back` (and at the top level when rollback is the only operation). **Assistant package.** The assistant context package `pohunek.context.assistant` is not part of the release archive, so after a committed upgrade to a newer version the upgrade installs it from the signed plugin index (see the end of this row). It asks the new daemon for the selected version and reports it in `assistant` of `--json` (`package_id`, `status`, `version`, `core_version`, `detail`, `command`, and `install` when the step did something), with `status` read after the step: `current` (the selected version serves and no read listing is newer than it: it is the version the index lists for this core, or no listing was compared), `outdated` (the index lists a newer version for this core than the selected one; `command` is `pohunek setup`, and the text output prints an `assistant` line naming both versions and the command), `absent` (not installed), `unselected` (installed with no selected version) or `unchecked` (the daemon could not be asked; `detail` says why and the text output says to compare `pohunek plugin list` with the core). None of these changes the exit status or rolls the upgrade back. **Repair.** An upgrade whose `--from` probes as the already active version restores that version's directory and makes the daemon job run from it: a missing directory is published without any flag, a directory `service_version_untrusted` refused (a link, another owner, a loosened mode, a missing binary) needs `--repair`, which renames the refused entry aside to `.pohunek_refused-<version>-<random>` in the versions directory (the name is never swept or collected, and the upgrade and uninstall reports list it; delete it yourself once you no longer need the evidence) and publishes the release's copy with the no-replace move. Nothing from the refused directory is executed, probed, preflighted or copied: the release is staged and probed first, the adoption preflight judges the release, and a `--from` inside the versions directory still has to pass the installed-directory check. The trust claim is that of `service install --from`: you chose the release, its binaries answer `--version`, and a sealed release's `runtime/` files are present; no digest of the binaries is verified. `service.toml` is never rewritten and worker jobs are never touched. The daemon job is then made to run from the restored directory: a missing job is registered again from `service.toml`, a stopped one is started, and a running one is restarted as a new process only when the directory was restored or `--repair` is given, after the adoption preflight judged the release (`service_upgrade_sessions_at_risk` and `--accept-runtime-loss` apply; a refusal changes nothing). A trusted directory with a running daemon and no `--repair` restarts nothing. `--repair` always restarts a running daemon of the active version, so a rerun after a crash between the publish and the restart finishes it. The same applies when the version is the previous version of an interrupted upgrade (its directory is published before the rollback runs), the version of a resumed upgrade (a refused directory is set aside before the steps resume; a resume past the daemon replacement restarts nothing, reports `daemon: kept` and leaves the restart to a second `upgrade --repair`), or a version being upgraded to. On macOS a directory its owner has no permissions on (mode 000, for example) cannot be renamed: run `chmod 700 <dir>` on it yourself first, which keeps it refused. Processes that already run, live workers and a daemon that was not restarted because the preflight refused are not attested: their image may come from the refused tree. The daemon of a resumed transaction that had already replaced it (`daemon: kept`) is one of them, and it still runs from the moved entry: rerun `pohunek service upgrade --repair --from <release of that version>` to restart it behind the adoption gate. After the repair `pohunek service uninstall --stop-sessions` or `pohunek session stop` through the reachable daemon is the answer to suspected tampering. `--json` adds a `repair` object (`version`, `restored`, `set_aside`, `daemon` as `none`, `installed`, `started`, `restarted` or `kept`) and `refused_entries`. While a `refresh-path` stopped at `registering`, or rolling back from `registering` on, runs over such a directory, `upgrade --repair --from` restores it before it refuses with `service_refresh_pending` (no daemon restart, no gate, `service.toml` and the record unchanged); rerunning `pohunek service refresh-path` then finishes the refresh or its rollback. After a committed upgrade to a newer version the command installs the assistant context package `pohunek.context.assistant` that the signed plugin index lists for the new release (the same index path as `pohunek setup`, which asks the network), and prints an `assistant` line with the outcome; `--json` carries `assistant.install` (`installed`, `current`, `not_published`, `held`, `failed` or `skipped`, with `replaced_version` and `replaced_digest` for `plugin select`). No outcome fails the upgrade. The step and `pohunek setup` take one decision about the listed digest (`setup_assistant::decide`): a listed digest the daemon holds revoked ends as `failed` with the text setup gives (`version <v> is revoked; wait for a release whose index lists a newer version`), and a listed digest installed with a fault (a damaged or missing root) is installed again, which restores the root; both are judged ahead of any hold of yours, because a revoked digest is never something to enable and a faulted install is repaired, not held. When the install restored a faulted root while the record stays unselected or disabled under your hold, the step re-reads the daemon, re-decides and ends `held` with the hold's command — the same hold `pohunek setup` reports after its own repair. An upgrade to a newer version asks the index once whenever the package has a serving selection or is absent, and a forward install stages from that same fetch. A rollback, an unchanged version and `--repair` never ask the index, and neither does a held selection unless the daemon lists a revoked or faulted digest of the package, which the index then judges under the hold — and if the index then cannot be read or lists nothing for this core, the step falls back to the hold when it names a command that works without the listing; a held package without one finds a listed version that is already installed reported `held`, installed but not selected or disabled, with the `plugin select` command. `--no-assistant-package` skips the step so a host without access to the index asks nothing, and reports `skipped` unless the daemon could not be asked (then `assistant` carries no `install`). Until the official index lists the package for the release and this host's platform the outcome is `not_published` and `pohunek setup` installs it later. |
| `pohunek service uninstall [--stop-sessions] [--purge] [--json]` | Remove the service; refuses while sessions are live unless `--stop-sessions`, and keeps durable metadata unless `--purge`. With `--purge`, recognized store-write temps and imported legacy archives are removed too; unrecognized data entries are retained and reported as byte-escaped display strings in `kept_purge_entries`. When the active version directory is untrusted or missing and worker jobs are live, the daemon cannot start to stop them and the uninstall fails with `service_version_untrusted` naming the version; the hint gives the `service upgrade --repair` command that restores the directory, after which `service uninstall --stop-sessions` succeeds. Entries earlier repairs moved aside are not deleted; they are listed as `refused_entries`. While units of the removed workflow plugin feature remain in the unit directory it refuses with `service_workflow_units_installed`, naming each unit; [install](install.md) gives the removal steps. |
| `pohunek service refresh-path [--dry-run] [--accept-runtime-loss] [--json]` | Re-record the executable search path from your login shell, as install would record it now, and restart the daemon with it. It runs the same bounded discovery (before it takes any lock), prints the directories added and removed, and then, in one journaled transaction under the transaction lock, rewrites the recorded path in `service.toml` (atomically; the file is re-rendered from its typed values, so unknown keys are kept and hand-written comments are not) and replaces the daemon job with the new definition: it does both or changes nothing. Only the daemon restarts; worker jobs keep running, and the output says how many (`daemon restarted with the new search path; N workers kept running`). The new daemon's adoption verdict is taken first and again right before the replacement, as for an upgrade: live or stopped sessions it would not adopt refuse the run (`service_upgrade_sessions_at_risk`) unless `--accept-runtime-loss` is given, which records nothing in the accepted-risk ledger; an acceptance an earlier upgrade of the installed version recorded still counts. A replacement or readiness failure rolls the path back and replaces the job again with the old one. Readiness requires a new daemon process, because the old one answers the same version. `--dry-run` takes no lock and changes nothing: it prints the difference, the adoption verdict and that the daemon would restart; over any pending refresh it returns `service_refresh_pending`, so rerun the command without `--dry-run` to resolve the pending one. A path that is already current changes nothing and restarts nothing. A refresh interrupted by a crash is resumed by rerunning the command, with the path it journaled (a different fresh discovery is only reported, and a failing login shell does not block the resume or a rollback it finishes); `install`, `upgrade` and `uninstall` roll it back before the job was replaced, and from then on `install` and `upgrade` refuse with `service_refresh_pending` until `refresh-path` completes or rolls it back (`uninstall` takes its session-checked flow). Refused with nothing changed: a login shell that fails, hangs or prints junk (`service_search_path_refresh_failed`), a host that records no path (`service_search_path_unmanaged`, the Linux user manager's `PATH`; a daemon whose unit sets no `PATH` re-reads it when it inspects the host, runs the doctor or starts a session, so a directory the login environment adds after the daemon started needs no refresh and no restart), a missing installation, no registered daemon job found before any record exists (`service_daemon_job_missing`), a pending install or upgrade (`service_refresh_blocked_by_transaction`), a `service.toml` edited while a refresh was pending (`service_refresh_config_changed`), and a `service.toml` of another schema than this release writes (`service_refresh_config_schema`). A daemon job that vanished while a refresh was pending: before `registering` the refresh is rolled back (file restored, record cleared) and the run returns `service_daemon_job_missing`; from `registering` on the rollback registers the job again from the previous definition after the same adoption gate, and the run still returns `service_daemon_job_missing` with the record cleared. A rolling-back record that a rerun finds without a job is finished the same way. Every `service_daemon_job_missing` message states what the run did to `service.toml` and to the record, and whether the rollback registered the job again (a dry run states the first two without reading, as it writes nothing; a message states none when a file cannot be read or holds bytes the run cannot account for). Its hint names `pohunek service upgrade --from <prefix>/libexec/pohunek/<active version>`, which registers a missing job again from `service.toml` and keeps the settings and the live sessions, with `pohunek service uninstall` as the alternative; after a rollback that registered the job again it says to rerun `refresh-path`. |
| `pohunek service status [--json]` | Daemon job, namespace, installed versions, worker jobs per generation, and any interrupted or running install transaction. A pending upgrade is shown as `pending upgrade <to> from <previous>` (`pending_transaction.previous_version` in `--json`), so rolling it back is `pohunek service upgrade --from <prefix>/libexec/pohunek/<previous version>`. |
| `pohunek service check [--prefix <dir>] [--accept-runtime-loss] [--preflight-budget <SECONDS>] [--json]` | Run every check the install (or, for an existing service, the upgrade) of this version makes before its first effect — `HOME` and XDG roots, the prefix, every directory it writes, a pending transaction, the recorded installation, and for an upgrade the live and stopped-session preflight, with earlier acceptances grouped as previously accepted — without changing anything, the ledger included; fails with the error code that command would, including `service_workflow_units_installed` (see `service upgrade`). A pending `refresh-path` record is refused as the upgrade's rollback of it would be: over a `service.toml` of an earlier schema with `service_refresh_config_schema` and the same hint as the upgrade, and over a `service.toml` edited after the refresh wrote it with `service_refresh_config_changed` and the same hint as `refresh-path`, after the adoption preflight as in the upgrade. The check previews that rollback, so it reads the file with the current-schema reader and classifies it against the journal: the installed release's own `refresh-path` resolves the schema one. |
| `pohunek service lock -- <command> [args...]` | Run a command while holding the service transaction lock; `pohunek service` commands it runs reuse the lock with the holder token in `POHUNEK_SERVICE_LOCK_TOKEN`, every other one is refused until it exits; the lock ends with this process, never with a process the command left behind. Exits with the command's status. If execution fails, the terminal goes back to the shell once the failed child's process group has no live member (the group probe answers `ESRCH`, or on macOS `EPERM` and a membership query finds no live process), and the error reports terminal ownership before/after recovery, the group's live-member query (`live_members=`, with each member and its state in `group_members=`) and the raw errno of each attempted recovery operation. |
| `pohunek plugin list / inspect / doctor` | List installed runtime packages, show one (record, health, declared runtime, exported commands and setup entries), or verify every package root; `doctor` exits 1 when findings exist. Setup entries are shown with their args in debug form. Local daemon only; `--host` is rejected. |
| `pohunek plugin compat [--json]` | Report what the local daemon's core accepts from a runtime package: the core version (the daemon's `daemon_version`, equal to `pohunekd --version`), the protocol version of the connection, the `runtime_api` generation and every runtime feature id a descriptor may list in `requires`. The same `runtime_api` and `runtime_features` fields are in every `host.inspect` answer. Against a daemon that does not report them (a release before 0.45) it fails with `plugin_compat_unsupported` (exit 1) and prints no feature list, because absent means unknown. Local daemon only; `--host` is rejected. |
| `pohunek plugin index refresh [--index-url <url>] [--repair-state] [--json]` | Fetch the official plugin index (v1 or v2 by host capability) and store it on the daemon after verifying it; local only. A document below the sequence marks the daemon holds is refused with `package_index_rollback`. `--repair-state` replaces a damaged `index-state.json` with a state that keeps the stored verified copy's marks, revocations and reserved runtime ids, and keeps the damaged bytes as a same-mode copy `index-state.json.damaged-<unix-ts>[-<n>]`; a plain refresh refuses a damaged file. Prints sequence, schema, entries, expires and stored time when text. Against a daemon without `package_index_apply_supported` it refuses with `plugin_index_unsupported`. |
| `pohunek plugin install (<source> [--sha256 <digest> \| --catalog <file> \| --index <file>] [--index-url <url>] [--no-enable] \| --release <dir> --runtime <id>) [--yes] [--json]` | Validate a package with a dry run and print what it declares (program, arguments, resume support, and every exported package command with its program, arguments and exposure, and every setup entry with its program, args and description); installs only after repeating the command with `--yes`. With a trust flag, `<source>` is an archive file: a third-party archive is trusted solely by the digest you supply, and `--catalog` or `--index` authorize official packages through a signed catalog or plugin index file; a `pohunek.*` package id is refused by digest with `package_id_reserved` and installs only from the catalog, the index, or the official index by package id. Without one, `<source>` is `<package-id>[@<version>]`: the CLI uses the stored official plugin index when the daemon has one younger than 24 hours and unexpired for the schema the package needs and not below the daemon's sequence marks, and refreshes it first otherwise (a failed refresh falls back to an unexpired stored copy with a warning on stderr, and without one fails with the refresh error; a stored copy that does not list the package triggers one refresh; a daemon without `plugin.index.apply` fetches the index directly). `--index-url` bypasses the stored copy and fetches that index instead, which the daemon still verifies and stores. The CLI fetches only `https` URLs and `http` to `127.0.0.1` or `[::1]`, redirects included, caps the index at 1 MiB and the archive at 8 MiB, and allows 10 s to connect and 120 s per download. It picks the highest semantic version listed for this platform and core version (or the pinned one; a `pohunek.context.*` reference resolves to `context` entries of the schema 2 document `official-index-v2.json` only and fails with `plugin_index_context_unsupported` before any fetch against a daemon that predates them, while any other reference reads `official-index-v1.json`, which every daemon accepts), checks the archive against the listed digest and hands both files to the daemon, which verifies the signature, revocations, freshness and digest again. The review names the resolved `<package-id>@<version>` and digest, and the command to repeat is `pohunek plugin install <package-id>@<version> --yes` (with `--no-enable` and `--index-url` kept), so `--yes` installs the reviewed version even if the index has moved on. A source ending in `.tar.zst`, or naming an existing path, without a trust flag fails with `plugin_trust_required` and fetches nothing; an unparsable reference fails with `plugin_source_invalid` (both exit 2). `plugin_index_unsupported` (a daemon older than 0.40 or a host without the index channel file) is checked through `host.inspect` before any fetch and before an `--index` dry run. Other refusals, all before anything reaches the daemon's install: `plugin_index_url_refused`, `plugin_download_too_large`, `plugin_index_unavailable`, `plugin_archive_unavailable`, `plugin_index_invalid`, `plugin_index_expired`, `plugin_index_package_not_found`, `plugin_index_version_not_found`, `plugin_index_core_unsupported` (the index lists the package, but no entry supports this core version), `plugin_index_platform_unsupported` (entries support the core, but none supports this platform), `plugin_archive_digest_mismatch`, `plugin_platform_unsupported`, `plugin_staging_failed`. The downloaded files live in a private temporary directory that is removed when the command ends. `--no-enable` installs it disabled. Install and update wait up to 30 s for one daemon response (a slower host or a large archive can exceed the 5 s default other commands use); the budget is the CLI's tolerance for a slower install, not a daemon install deadline, and a `request_timeout` leaves the outcome unknown, so check `plugin list` before repeating the command — there is no retry. `--release <dir> --runtime <id>` installs the official package of `<id>` from the extracted daemon archive `<dir>` (`runtime/packages/<id>.tar.zst` with `runtime/runtime-catalog.json`) and excludes `<source>`, the trust flags, `--index-url` and `--no-enable`. When a local daemon answers, the install goes over `package.install` exactly as with `--catalog`, so the running daemon stays the only writer of the registry. When no daemon listens (the socket is absent or refuses), the CLI verifies `<dir>` as `pohunek setup` verifies an archive (`MANIFEST`, `packaging/verify-archive`, ownership; a directory that is not an extracted archive is refused), checks that its `pohunekd` answers `--version` with this CLI's version, and runs that `pohunekd ensure-official-runtimes --runtime <id>` one-shot: a dry run, the preview, consent (`--yes`, or a terminal; `--json` needs `--yes`), the apply, and a verifying dry run that must list the runtime as `present`. The preview (and the `--json` result) lists every package the step installs, every host profile it binds or repins, and the catalog trust state it records, and the apply must change exactly those; a plan that would keep an installed package instead of installing the release's (for example the same version under another digest) is refused before consent. The catalog signature, anchor, revocations, freshness, digest and claim checks are the daemon's own, so a tampered archive or catalog is refused as on the daemon path. No service is installed and nothing listens; `XDG_RUNTIME_DIR` must be set on Linux. Errors: `release_install_blocked` (the directory, its version, an installed service of another version, a pending service transaction, a daemon holding the lock, or the plan is refused; nothing changed), `release_install_consent_required`, `release_install_declined`, `release_install_incomplete`. |
| `pohunek plugin link <dir>` | Copy a developer package directory into storage; installed disabled and unselected, with the same `--yes` consent. A directory whose descriptor names a `pohunek.*` package id is refused with `package_id_reserved`; that namespace installs only from the release catalog or the official plugin index. |
| `pohunek plugin update <package> <archive> (--sha256 <digest> \| --catalog <file> \| --index <file>)` | Install a new version of an installed package next to the old one, enabled and selected; the old digest stays installed for `select` rollback. Needs `--yes`. An official archive (by its catalog, or a digest the registry records as official, or a package whose origin this client does not know) whose version is lower than the selected official version is refused before anything is written (`plugin_update_downgrade`, naming both versions). Versions compare by semantic version precedence, ignoring build metadata. A version that is not a semantic version cannot be ordered and is refused too (`plugin_update_version_unordered`). Roll back on purpose with `plugin install` (another version stays selected), then `plugin select`. The guard is in the CLI only: `package.install` and `package.select` (SDK, daemon) keep selecting what they are told to. `update` waits like `install`: up to 30 s for one daemon response — the CLI's tolerance for a slower install, not a daemon install deadline. |
| `pohunek plugin select / enable / disable <package> [--digest <d>] [--version <v>]` | Pick the version bare requests resolve to, or allow or block fresh launches (live sessions keep running). A digest a recorded catalog revoked is refused with `package_revoked` and the `plugin select` hint; the daemon never reselects another version on its own. An ambiguous selection is an error, never a guess. For a selected version the index no longer lists, `pohunek doctor` reports the same `package_revoked` failure. When the verified index admits only lower versions for this host, the detail says `plugin update` does not downgrade and names `pohunek plugin install <package-id>@<version> --yes` followed by `pohunek plugin select <package-id> --version <version>` for the highest admitted version (by digest when that admitted digest is already installed). When it admits a higher version, the detail names `pohunek plugin install <package-id> --yes` followed by `pohunek plugin select <package-id> --version <highest admitted>`; when that admitted digest is already installed, the select names the digest, because selecting by version is refused as ambiguous whenever another digest of the same version is installed. When the admitted version is installed under an older digest the index no longer admits (it republished that version), either branch names `pohunek plugin uninstall <package-id> --digest <older digest> --yes` first, because the install is refused while that digest stays installed. When the highest admitted version equals the selected one under another digest, it names `pohunek plugin uninstall <package-id> --digest <delisted digest> --yes` first (the registry refuses a second digest of an installed id and version), then the same install and select. When the detail names uninstalling a delisted digest a session or profile still references, it adds that the profile pin or the session using it must be removed first (uninstall is refused while referenced). When the verified index admits no version for this host, the detail says so and names `pohunek plugin uninstall <package-id> --version <delisted version> --yes`, or selecting another installed admitted version by its digest when one exists. |
| `pohunek plugin uninstall <package> [--digest <d>] [--version <v>] [--remove-modified] --yes` | Remove an installed package no session or profile pins; `--remove-modified` is only for a root that fails verification. |
| `pohunek plugin run <package-or-runtime-id> <setup> [args...]` | Run a setup entry a package declares ([Declaring package setup entries](knowledge/guides/runtime-packages.md#declaring-package-setup-entries)) on this terminal. The package is an installed package id, or a runtime id that exactly one selected package serves. The program runs with the caller's terminal, a clear environment (an allowlist of the caller's variables plus `POHUNEK_SETUP_PACKAGE`, `POHUNEK_SETUP_PACKAGE_ROOT` and `POHUNEK_SETUP_DIGEST`) and the entry's fixed arguments followed by `args`, at most 16 of at most 256 bytes without control characters. Refused without a terminal on stdin and stderr, and inside a pohunek session (`POHUNEK_SESSION_ID` set). The program's exit status becomes the command's, 128 plus the signal number when a signal ends it. Ctrl-C and Ctrl-\ reach the program through the terminal and are ignored by this command while the program runs, so the program ends first, restores the terminal and sets the status. The daemon only resolves the entry and never runs it. Local only: a remote `--host` is refused with `plugin_local_only`. Refusals exit 2 for a usage error (`setup_arguments_refused`, `setup_name_invalid`, `setup_package_not_found`, `setup_runtime_ambiguous`) and 1 otherwise, with their stable codes (`setup_in_session`, `setup_tty_required`, `setup_unsupported`) and the daemon's `command_setup_*` error code. |
| `pohunek plugin profile list [--json] [--all]` | List host agent profiles (`agents/*.toml`), `owner` profiles (audience absent or `owner`) by default, every profile with `--all` (an `unreadable` entry always shows because its audience cannot be known). Table columns add `DISPLAY NAME` (`-` when absent) and `AUDIENCE`; `--json` entries carry `display_name` and `audience` when the file sets them, plus `hidden` (the count held back) and `truncated`. The footer says `N profiles hidden (agent/hidden audience); use --all` when N > 0. Each row otherwise carries base runtime, pinned package and digest, and a `FILE` digest (`file_digest` in `--json`: the sha256 of the profile file, the value `create --replace` expects) and a state: `builtin` (the base is the built-in `shell`), `pinned`, `needs_migration` (an installed package serves the base but the profile pins none), `package_not_installed` (the base is not built in and no installed package serves it, so the profile cannot launch; the detail names the package install, the official one for `codex`, `claude` and `hermes`, then the migration), `package_unavailable` (the pinned digest is installed but cannot be loaded, or no installed package serves the base but one that may serve it cannot be loaded; the detail names `pohunek plugin doctor`, which reports the fault and its repair, and for an unpinned profile the migration after it), `pin_not_installed`, `preset` (a preset of another profile: base `-`, detail `preset of <parent>`, and `preset_of` in `--json`), or `unreadable`. Reports parse errors by line only; never prints file content. |
| `pohunek plugin profile create <name> --base <runtime> [--home <abs-path>] [--program <abs-path>] [--arg <a>]... [--secret-env <NAME>]... [--options-file <path>] [--replace <sha256:...>] [--dry-run] [--json]` | Create a host agent profile through the daemon's `package.create_profile` method; the command never writes the file. The daemon composes the profile, validates it as a launch would, pins a package-served base to the selected, enabled package serving it, and writes it atomically at mode 0600 under the package lifecycle authority (the agents directory is created at 0700; a symbolic link or a group- or world-writable directory in its path is refused with `package_profile_dir_unsafe`). `[env]` holds only the base runtime's config home variable (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, ...), taken from the package descriptor and set to `--home`, which must be an absolute path without `~`, `.`, `..` or empty components (`package_profile_home_invalid`; a base without a config home takes none, `package_profile_home_unsupported`). Secrets are passed by name with `--secret-env` and never as values; an argument or a home that looks like a credential literal (vendor token prefix, JWT, PEM, `Bearer`/`Basic` value, URL password, or a value of a flag named like a key, token, secret, password, auth or cookie) is refused with `package_profile_credential_literal` and nothing is written or echoed. An existing name is refused (`package_profile_exists`) unless `--replace` names the current file digest from `plugin profile list --json` (with `--all` when the profile's audience is not `owner`) (`package_profile_digest_mismatch` otherwise, also when the file changed before the rename); a replacement keeps the `[rights]` table of the file it replaces; sessions that already use a replaced profile need `session resume --accept-profile-change` once. `--program <abs-path>` writes the profile's `program`, the executable a launch runs in place of the base's program, for example an owner wrapper that selects an account; the daemon accepts it only when it is an absolute path of plain components that names a regular executable file (a symbolic link is refused) owned by the effective user or root and writable by neither its group nor others, at most 4096 bytes, not credential-shaped (`package_profile_program_invalid` otherwise, with nothing written; a credential-shaped value is `package_profile_credential_literal`). A daemon without `package_create_profile_program_supported` gets nothing sent and `profile_create_program_unsupported`. `--dry-run` prints the profile and its digest and writes nothing, not even the agents directory. Local only: `--host` is refused. A daemon that predates the method gets nothing sent and `profile_create_unsupported`. `--options-file` reads a regular file of at most 1 MiB whose only root key is `options` (the `[options.<id>]` tables of [Launch options](knowledge/concepts/agent-profiles.md#launch-options)) and sends it as `options_toml`; the daemon writes the tables after `secret_env` and before `[env]` and validates them with the load rules of a launch, so a choice env that names a `--secret-env` slot or holds a credential literal, or a file with another root key, is refused with `package_profile_unusable` and nothing is echoed or written; a path that is not a regular file (a symbolic link, FIFO or device, checked before the file is opened) and an unreadable or oversized file fail with `profile_options_file_invalid` before anything is sent. A daemon without `package_create_profile_options_supported` gets nothing sent for `--options-file` and `profile_create_options_unsupported`. |
| `pohunek plugin profile create <name> --preset-of <parent> [--opt <option>=<choice>]... [--locked] [--replace <sha256:...>] [--dry-run] [--json]` | Create a preset through the daemon's `package.create_preset` method; the command never writes the file. `--preset-of <parent>` writes a preset of an existing full profile instead ([Presets](knowledge/concepts/agent-profiles.md#presets)): `--opt OPTION=CHOICE` (repeatable, each option once) selects the choices it launches with and `--locked` makes a launch refuse `--opt`; it conflicts with `--base`, `--home`, `--arg`, `--secret-env` and `--options-file` (exit 2), the daemon validates the preset as a launch resolves it (a parent that is missing, a bare runtime or another preset, or a choice the parent does not declare, is `package_profile_unusable`), and `--replace`, `--dry-run` and the 0600 publish work as for a profile. A daemon without `package_create_preset_supported` gets nothing sent and `profile_create_preset_unsupported`. Local only. |
| `pohunek plugin profile rm <name> --digest <sha256:...> [--json]` | Remove a host agent profile or preset through the daemon's `package.remove_profile` method; the command never deletes the file. `--digest` is required and must be the profile file's current `file_digest` from `plugin profile list --json --all`; any other version is refused with `package_profile_digest_mismatch` and left as found, also when the file changes during the removal. The daemon reads the file with the profile acceptance rule (a symbolic or hard link is `package_profile_unusable` and nothing is touched) and removes it under the package lifecycle authority, bound to the inode it read, so a file swapped in meanwhile is never removed. A name without a file is refused by kind: `package_profile_builtin` for a built-in runtime such as `shell`, `package_profile_package_runtime` for a runtime an installed package serves (disable or uninstall the package instead), `package_profile_not_found` otherwise. A profile that a starting or running session uses is `package_profile_in_use` (stop the session first), and a profile that a preset names as its parent is `package_profile_has_presets` (remove the presets first; a preset itself is removed like any profile, also when its parent is gone). A session or preset holds the profile when its name opens the same file now, also through an in-tree symbolic link or another spelling that a case-insensitive volume folds onto it; a name that opens a profile stored under another spelling is refused with `package_profile_not_found`, so pass the name exactly as `plugin profile list` shows it. A stopped session of a removed profile keeps its frozen revision: `session resume` fails with `agent_profile_missing` until the same profile is restored. `--json` prints `{profile, file_digest}` of the removed file; the text form is `removed <name> digest <sha256:...>`. Local only: `--host` is refused. A daemon without `package_remove_profile_supported` gets nothing sent and `profile_remove_unsupported`. |
| `pohunek plugin profile fold <name> <name>... --into <parent> --dry-run [--json]` | Propose how two or more host profiles that differ only in `args` and `[env]` collapse into one parent profile with `[options]` and one preset per input (see [Agent profiles](knowledge/concepts/agent-profiles.md#folding-a-profile-family)). The command reads the files with the same owner-secure loader as `list` and never writes, so `--dry-run` is required (exit 2 without it, or with fewer than two names). Each `args` list is split into flag groups (a token starting with `-` and the tokens up to the next one; tokens before the first flag form `_positional`, keyed by the flag up to `=`): a group equal in every input stays a shared argument, any other becomes an option named after the flag, with one choice per variant (named after its value tokens, else `c<n>`) and `none` where an input lacks the flag; the first input's variant is the default. An `[env]` key with one value everywhere stays shared, any other becomes an `env-<key>` option with choices `v1`, `v2`, ... and `none`. Env values are never printed: the proposal holds `"<value of KEY from PROFILE>"` placeholders. Each preset selects its input's choices and keeps its `display_name` and `audience`; the check line per input says `args equal`, or `args reordered: <old> -> <new>` when a varying flag stood before a shared one. `--json` prints `{parent: {name, text}, presets: [{name, text, args_order}]}`. Refusals (exit 1, naming keys, profiles and argument indexes, never a value): `fold_incompatible` for a preset, a profile with `[options]`, or inputs that differ in `base`, `package`, `digest`, `program`, `manifest`, `[resume]`, `[input_rules]`, `[rights]` or `secret_env`; `fold_ambiguous_args` for a flag an input repeats; `fold_credential_literal` for an argument (or `resume.args` entry) that looks like a credential; `fold_input_invalid` for a missing, unsafe or malformed file, a name given twice, or a parent name that is also an input. Local host only. |
| `pohunek plugin profile migrate <name> [--digest <d>] [--yes]` | Pin a profile to an installed package; the daemon rewrites only its `package` and `digest` keys (every other byte, including `[env]`, is preserved) under the package lifecycle authority with an atomic rename, so the profile never goes missing. Without `--digest` it uses the selected, enabled package serving the base runtime. Previews first and needs `--yes`, which binds only if the profile still holds the pin the preview showed (`package_profile_pin_changed` otherwise; a daemon that cannot check this gets the plain bind and a note on stderr); a profile never changes digest through `plugin update` or `select`. `service upgrade` repins a profile pinned to an older version of the release's official package and keeps every other pin. |
| `pohunek plugin profile show <name> [--json]` | Show one agent profile as the local daemon's `host.inspect` inventory reports it: display name, audience, base runtime, availability, version and the options a session can select with `session new --opt`, one row per choice with its label, the default marked `*`, and `unavailable (<reason>, needs <min_runtime>)` for a choice whose floor the runtime does not meet. The profile file is not read, so no `[env]` or choice value is printed. `--json` prints the inventory entry. An unknown name fails with `plugin_profile_not_found`. Local host only. |
| `pohunek daemon start [--detach] [--dev-subprocess]` | Run the installed daemon by hand (needs `service.toml`; refused with `service_version_untrusted` when the active version directory is missing or not what `service install` publishes, the check `service install` applies. Make sure nothing runs from that directory, then run `pohunek service upgrade --repair --from <unpacked release archive of the active version>`; the [debug daemon runbook](knowledge/runbooks/debug-daemon.md#active-version-directory-refused) is the procedure), or with `--dev-subprocess` a development daemon with plain subprocess workers. |
| `pohunek health [--json]` | Daemon liveness, build, and protocol version. |
| `pohunek status [--json]` | Alias for `health`. |
| `pohunek subscribe [--json]` | Stream daemon events as newline-delimited JSON. The stream is JSON with or without `--json`; the flag keeps error rendering in JSON. |
| `pohunek session new` | Start a session: `--agent`, `--name`, `--project`/`--repo`, `--branch`, `--base-branch`, `--from-remote`, `--reset-diverged`, `--cwd`, `--input`, `--input-stdin`, `--input-ack-timeout-ms <1..8000>`, `--request-timeout-ms`, `--request-id <id>`, `--fetch-ref <ref>` (requires `--branch` and `--fetch-commit <sha>`), `--opt OPTION=CHOICE`, `--no-repo-hooks`, `--sandbox`, `--login <name>` (requires `--sandbox`), `--meta k=v`. `--sandbox` runs the session inside a sandbox VM on this host (available on `x86_64` Linux after `pohunek sandbox setup`; refused with `session_new_sandbox_unsupported` on hosts that do not run sandboxes). `--login <name>` selects a registered sandbox login (see `pohunek sandbox login add`) so the sandboxed session may reach its model provider. `--input-ack-timeout-ms` (needs `--input` or `--input-stdin`) waits that long for the agent to start working on the initial input: `--json` then carries a top-level `prompt_delivered` and the human output prints `prompt delivered: yes/no`; the session is kept either way. A kept create whose agent is `blocked` on a dialog with the initial input not yet delivered prints a `waiting on a dialog` line naming `pohunek session screen <id>` and `pohunek attach <id>` (`<host>/<id>` for a session on another host), with or without the flag, and a host whose daemon does not advertise `session_new_input_ack_supported` is refused before the session is created (`session_new_input_ack_unsupported`). `--cwd` is the directory the session starts in: with `--project` or `--repo` it may lie inside the checkout or anywhere else on the target host, and the session starts with the reference's project association (what a later `cd` does to it: [Sessions](knowledge/concepts/sessions.md)). It must be an existing directory: a local relative path is resolved against the CLI's directory, a remote one must be absolute, a missing one is refused by the host, `--cwd` with `--branch` is refused (`cwd_with_worktree`), and a host whose daemon predates the behavior is refused before the session is created (`session_new_cwd_unsupported`). Without `--cwd`, a local start with neither `--project` nor `--repo` runs in the root of the git work tree around the CLI's directory (the CLI's directory itself outside a work tree); an explicit `--cwd` below the checkout root starts there. `--from-remote` (requires `--branch`, excludes `--base-branch`) fetches `origin/<branch>` and starts the worktree from it: a local branch that is behind is fast-forwarded, one that is ahead is used with a `branch_ahead_of_remote` warning, a diverged one is refused with `branch_diverged` unless `--reset-diverged` keeps it as `backup/<branch>-<short-sha>` and resets it, and the output (and `--json` `worktree_source`) names the commit the worktree was built from; a host whose daemon does not advertise `session_new_branch_source_supported` is refused with `session_new_branch_source_unsupported` before the session is created ([Worktrees](knowledge/concepts/worktrees.md)). `pohunek assistant` takes the same two flags and reports the worktree source the same way; it does not take `--fetch-ref`. Without `--from-remote`, an existing local `--branch` is checked out as it is; an explicit `--base-branch` it ignores at another commit is reported as a `base_branch_fallback` warning ([Worktrees](knowledge/concepts/worktrees.md)). `--fetch-ref <ref>` (requires `--branch` and `--fetch-commit <sha>`) fetches one extra ref from `origin` into the worktree's repository without checking it out (a GitHub pull-request head is `refs/pull/<n>/head`); the commit is a full lowercase hex id the ref must peel to, the `--json` output carries it as a top-level `fetched_ref`, the human output prints it as `fetched: <source> -> <ref> at <commit>`, and a host whose daemon does not advertise `session_new_fetch_ref_supported` is refused with `session_new_fetch_ref_unsupported` before the session is created (nothing is created; the fetch itself needs git 2.29 or newer on the host, older hosts fail it with `fetch_ref_failed`). A first response without the outcome from an advertised daemon fails with `fetch_ref_outcome_missing`: the session exists and keeps running, its id is in `details.session_id`. A repeat of the same `--request-id` answers `replayed: true` with no `fetched_ref` ([Worktrees](knowledge/concepts/worktrees.md)). `--meta pohunek.attention.children=isolate` sets the reserved pair on the new session, so the attention of every session spawned under it stays local to the subtree (any other value for the key is refused by the daemon with `bad_request`, and a repeated `--meta` with the same key fails before anything is sent). A host whose daemon does not advertise `session_attention_isolation_supported` is refused with `session_attention_isolation_unsupported` before the session is created (nothing is created); each isolated descendant then reads `isolated <id>: attention isolated by <isolator>` under the `session list` table, and `--json` carries `attention_isolated_by` on its row only. A `request_timeout` leaves the outcome unknown ([CLI Process API](public-api.md#cli-process-api)); `--request-id <id>` (1 to 128 bytes of `A-Za-z0-9._:-`) makes the creation idempotent, so repeating the command with the same id returns the session the first one created (`--json` then carries `replayed: true`) and a host whose daemon does not advertise `session_new_request_id_supported` is refused with `session_new_request_id_unsupported` before anything is sent. `--opt OPTION=CHOICE` (repeatable, each option at most once) selects one choice of an option the agent profile declares ([Agent profiles](knowledge/concepts/agent-profiles.md#launch-options)); an option not named takes its default. A malformed value or an option named twice is a usage error (exit 2) before anything connects. The human output prints `options: <option>=<choice>, ...` with every option's resolved choice, `--json` carries them as `agent_options`, and a host whose daemon does not advertise `session_new_agent_options_supported` is refused with `session_new_agent_options_unsupported` before the session is created. `--no-repo-hooks` runs none of the checkout's own hooks (`.pohunek/hooks/<event>` and the legacy `.pohunek/setup`) for any lifecycle event of the session, for its whole life (create, start, agent-state, stop, removal, a resume, a daemon restart, a failed create's rollback), while the host's `~/.config/pohunek/hooks/` scripts still run; use it for a checkout whose content you do not trust, such as a pull-request head started with `--base-branch refs/pull/<n>/head`. The human output prints `repo hooks: skipped`, `--json` carries `skip_repo_hooks: true` on the session, and `session inspect` shows a `repo_hooks skipped` row. A `[hooks] required` event the host has no script for fails the start with `hook_required_skipped` before anything runs ([Worktrees](knowledge/concepts/worktrees.md)), and a host whose daemon does not advertise `session_new_skip_repo_hooks_supported` is refused with `session_new_skip_repo_hooks_unsupported` before the session is created. The switch also runs none of git's own hooks and no fsmonitor hook for the session, which a relative `core.hooksPath` (husky style), a configured hook (`hook.<name>.command`, git 2.54 or newer) or `core.fsmonitor` would resolve inside the checkout: the daemon's git commands for it run with `core.hooksPath=/dev/null` and `core.fsmonitor=false` and turn off every configured hook and filter driver the configuration defines (a Git LFS file stays a pointer file), `session diff` runs no textconv driver, and the agent and the host hook scripts get the hook path, fsmonitor and configured-hook settings as more `GIT_CONFIG_COUNT` pairs behind the pairs their environment already has (their own git still applies filter drivers, see [Worktrees](knowledge/concepts/worktrees.md)). The switch also covers submodules: the daemon's git does not look inside them, and reads their uncommitted work checkout by checkout; `session diff` shows a submodule in the short form, names moved submodule commits and marks no uncommitted work inside a submodule with `-dirty`; an agent environment that sets `GIT_CONFIG_PARAMETERS` or a `GIT_CONFIG_COUNT` that is not a number, or in which git cannot list the configured hooks, fails the start with `git_hooks_env_conflict`. Sessions do not inherit the switch: a child or a later `--cwd` session in the same checkout runs its allowed hooks unless it is started with `--no-repo-hooks` too. |
| `pohunek session list` | List sessions, including a `running/recent` subagent count and a `BACKGROUND` column of compact per-kind counts of the latest background snapshot (`a` subagent, `s` shell, `m` monitor, `w` workflow, `t` teammate, `o` every other kind; zero kinds omitted; `-` when no snapshot has been reported, `0` when the latest snapshot lists no task). Example row: `2a 2s 1m`. The `STATE` column shows the one state the client derives from `state` and `runtime.state`: a session whose runtime is `lost` reads `crashed` whether or not the daemon proved the loss, a live session whose runtime is `reconnecting`, `conflict` or `incompatible` shows that runtime state, a live session whose last turn ended on a provider error shows `error` (`agent_error` on the wire, see [public API](public-api.md)), and a runtime state this client does not know shows `unknown`. For each crashed session a footer line `lost <id>: <cause>; <recovery>` follows the table, where the cause is the readable end of the worker (the memory killer and peak, the signal or exit code, the loss of the user service manager, a host restart, or the daemon's reason when it holds no evidence) and the recovery is `recoverable with session resume`, `cannot be recovered (<code>)` or `no native resume`; `session inspect` prints the same `condition` row and `lost:` line. The `ACTIVITY` column reads `blocked/<kind>` (`blocked/permission`, `blocked/question`, `blocked/auth`, `blocked/unspecified`) with the kind of the program's `blocked` status record (`unspecified` when the record names none), and the column widens to fit; `--json` carries the same kind as `blocked_kind`. A failed turn keeps `idle` there (the program is at its prompt), the derived `STATE` reads `error`, and `--json` carries `agent_error` (`class` and `at_ms`). Repeat `--filter state=running` (it tests the logical `state` field, not the derived `STATE` column, so it lists a `crashed` or `reconnecting` row whose `state` is `running`), `--meta-eq key=value`, and `--meta-has key` to combine predicates with AND; `--spawned-by <session-id>` adds the predicate for the sessions that session spawned (the daemon records the spawner from the request origin when a session creates another, see [Sessions](knowledge/concepts/sessions.md); a daemon that predates the predicate refuses it, and a protocol-3 daemon is refused before the request is sent); `--top-level` keeps only the roots (sessions with no `spawned_by`, plus orphans whose spawner is absent from the list) and refuses an older daemon before the request is sent. `--tree` renders the human table as an indented parent-before-child hierarchy, two spaces per depth, with orphans as roots (it needs no advertised capability: the CLI derives the order from the returned view); it conflicts with `--json`, `--quiet`, `--filter`, `--meta-eq`, `--meta-has`, `--spawned-by` and `--top-level`. Each orphan gets one footer line `orphan <id>: spawned by <parent>, which is not listed on this host` (`--tree` only: any filtered list can hide a spawner that is listed on the host). Metadata values split at the first `=` and may be empty; keys are opaque. `-q` prints ids only. The `AGENT` column shows `<agent> (<display_name>)` — the agent name stays the lookup key, the label in parentheses is presentation only — when the profile sets one, else the agent name. A set larger than one control line is listed completely: the command pages with `session.list` `limit`/`cursor`, 200 sessions at a time, and halves the page when the daemon answers `session_list_too_large`. `--all-hosts` queries `local` and every discovered peer in one process, each under `read_deadline_ms`, and prints one entry per host; the command itself succeeds while a host does not answer. `--json` carries the normal envelope with `ok.hosts`, one entry per host: `host_id`, `transport_target`, `ok`, `elapsed_ms`, then `sessions` (the same array a single-host list returns) or `error_code` and `last_error`. Human output prints `host <id> (<n> sessions, <ms> ms)` and the table per host, or the host's error line. It conflicts with `--host`, `--tree` and `--quiet`, and never fails because one host is unreachable. |
| `pohunek session inspect <target>` | Full logical session record: agent state, current/recent subagents, runtime state and generation, cwd, project, branch, worktree, recovery binding. An `attach_ownership` row names the current owner's client label and how many clients are attached (`<none>` when no client is attached or a daemon predates the view); the daemon's `[attach] ownership` policy and the in-attach role changes are described under [Sessions](knowledge/concepts/sessions.md). Adds a `blocked_kind` row (`<none>` unless the agent is blocked on a reported kind), an `agent_error` row with the closed reason class (`credential`, `rate_limit`, `overloaded`, `other`; `<none>` unless the last turn ended on a provider error) and an `agent_error_age` row (how long ago the program reported it), `background_items` (`<none>` without a snapshot, `0` for an empty one) and `background_observed` (age of the snapshot, `<none>` without one), then one line per subagent with its background label and age, and one `background [<kind>]: <status> <program> <label> first seen >= <age>` line per other background item. An absent program or label prints `-`. Labels and programs are escaped for the terminal. A session whose profile sets `display_name` also shows an `agent_display_name` row. |
| `pohunek session stop/resume/rm/rename/input/attach <target>` (run inside a session) | A command run inside a session's process tree reaches only that session's `spawned_by` descendants, plus `session input` to its parent while the parent is not blocked; any other target exits non-zero with `session_right_denied` (`reason=not_descendant`, `parent_blocked`, `unknown_caller` or `unattributed_caller`). `session new` run inside a session records that session as the parent and is limited by the profile's `[rights] spawn_profiles`. `session retention sweep` run inside a session sweeps only its own subtree; a caller the daemon cannot place is refused even with `--dry-run`: a foreign or unattested peer with `unknown_caller`, and a process outside every verified root while a live session has none with `unattributed_caller`. The owner's terminal, a `shell` session no session spawned, a session whose profile sets `[rights] owner_equivalent`, and a process that left the tree keep owner rights. |
| `pohunek plugin ...`, `pohunek integration install/uninstall`, `pohunek project add/rename/rm` (run inside a session) | A session whose profile sets `[rights] spawn_profiles` gets `session_right_denied` (`reason=profile_limited`) for the commands that change the host. `project rm --prune-worktrees` from any session removes only worktrees of that session's own descendants and otherwise removes nothing (`reason=not_descendant`). |
| `pohunek session adopt <child> <new-parent> [--json]` | Give `<child>` the parent `<new-parent>`, so the rights of a session's tree follow the new link. Owner only: run inside a session it exits non-zero with `session_right_denied` (`reason=owner_only`); a loop (`reason=cycle`), a session as its own parent (`reason=self_parent`) or a session inside a running `session rm --with-children` (`reason=tree_removal_in_progress`) is `session_adopt_refused`. Needs a daemon that advertises `session_adopt_supported`. |
| `pohunek attach <target>` | Attach the current terminal; `Ctrl-]` detaches. `--take` claims the session's ownership (input and geometry) even when another client holds it, `--viewer` watches the session without claiming either (the two flags are mutually exclusive), and without either flag the attach asks for the role the host's `[attach] ownership` policy names — `last_wins` by default, so the newest attach owns a session another device left attached. An automatic reconnect after a network drop never takes the role back. `Ctrl-\` opens the session menu (`d` detach, `k` kill, `t` terminate and delete, `n` new session in this worktree, `r` rename, `o` take ownership): its header shows `role: owner` or `role: viewer`, `o` promotes this attached terminal in place without reconnecting, and the claim sends this terminal's size to the PTY at once. A resumed reconnect keeps the terminal (screen and modes) across the streams and replays only the missing output. The attach also emits the attached session's live agent state to its own terminal as OSC 7501 program-status records (Rex and other terminals that implement the protocol render them): `working` → `state=working`, `blocked` with a reported wait → `state=blocked:kind=permission|question|auth` (a blocked without a reported wait sends no `kind`), the first idle → `state=idle`, an idle after a turn → `state=done`, a turn that ended on a provider error → `state=error` while the session carries `agent_error`, a session that exited or was lost for good → `state=error`, and a purposeful detach → `state=clear` (removes the record and every child). Every record carries `app=pohunek` and the runtime id as a `runtime=<worker-instance-id>` pair (a pair the protocol ignores today, kept for terminals and panels that read it); provider subagents are reported as child records `id=sub/<subagent-id>` with a `title` label when the provider names one. The records are client output only: they never enter the attach stream, so they never reach the agent, and they do not touch the worker's probe answers or their order. Records are written only when the client's stdout is a terminal, never into a redirected or piped stdout. Set `attach_program_status=false` in `attach.conf` to turn the emission off; the attach then writes no OSC 7501 record. When the terminal set `OSC7577_TOKEN` in the attach's environment (Program Resume Protocol, OSC 7577), the client also reports itself to the terminal as the resume command right after the stream is up, and sends `clear=1` when `Ctrl-]` detaches; without the token it sends nothing. The detach does not wait for a program that does not read its input: the bytes still queued in the client are dropped and the client prints `[pohunek] detached; <n> bytes of typed input were dropped unsent; input the daemon had not yet passed to the program may be dropped as well`. The client reads up to 1 MiB of typed input ahead while the program does not read, so a `Ctrl-]` typed behind more unread input than that is seen only once the program reads. When stdin ends (piped input), the client closes only its write half and keeps showing output until the daemon closes the stream, which it does once the program's terminal accepted all of the input (written to the terminal, not necessarily read by the program); it does not wait for the program to exit, and output still queued when the stream closes may not be shown. A typed stream failure at that point is reported. If the program never reads, it waits; `Ctrl-C` ends it. If the session ends while the attach is connected — the shell exits, the session is stopped, or it is removed from the attach menu or after the reconnect probe saw it running — the attach ends with exit 0; when that end is only detected because the re-attach after a reconnect probe was refused, the client confirms the end with one inspect and prints `[pohunek] session <id> <state>; attach ended` on stderr, where `<state>` is the confirming inspect's state (`removed` when the session is already gone). If the stream closes and the session is removed before the reconnect probe runs — also when the removal lands during a daemon restart — the attach ends with exit 0 as soon as the probe sees the session gone and prints `[pohunek] session <id> removed; attach ended` on stderr. A daemon that is unreachable, that is shutting down, or a session that is `starting`, is retried until the reconnect window ends. A remote attach also detects a peer that stopped answering without closing the connection: the stream's TCP keepalive (`attach_liveness_interval_seconds` and `attach_liveness_timeout_seconds` in `attach.conf`, defaults 10 s and 30 s; both are whole seconds of at most 32767, the timeout must be at least twice the interval, the pair may not ask for more than 127 keepalive probes, and `0` turns the detection off) fails it after about the timeout, the client prints `[pohunek] attach connection for session <id> stopped responding; reconnecting` on stderr and reconnects inside the same budget as a close; a stream the path resets prints `was reset` instead. The kernel sends no keepalive probe while the client holds typed input the daemon has not acknowledged, so such a stream is reported only when the kernel gives up retransmitting (about fifteen minutes with the default `tcp_retries2`). The classification covers the overlay transport only: a local unix-socket stream that resets or breaks ends the attach with the I/O error it always reported. A reattach that delivered output starts a fresh reconnect window and attempt count, so a second outage later in the same attach is retried on its own budget; at most eight such resets may follow each other, so a path that delivers the repaint and dies at once ends at `giving up` instead of reconnecting forever, while a stream that outlived the liveness timeout (the reconnect window when the detection is off) clears that count and the attach keeps reconnecting for as long as it runs. The outage line appends `; reconnecting` only when the budget grants another attempt. |
| `pohunek session input <target> <text>` | Inject a prompt with agent-correct framing; use `--stdin` for non-argv input. `--until <activity>` (repeatable) and `--timeout <ms>` wait for the agent's reaction in the same call; `--until working` confirms that the agent started on the input (`submitted: true`), by activity or, on a Claude session, by the prompt-submit hook (`prompt_accepted: true`). On a Claude, Codex or Pi session, terminal output seen by the process watcher is not a reaction: the call fails with a `session_input_timeout*` code instead of confirming text that may still sit unsent in the prompt. |
| `pohunek session screen <target>` | Read the current rendered terminal; `--json` preserves runtime identity, watermark, geometry, cursor, visible lines and, when the screen has any, `links`: the `http(s)` URLs in the text and the OSC 8 hyperlinks, each with its `source` and first cell ([Public API](public-api.md#session-observation)); the text output stays the visible lines, and nothing opens a reported URL. A stopped or finished session answers `session_terminal_unavailable`, and so does a running one whose terminal model failed to read the screen for the links (it recovers at the next resize or screen-buffer switch). |
| `pohunek session read <target> [--source <source>] [--lines <n>] [--format <format>] [--json]` | Read a bounded terminal capture; the source defaults to the current visible screen. |
| `pohunek session resize <target> --cols <n> --rows <n> [--json]` | Resize a managed session terminal; prints the size the worker applied. |
| `pohunek session metadata <target> [--set k=v] [--clear k] [--json]` | Merge or clear owner-controlled session metadata (both flags repeat). Setting `pohunek.attention.children=isolate` withholds descendant attention below that parent (any other value is `bad_request`); clearing the key restores roll-up. |
| `pohunek session retention sweep [--dry-run \| --apply] [--limit <n>] [--spawned-by <session-id> \| --session <session-id>] [--json]` | Run one retention sweep now with the stored policy TTLs: `--dry-run` reports the selected sessions, `--apply` removes them with their owned worktrees, never beyond the policy's per-sweep cap. `--spawned-by` sweeps only the direct children of that session (orphans included), `--session` (repeatable) only the named sessions; the two selectors exclude each other, need a daemon that advertises `session_retention_selector_supported`, and are refused with `bad_request` when combined, empty or oversized. |
| `pohunek session detection <target>` | Show which source decided the activity (`state_source`, the OSC 7501 record, the release gate, probe answer and last evidence age) and preview the active detection manifest regions; a stale-record fallback in force prints as `fallback: screen <screen_state> (rule <rule_id>; record <record_state>, <record_age_ms> ms old)`, otherwise `fallback: none`. When the daemon reports an `explain` object (an older daemon omits it, and the output then ends at the previews), an `explain:` block follows the evidence header: `explain: <outcome>` (`rule_matched`, `rule_suppressed`, `no_rule_matched`, `no_manifest`, `detection_disabled`), then `manifest:` (origin, the first 12 hex digits of the digest, rule count), `activity:`, `winner:` (rule id, priority, region, state and the set manifest flags), `suppression:` (reason and rule id), `pending:` (candidate activity and source, `confirmations x/y`, age of the first sighting) and one `rule:` line per manifest rule with its outcome (`won`, `outranked`, `no_match`, `region_absent`, `composer_fact_unknown`, `needs_held_record`, `authority_open`). Rule ids and regions are printed with control characters escaped. `--json` also lists every supported region kind, the `status` object and the `explain` object, which is passed through as the daemon sent it. |
| `pohunek session output <target>` | Read a newest retained tail or continue with `--worker-instance-id` (the session's `worker_instance_id`), `--runtime-generation`, and `--after-offset`; `--wait-ms` performs a bounded wait. A stopped or finished session answers `session_terminal_unavailable`. |
| `pohunek session search <pattern> [--session <target>]... [--max-hits <n>] [--max-hits-per-session <n>] [--timeout-ms <ms>] [--all-hosts] [--json]` | Search the retained output rings of live sessions with a regex ([Public API](public-api.md#session-observation)); without `--session` every live session of the target daemon is searched, with `--session` only the named ones (repeatable, grouped by host). The human output lists one block per session with `offset` and a line excerpt (control characters escaped) and names each host above its blocks (`host <host>:`) whenever the search runs per host; `--json` carries the full result as exactly one JSON document: without `--session` the plain result envelope of the one daemon the search targets, and with `--session` (one target or many, also when every target lives on the same host) or `--all-hosts` one `{hosts: [...]}` envelope with one row per searched daemon, each holding that daemon's own result envelope. The result holds hits with the session id, match `offset` and the containing line's `line_start`/`line_end`, the sessions searched, the ones skipped (`search_unsupported` when a worker predates the method, `runtime_changed` when its runtime was replaced during the scan, `scan_failed`, `deadline_truncated` when the deadline passed before its scan could start; an unknown reason from a newer daemon prints as `unknown`), and the flags `sessions_with_more`, `total_cap_hit` and `deadline_hit` for a bounded result. A session's worker that predates the method is skipped, never fatal. A pattern that does not compile fails with `session_search_pattern_invalid`; a daemon without the method is refused before sending (`session_search_unsupported`). `--all-hosts` searches every reachable daemon without explicit ids; it conflicts with `--session` and with `--host`. |
| `pohunek session wait <target>...` | Wait for the next turn event (`turn_completed`, `turn_error`, `agent_blocked`, `approval_required`, `exited`) of one or more sessions on one host: `--until`, `--after <cursor>`, `--timeout <duration>`; this is the mode with no flags. Any legacy flag (`--state`, `--activity`, the `--after-*` cursors, the runtime identity, `--timeout-ms`) selects a single-target long-poll of up to 8000 ms for explicit predicates. In the legacy mode, a wait the daemon ended for a reason this client does not know exits non-zero with `session_wait_reason_unknown`, because the client cannot tell whether the condition matched. |
| `pohunek session resume <target> [--accept-profile-change] [--no-recovery-note] [--json]` | Relaunch a stopped or lost session from its captured native reference. A session launched from a host profile relaunches only while the profile still has the revision frozen into the session; an edited or legacy profile fails with `agent_profile_changed` and a deleted one with `agent_profile_missing`. An adopted built-in session resumes without the flag when the profile differs from the frozen one only by its `package` and `digest` keys, the pin `plugin profile migrate` writes. `--accept-profile-change` relaunches under the current profile and freezes its revision; the local daemon honors it, a remote host refuses it with `agent_profile_change_local_only`. A resume of a lost runtime proves the previous runtime ended first (job retirement and a marker sweep), so the CLI waits for the daemon's own result instead of the 5 s default and returns as soon as the daemon answers; after 5 s of waiting, human output prints a notice on stderr. The deadline is a bound, not a delay: it is the longest the daemon's validated settings allow, 110 minutes at the maximum 10 minutes per step and about 2 minutes with the installed defaults (30 s job exit, 5 s sweep grace, 10 s worker connect, 45 s worker initialization). A refusal for unreadable-marker processes lists them. If the deadline still elapses, the error is `session_resume_outcome_unknown`, not `request_timeout`: the resume may still complete, so run `session inspect` before retrying. A session with recorded option choices resumes with them; a choice the profile no longer declares fails with `agent_option_choice_missing`, also with `--accept-profile-change`. A resume of a lost runtime writes the crash-recovery note into the relaunched agent's prompt (see [public API](public-api.md#the-crash-recovery-note)); `--no-recovery-note` turns it off for this call whatever the host configuration and the session's profile ask for. The command never waits for the note: the answer prints its state while the daemon settles the delivery afterwards. |
| `pohunek session lost [--json] [--host <host>]` | List the sessions the host lost, grouped by loss group. Each group line gives the member count, the UTC clock time of the group's first detected loss, the cause tally (the `exit.cause`, else the `loss_cause`, else the `loss_reason`), the group id and the number of members `session recover` would bring back. The command asks for the preflight, so that count is the one a recovery acts on. Lost sessions without a recorded group (a loss recorded before groups existed) follow as `ungrouped`. Needs a daemon that advertises `session_loss_groups_supported`; an older daemon is refused before anything is sent (`daemon/session_loss_groups_unsupported`). `--json` prints the normal envelope with `ok.groups`, `ok.ungrouped` and `ok.members`. |
| `pohunek session recover (--group <GROUP-ID> \| --latest \| --since <RFC3339> \| <target>...) [--dry-run] [--accept-profile-change] [--no-recovery-note] [--json] [--host <host>]` | Recover lost sessions in place, through `session resume`, one at a time in detection order. Exactly one selector is required: `--group` names a group from `session lost`, `--latest` picks the group whose latest member was detected last (`bad_request` when no lost session has a group), `--since` selects every lost session detected at or after the RFC 3339 time, and positional targets select sessions by id or name (a target that is not lost is reported as `skipped` with reason `session_not_lost`). Each member the preflight reports as `would_recover` is resumed under its own id with a new worker generation; a member reported `not_recoverable` is listed with its reason and, when there is one, a `relaunch` hint (start a new session with the same agent and working directory through `session new`, which creates a new id; nothing is launched for it). `--dry-run` prints the same plan and resumes nothing. `--accept-profile-change` also resumes a member the preflight refused only with `agent_profile_changed`, with the same rule as `session resume`: the local daemon honors it and a remote host refuses it. The command exits non-zero when an attempted member is refused or its outcome is unknown (`session_resume_outcome_unknown`: the resume may still complete, so run `session inspect` before retrying); a `not_recoverable` member is reported, not a failure. Recovery never stops early, and it runs one member at a time on purpose (a host that just ran out of memory is not asked to relaunch many agents at once); each member's crash-recovery note settles (at most 60 s) before the next member is resumed, so notes never stack. `--no-recovery-note` turns the note off for every member; without it the note of each recovered member is delivered as its host configuration and profile ask (see [public API](public-api.md#the-crash-recovery-note)). `--json` prints the usual envelope with `ok.groups` and `ok.members`, one `{session_id, outcome, reason?, error?, session?, relaunch?, name?}` per member, where `outcome` is `recovered`, `refused`, `skipped`, `outcome_unknown`, `would_recover` (dry run) or `not_recoverable`. |
| `pohunek sandbox status [--json]` | Report whether this computer can run sandboxed sessions (`ready`, `not_set_up`, `unavailable`, or `off`), and otherwise what is missing and the one step that fixes it. Exits 0 only when `ready`. |
| `pohunek sandbox setup [--json]` | Download the sandbox files named by the daemon, verify them against the daemon's pins, and check this computer once. Exits 0 only when `ready`. |
| `pohunek sandbox take <target> [--branch <name>] [--uncommitted] [--accept-auto-run-files] [--expect <commit:snapshot:branch_at>] [--json]` | Create or fast-forward a branch of the session's repository with what came out of its sandbox; the only step that writes there. Default branch: the session's own. `--uncommitted` adds the uncommitted and untracked files as one commit. Files that tools run by themselves (`.pohunek/`; agent settings, hooks and instructions such as `.claude/`, `.codex/`, `.agents/`, `AGENTS.md`, `CLAUDE.md`, `.mcp.json`, `opencode.json`, `opencode.jsonc`, `AGENTS.override.md`; `.envrc`; editor and container settings such as `.vscode/`, `.idea/`, `.zed/`, `.devcontainer`; hook managers; CI files; `.gitattributes`, `.gitmodules`; commit pointers, links leaving the tree or holding a NUL, and whatever a link of a listed name leads to, with the links at or below it) are listed and need `--accept-auto-run-files`; a terminal asks about both once. A file that ran by itself on the branch already, with the same content and mode, is not asked about again. A changed link which tools follow out of the repository or into or through a submodule, or which cannot be followed, and a changed submodule of a listed name, are asked about at every take all the same, and the answer says that what lies behind them was not examined. Past a bound on links every changed file is listed and a note says so. A list names at most 200 files and says how many more there are; a name too long for the answer is shown shortened in its middle. A branch that is checked out, or has commits the work does not build on, is refused: give another with `--branch`. A branch standing at the exact snapshot of an earlier `--uncommitted` take is replaced without a flag when the commit taken then is an ancestor of the new tip and nothing holds the branch (no worktree, rebase, bisect, or `--update-refs`). A refusal for unaccepted files prints a command with `--expect`, which takes only if the work and the branch are still what was refused; the files taken are listed. An export that did not come out, with no earlier work, is `sandbox_import_refused`. |
| `pohunek sandbox login add <name> (--api-key --origin <url> \| --gateway <url> \| --claude-subscription \| --openai-plan \| --from-package <runtime>) [--protocol <protocol>] [--model <model>] [--path <METHOD /path>] [--auth <bearer\|x-api-key\|none>] [--no-key] [--replace] [--key-stdin] [--expect <digest>] [--json]` | Register the credential a sandboxed session uses to reach a model provider. Exactly one source is named: `--api-key` with `--origin` for a key of a provider, `--gateway` for a gateway, `--claude-subscription` for the Claude subscription of the owner, `--openai-plan` for the `ChatGPT` plan of the owner, or `--from-package <runtime>` to propose an API-key login from that installed runtime package's `[[sandbox.proposal]]` entry (merging its paths ahead of any `--path` flags; conflicts with `--origin`, `--protocol`, `--no-key`, and `--accept-claude-terms-risk`). The `--openai-plan` source is refused by the daemon (`sandbox_login_refused`) and names `--api-key` and `--gateway` instead. The credential is never an argument: `--key` and `--secret` are a usage error and their value is never echoed; the key is read from stdin with `--key-stdin` or typed at a terminal that does not echo it. A login is confirmed in two steps: the first call proposes it and names the digest of the proposal, the second names that digest with `--expect` and carries the key. A terminal asks between the two, `--json` prints the proposal. `--claude-subscription` asks for the typed acceptance of its terms (`I accept`), or takes `--accept-claude-terms-risk`. `--no-key` stores a gateway login that sends no credential, `--replace` replaces a login of the same name, `--protocol` names the protocol of the provider (`openai-responses`, `openai-chat`, `anthropic` or `gemini`; `openai-responses` by default and `anthropic` for `--claude-subscription`, which accepts no other), `--model` a model the login may use (repeatable), `--path` an extra route it may reach (repeatable) and `--auth` how the credential is sent. The local daemon only. |
| `pohunek sandbox login list [--json]` | Name the logins the local daemon holds, sorted by name, one line each: name, source, protocol, origin, models when set and the created time; the last-used time appears only when recorded, and this release records no use. The owner of the daemon only. |
| `pohunek sandbox login rm <name> [--json]` | Remove a login by name. The owner of the daemon only. |
| `pohunek sandbox logout <name> [--json]` | Alias of `pohunek sandbox login rm`. The owner of the daemon only. |
| `pohunek session diff <target> [--base <ref>]` | Unified diff of the session's worktree vs its base. For a sandboxed session, of what came out of the sandbox vs the commit it started from, in two labelled parts, the commits and the uncommitted changes; files that tools run by themselves come first, a terminal is shown control characters written out (a pipe and `--json` get them as they are), and what the diff leaves out is said on stderr, after the diff. |
| `pohunek session rename / stop / rm` | Rename, stop, or evict a session. `rm --discard-work` deletes work of a sandboxed session that was not taken out (conflicts with `--with-children`). `stop` waits for the daemon's own result (up to 90 minutes) instead of the 5 s default and `rm` likewise (up to 110 minutes: the stop budget plus the worktree hooks at their 5 minute timeout); after 5 s of waiting, human output prints a notice on stderr, never with `--json`. A deadline that elapses is `session_stop_outcome_unknown` (run `session inspect`; repeating a stop is harmless) or `session_remove_outcome_unknown` (run `session list` before retrying). A worker that stops answering a removal's stop ends the removal with `worker_operation_failed` after the daemon's own bound, while a stop ends such a worker through the service manager; a stop or removal refused with `session_runtime_reconnecting` is retried. Once a stop or an exit is committed, the daemon acknowledges the worker, which exits, and retires the generation's supervisor job; the stopped session keeps no process. A stop the worker refuses leaves the session running and monitored, with the stop intent still pending. A worker that has stopped the session's processes but not yet committed its terminal outcome within its 10 s wait refuses the stop as retryable; the daemon sends the stop once more and waits up to another 10 s for that commit, so a `stop` or `rm` right after a session ends returns its result. A commit still pending after both waits fails the call with `worker_operation_failed`, and the pending stop intent decides the outcome once the commit lands. A stop whose worker ended the session but whose terminal commit fails (a store outage) returns that error the same way: the session stays monitored with the stop intent pending, and the daemon commits `stopped` as soon as the store accepts the write. `stop` and `rm` refuse locally with `session_runtime_state_unknown`, before sending a request, when the daemon reports a runtime state this client does not know. |
| `pohunek session rm <target> --with-children` | Remove a session together with its descendants, deepest first (the `session.remove_tree` cascade): every descendant goes through the normal `session rm` safety with one exception (a live descendant is kept and never stopped; only the named root is stopped first), a kept or refused node keeps its ancestors, and a child added mid-cascade is kept. The human output prints one line per walked node with its outcome and reason plus the `removed/kept/refused` counts; the command exits non-zero unless the root is removed. |
| `pohunek session rm <target> --accept-unconfirmed-cleanup` | Evict a session that `rm` refused with `runtime_supervision_ambiguous` only because same-user processes with unreadable environments may belong to its runtime (the refusal lists them). On macOS 27 the kernel withholds the environment of Apple platform binaries; the sweep reaps those the lost worker created (a `/bin/zsh` session root and its helpers) without this flag when the worker journaled its creation number in the current boot, and dismisses those created before the worker. When the worker also journaled its kernel coalitions (`worker_coalitions`, same boot), it dismisses every hidden process the kernel puts in other coalitions than the worker's, such as a launchd job, helper or another session's agent started after the worker. An orphan that re-executed after its creator died and a process whose creator exited after the worker started remain candidates once they have outlived the sweep grace (`sweep.grace_ms`, during which the sweep keeps re-reading the table for a process that is only passing; one removal waits at most one grace in total across all its runtimes, and on Linux a candidate that has already run longer than the grace and whose environment stays permission-denied is not waited for, while one whose environment reads as unobservable, such as a process replacing its executable, is waited for the whole grace; a removal left pending by such candidates is retried without rescanning until one of them exits), so the flag may still be needed after a lost runtime (not when the host has rebooted since the worker started and the journal proves it: the worker journaled `boot_session_id`, or, on Linux, a `boot_identity` that is a boot UUID from before that field existed; nothing of its runtime remains, the sweep is complete without scanning and no flag is needed. On macOS a journal from before `boot_session_id` carries only the clock-shiftable `kern.boottime`, proves nothing and needs this flag); the refusal lists each by pid and command name for you to judge. On Linux the sweep dismisses, without this flag, every hidden process that lives outside the `user@<uid>.service` cgroup subtree of the worker's journaled `worker_control_group` (same boot), such as a Docker scope or a logind session scope, and every hidden process inside it that is outside the sessions slice holding the worker (an `app-*.scope`, a `systemd-run --user --scope` unit, another user service) or in the worker unit of another session; a hidden process in the worker's own unit, in another generation of its session, or beside the unit under the sessions slice (tmux's `tmux-spawn-*.scope`) remains a candidate. The same holds for every hidden process when the worker journaled no creation number or coalitions (and, on Linux, no control group), which is a worker started by the previous release. Those candidates are never signalled and, if one carries the runtime marker, keep running unsupervised after the worktree, logs, and record are deleted. The consent covers one call, is never automatic, and without it the removal stays refused; the consent never signals a process, it only lets the record go although those processes cannot be inspected. A removal accepts at most 1024 such processes (every accepted process is logged, one `warn` line each, and a macOS host can hold several hundred hidden ones) and is refused with a count of at least the candidates found above that; the result lists the first 64 accepted processes and `accepted_unconfirmed_total` is the full count; inspect and end the listed processes, then retry, as the safe path. The result lists the first 64 accepted processes; a daemon without the method answers `method_not_found`. The flag also removes a `conflict` session whose record names no worker generation (`session rm` otherwise fails with `session_runtime_conflict`): the identity proof is skipped, no job is retired, the session's runtimes (the record's and every one its journals name) are swept by ownership marker, and the output says `identity proof skipped`. It is refused, keeping everything, while a worker still answers on the session's slot or a journaled worker still runs. A `conflict` that names a generation, such as `resume_binding_shape_mismatch` with a recorded worker, is removed by `session rm` alone after the daemon proves its identity. |
| `pohunek project set <id\|label> --sandbox required\|off` | Require a sandbox for every session of a project, or stop requiring one by this setting; see [Projects that require a sandbox](#projects-that-require-a-sandbox). Owner only. `required` is refused by a daemon that runs no sandbox. |
| `pohunek project add / list / show / rename / rm` | Manage git-repo-aware project records. `project list` lists a set larger than one control line completely: it pages with `project.list` `limit`/`cursor`, 200 projects at a time, and halves the page when the daemon answers `project_list_too_large`. |
| `pohunek project hooks <PROJECT> [--checkout DIR \| --commit REV] [--yes] [--json]` | Show every hook script of a project's repository with its state (`new`, `changed`, `allowed`, `declined`, `unusable`, `checkout_only`) and text (control characters escaped; a `checkout_only` script, which git rewrites on checkout, has none). In a terminal outside pohunek sessions it asks once: `y` allows all shown, `n` turns them off, Ctrl-C keeps the answers. Without a terminal it only shows; `--yes` allows. `--checkout` reads another checkout, plus the main checkout's `pre-create` and `post-remove`; a create reads those two from its `--repo`, so pass a linked worktree used as `--repo` here. `--commit` reads a revision, as a required `post-create` refusal names it. A script larger than 64 KiB, holding a NUL byte or starting with `-` or `+` never runs. `post-create` does not run for worktrees that already exist. Local daemon only. |
| `pohunek project actions / action / prompt` | Resolve per-project launch recipes and prompt templates. `project actions` answers `project_actions_too_large` when a project resolves more than 3200 actions (the daemon's hard count bound) or the reply would exceed one control line; a config name (action, template, prompt, agent, profile, …) over 128 bytes is refused with `invalid_name`, never echoed. |
| `pohunek project candidates [--sources pohunek,history] [--json]` | Propose repositories without registering anything: the default source lists the repositories of the host's pohunek sessions (worktrees collapse onto their repository); `--sources history` reads the agent CLI history (instead of the session source; `--sources pohunek,history` reads both) the installed runtime packages declare, and is the consent to do so (it is served on the local control socket only, so `--host` of another host refuses it). Only the working directory and modification time of each history file are read; a path outside the user's home, missing, in a temporary directory or outside a git repository is counted in `dropped`, never named. Reached bounds are reported in `limits_reached`, not as an error. See the privacy contract in `docs/public-api.md`. |
| `pohunek host discover / list / inspect` | Find peers of the configured overlay running daemons (standalone cache; `--refresh`) and query live capabilities. A daemon-side `host.discover` reply above 1500 peer records or one control line answers `host_discover_too_large`; over-cap peer fields are omitted and named in the record's `reason` (`identity_too_large`, `daemon_version_too_large`), and the local record's `reason` is a probe code (`local_probe_timeout`, `local_probe_failed`, `local_daemon_error`). |
| `pohunek host governance inspect <host>` | Read the safe stable host identity and local governance state; `--json` preserves explicit absence and canonical revisions. It does not mutate enrollment or ownership. |
| `pohunek host command run <host> <package> <command> [--timeout-ms <MS>] [--max-output-bytes <N>] [--json]` | Run one command an installed package declared (see [Runtime Packages](knowledge/guides/runtime-packages.md#calling-a-command)) on a named host, `local` or an overlay peer, once. The program and its arguments are fixed by the descriptor the owner consented to at install: the CLI has no argument, environment, working-directory or stdin option, and clap refuses anything after the command name. Success prints the program's stdout byte for byte and exits 0; `--json` prints the full reply (`package`, `command`, `digest`, `output`, `duration_ms`). `--timeout-ms` and `--max-output-bytes` (at least 1) lower the daemon's ceilings of 60000 ms and 128 KiB; a larger value is lowered to the ceiling. An error prints its fixed text and hint on stderr (nothing on stdout), or the typed error with `--json`, and exits with the status of its class: `40` `command_unsupported` (the daemon predates the method), `41` `command_package_not_installed`, `42` `command_not_selected`, `43` `command_package_disabled`, `44` `command_not_declared`, `45` `command_not_exposed` (a `local` command called over the overlay), `46` `command_busy`, `47` `command_failed` (the program's own status or signal is in `err.details.process_exit` and on stderr, never in the exit status), `48` `command_timed_out`, `49` `command_output_too_large`, `50` `command_output_not_utf8`, `51` `command_unavailable`, `52` any other `command_*` code (a newer daemon's error this CLI does not know; read `err.code` under `--json`). Any other failure (unreachable host, transport error) exits 1 and a usage error 2. |
| `pohunek completions <bash\|zsh\|fish>` | Print static shell completion; add `--dynamic` for bounded host/session and package candidates. |
| `pohunek notifications list / watch` | Inspect or stream the attention inbox (`agent_blocked`, `approval_required`); `--all-hosts` fans out. The daemon's memory-pressure records are `system` records (`memory_pressure:warning` / `memory_pressure:critical`) that only the daemon creates; see [Memory-pressure records](public-api.md#memory-pressure-records). A turn end is not a notification: use `pohunek session wait`. |
| `pohunek integration install [--skill]` | Install Codex/Claude hooks into the runtime's own config home, one host profile's home (`--profile NAME`) or every distinct home (`--all-profiles`), or install a selected Hermes profile's managed plugin from the installed Hermes package with explicit access mode and host allowlist. `--skill` also writes the bundled agent skill (`pohunek agent-skill`) to `<skills dir>/pohunek/SKILL.md` with an ownership marker `.pohunek-managed` (modes 0600 and 0700), so the user's own Claude or Codex can drive Pohunek outside Pohunek sessions; without it nothing skill-related is written. The skills directory comes from the runtime package's `[agent_skill]`: `skills` in the config home for Claude, `~/.agents/skills` for Codex, which every Codex home and profile of the user shares (so `--all-profiles` writes it once). A skill that Pohunek did not install (`integration_agent_skill_foreign`), one edited since (`integration_agent_skill_modified`) and one behind a link or a group- or world-writable directory (`integration_agent_skill_unsafe`) is left as found, reported in that home's `skill` entry, and makes the command exit non-zero while the hooks are still installed. A named runtime that declares no skill location, or that has no daemon-managed hook integration (`integration_agent_skill_unsupported`, including `--agent hermes`), refuses the request before anything is written. A daemon that predates `--skill` is sent nothing (`integration_agent_skill_daemon_unsupported`). |
| `pohunek integration status` | Inspect daemon-managed Codex/Claude hooks on the effective `--host` (`--profile` and `--all-profiles` select profile config homes and are local-only), or one explicitly selected local Hermes target. Each home also reports its agent `skill`: `absent`, `current`, `stale` (another Pohunek version wrote it), `modified` (edited since), `foreign` (not installed by Pohunek), `unsafe` or `unsupported`, with its path, the installed and expected sha256 and whether every home shares it. The skill never changes the hook `state` or `recovery`. |
| `pohunek integration doctor / uninstall` | Diagnose or remove daemon-managed Codex/Claude hooks (`doctor` follows `--host`; `uninstall` targets the local daemon; both accept `--profile NAME` and `--all-profiles`, local-only), or, with `--agent hermes`, one explicitly selected local Hermes plugin target. |
| `pohunek integration uninstall --agent <agent>` | `uninstall` also removes the agent skill when its marker proves Pohunek installed it, and leaves any other file alone (`left_foreign`); `--skill` removes only the skill and keeps the hooks. A skill in a location every home shares (Codex) is kept by a `--profile` removal (`kept_shared`) and removed by the bare runtime or `--all-profiles`. To reset an edited skill, run `uninstall --skill` and then `install --skill`. |
| `pohunek integration update --agent hermes` | Atomically refresh one explicitly selected local Hermes plugin target. |
| `pohunek integration update --agent <agent> --skill` | Re-install for the selected home (`--profile`, `--all-profiles`): it installs or refreshes that home's hooks as `integration install` does and brings the agent skill to the current text, creating it when absent; a marked skill of another version is replaced, a modified or foreign one is left alone and reported. Without `--skill` the command stays Hermes-only. |
| `pohunek setup [--yes \| --dry-run] [--hooks <none\|all\|agent[:profile],...>] [--index-url <url>] [--json]` | The one host setup: installs the service from this release, applies the official runtime packages, profile pins and hooks for the runtimes this host has, installs the assistant package `pohunek.context.assistant` that matches this release, and writes the missing config files. It previews every change and asks once; `--yes` applies without asking, and without a terminal or with `--json` it needs `--yes`. `--dry-run` prints the plan and changes nothing. `--hooks` limits the hooks to none or to the listed agent homes (default `all`). It never upgrades an installed service. |
| `pohunek setup config [--force] [--json]` | Install the default `attach.conf` and prompt templates; existing files are kept unless `--force`. |
| `pohunek setup completions <bash\|zsh\|fish>` | Install completion in the shell's conventional user directory; add `--dynamic` to opt in to runtime candidates. |
| `pohunek assistant project / update [request…]` | Steer the assistant toward project configuration or toward reconciling an update; the flags are those of `pohunek assistant`. |
| `pohunek assistant [intent] [request…]` | Launch the self-help assistant with the knowledge bundle of the assistant context package (`pohunek.context.assistant`, installed by digest; when the daemon reports it missing the CLI installs the version the signed plugin index lists through daemon verification and retries once, or names `pohunek assistant setup` when it cannot) + launch snapshot (launch metadata only); `--from-remote` and `--reset-diverged` start its worktree from `origin/<branch>` as for `session new`; `--request-stdin` reads the request from stdin, `--request-timeout-ms`, `--request-id` and `--meta k=v` as on `session new`. A local launch without `--project` or `--repo` starts its session with `cwd` `<data-dir>/assistant`, which the launcher creates at mode 0700 when missing (an existing path that is not a user-owned directory, or is group- or world-writable, is refused with `assistant_workdir_unusable` before any daemon is started or dialed; the launcher never chmods or replaces it). |
| `pohunek agent-skill` | Print the complete bundled agent skill; `--json` wraps the skill text and its `content_sha256` in the process envelope. Fully local — `--host` is accepted and ignored. |
| `pohunek prompt render / link` | Render provider prompt templates and work-item link metadata (called by external launchers). |
| `pohunek bridge` | Forward this process's standard streams to the owner-only daemon socket of the machine it runs on. It is the remote half of an SSH host — the CLI runs `ssh -o BatchMode=yes <host> pohunek bridge` — so the daemon sees an ordinary local owner connection. Purely local: a remote `--host` is refused with `local_only_command`. Nothing is parsed or rewritten: one byte pipe carries the control protocol and an attach stream alike, and a missing or refused socket fails with the existing `daemon_unreachable`. |

`--preflight-budget <SECONDS>` (1 to 300, default 20) sets the probe and reference-check budget of this release's upgrade preflight only. A rollback judges with the previous release's daemon, which does not take the flag, so the rollback's preflight always uses the default budget.

### Moving a session between hosts

A session can move to another of your hosts with its conversation, branch and
uncommitted work. The two hosts are set up once: run `pohunek session move <host>`
and follow what it prints (it asks to allow the repository here and names the
`pohunek move allow-from` command to run on `<host>`). A daemon that predates
moves answers `session_move_unsupported`. A session that runs in a sandbox stays on its
host, and a project that requires a sandbox takes no moved session.

| Command | What it does |
|---|---|
| `pohunek session move <host> [<session>] [--all] [--dry-run] [--end-background] [--no-wait] [--wait-limit <duration>] [--json] [--cancel]` | Moves a session to `<host>`, named as `pohunek host list` names it. Without `<session>` it is the session the command runs inside, else the one whose worktree holds the current directory; none or several is a refusal that lists them. Every question comes first, and only to a person at a terminal: whether sessions of the repository may move there, when this host does not allow it yet, and whether work the agent left running may end. Then it waits for what passes by itself: a `<host>` that does not accept this host yet (the command to run there is printed), and a working agent, until the end of its turn. Ctrl-C while it waits changes nothing. Without a terminal and with `--json` it asks nothing, waits for the agent at most 30 minutes or `--wait-limit`, and a missing folder trust on the target blocks the move; `--no-wait` refuses a working agent. After the move started, Ctrl-C stops the watching, not the move. A refusal says what to do next and changes nothing. A session that runs it for itself is asked nothing and gets its answer at once: the move follows its turn, after the owner's approval unless the host is allowed with `--session-may-move allow`. The owner approves by running the same command for that session, which names the background work the move would end; `--no-wait` with a working agent approves nothing, and when `--wait-limit` or the 30 minutes pass the request stays approved and the result is `still_waiting`. `--cancel` withdraws a move that has not started. `--json` prints one result with `outcome` (`moved`, `planned`, `refused`, `stayed`, `unknown`, `interrupted`, `start_failed`, `lost`, `requested`, `cancelled`, `still_waiting`). `--all` moves every running session of this host, one result each; stopped sessions stay and are counted. The result also carries `commands`, each next step as `command`, a stable `effect` (`move`, `move_ending_background`, `move_waiting_longer`, `approve_move`, `cancel_request`, `resume`, `inspect`, `open`, `allow_target`, `allow_source`; the notes about moved sessions and `take-over` also give `keep_this_copy`, `keep_other_copy`, `delete_newer_work` (the one that destroys work), `dismiss_note`, `plan_take_over`, `take_over`, `move_here`, `allow_prepare`) and a `description`. A command names its host with `--host` when that is not this machine and quotes its arguments for a shell. A command that a host takes only from itself (`take-back`, `take-over`, `move allow-to`, `move allow-from`) is printed without `--host` and carries the host to run it on in `host`; the text reads `on <host>, run: <command>`. `pohunek attach` takes the name of a moved session as well as its id. |
| `pohunek session rm <target> --yes` | The daemon refuses to remove a moved session whose copy here alone holds newer work (`session_remove_newer_work`). At a terminal the command asks, default no; `--yes` answers it, and without a terminal and with `--json` the flag is needed. |
| `pohunek session keep <target>` | Stops showing that another host has newer work of this session. Nothing is deleted on either host; newer work brought again shows it again. |
| `pohunek session inspect <target>` | For a session that is sent ahead, `prepared` says how old the state the other host holds is, and `prepared_credentials` names the untracked files among it that look like credentials. |
| `pohunek session list --moved` | One entry for every session another host has a part in, with the commands for what is open. |
| `pohunek session take-over [<session>] [--yes] [--json]` | Starts a session here from what its host sent ahead, while that host does not answer. The daemon takes this from its own machine only: with a `--host` reached over an overlay it is refused. Without `<session>` the only one that can be started is meant, and several are listed. The question says how old that state is; anything done there later is not included and stays on that host. A host that answers is offered a move instead, which brings everything. `--json` prints one result with `outcome` (`listed`, `confirm_needed`, `taken_over`, `conflict`, `refused`). |
| `pohunek session take-back <session> [--yes]` | Owns a moved session on this host again when the other host is gone. The daemon takes this from its own machine only: with a `--host` reached over an overlay it is refused, and the command to run on that host is printed. A copy there may keep running until that host is reached, and work done there is not included. |
| `pohunek move allow-to <host> [--project <repository>]... [--session-may-move ask\|allow]` | Lets sessions of a repository, or of the one in this directory, move to `<host>`. Repositories already allowed stay. An entry recorded for the same daemon or the same overlay peer under another identity, as after a reinstall, is replaced, and what it allowed is named and not carried over. |
| `pohunek move allow-to <host> --prepare` / `--no-prepare` | Also sends the sessions of the repository to `<host>` after each finished turn, so that they can be taken over there while this host is off; or stops doing so. |
| `pohunek move allow-from <host>` | Accepts sessions `<host>` moves here. Run it on the target once; it replaces an earlier entry of the same host. |

The uncommitted files of a moved session stay where they were: the worktree on
the old host is not touched, and `pohunek session inspect <id>` there shows it
as `cwd`. They travel with the move as well, so the copy on the target has them.
The conversation put away on the old host is removed after `[move]
max_age_days`, whatever the worktree holds. A terminal attached to a session
that moves follows it.

### Working across hosts

```bash
pohunek host discover                          # which overlay peers run a daemon?
pohunek host inspect buildbox --json           # agents/worktree capabilities, live

pohunek session new --host buildbox --project myapp --agent codex \
  --branch feat/parser --input "Fix the parser fuzz failures."

pohunek session list --host buildbox
pohunek attach buildbox/s-01J00000000000000000000000 # raw PTY over the mesh

pohunek notifications watch --all-hosts        # one triage stream for every machine
```

Remote session starts ask for confirmation (skip with `--yes`); project
references resolve on the *target* host.

#### Overlay configuration

A host works over one overlay provider, or over NetBird and Tailscale together.
Without configuration that is NetBird on TCP port 18722. An owner-private
`~/.config/pohunek/overlays.toml` (`$XDG_CONFIG_HOME/pohunek/overlays.toml`)
names the providers and the port; both the CLI and the daemon read it:

```toml
providers = ["netbird"]   # "netbird", "tailscale" or both, each once: ["netbird", "tailscale"]
port = 18722              # optional, 1..=65535
```

When nothing exists at that path the defaults apply and the directory is not
inspected. When anything exists there, every component of the directory path
must be a real directory (no symlink) owned by you or root and not writable by
other accounts, and the file must be a regular file owned by you with mode `0600`. A problem with the
file or the directory is `overlay_configuration_invalid`; the CLI and the daemon
refuse to continue, and the message names the file, never a value in it. The
daemon reads the file at start: restart it after a change. `POHUNEK_REMOTE_PORT`
overrides `port` for the process that sees it; a service-started daemon does
not, so put a port that both sides must use in the file. Upgrade every
client and restart every daemon before you set `port`: a daemon or client of an
earlier release (another host's CLI, a Rust client pinned to an earlier tag)
ignores the file and keeps the environment value or 18722. See
[Remote hosts](knowledge/guides/remote-hosts.md) and, for `providers = ["tailscale"]`, the
[Tailscale guide](knowledge/guides/tailscale.md). The only filesystem path the CLI
sends is an explicit absolute `session new --cwd`, which the target host
resolves on its own filesystem.

The human `host inspect` table adds `config_home_id=...` to every runtime that
declares a config home. Entries that show the same value launch against the same
config directory (one account); the value is an opaque keyed digest and never a
path. A labelled profile entry also shows `display_name=...` and `audience=...`
whenever the profile file sets the key (an absent `audience` means `owner`).
The `host_hooks:` line names the events the host-global hook layer has a script
for (`none` when it has none), and `--json` carries the same as `host_hooks`, one
boolean per event; neither names a path. A client that refuses a pull-request
head checkout while a host `post-create` would run in it reads that field.

#### SSH hosts

A machine the owner already reaches with `ssh` needs no overlay. An entry in the
owner-private `~/.config/pohunek/hosts.toml`
(`$XDG_CONFIG_HOME/pohunek/hosts.toml`) names the transport of a host:

```toml
[[host]]
name = "box"                 # typed after --host, never "local"
transport = "ssh"
ssh_host = "box.example.net" # the ssh destination
ssh_user = "owner"           # optional; becomes owner@box.example.net
ssh_port = 2222              # optional; passed as -p
options = ["IdentitiesOnly=yes"]  # optional; see the admitted list below
```

```toml
[[host]]
name = "mesh-box"
transport = "overlay"       # explicit, and the same as an unconfigured name
```

An SSH host is reached by running the `ssh` client with one fixed command line:

```text
ssh -T -o BatchMode=yes -o StrictHostKeyChecking=yes -o ConnectTimeout=<s> \
    [-p <port>] [-o <Key=Value>...] <destination> pohunek bridge
```

`pohunek bridge` on the other machine forwards its standard streams to that
machine's owner-only daemon socket, so the remote daemon sees a local owner
connection: no wire verb, no new authentication mode and no TCP listener are
involved. No listener is opened for an SSH host, and overlay discovery never
reports it (`host discover`/`host list` list overlay peers only). An
`--all-hosts` fan-out does include every host configured as SSH, because it is
explicit configuration rather than a discovered peer.

The two decisive keys are fixed and this file cannot change them.
`BatchMode=yes` and `StrictHostKeyChecking=yes` are always sent first, OpenSSH
keeps the first value it is given, and a command-line value wins over
`~/.ssh/config`, so neither key can be switched off by `hosts.toml` or by your own
config. That pinning covers those two keys and nothing more: `ssh` still reads
the rest of your `~/.ssh/config` for this destination, and a trust key set there
— `KnownHostsCommand`, `UserKnownHostsFile`, `GlobalKnownHostsFile`,
`HostKeyAlias`, `RevokedHostKeys`, `HostKeyAlgorithms`, `ProxyCommand`,
`ProxyJump` — is honoured, and can change which key
`StrictHostKeyChecking=yes` accepts or where it looks it up. This client does not
read, police or override that file; whoever sets such a key there has decided
what that `ssh` trusts.

The `options` list is an allowlist, not a denylist: only keys that cannot
influence **which host key the `ssh` client trusts** are admitted, because every
OpenSSH release may add a key that changes trust and a list of forbidden names
would admit it by default. Admitted, each for the reason beside it:

| Option | Why it is safe |
|---|---|
| `ConnectionAttempts` | how often a connect is retried, inside the connect budget |
| `ServerAliveInterval` | how often a silent server is probed |
| `ServerAliveCountMax` | how many silent probes are tolerated |
| `TCPKeepAlive` | whether the socket keeps itself alive |
| `IdentityFile` | which private key the client offers, never the host's key |
| `IdentitiesOnly` | whether only the named identities are offered |
| `CertificateFile` | which certificate the client presents |

The same list is `pohunek_client::ADMITTED_OPTION_KEYS`. Any other key, including
`StrictHostKeyChecking`, `BatchMode`, `UserKnownHostsFile`,
`GlobalKnownHostsFile`, `KnownHostsCommand`, `HostKeyAlias`, `RevokedHostKeys`,
`VerifyHostKeyDNS`, `CheckHostIP`, `UpdateHostKeys`, `HostKeyAlgorithms`,
`ProxyCommand` and `ProxyJump`, is refused when the file is read with
`ssh_option_not_allowed`, which names the key (never a value from the file) and
points at this list. There is no opt-in that admits it.

`ConnectTimeout` is refused for a different reason and with the same error. The
transport derives it from the caller's own connect budget and always sends it
first, so an entry's value would load and then be silently ignored, and a connect
budget longer than the caller's deadline is not something an entry may ask for.
A key the transport emits itself therefore never counts as admitted.

An owner who needs one of those keys cannot pass it through `hosts.toml`. `ssh`
may still apply one that your own config sets for that destination, and this
client neither honours nor checks that choice: `ssh` applies it, so
`StrictHostKeyChecking=yes` verifies against whatever key source your config
points at. That is your decision, not a policy this transport can enforce. To
reach a host this account does not know yet, add its key to the file `ssh`
actually reads for it — by default `~/.ssh/known_hosts` — after verifying the
fingerprint out of band, for example with
`ssh-keyscan -p <port> <destination> >> ~/.ssh/known_hosts`. This client never
trusts a key on the owner's behalf and never writes to `known_hosts`.

The file follows the `overlays.toml` rules: absent means no configured host and
nothing is inspected; when anything exists there, the directory path holds no
symlink and is owned by you and not writable by other accounts, and the file is
a regular file owned by you with mode `0600`, UTF-8, at most 64 KiB, with no
unknown key. A problem is `host_configuration_invalid` and names the file and at
most a line number. A local command never reads it, so a broken or absent file
cannot break a local operation, and a host name configured as SSH never
consults the overlay, so a broken overlay cannot break it either. A missing or
unstartable `ssh` client is `ssh_unavailable`.

```bash
pohunek --host box session list
pohunek --host box session new --agent shell --project demo --yes
pohunek --host box attach s-01J00000000000000000000000
pohunek notifications watch --all-hosts
```

An SSH host answers every command the same way an overlay peer does, including
`--json`, `attach` with `Ctrl-]` and its automatic reattach, and the per-host
`--all-hosts` output. The machine that runs `pohunek bridge` needs the release's
`pohunek` binary on the `PATH` of the `ssh` session (a non-interactive
`ssh <host> printf ok` must find it) and a running daemon whose socket the
account of that session owns.

### Host setup

Bare `pohunek setup` is the command to run on a host once, and again after an
upgrade of the release files. It runs in this order:

1. Service: without an installed service it installs the release binaries next
   to the running `pohunek`. When those binaries are an extracted release
   archive (a `MANIFEST` or a `packaging/` directory beside them), setup
   first verifies the archive with its own `packaging/verify-archive`, as
   `packaging/install-daemon.sh` does, and stops before any change if the
   archive is refused or incomplete; nothing from the archive runs before
   that. The check covers the archive's integrity and structure against its
   `MANIFEST`; whether the archive is an authentic release is what
   `gh attestation verify` of the download establishes. A directory with neither
   (a development build, or a package manager's layout such as Homebrew's) is
   not verified by setup, and it cannot be told from an archive stripped of
   both; what rules out tampering there is the download's attestation or the
   package manager's checksum. The install itself applies the runtime packages
   and profile pins that the host's profiles, sessions and integrations need;
   it reports them. An installed service of the same version is kept.
   An installed service of another version is a gap: run
   `pohunek service upgrade` first, because setup never upgrades.
2. Plan: the release's planner reads the runtime catalog and reports every
   runtime whose package program is on the service `PATH`, with the gaps that
   remain (the agent is not on the `PATH`, its config home is missing, or the
   platform has no package). The plan only reads.
3. Preview and consent: every effect and gap is printed before anything is
   written, including the catalog trust state (`record` means the install or
   the apply records it; on an installed service with no official package to
   install, nothing records it and the preview says so, to be recorded with the
   next official package install or `pohunek service upgrade`) and every Hermes
   home the apply acts on. The owner
   confirms once. A plan the planner refuses stops the run before its first
   change. An interrupted `pohunek service install` or `upgrade` that is still
   pending stops the run before any change too; the stop names the command that
   resumes it, or `pohunek service uninstall` to roll it back.
4. Apply: after a fresh install, setup reads the plan again and checks that it
   matches the preview. It allows only the transitions the install engine
   reports: a previewed package the engine installed is now present, and a
   previewed profile the engine pinned has left the plan. Setup then installs
   the remaining packages, enables and selects a package that the install left
   disabled or unselected, pins the remaining profiles, and installs the hooks in
   the homes that exist, except a hook the daemon already reports as current. A runtime already served by another package is left
   untouched.

   The Hermes homes applied are exactly the homes the preview listed. A home
   with the pohunek marker is updated, unless the preview lists it as
   `current`: its plugin already is the selected package's, unmodified and
   enabled, the `hermes` is a release the selected package supports, and the run selects no other
   Hermes package, so it is kept
   without a write. Setup runs the `hermes` executable on the daemon job's
   `PATH`, the one the plan detects Hermes with. A home without the marker
   is a gap: setup
   does not choose a Hermes access policy for you, so it names the Hermes
   install command for such a home (`pohunek integration install --agent
   hermes` with the home and an explicit access policy) and writes
   nothing into it. A home that appears after the preview is not touched; a
   listed home that has gone is reported. A profiles directory that cannot be
   read is reported as a failure. A gap does not fail the run.
5. Config: the missing config files are written and existing files are kept.
6. Verdict: the plan is read again. Every runtime the preview planned must be
   present in it, it must carry no refusal, and it must not list a runtime the
   preview did not show. Every profile pin the preview showed must be done. No
   hook may have failed. Then the daemon's health and `doctor` run; a failed
   check is named in the output. Hook gaps are listed, not failed.

If the plan read after the service install differs from the preview in any way
the install engine does not account for, setup stops there. The output names the
installed version, the prefix and the changes the install made; setup itself
changed nothing else. Fix the cause the output names and run `pohunek setup`
again: it plans from the installed service and converges without reinstalling
it.

On a host without the service, a runtime a profile, session or integration
uses that has no package for this platform is a gap in the preview, and the
install goes on: the preview says that no package is installed for it, the
install's own runtime step reports exactly that gap instead of refusing it, and
the service, the config and the other runtimes are installed. A runtime the
release catalog lists more than once for this platform, which a profile,
session or integration uses, is a malformed release: setup stops before any
change; use a release whose catalog lists it once, or remove or repin the
profile, then run `pohunek setup` again. A runtime only the detection found and
the catalog lists more than once is a gap that blocks nothing. On a host with
the service, setup reads the plan again after you confirm; if the host changed
while you read the preview, for example a profile was pinned meanwhile, it stops
before any change and asks for a new run. Each profile pin is then made only if
the profile still holds the pin the plan showed, so a pin made after that read
is refused (`package_profile_pin_changed`) instead of overwritten; against a
daemon that cannot check this, setup prints a note and the overwrite race
remains for that run.

The run is refused when it cannot ask: without a terminal and without `--yes`,
or with `--json` and no `--yes`. The refusal changes nothing, and its hint
names `pohunek setup --dry-run --json` to read the plan and `--yes` to apply
it.

`--dry-run` reads the plan and prints it, then exits: in a terminal as the
preview a run shows before it asks, and with `--json` as one document whose
`ok` is that preview, the same object a `--json --yes` run carries in
`preview`. It asks nothing and changes nothing: no service, package, profile,
hook or config file, and it takes no lock a run would wait for. Like a run's
plan, it runs the agents' read-only queries: the version probes of the
release daemon's detection (including the version-manager shim lookup, which
asks `mise` read-only which installed executable a shim would run, offline
with no auto-install) and, for a marked Hermes home, `hermes --version`
and `hermes plugins list --json`, which tell whether it is a Hermes release the
selected package supports and whether the plugin is enabled. A plan that
blocks the run, such as an installed service of another version or a release
archive that fails its verification, is the same error the run returns.
`--dry-run` with `--yes`, or with a setup subcommand, is a usage error.

`--hooks <selection>` chooses the agent homes that get hooks, so a client that
asks the owner per home can drive one `setup --yes`. The selection is `all`
(the default, as bare `setup` always behaved), `none`, or a comma-separated
list of `agent` and `agent:profile`. `claude` names the default Claude home;
`claude:work` names the home of the host profile `work`; `hermes` and
`hermes:work` name the default Hermes home and a named Hermes profile. The
preview, the `--json` result and `--dry-run --json` list only the selected
homes (`integrations`, `hermes_homes` and the `gaps` about the config home of a
selected profile; a gap about the runtime or its default home is always
listed), and the apply touches no other agent
home: `--hooks none` leaves every agent home byte-identical. A home whose hooks
are injected per launch (Claude through `claude-launch-hook-v1`, Codex through
`codex-launch-hook-v1`) is listed and may be selected like any other, but the
daemon reports it `current` with nothing installed, so setup writes nothing to
it, selected or not; the selection still decides which Hermes homes and which
homes with an installed hook handler setup acts on. A selected home the daemon
reports `current` with a warning (such as a Codex config with
`features.hooks = false`, which no launch overrides) is left as it is and the
warning is printed as `hook gap: <home>: <warning>` and listed in the result's
`verdict.hook_gaps`. Packages, profile
pins and config files do not depend on the selection. A selection naming an
agent or profile that has no home on this host fails with the usage exit status
2 and the code `setup_hooks_unknown` before anything is changed; the message
lists the homes the host has. The check runs when the plan is read, after the
refusals that precede a plan (consent, a pending transaction, a service of
another version, a refused release plan). A malformed selection is refused by
the parser, and `--hooks` with a selection other than `all` together with a
setup subcommand is a usage error.

The assistant package `pohunek.context.assistant` is installed under the same
consent, so `pohunek assistant` works on the host after `setup --yes`. The plan
resolves it through the signed plugin index (`official-index-v2.json`) with the
resolver of `plugin install`, and the preview and `--dry-run --json` carry it in
`assistant`: `{"status":"install","package_id":...,"version":...,"digest":...}`
for a package the run installs (with `replaces` naming the selected version it replaces, when there is one), `present` for one already installed, enabled and
selected (at the listed digest, or a serving selected version that is not older than the listed one, which setup keeps and reports with its own version and digest), and `gap` with a `detail` and the manual
`command` when it cannot be installed. When your own choice on the installed
package stands (a version you selected and disabled — even one the daemon now
holds revoked or faulted — or an installed package with no selected version),
the step is `hold` with a `detail` that names the undo commands — `plugin
enable` of the disabled version when its digest is healthy, otherwise an
install and `plugin select` of the healthy listed version — and nothing
installs or changes. A dry run reads only the index; the
digest it shows is the index's claim, and the daemon verifies the index
signature, revocations, freshness and archive digest when the package installs.
The apply resolves the archive again at the previewed version and refuses a
digest that differs from the previewed one before anything reaches the daemon.
Nothing is installed without the daemon's verification: an unreachable index, an
index that does not list the package or whose document expired, a daemon that
refuses the document, and a daemon without the plugin index channel are gaps. A
package installed at the listed digest that the owner disabled or did not select
is a `hold` too: setup leaves that choice and names the `plugin enable` and
`plugin select` commands. A serving selected version that is not older than the listed one is kept (`present`), so setup never downgrades a hand-installed or newer build; this rule takes precedence over the listed digest, so it also applies when the listed digest is installed but not selected. A selected version that does not serve, or that is older than the listing, is replaced by the listed one only when the listed digest is not installed and the package has no hold of yours: a version you selected and disabled — even one the daemon now holds revoked or faulted — or an installed package with no selected version, is left as set with a `hold`; nothing installs enabled and selected over your disable. The hold names an undo command that works in that state: `plugin enable` of the disabled version when that digest is healthy, and otherwise an install and `plugin select` of the healthy listed version (never an `plugin enable` of a revoked digest, which the daemon refuses); with no selection at all it names the `plugin enable` and `plugin select` of the newest installed digest, which need not be the listed one; when every installed version is revoked or faulted, the hold stands with the listing known and names the undo the listed digest's installed record gives (install and select, enable and select, or select). It is the same hold the service upgrade reports. An installed listed digest is never switched by the run, and a revoked or faulted listed digest is judged ahead of any hold of yours: revoked stays a gap whose detail says the version is revoked and to wait for a release whose index lists a newer version, with the manual install command, and a faulted one (for example a missing or damaged root) is installed again, which restores the root; a healthy disabled listed digest stays a `hold` naming the `plugin enable` command (and `plugin select` where another selection must move), and a healthy enabled but unselected one a `hold` naming `plugin select`, both under your hold; when the faulted listed digest is repaired under your hold, the run reports that hold instead of a gap; when it is not the selected package the gap says `the package installed but is not enabled and selected` and the next run takes the hold (`pohunek plugin select` of the listed digest, or `plugin enable` of a disabled selection). A daemon that cannot list its packages is a gap with the daemon's error, not an install. The result's `verdict.assistant_gap` carries the gap text, or is `null` when the package is installed.
The other steps finish, then the run exits with `setup_incomplete` naming the
gap and the manual command from the [install guide](install.md#install-the-assistant-package),
and a re-run completes the package. `--index-url <url>` replaces the official
index (only `https` URLs and `http` to `127.0.0.1` or `[::1]` are read; the
daemon still verifies the signature) and is a usage error with a setup
subcommand.

`--json --yes` applies the plan without asking and prints one result document.
It carries the full preview in `preview` (service, packages, profiles,
integrations, gaps, catalog, every selected Hermes home, the config files and the assistant package), then the
`applied` lines, the hook outcomes, the config result and the verdict. It
prints no separate preview, because it cannot ask: to read the plan first, run
`pohunek setup --dry-run --json`.

A failure after the first change prints an error instead of a result, and its
message lists the changes made (`Changes made: ...`); `--json` carries the same
text in `msg`. The finished steps are kept, including the config files created
so far. Run `pohunek setup` again to complete them. `--host` is ignored.

### Sandbox setup

```sh
pohunek sandbox status [--json]
pohunek sandbox setup [--json]
```

`sandbox status` says whether the computer that runs the sessions can run them
in a sandbox, and otherwise what is missing and the one step that fixes it.
`sandbox setup` downloads the released files the daemon names (about 232 MB),
checks each against its SHA-256, hands them to the daemon and removes the
downloads. It runs only on that computer: with a remote `--host` it refuses and
names the command to run there. Both exit 0 only for a ready sandbox. On `x86_64` Linux, the daemon enables
sandbox support and reports `unavailable`, `not_set_up`, or `ready`; on other
targets (`aarch64` Linux, macOS), the daemon reports `off`.

Inside a sandbox `/tmp`, `/run` and `/dev/shm` are memory and empty after a
stop. The checkout and the home stay on the session's disk, also where their
paths lie below one of them. A linked worktree with changes in that memory is
named as gone with it, unless files of it are staged, which the disk keeps;
where nothing else is left on the disk, the refused removal offers no resume.

A ready `status` also prints the limits of a new session and the root image,
and warns about a host kernel older than the upstream fixes of known KVM
escapes. A host that was set up runs its checks again by itself when a session
starts or resumes after an update of its kernel or of Pohunek.

### Sandbox logins

A sandboxed session reaches a model provider with a login that the daemon
holds. The client never sees the credential itself: it registers the login
with the daemon and the daemon keeps it where only the owner can read it.

```sh
pohunek sandbox login add work --api-key --origin https://api.example.com --protocol openai-responses --model gpt-5
pohunek sandbox login list --json
pohunek sandbox login rm work --json
pohunek sandbox logout work
```

`add` names one source and no other:

- `--api-key` with `--origin <https url>`: a key of the provider at that
  origin.
- `--gateway <url>`: a login for a gateway.
- `--claude-subscription`: the Claude subscription of the owner.
- `--openai-plan`: the `ChatGPT` plan of the owner. This release does not
  support it: the daemon refuses it with `sandbox_login_refused` and names
  `--api-key` and `--gateway` instead.
- `--from-package <runtime>`: propose an API-key login from an installed
  runtime package's `[[sandbox.proposal]]` entry. Its declared paths are merged
  ahead of any `--path` values; it conflicts with `--origin`, `--protocol`,
  `--no-key`, and `--accept-claude-terms-risk`. Nothing is stored until the
  proposal digest is confirmed.

`--protocol` names the protocol of the provider (`openai-responses`,
`openai-chat`, `anthropic` or `gemini`; `openai-responses` by default and
`anthropic` for `--claude-subscription`, which accepts no other), `--model` a
model the login may use (repeatable), `--path <METHOD /path>` an extra route it
may reach (repeatable) and `--auth` how the credential is sent (`bearer`,
`x-api-key` or `none`). `--no-key` stores a gateway login that sends no
credential and `--replace` replaces a login of the same name.

The credential is never an argument. `--key` and `--secret` are a usage error
and their value is never echoed. The key is read from stdin with `--key-stdin`,
or typed at a terminal that does not echo it. A `--claude-subscription` login
asks for the typed acceptance of the terms of the subscription (`I accept`), or
takes `--accept-claude-terms-risk`.

A login is confirmed in two steps. The first call proposes it and names the
digest of the proposal (64 lowercase hex digits of a SHA-256, with no
`sha256:` prefix); the second names that digest with `--expect` and carries
the key. A terminal asks between the two and repeats the call, a
script runs them itself. `--json` prints the proposal and the saved login.

`list` names the logins the daemon holds with their name, source, protocol,
origin, models when set, creation time and, only when recorded, last-used time
(this release records no use); `rm` removes one by name and `sandbox logout` is
an alias of `rm`. The local daemon serves all three, and
only the owner of that daemon may call them.

A sandboxed session uses a login by name:

```sh
pohunek session new --sandbox --login work
```

### Projects that require a sandbox

A project requires a sandbox when the owner sets it (`pohunek project set
<id|label> --sandbox required`) or its repository holds `.pohunek/sandbox.toml`:

```toml
required = true
```

The file counts in the main checkout, in the checkout a session starts from and
in the commit or branch it starts on. Either source requires a sandbox, and no
file lifts the requirement. The owner does: `pohunek project set <id|label>
--sandbox off` sets aside both the setting and the repository's file for that
clone, and `project show` then lists `sandbox off`. A waiver counts only for
the project the directory belongs to: `--project` or `--repo` with a `--cwd` in
another repository follows that repository's requirement. The file is at most
4096 bytes, has no other key and is not a link; anything else refuses the
session instead of being ignored. For a session in a linked worktree, the main
worktree adds to this: its file, and the one its `HEAD` commits. That `HEAD`
counts in every layout but a bare repository, also where git names no folder of
the main worktree (a separate git directory, a submodule). The file that `HEAD`
lists refuses the session when it is a link, too large, not a policy, or its
content is not downloaded, and then the refusal names the command that fetches
it. The main worktree's own file refuses when what it says is not a policy or is
too large. One that is a link or cannot be opened there refuses nothing.

`session new` for such a project is sandboxed with or without `--sandbox`,
whichever client sends it; one started in a subdirectory starts at the root of
the checkout and says so. A program that would start on the computer itself, a
resume of an earlier session included, is refused with `sandbox_required`. A
requirement that cannot be met refuses the start too and never falls back to the
computer itself: on a daemon that runs no sandbox (such as `aarch64` Linux or
macOS), or on a host that cannot run one, such a repository starts no session
until the owner turns the requirement off. The refusal names that command.

The repository's own hooks would run on the computer itself, so they do not run
for such a project, also for a session that started earlier, and a warning says
so. The owner's hooks run.

The policy belongs to one clone: a second clone is another project. Only the
owner removes the record of a project set to require a sandbox. A session that
runs on the computer itself can edit the repository's file, as it can any file
of the owner.

### Shell completion

Print a static script for manual loading, or install it in the shell's
conventional per-user directory:

```bash
pohunek completions bash > pohunek.bash
pohunek setup completions zsh
pohunek setup completions fish --dynamic
```

Static completion performs no I/O beyond script generation. Dynamic completion
is opt-in: it reads the existing owner-private host-discovery cache and makes a
live, deadline-bounded `session.list` call for session targets. Every remote
candidate has a provider-qualified `<overlay>:<address>` form; a short host name
is offered only when it identifies one reachable route. A qualified `host/id`
target overrides `--host`; otherwise an explicit `--host` selects the session
source and the default is local. Missing daemons, unavailable overlays, name
collisions, and timeouts produce no shell diagnostics or unsafe fallback
candidates. The setup command does not edit shell startup files; for Zsh it
prints the `fpath` step required before `compinit`.

### Automation and bounded observation

Use stdin for prompts that must not appear in the process list. The creation
forms `--input` and `--input-stdin` (alias `--stdin`) are mutually exclusive;
`session input` likewise accepts either positional text or `--stdin`:

```bash
printf '%s' 'Review the failing test and propose a fix.' \
  | pohunek session new --agent codex --input-stdin --json

printf '%s' 'Review the failing test and propose a fix.' \
  | pohunek session new --agent codex --input-stdin --input-ack-timeout-ms 8000 --json   # adds prompt_delivered

printf '%s' 'Run the focused tests.' \
  | pohunek session input s-01J00000000000000000000000 --stdin --json
```

Stdin holds the input, so a remote `session new --input-stdin` cannot prompt for
confirmation. Without `--yes` it fails with `confirmation_required` before it
reads stdin or contacts the daemon, as `pohunek assistant --request-stdin`
does.

`session input` can also wait for the agent's reaction in the same call:
`--until` names the activities that end the wait (repeatable, default `idle`
and `blocked`) and `--timeout` bounds it to `1..8000` ms (default 8000). The
whole wait contract is validated before any text is delivered. Agent profiles
whose submit framing has a delay (Codex, Claude Code, Hermes) are served by two
daemon-paced writes: the daemon types the text, waits out the delay, re-checks
the agent, and only then presses Enter. Use `--until working` to confirm that the
agent started on the input; an `idle` target on such a profile counts only after
`working` followed the submit, because the prompt box reads as idle until Enter
is written. A `--timeout` that is not longer than the profile's submit delay writes nothing and fails with `session_input_timeout`. A successful waited input reports `submitted: true`. On a Claude
session whose hooks are current, the prompt-submit hook also answers a
`--until working` wait when no `working` activity was observed: the JSON result
has `prompt_accepted: true` and no `activity`, and the human line reads
`session s-… input accepted submitted=true prompt_accepted=true
source=prompt-submit-hook`. If neither the activity nor that report arrives,
the wait ends in `session_input_timeout` and the message says so. To follow a
whole turn, wait with `session wait`:

```bash
pohunek session input s-01J00000000000000000000000 'make test' \
  --until working --timeout 5000 --json       # the agent started on it

pohunek session input s-01J00000000000000000000000 'Continue.' --json
pohunek session wait s-01J00000000000000000000000 \
  --activity idle --activity blocked --timeout-ms 8000 --json
```

A waited input refuses a blocked agent with `session_agent_blocked`: an approval
is pending and belongs to the operator. `session_input_not_submitted` means the
agent turned blocked after the text was typed, or the deadline or a shutdown
arrived before Enter: Enter was not written and the text may remain in the
agent's input box (it cannot be retracted). `session_input_timeout` means
delivery or the target activity did not arrive before the deadline; the text may
already have been delivered, so inspect the session instead of resending it.
`session_input_stalled` means the agent stopped reading its terminal: the PTY
accepted no byte for `input.write_stall_timeout_ms` (service.toml, 3000 ms by
default), and part of the text may already have reached the agent. See
[sessions](knowledge/concepts/sessions.md) for the full wait contract.

Every `--json` success is one document shaped as
`{cli_version, protocol: {minimum, maximum}, ok}`; failures use the same prefix
with `err` instead of `ok` and exit non-zero. Human diagnostics remain on
stderr. Long counters such as `runtime_generation`, offsets, and watermarks are
decimal JSON strings.

Start observation with a screen or newest output tail, then carry the returned
runtime identity and cursor into later calls:

```bash
pohunek session screen s-01J00000000000000000000000 --json
pohunek session detection s-01J00000000000000000000000 --json
pohunek session output s-01J00000000000000000000000 --max-bytes 65536 --json
pohunek session output s-01J00000000000000000000000 \
  --worker-instance-id runtime-1 --runtime-generation 3 --after-offset 4096 \
  --max-bytes 65536 --wait-ms 5000 --json
pohunek session wait s-01J00000000000000000000000 \
  --worker-instance-id runtime-1 --runtime-generation 3 --after-output-offset 4096 \
  --timeout-ms 8000 --json
```

Detection manifests support `osc_title`, `osc_progress`, `whole_recent`,
`bottom_lines(N)`, `bottom_non_empty_lines(N)`, `top_non_empty_lines(N)`,
`last_non_empty_above_prompt_box`, `after_last_prompt_marker`,
`prompt_box_body`, and `after_last_horizontal_rule`. The detection diagnostic
shows the current matcher text for only the active manifest's required regions;
screen previews preserve the same wide-glyph and soft-wrap behavior as live
matching.

Waiting output and `session wait` use dedicated connections. Re-issue short
waits as needed; a killed client does not promise immediate daemon-side waiter
cancellation, so the requested timeout is the release bound.

If `session output` returns a structured `gap`, retained history no longer
contains the requested range: discard that cursor and restart from a current
screen or newest tail. If it reports `session_runtime_changed`, discard the old
runtime identity and cursor before retrying. A `session wait` result with
`reason: "timeout"` is a bounded no-change outcome, not proof of idle or
health; a wake reports the changed runtime/session snapshot and watermark.

TypeScript clients running inside a managed session configure the atomic origin
pair explicitly; the SDK copies it to ordinary, subscription, and dedicated
observation connections and never reads `process.env`:

```ts
const client = await connectLocal(socketPath, {
  origin: { sessionId: "s-origin", daemonId: "daemon-origin" },
});
```

### Following agent turns

A manager agent that starts sessions and follows them waits for turn events
instead of polling. A turn event is a finished turn (`turn_completed`), an agent
blocked on the owner (`agent_blocked`), a pending approval
(`approval_required`), a turn that ended in an error (`turn_error`, reported by
a provider hook or by the daemon for a session whose status record reported a
failed turn), or the session entering `stopped`, `done`, or `failed`
(`exited`); a session whose runtime was lost with an observed end enters
`failed`, so it records `exited` and ends the wait. A turn end and a turn error create no notification record, while an
`agent_blocked` or `approval_required` event also names its inbox record.
`turn_completed`, `turn_error`, `agent_blocked`, and `approval_required` are
recorded when the attention debounce window (`attention_debounce_secs`, 5 seconds by
default) after the agent's report ends, so a stop followed at once by resumed
work is not a finished turn; `exited` is recorded at once. Every result carries
the next cursor; pass it as `--after` so the next wait returns only events
recorded after it and nothing recorded between two waits is lost.

The cursor orders recording, not the agent's timeline: the stop of the previous
turn can be recorded after a cursor taken shortly after that stop. If the turn
ended at T, a cursor is taken at T+1s, input is sent at T+4.5s, and the agent is
seen working only at T+5.2s, the old `turn_completed` is recorded at T+5s and a
wait `--after` that cursor returns it as the end of the new prompt. Chain the
next prompt from the cursor of the result that returned the previous turn
event, or take a fresh cursor only once at least `attention_debounce_secs` have
passed since the previous turn ended. A short wait returns the current cursor,
usually with `reason: timeout`, but it can also return an `event` (handle it) or
`targets_ended`:

```bash
# a cursor taken at least attention_debounce_secs after the previous turn ended
pohunek session wait s-01J00000000000000000000000 --timeout 1ms --json
pohunek session input s-01J00000000000000000000000 --stdin --json < prompt.txt
pohunek session wait s-01J00000000000000000000000 s-01J00000000000000000000001 \
  --until turn_completed,turn_error,agent_blocked,approval_required,exited \
  --after <cursor> --timeout 5m --json
# the cursor of that result covers the finished turn: chain the next prompt from it
```

`session wait <target>...` takes up to 32 targets; every target must be on one
host, or the command fails as a usage error before any request (run one wait
per host). Targets may be ids, `host/id`, or display names; an exact id is
confirmed with an id-filtered `session.list`, and only a display name reads the
full list. `--until` takes a
comma list or a repeated flag and defaults to every kind. `--timeout` needs a
unit (`ms`, `s`, `m`, or `h`, for example `90s` or `5m`); without it the daemon
default applies (5 minutes unless `service.toml` `[waits]` sets another), and a
value above the daemon ceiling (30 minutes by default) fails with
`session_wait_limit_exceeded`. With no flags at all, `session wait
<target>` is a turn wait with every kind and the daemon default.

`--json` prints the daemon result as one document: `reason` (`event`,
`timeout`, `cursor_reset`, or `targets_ended`), the `event` (`session_id`,
`kind`, `at`, and `notification_id` when the event names an attention record), the next
`cursor`, and `progress` for every target. The human form prints the event as
`<session> <kind> <at>` or the bare reason, then one `progress:` line per target
(`<session> <state> <activity> agent_error=<class> output_advanced=<bool>
last_output_at=<time> turn_started_at=<time>`, `-` for a value the daemon has
not observed), then `cursor: <cursor>` as the last line, so a shell loop can
chain waits:

```bash
cursor=$(pohunek session wait s-01J00000000000000000000000 --timeout 1ms | sed -n 's/^cursor: //p')
pohunek session wait s-01J00000000000000000000000 --after "$cursor" --timeout 5m
```

The command exits 0 for every reason, a timeout included, as the legacy wait
does; branch on the reason. A `timeout` with `output_advanced=true` and activity
`working` means the agent is still working, so wait again with the new cursor;
an `agent_error` means the turn failed and needs the owner
(a credential, a rate limit or an overloaded provider); a long-quiet
`last_output_at` means it is stuck or waiting at an empty prompt, so
inspect it. `cursor_reset` means the cursor came from another daemon instance
(for example before a restart) or is older than the retained events: events in
between are not reported, so take the fresh cursor and inspect the sessions.
`targets_ended` means every target is terminal and nothing newer is pending.
To stream attention instead of waiting, use `notifications watch --session <id>
--kind agent_blocked --unread`.

The legacy single-target predicate wait stays available unchanged: any of
`--state`, `--activity`, `--after-updated-at`, `--after-terminal-watermark`,
`--after-output-offset`, `--worker-instance-id`, `--runtime-generation`, or
`--timeout-ms` selects it, it requires `--timeout-ms` (1 to 8000), and mixing
it with `--until`, `--after`, or `--timeout` is a usage error.

### Notifications triage

```bash
pohunek notifications list --unread
pohunek notifications list --kind approval_required --all-hosts

# follow new attention of one session
pohunek notifications watch --session s-01J00000000000000000000000 --kind agent_blocked --unread --json
```

The inbox holds attention (`agent_blocked` and `approval_required`) and the
daemon's own host memory notices (`system` records under a `memory_pressure:*`
dedupe key, see [Memory-pressure records](public-api.md#memory-pressure-records)).
A record resolves (`acknowledged`) when the session works again or ends (for an
approval the agent's own status report raised, a repaint of its screen is no
work: only its next reported or visible turn resolves it), and a
resolved record is removed after `record_ttl_secs` (14 days; the `[notifications]`
table of `service.toml` also sets `attention_debounce_secs`,
`attention_dedupe_window_secs` and `record_sweep_interval_secs`). There is no
command to read, acknowledge, archive or delete a record. `--kind` accepts the
two attention kinds only; a finished turn is a `session wait` event.

`notifications watch` filters with `--session`, `--kind`, and `--status`
(`--unread` is `--status unread`) apply client-side to the record each create
or update event carries, so an update that marks an earlier record
`acknowledged` does not pass `--unread`. While any filter is set, delete events
are dropped, because they carry only the notification id; for the same reason
`--status deleted` is refused.

### Assistant

```bash
pohunek assistant "why does attach fail on my laptop?"
pohunek assistant setup                # steer toward host setup
pohunek assistant debug --host buildbox --no-snapshot
pohunek assistant --agent hermes "Explain the current session runtime."
```

The assistant is an ordinary agent session — the same PTY, attach, and
notification machinery — launched with a materialized offline knowledge
bundle and a launch snapshot that holds launch metadata only (intent, request,
selected host, project and agent, launching client version). The snapshot is not redacted
and carries no live state, so keep secrets out of the request. Its
automatic preference order is `pohunek-assistant`, `codex`, `claude`, then
`hermes`; explicit Hermes selection still requires the supported runtime on the
selected host. Codex, Claude Code and Hermes are served only by their official
packages: on a host with none of them (and no capable host profile) the
assistant answers `no_capable_agent`, whose hint names the package install.

When the daemon reports the assistant context package missing
(`assistant_package_missing`), the launch does not stop with an install
placeholder: a local launch runs the same plan as `pohunek setup`. An install
step previews the version and digest, asks once (`--yes` applies without
asking; with `--json` or without a TTY and without `--yes` it prints the
preview and stops with `setup_consent_required`), installs through the
daemon's signed plugin index verification, and retries the launch once. A gap
or an already-present package prints the plan's outcome with the error, and
the returned error carries the same runnable remedy in its recovery hint, so
both the human line and the `--json` document name a concrete command and
never a `<placeholder>`. A remote launch installs nothing remotely and names
`pohunek assistant setup` for that host. When the official index lists no
package the daemon's core can use (the id is absent or no entry supports that
core), the message names the core version and says to rerun
`pohunek assistant setup` after admission; the entries the index resolution
matches against are those of the daemon's core version, not the CLI's. A
daemon version that is not a semantic version stops the recovery with
`host_cap_probe_failed` before anything installs, since the index entries
cannot be matched against it.

When the knowledge bundle of the launch is older than the version the plugin
index lists for the daemon that serves it (package versions compared by
semantic version precedence; a version that cannot be ordered never counts as
older), the human output prints `note: the assistant package ... is older
than the version ... the plugin index lists for this core` on stderr (stdout
stays the launch result), and `--json` carries the same text in
`knowledge_bundle_note` (of the launch result's `assistant` object, and of
`--print-prompt`). The note names `pohunek setup`, which replaces the older
selected package with the version the plugin index lists; a package the owner
disabled or did not select stays as set and `setup` names the `plugin enable`
and `plugin select` steps. The launch itself is unchanged and never reads the
network: the listing is answered by the serving daemon from its own verified
stored signed index copy, on its own core version and platform, and carried
in the `assistant.materialize` result (`listed`). A daemon with no stored
index, an expired or unverifiable stored copy, or no listed entry for its
core or platform reports which cause applies and simply carries no outdated
note (the newer-core note still applies when the bundle names one); a
daemon that predates the listing field answers no outdated note. A
client-side stored copy on the launching host is never consulted for a
launch, so a remote launch is answered about the remote host. A later core
minor with a forward-compatible package (the index admits the installed
version for the new core) never carries the note: the core version alone is
not compared. When the bundle's own `major.minor` names a newer core minor
than the serving daemon's (the bundle was built for a newer core than the
daemon that serves it), the note names the bundle's core against the
daemon's; the bundle still runs. Run the command on the host whose daemon
serves the launch.

Keep a request out of the process list with `--request-stdin`. The CLI reads
bounded UTF-8 text from stdin and trims surrounding whitespace. An empty
request fails with `cli_usage` before any daemon is started or dialed. The flag
cannot be combined with request words, and a remote launch with it needs
`--yes`, since stdin cannot also answer the confirmation prompt.
`--request-timeout-ms`, `--request-id` and `--meta key=value` work as on
`session new`:

A local launch that names neither `--project` nor `--repo` starts its
session with `cwd` `<data-dir>/assistant`: a dedicated directory the
launcher creates, with its missing parents, at mode 0700, so
Claude Code's folder-trust answer persists per host instead of re-asking on
every launch. The directory is per directory by design — Claude Code trusts a
directory, never `$HOME` — which is why the assistant does not start in `$HOME`
or in the invoking shell's directory. Pohunek never writes `~/.claude.json`;
the trust state belongs to Claude Code's own config directory. An existing
path that is not a directory the invoking user owns, or that is group- or
world-writable, is refused with `assistant_workdir_unusable` before any daemon
is started or dialed; the launcher never chmods or replaces it (remove or fix
it yourself). A narrower existing mode is left alone. A launch with
`--project` or `--repo` starts in that project directory, and a remote
launch sets no working directory: no local path is meaningful on another
host.

```bash
printf '%s' 'Why does attach fail on my laptop?' \
  | pohunek assistant --request-stdin --request-id launch-7f3a9c --json
```

A launch against a daemon that supports request ids sends its `session.new`
with a key (your `--request-id`, or a generated `asst-<32 hex digits>`) and, when
no answer arrives, repeats it once within the same deadline: the daemon returns
the session the first request created, or `session_request_in_progress` while it
is still being created. A launch that still ends without an answer names its
key in the error. On a local host, rerunning the same command with `--request-id
<id>` returns the session; a remote host picks a different snapshot path for
every launch, so there the repeat answers `session_request_conflict` with the
created session in `details.session_id` (or creates it when the first request
never arrived), and a `--meta` lookup finds it too. Against a daemon without
that support the launch sends one
`session.new` and never resends it; after an unknown outcome look up your
`--meta` key before launching again. Only the CLI's own refusals before the
request prove that nothing was created. See "Assistant request and creation
outcome" in [public-api.md](public-api.md).

### Hermes Agent and operator plugin

Pohunek manages the local interactive Hermes terminal as `--agent hermes`. The
daemon compiles no Hermes in: only the official `pohunek.runtime.hermes`
package serves `hermes`, so install it from the extracted daemon archive first.
Without it `session new --agent hermes` fails with `agent_profile_not_found`, whose hint
names the install. Before launching, inspect the target host: the `hermes`
runtime must be `available` and report `supported=true`: its `version` lies in
the range the Hermes package declares (`[0.20.0, 1.0.0)`).

```bash
pohunek plugin install runtime/packages/hermes.tar.zst --catalog runtime/runtime-catalog.json --yes
pohunek host inspect local --json
pohunek session new --agent hermes --name "investigate-login-bug"
```

On a host that runs only the CLI against a remote daemon, install the package from the extracted daemon archive of the same version with
`pohunek plugin install --release <dir> --runtime hermes --yes`; it needs no local daemon and installs no service.

Pohunek launches exactly `hermes chat`. A valid reported native Hermes reference
is resumed only as `hermes chat --resume <reference>`; it never uses
`--continue` or `--pass-session-id`. Pohunek never reads Hermes `state.db`.

Install the operator plugin only into a target you name explicitly. The default
profile is valid only when stated as `--hermes-profile default`; named profiles
and a custom absolute home are isolated alternatives. The installer creates a
Pohunek-owned owner-private policy outside the plugin checksum set, and binds
its exact absolute path into the managed plugin asset.

The operator plugin comes from the installed, enabled and selected official
Hermes package (`pohunek plugin install runtime/packages/hermes.tar.zst
--catalog runtime/runtime-catalog.json` from a Linux daemon archive). Without
it, `integration install` and `update` fail with
`hermes_package_not_installed` and change nothing, while `status`, `doctor`
and `uninstall` keep working on an existing install.

```bash
# Observation plus constrained peer-session management in one named profile.
pohunek integration install --agent hermes --hermes-profile work \
  --access-mode manage --allow-host local --json

# A default profile must still be selected explicitly.
pohunek integration status --agent hermes --hermes-profile default --json
pohunek integration doctor --agent hermes --hermes-profile work --json

# A relocated profile must be an explicit absolute, owner-private target.
pohunek integration install --agent hermes \
  --hermes-home /absolute/private/hermes-home \
  --access-mode read_only --allow-host local --json
```

`read_only` registers observation tools; `manage` adds constrained session
management; `full` alone registers stop and remove. Remote host access is
restricted by the explicit allowlist and goes directly to that daemon over
its overlay, never through SSH. `*` needs `--confirm-wildcard`. Use
`integration update` for a version/policy refresh and `integration uninstall`
to remove only managed assets; add `--confirm-modified` when the ownership
check reports changed assets. `status`, `doctor`, `update`, and `uninstall` are
local for Hermes. Codex and Claude expose daemon-backed `integration status`
and `integration doctor` on the effective `--host`, and a local `integration
uninstall`; `update` remains Hermes-only and returns a typed unsupported-action
error for those agents. A
remote status recovery hint names the daemon host where the local-only installer
must run; `--host` never turns `integration install` into a remote mutation.

### Codex and Claude config homes

`--agent` offers `hermes`, which selects the CLI-run Hermes operator plugin
lifecycle above; any other value is a runtime id, and `codex` and `claude` are
runtime ids: the daemon compiles neither in, so
`integration install --agent codex` or `--agent claude` needs the official
package of that runtime installed and answers `runtime_not_installed` (with the
package install as the hint) until it is. `status`, `doctor` and `uninstall`
with `--agent codex` or `--agent claude` work without the package: they address
the config home of the earlier built-in (`CODEX_HOME`, else `~/.codex`;
`CLAUDE_CONFIG_DIR`, else `~/.claude`), so hooks pohunek installed there can be
reported and removed; `--profile` and `--all-profiles` reach the homes of host
profiles over that runtime through each profile's own `[env]`, although such a
profile does not resolve without the package. Without `--agent`, `status` and
`doctor` cover only the runtimes the daemon serves, and a home that several
served runtimes reach through one handler (a third-party package declaring the
Claude handler and `~/.claude`, say) is attributed to none of them: each
reports `integration_home_ambiguous_owner` with its hint (the doctor as a
`config_root_invalid` finding whose remediation names `--agent`), and a bare
`install` fails with it before writing any home. Name the runtime with
`--agent` to act on such a home. On a host where no served runtime has
daemon-managed hooks, a bare `install` fails with
`integration_no_managed_runtime`, whose hint names the official package install
and then `pohunek integration install --agent <runtime>`. `--all-profiles` also
covers host profiles over the runtime that do not resolve (an unpinned profile
over a package-served `claude`, say): status, doctor and uninstall reach the
home their own `[env]` names, and install lists them as failing.

A Codex or Claude agent reads its settings and hook registration from a config
home: the runtime's declared variable (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`) as the
launched agent sees it, else `~/.claude` / `~/.codex`. A host profile can point
that variable somewhere else in its `[env]`, which is how one machine keeps
separate subscriptions. A runtime whose handler installs hooks (Claude
packages before 2.4.0, Codex packages before 1.11.0) needs them in each home an
agent can run with. The Claude package 2.4.0 and the Codex package 1.11.0
inject their hooks per launch instead
([Claude package: hook delivery](knowledge/guides/claude-package.md#hook-delivery),
[Codex package: hook delivery](knowledge/guides/codex-package.md#hook-delivery)):
`integration install --agent claude|codex` writes no hooks for them (`--skill`
still installs the skill), and `integration uninstall --agent claude|codex`
removes hooks an earlier release installed, which every launch of that runtime
warns about until they are gone. The commands below address homes the same way
for both kinds:

```bash
# The runtime's own home (no profile).
pohunek integration install --agent claude

# The config home a host profile launches with; the profile must extend the runtime.
pohunek integration install --agent claude --profile work
pohunek integration status --profile work --json
pohunek integration doctor --agent claude --profile work

# Every distinct home of the runtime: its own and each host profile's.
pohunek integration install --agent claude --all-profiles
pohunek integration uninstall --agent claude --all-profiles
```

`--profile` and `--all-profiles` are mutually exclusive, are refused together
with the Hermes selectors (`--agent hermes`, `--hermes-profile`,
`--hermes-home`), and are served by the local daemon only (`status` and
`doctor` with a remote `--host` get `local_only_method`), because the reports
name directories derived from the profile's environment. Without `--agent`,
`--profile NAME` selects the profile's own runtime. A profile value that is not
an absolute path (`~/x`) is refused, never expanded.

Before an install or uninstall that carries a selector the CLI sends a
read-only `integration.status` with the same selector and proceeds only when the
daemon answers `home_selectors: true`. A daemon that predates the selectors would
ignore them and change the default home, so the CLI refuses with
`integration_home_selectors_unsupported` (update and restart the daemon) and
sends nothing mutating; `status` and `doctor` apply the same check to their own
reply. Recovery hints name the `--profile` the daemon verified for the home.

The directory is resolved from the environment a launched agent sees, not from
the daemon's own process environment: a `CLAUDE_CONFIG_DIR` or `CODEX_HOME` set
only in the daemon's service environment does not steer `integration install`
or `status`: they use `~/.claude` / `~/.codex`, and hooks installed in the
directory that variable names are not reported. Add the variable to the daemon's environment
allowlist so launched agents see it too, or move it into a host profile's
environment and use `--profile`. A package runtime that names a daemon-run
integration handler needs a `[config_home]` descriptor table; without one it is
left out of bare `install`/`status`/`doctor` and `--agent` answers
`agent_config_home_undeclared`.

`--all-profiles` runs one transaction per distinct directory (profiles that
resolve to the same canonical directory share one), skips homes whose directory
does not exist and fails when none exists, labels every result with the
profile(s) it stands for, and exits non-zero when any home failed. There is no
atomicity across homes: a home that fails rolls back to its own prior tree and
the others keep what they committed. A profile file that does not resolve is
skipped, and the daemon logs a warning that names it.

The plugin is a delegated-tool guardrail, not a sandbox against a same-user
Hermes process with shell or file-write access. It repeats the daemon's exact
origin-session denial for `session.stop`, `session.resume`, `session.remove`,
`session.resize`, `session.set_metadata`, `session.rename`, and
`session.input` (the daemon also denies `session.remove_accepting_unconfirmed`, which the plugin never offers). Only `session.report_agent`, `session.release_agent`, and
`session.report_native_id` remain lifecycle-report exceptions. Hooks use
bounded local reporting, never a subprocess, network connection, or Hermes
database; if they fail, turns remain usable and daemon process/screen detection
is the fallback.

Hermes programmatic input preserves multiline prompts with bracketed paste and
a separate submit. It accepts LF and tab, rejects other terminal control
characters without rewriting them, and refuses input while Hermes is visibly
waiting for owner approval.
