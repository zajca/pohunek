# Durable Session Worker Operations

This runbook covers normal daemon restart, worker diagnosis, runtime loss, and
safe administrative actions for worker-backed sessions.

## Process Model

`pohunek service install` installs the daemon as the only login service, and
the daemon starts one native job per worker generation. `<ns>` is the
installation namespace (the `namespace` field of `pohunek service status
--json`): the first 12 hex digits of SHA-256 over the user ID and the canonical
state and runtime roots. `<generation>` is an 8-character lowercase base32
token the daemon mints and persists before it starts the job.

| Job | Linux (systemd user manager, 255 or newer) | macOS (launchd `gui/<uid>`) |
|---|---|---|
| Daemon | `pohunek-<ns>-daemon.service`, `Restart=on-failure` | agent `io.github.zajca.pohunek.<ns>.daemon` in `~/Library/LaunchAgents`, `KeepAlive={SuccessfulExit=false}` with `ThrottleInterval` |
| Worker generation | transient unit `pohunek-<ns>-worker-<session-id>-<generation>.service`, `Restart=no`, `KillMode=control-group`, `SendSIGHUP=yes` | job `io.github.zajca.pohunek.<ns>.worker.<session-id>.<generation>`, `RunAtLoad`, no `KeepAlive`, `AbandonProcessGroup=false`, `ExitTimeOut` from `service.toml` |
| Accounting | slice `pohunek-<ns>-sessions.slice` (`MemoryAccounting`, `TasksAccounting`) | open-file limit from `service.toml` on every job |
| Memory | `MemoryHigh`, `MemoryMax`, `MemorySwapMax` from `[memory_bounds]`: on each worker unit at its start, on the slice at every daemon start | none; launchd enforces no per-job memory bound |

Worker jobs have no unit file or `LaunchAgents` entry. On Linux they exist only
in the running user manager. On macOS their definitions live in
`~/.local/state/pohunek/launchd/` (directory `0700`, files `0600`) and their
stdout/stderr in `~/.local/state/pohunek/logs/launchd/`; both are removed when
the generation is retired, and launchd never loads them again at login.

The daemon job has no stop-propagation dependency to workers. Restarting or
killing the daemon closes public and private controller connections but does
not stop a worker or signal its child. Worker jobs have no restart policy: once
a worker exits, restarting it cannot reconstruct the destroyed PTY.

Workers survive closing a terminal, locking the screen, and restarting, crashing
or upgrading the daemon. They do not survive logout or reboot, a worker failure,
or the end of the user manager (`user@<uid>.service` on Linux, which holds every
worker's cgroup, so a global OOM kill of it ends every session; the `gui/<uid>`
launchd domain on macOS, which logout ends). A jetsam kill ends a worker on
macOS. Each such loss ends as `lost` with reason `runtime_lost`; the daemon
never restarts or resurrects the session.

## Memory bounds and pressure

`[memory_bounds]` (see [setup](../knowledge/guides/setup.md)) applies only on
Linux. Check that the memory controller is delegated to the user manager; without
it systemd accepts the bounds and enforces none:

```bash
cat /sys/fs/cgroup/user.slice/user-$UID.slice/user@$UID.service/cgroup.controllers
```

The output must list `memory`. Keep `session_high` below `session_max` so the
kernel throttles a worker before it kills it. Slice bounds take effect after a
daemon restart, which also resets a slice whose bounds were removed from
`service.toml`; they are runtime properties that last until logout or reboot.
A slice bound below the memory or swap the live sessions hold is not applied
(the daemon logs a warning and `memory_bounds` stays `warn`): lowering a live
`MemoryMax` under its usage would OOM-kill the sessions. Restart the daemon once
they use less.
A worker keeps the bounds it started with, so a change reaches
only new worker generations; `pohunek doctor` reports `memory_bounds` as `warn`
while a live worker runs under older bounds. `memory_pressure` in
`pohunek doctor` shows the watcher level, `MemAvailable`, free swap and PSI
`avg60`. The watcher raises one host `system` notification per escalation, with
dedupe key `memory_pressure:warning` or `memory_pressure:critical`, that names
the signals and the top sessions. Killing processes does not free the Shmem the
notification reports (tmpfs held on the host); see issue
[#250](https://github.com/zajca/pohunek/issues/250). The watcher does not run on
macOS, where `memory_pressure` reports "not sampled on this platform".

## Verify a Lossless Daemon Restart

Choose a non-critical live session and capture its identities:

```bash
pohunek session inspect s-42 --json
pohunek service status --json
```

Record `runtime.worker_id`, `runtime.worker_instance_id`, the session root `pid`, and
the session's `workers` entry (`generation` and `pid`). Restart only the control
plane. On Linux:

```bash
systemctl --user restart pohunek-<ns>-daemon.service
```

On macOS, the standard launchctl command below restarts the agent (it is not
exercised by Pohunek's tests):

```bash
launchctl kickstart -k gui/$(id -u)/io.github.zajca.pohunek.<ns>.daemon
```

Then:

```bash
pohunek health --json
pohunek session inspect s-42 --json
pohunek service status --json
```

The health request succeeds only after startup reconciliation. The worker id,
runtime id, root child PID, worker generation, and worker PID must be
unchanged. An existing attach socket closes during restart; reconnecting attach
clients open a new public stream to the same runtime.

A daemon that stops hands the controller lease of every live worker back before
it exits, so the restarted daemon adopts those workers at once instead of waiting
out `worker_connect_deadline` for a lease that is still held. The release asks
run together, so one worker that never answers does not hold up the releases of
the other workers. Sessions that sit in `reconnecting` for about that long after
a restart therefore mean one of two things: the daemon that stopped is older
than this release and holds leases it never releases, or a worker did not answer
its release. The stopping daemon logs such a session with `worker kept its
controller lease`, and the next one adopts it by reconciliation once it gives up
waiting.

An attach whose program does not read its input (a paste waits) continues when
the program reads, and ends earlier when the client closes a Unix socket
connection completely, when the session stops or when the lease is released.
A client that shut down only its write half is drained instead: the daemon
closes the stream once the program's terminal accepted the last input frame.
On a TCP connection (a remote host, or a relay whose upstream is TCP) the
daemon sees a client's disconnect only when it reads or writes the connection,
so a client that disconnects while the program neither reads nor writes keeps
the attach until the program reads, the session stops or the lease is
released. `pohunek session stop` or a detach by stream id ends it at once.

## Diagnose Runtime State

Start with the public logical record:

```bash
pohunek session list --json
pohunek session inspect s-42 --json
```

Interpret the runtime independently from the agent lifecycle:

| Runtime state | Meaning | Safe next action |
|---|---|---|
| `starting` | A worker is bootstrapping or initializing | Wait for creation to commit or return a typed failure |
| `live` | The daemon controls the current worker generation | Attach or continue normally |
| `reconnecting` | Reconciliation knows the worker but has not finished adoption; `runtime_supervision_unavailable` means the service manager could not be inspected | Wait; reconciliation retries on its own. Do not recover or restart the worker |
| `terminal` | The worker observed child exit | Inspect the terminal result; acknowledge or recover explicitly when eligible |
| `lost` | The PTY generation no longer exists; `runtime_lost` after its journaled worker ended and the ownership-marker sweep was confirmed (or blocked only by processes with unreadable markers while the user manager that held the worker is proven gone, `loss_cause=user_manager_lost`), `runtime_lost_cleanup_unconfirmed` when that sweep could not be confirmed, or `worker_unavailable` when no worker journal exists for the generation | Preserve the logical record; use explicit native recovery only when available. After `runtime_lost_cleanup_unconfirmed`, check `ps` for that session's processes first. Losses detected within 120 s of each other (`[recovery] loss_group_window_ms`, default 120000) share a `loss_group`; see [Recover a host-wide loss](#recover-a-host-wide-loss) |
| `conflict` | More than one or mismatched runtime identity is present: `runtime_supervision_ambiguous` (job present, worker socket silent, journal not terminal) or `runtime_identity_mismatch` (job definition or process does not match the record) | Preserve evidence; the daemon never kills a worker automatically and re-checks the conflict in the background (1 s doubling to 60 s) until it adopts the worker `live` (only while no other socket claims the session) or the session becomes `lost`. `session stop` ends a conflict whose recorded identity the journal proves; `session rm` removes the logical record. |
| `incompatible` | A live worker has no compatible private protocol (`worker_protocol_incompatible`), or its journal names a release before 0.33.1, whose children carry no worker-instance marker (`worker_marker_legacy`) | Run a compatible daemon; leave the worker alive |

Startup reconciliation reports worker endpoints and jobs outside that table
through `session_runtime_discovered` events: `worker_job_absent` marks a live, adopted worker whose
native job is missing (the worker is managed; the job was removed outside
Pohunek), and `stale_worker_generation` marks a still-running job of a
generation no record owns (left alive, `orphaned`, `runtime_slot` = its service
ID). A lost session without a journal for its generation reports
`worker_unavailable`; its job is retired but no leftover process is swept,
because nothing proves which runtime ran. When the journals or worker sockets
cannot be read at all, the session is `conflict` with
`runtime_supervision_ambiguous` and nothing is touched until a later check
succeeds. While the service manager cannot be inspected, affected
sessions are retried in the background after 1 s, doubling to at most 60 s.

A stale `control.sock` that refuses connections is not proof of an identity
conflict or of runtime loss. Reconciliation checks the recorded generation's
job and worker journal before deciding: an absent job and a journaled worker
proven gone lead to the marker sweep and `lost` after it is confirmed; a
present job with a silent socket remains `conflict`. An unreadable journal or
an unconfirmed sweep does not establish confirmed cleanup; inspect the
remaining process evidence before native recovery. Check the session's
`runtime.state` and `runtime.loss_reason` before `session resume`.

`pohunek service status --json` lists every worker job of the installation
with its `generation`, `state`, `pid`, and the executable and arguments the
backend proved. To inspect the native job itself without mutating it, on Linux:

```bash
systemctl --user status pohunek-<ns>-worker-s-42-<generation>.service
systemctl --user show \
  -p ActiveState -p SubState -p MainPID -p ControlGroup \
  pohunek-<ns>-worker-s-42-<generation>.service
```

On macOS, use only the exit status of `launchctl print`: `0` means loaded and
`113` means absent. The printed text is informational and changes between
macOS releases.

```bash
launchctl print gui/$(id -u)/io.github.zajca.pohunek.<ns>.worker.s-42.<generation>
```

The worker socket is under
`<runtime-root>/workers/<session-id>/control.sock`. A valid explicit
`XDG_RUNTIME_DIR` selects its `pohunek` child; Linux requires that variable,
while macOS without it uses `/private/tmp/pohunek-<effective-uid>`. The journal
is under
`${XDG_STATE_HOME:-$HOME/.local/state}/pohunek/workers/<session-id>/<worker-id>.json`.
Do not remove either path while its job is active. A failed connection does not
prove that unlinking the socket is safe.

Structured daemon and worker logs live under
`${XDG_STATE_HOME:-$HOME/.local/state}/pohunek/logs/`. Lifecycle records include
session, worker, runtime, phase, and outcome identifiers. They intentionally
exclude environment values, input, prompts, raw terminal bytes, data tokens,
controller tokens, and native reference values.

## Safe and Unsafe Actions

Safe control-plane restart: restart the daemon job as shown above.

Intentional session stop:

```bash
pohunek session stop s-42
```

`session stop` also ends a `conflict` session by the identity its record
names. Before anything is written it proves that the journal of the recorded
generation names the recorded worker and that the service manager's job under
that generation (executable, `--session-id`, `--worker-generation`, main
process) is that worker's. It refuses with `session_runtime_conflict` (no
recorded generation or worker), `runtime_identity_mismatch` (no journal names
the recorded worker, or the job is not that worker's),
`runtime_supervision_ambiguous` (journals unreadable, or no job holds the
recorded worker process while it still runs), or
`runtime_supervision_unavailable` (job cannot be inspected). It then retires
the exact generation's job, requires every worker journaled for it to be gone,
and sweeps the session's ownership-marked processes; a sweep that cannot
confirm every marked process exited refuses with
`runtime_supervision_ambiguous` and a `recover` hint, and a stop never accepts
unconfirmed cleanup. A refusal leaves the record unchanged; a record naming a runtime the journal
does not is refused with `runtime_identity_mismatch`, and only journal-proven
runtimes are swept. A stop interrupted
after the job was retired (or whose retirement failed without the worker being
proven untouched) keeps its persisted intent, even over a `resume_binding_*`
conflict, and ends only with a confirmed marked-process sweep (also when the
worker left a terminal journal): reconciliation finishes it
as `stopped` once the worker is gone and the sweep is confirmed, and never
turns a committed stop into `lost`. `session stop` of
a `lost`, `reconnecting`, or `incompatible` session is refused with
`session_runtime_lost`, `session_runtime_reconnecting`, or
`worker_protocol_incompatible`. Each classification as `conflict`, `lost`,
`reconnecting`, or `incompatible` logs one WARN, `session runtime is not usable`,
with the fields `runtime.state` and `reason`, to `pohunekd.jsonl`.

Do not restart a worker job, and do not start one by hand. The old worker's
exit destroys its PTY, while a new process would be a different runtime
generation without a valid recovery transaction. Stopping a worker job
(`systemctl --user stop`, `launchctl bootout`) is a last-resort destructive
action: systemd's `KillMode=control-group` terminates the worker and its managed
descendants; launchd terminates the worker's process group, and descendants
that left that group are only reaped by the daemon's ownership-marker sweep
once it reconciles the lost generation.

Do not:

- unlink a worker socket because the daemon cannot connect;
- delete a journal of a session that still has a record, or a launchd definition while its job is active (the daemon alone deletes the journals of sessions that no longer exist, as described under "Worker journal retention");
- kill a worker by hand to clear `conflict` or `incompatible`; use `session stop` for a provable `conflict`;
- interpret daemon disconnection as child exit;
- invoke `session.resume` for a live or reconnecting runtime;
- edit `worker_id` or the persisted `runtime_id` in metadata by hand.

After preserving diagnostic evidence, `pohunek session rm <id>` can remove a
`lost`, `conflict`, `reconnecting`, or `incompatible` session. A `lost` runtime
has ended, so removal leaves its worker job alone. For a `reconnecting`,
`incompatible`, or `runtime_supervision_ambiguous` conflict session, removal
first retires the worker job of the exact generation the record names through
the service manager, which stops that worker and its child, requires every
worker the session's journals record for that generation to be gone, and then
deletes the record. Removal is
refused and the record kept when the record names no worker generation or the
runtime is a conflict for another reason such as `runtime_identity_mismatch`
(runtime code `session_runtime_conflict`, `session_runtime_reconnecting`, or
`worker_protocol_incompatible`), when the service manager cannot complete the
retirement (`runtime_supervision_unavailable`), when a worker journaled under
another generation still runs (`runtime_identity_mismatch`), and when the
session's journals cannot be read or a journaled worker of the generation still
runs after the retirement (`runtime_supervision_ambiguous`). Every removal,
including that of a live, terminal, or `lost` session, then sweeps the
processes carrying the session's `POHUNEK_WORKER_INSTANCE_ID` markers, because on macOS
a descendant that left the worker's process group survives both the stop and
the job retirement. A sweep that cannot confirm every marked process exited
(for example a process whose environment cannot be read) fails the removal
with `runtime_supervision_ambiguous` and keeps the session listed with its
removal intent. Run `session rm` again once the leftover process is gone; the
next daemon start also finishes the removal. A removal that reconciliation
finishes after a daemon restart shows the session as `conflict` with that
reason while it retries in the background.

## Runtime Loss and Explicit Recovery

Worker crash, worker `SIGKILL`, logout, host reboot, user-manager shutdown, or
power loss destroys the live PTY generation. The daemon retains the logical
session and reports `runtime.state=lost`; it never starts provider-native resume
during reconciliation. When the worker's job ended while its journal still said
live and the journal's worker process is proven gone, reconciliation first
sends `SIGTERM`, then after the configured `[sweep] grace_ms` `SIGKILL`, to every
same-user process that carries exactly that generation's `POHUNEK_WORKER_INSTANCE_ID`
ownership marker, checking each process's start identity before each signal.
It retires the ended job and its definition, then reports `runtime_lost`.
A process that carries the session's `POHUNEK_SESSION_ID` and
`POHUNEK_WORKER_ID` but no `POHUNEK_WORKER_INSTANCE_ID`, as the children of a
worker released before 0.33.1 do, cannot be attributed (a lifecycle hook the
daemon runs carries no `POHUNEK_WORKER_ID` and is ignored): it is not signalled, the
`session.runtime.sweep_unmarked` WARN names it by pid (`sweep.unmarked_pids`,
at most eight), and the loss is reported with
`runtime_lost_cleanup_unconfirmed`; end such a process by hand once it is
confirmed to be the session's.
Uncertain evidence kills nothing.

If the immutable launch agent has a valid native recovery reference, the
operator may call `session.resume`. Recovery preserves the logical session id,
name, creation time, metadata, project, and worktree, but starts a new worker
generation (a new native job), runtime id, PTY, child PID, and provider process.
The old generation must be proven ended first; two generations of one session
are never live at once. Clients receive
`session_native_recovered` and must present the generation change visibly.
Shell sessions and uncaptured agent sessions cannot be reconstructed.

## Recover a host-wide loss

One event (the host running out of memory, a user manager shutdown, a reboot)
can lose many sessions at once. Each lost runtime carries `loss_group` and
`loss_detected_at`; the losses of one daemon-start reconcile pass share a group,
and live losses share the open group while each is detected within
`[recovery] loss_group_window_ms` (default 120 s) of its latest member.

1. List the groups: `pohunek session lost`. Each group shows its member count,
   the first detection time, the causes and how many members can be recovered.
   Sessions with no group (a loss recorded before groups existed) are listed as
   `ungrouped`; recover those by naming them.
2. Preview the plan: `pohunek session recover --group <group-id> --dry-run`
   (or `--latest`, `--since <RFC 3339 time>`, or session targets). Every member
   is `would_recover` or `not_recoverable`, with the reason `session resume`
   would return. The preview runs the same checks as the resume, including the
   native transcript check.
3. Recover: run the same command without `--dry-run`. Each `would_recover`
   member is resumed under its own id, in detection order, one at a time. A
   `not_recoverable` member is listed with its reason and, where there is one,
   a `relaunch` hint: start a new session with the same agent and working
   directory through `session new`. That creates a new session id, and nothing
   is launched for it.
4. Read the result. The command exits non-zero when a member was refused or its
   outcome is unknown. An unknown outcome (`session_resume_outcome_unknown`)
   means the resume may still complete: run `session inspect` on that session
   before retrying it. Rerunning is safe for a member already recovered, because
   it is then no longer lost and is skipped.

A `would_recover` member can carry the advisory `runtime_lost_cleanup_unconfirmed`.
The preview does not run the marker sweep that the resume runs, so the resume's
outcome can differ; check `ps` for the session's processes first, as in the
`lost` row of the table above.

`--accept-profile-change` also resumes members refused only because their
profile changed (`agent_profile_changed`). The local daemon honors it; a remote
host refuses it, as `session resume` does.

Recovery is sequential on purpose. Memory budgeting for a large recovery is
tracked separately (#425).

Each recovered member also receives the crash-recovery note: one line written
into its prompt, so an agent that continues the conversation it already had
learns that its runtime was lost and that the background shells, subagents and
monitors of that runtime ended with it. The note is on by default and is
submitted, waits for the editable prompt (`ready_grace_ms`, default 5000 ms),
and never types into an approval dialog. The command pauses until a member's note
has settled (at most 60 s) before it resumes the next one, so notes never stack
in a batch. To leave the agents untouched, pass `--no-recovery-note`;
`pohunek session resume` accepts the same flag for a single session. The note's
mode and text come from `[recovery_note]` in `service.toml` and, overriding it,
from the session's profile; see the
[public API](../public-api.md#the-crash-recovery-note).

## Worker journal retention

`<state>/workers/<session>/` holds the journals of every worker a session ever
had. The daemon deletes that directory in two cases and never otherwise:

- **Removal.** `session rm` deletes the directory after the session record is
  gone. The order is the reverse of the logs and the private temporary
  directory, which go before the record: until the record is deleted, a removal
  replayed after a failure still reads the journals to prove the session's
  workers gone. A failed store delete therefore leaves the journals in place,
  and the retried removal deletes them. A removal that proceeded past an
  unconfirmed process (`--accept-unconfirmed-cleanup`) keeps the directory as evidence
  for the startup collection. A record delete the store did not sync to
  disk (a crash could undo it) keeps it too, because a replayed removal may
  still need the journals; the startup collection removes the directory once
  nothing names the session. A failed directory delete is only
  logged, because the removal already succeeded.
- **Startup collection.** Before the control server accepts requests, the
  daemon collects the directories no startup evidence names: no store record,
  resume binding, rejected store line, worker socket or claim, or supervisor
  job. A directory goes only when everything in it is untouched for
  `[worker_journals] max_age_days` (default 7, `1..=365`), holds only worker
  journals and unfinished writes, every journal is understood, and every
  worker the journals name is gone from one snapshot of the process table
  taken for the pass. A journal of a newer schema, an unreadable file, or an
  unknown file name keeps the directory. The collection is skipped as a
  whole, with one log line, when the owners cannot be established (a failed
  socket, job or journal discovery, or a store line that names no session) or
  the process table cannot be read. A stale `.<journal>.<pid>.<seq>.tmp` file
  of a writer that is gone, or older than the window, is removed from any
  directory.

A directory is deleted by renaming it to `workers/.gc.<session>.<pid>.<seq>`
first and then unlinking only journal and unfinished-write names, so a reader
never sees a half-deleted session. Startup finishes a tombstone a crash left;
one that still holds an unknown name is kept and counted in the summary. One
`worker journal collection finished` line per start reports the deleted
directories, files and bytes, and the directories kept by reason.

The journals of a session that still has a record are never deleted: resume,
terminal import, native-claim checks and the lost-runtime sweeps read them. A
store restored from a backup older than a removal shows that session without
journals; that reads as `worker_unavailable` or `lost`, which is fail-closed
(no process is killed), exactly as for the logs, worktrees and temporary
directory the same removal deleted. A 0.37 daemon on the same state ignores
tombstones and the `[worker_journals]` table (with one unknown-key warning).

## Upgrade and Rollback

Upgrade with `pohunek service upgrade` (the daemon archive's
`packaging/install-daemon.sh` runs it). Each version lives in its own
`<prefix>/libexec/pohunek/<version>/` directory; worker jobs reference the
absolute versioned `pohunek-sessiond` and journal it, so an upgrade switches
`active_version` in `service.toml`, rewrites the daemon job to the new version,
and restarts only the daemon. Running workers keep their PID, PTY, and child.
Version directories still referenced by a non-final worker journal or a running
process are kept, and every version is kept while a journal written by an older
pohunek under an earlier journal schema names a worker that may still run; `pohunek service status --json` shows which journals and
processes reference each version.

Worker-aware releases negotiate the current and immediately preceding private
worker protocol. An unsupported worker remains alive as `incompatible`. Do not
force a worker restart as a compatibility shortcut.

When an older compatible worker lacks a newer attach feature, the daemon falls
back to that worker protocol's bounded replay attach path. Snapshot-first
terminal restoration is an enhancement, never a condition for reaching a live
PTY after a daemon upgrade.

Worker-internal fixes apply only to worker generations started after the
upgrade. Already-running workers continue executing their own versioned binary. Replace a live session only through an explicit safe
operator workflow; never restart its worker merely to pick up an update.

The first worker-aware release is a separate boundary from the normal N/N-1
window. A host still on the legacy daemon-owned PTYs installs release v0.40.1
first, the last release that migrates it.
