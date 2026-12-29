# Complete macOS Host and Client Support RFC

Status: accepted product contract; macOS on Apple Silicon is supported. The
open items of #100 and #102-#105 are ordinary follow-ups. The text below is
design history.

## Tracking authority

This RFC records accepted product and architecture constraints. It is not the
delivery tracker. The issue hierarchy rooted at
[#94](https://github.com/zajca/pohunek/issues/94), the
[`Complete macOS support` milestone](https://github.com/zajca/pohunek/milestone/2),
and the [macOS project](https://github.com/users/zajca/projects/4) are the source
of truth for implementation scope, dependencies, sequencing, and status. When
tracking data differs from this document, GitHub tracking wins; changes to the
product or architecture contract still require this RFC and canonical docs to
be updated.

## Outcome and support contract

Pohunek will support a Mac as a first-class owner host and client without
weakening its owner-first, direct-overlay, or PTY/TUI-first architecture. The
complete release includes the CLI, daemon, independent session workers, native
Iced GUI, owner WebUI (an external client in `zajca/pohunek-work`), Codex, Claude Code, the pinned Hermes runtime,
and direct communication with Linux hosts over a configured overlay.

The release targets native `aarch64-apple-darwin` artifacts without a Rosetta
dependency. Intel Macs and `x86_64-apple-darwin` artifacts are outside the
current release scope; adding them requires a separate accepted scope and native
acceptance evidence. The minimum is macOS 14.0: CI pins
`MACOSX_DEPLOYMENT_TARGET=14.0`, and the archives record and enforce that floor.
Supported current versions must also be named and tested at release time.

Revision (2026-10-16, #1224, repository owner decision): macOS 14 is a supported
build target without CI acceptance, and macOS 15 is the tested platform. CI and
release acceptance run on macOS 15 only; no macOS 14 runner is kept, because
GitHub retires the hosted `macos-14` image on 2026-11-02. Nothing refuses to
install or run on macOS 14. The minimum-OS acceptance host that #105 asked for
is not part of the release gate; the gate accepts the tested macOS 15 platform.

Production services run as the logged-in owner through launchd user agents.
Closing a terminal or locking the screen does not stop workers. Logout may end
the launchd login domain, and reboot cannot preserve live processes. Pohunek
must report those boundaries honestly and retain only durable metadata and
explicit recovery paths.

Unattended boot before login, root-owned system services, a privileged helper,
Windows support, and hostile-workload isolation are separate scopes. Linux-only
sway/rofi integration remains an optional platform-specific capability.

## Architectural boundaries

`crates/platform` owns narrow target-neutral contracts for process facts,
stable same-boot process identity, kernel-derived Unix peer identity, and native
service supervision. It contains concrete OS implementations but no session
state, provider policy, public protocol, GUI state, or network routing policy.
Unsupported target operations are absent at compile time or fail with a typed
error; there is no production success stub.

Process start identities are opaque equality tokens, not portable timestamps.
Persisted uses must bind them to the relevant boot identity. Only required
process facts and allowlisted Pohunek ownership markers may leave the platform
layer. Complete process environments never enter logs or public responses.
A process whose environment the kernel withholds from the caller reads as
unobservable, never as unmarked: macOS 27 returns the argument vector alone for
restricted platform binaries such as `/bin/sh` and `/bin/zsh` (#790). The
runtime sweep decides such a process by fork lineage instead of markers (#795).
The kernel gives every process a boot-wide creation number (`SpawnId`, read
through `PROC_PIDUNIQIDENTIFIERINFO`, served for every same-user process,
withheld environment or not) and records the creation number of the process
that created it. Numbers are never reused within a boot and rise from creator to
created. The recorded creator number keeps naming the creator after the creator
exits, until the process executes a new image after being reparented: the exec
rewrites it to launchd's number (`SpawnId::LAUNCHD`, 1). A creator number equal
to launchd's is therefore ambiguous, a genuine launchd child or a re-executed
orphan of any creator, and never excludes a process. Given the lost worker's
creation number, a withheld-environment process is:

- attributed to the runtime and reaped like a marked one when its creator chain
  reaches the worker;
- dismissed, and not reported, only when its own number is below the worker's
  or its chain reaches a non-launchd creator older than the worker;
- otherwise left alone and reported as an unreadable candidate, and the cleanup
  stays unconfirmed (fail closed): an orphan that re-executed after its
  creator died, and a process whose creator exited after the worker started
  and is absent from the process table;
- dismissed, and not reported, when its lineage is open and the kernel puts it
  in a resource coalition and a jetsam coalition (`PROC_PIDCOALITIONINFO`) that
  both differ from the worker's, as a job launchd started after the worker
  does. A descendant keeps the worker's coalitions across fork, exec,
  `setsid` and reparenting, and an unprivileged process cannot move into
  another job's coalition. Equal or unreadable coalitions prove nothing, and a
  lineage descendant whose coalitions differ is skipped, never selected.

Under a session-marker requirement a lineage-proven descendant is skipped as
session-unverified, because its session marker cannot be read. Only a host that
reports lineage (macOS) has this proof; Linux decides an unreadable process by
start-time ordering only. Darwin start identities stay wall-clock tokens that
do not order process starts, so they play no part in the decision.

The worker journals its creation number as the optional `worker_spawn_id`
(decimal string) and its coalitions as the optional `worker_coalitions`
(`<resource>:<jetsam>` decimals). The daemon passes each to the sweep only when
it parses and the journal's boot identity equals the boot identity the host
reports now, because creation and coalition numbers restart at reboot; several journals of one runtime bound it only
when they agree on the number. Every journal-backed sweep (lost-runtime
reconciliation, stop and removal) passes it. The sweep of a runtime absent from
its journal, which requires the removed session's ID in a process's markers,
passes none.

Daemon runtime policy remains in `crates/daemon/src/runtime`. Its supervisor
interface uses validated logical service IDs, portable states, and optional
stable process identities. systemd unit names, D-Bus paths, launchd labels, and
raw main-PID semantics remain backend details. Starting, bounded discovery,
inspection, explicit replacement, and targeted retirement are required
operations. A supervisor activation result is not worker readiness or identity
authority; the private worker handshake remains authoritative.

Standalone Unix-socket and direct-overlay operation remain first-class. NetBird
is the production overlay. macOS support does not add SSH transport and does
not require the optional team relay.

## Secure paths and durable files

Existing XDG config, data, state, and cache precedence remains consistent. A
port must not relocate durable host identity or create a second `HostId`.

Linux keeps its required runtime-directory contract. On macOS, when an explicit
`XDG_RUNTIME_DIR` is absent, the shared default is the short owner path
`/private/tmp/pohunek-<effective-uid>`; ambient `TMPDIR` does not select it. The
implementation must validate the trusted parent and descriptor-relative owner,
type, and mode of every pre-existing entry. It must reject unsafe symlinks or
foreign entries rather than repairing or deleting them. Private directories use
mode `0700`, and private sockets/files use `0600` unless an established
executable contract requires otherwise.

All clients, workers, hooks, launchd jobs, and the Bun backend must resolve the
same runtime path. #96 provides the shared contract and fixtures; #103 owns the
Bun consumer integration. The complete encoded socket path must fit Darwin's
Unix-socket limit before any mutation.

Durable replacement writes and synchronizes the temporary file before its
atomic rename, then synchronizes the containing directory. Atomic no-replace
installation commits only when the destination was absent at that instant and
reports a collision distinctly. Failure to synchronize the directory after a
rename is an uncertain committed result, not success; callers retain their
existing fail-closed recovery behavior. Cross-process locks and
descriptor-relative ownership, type, mode, no-follow, and inode checks retain
the same meaning on Linux and APFS.

## Native identity, PTY, and supervision

Darwin process inspection must provide PID, parent PID, UID, opaque start
identity, executable, argv, cwd, foreground process group, required ownership
markers, and bounded inventory. Exit observation uses kqueue process events with
registration/recheck logic that rejects exit and PID-reuse races.

Unix peer credentials come from the accepted socket before request dispatch.
Darwin uses `LOCAL_PEERCRED` for the owner and `LOCAL_PEERPID` for the process
id. Same-owner checks, process-start checks, launch ancestry, frozen provider
binding, lease, sequence, expiry, and immutable identity rules remain unchanged.
Request fields and UID alone cannot establish a PID-bound claim, and a peer the
kernel cannot attest is an explicit rejection rather than a downgrade.

Peer identity has two halves with different guarantees, and the contract names
them separately. The owner is **connection-time** identity: both kernels freeze
it when the connection is established, Linux in the socket's `SO_PEERCRED`
record and Darwin by copying the connecting process's credentials into the
accepted socket inside `unp_connect`. The process id is **inspection-time**
identity: Linux freezes it with the rest of `SO_PEERCRED`, but Darwin serves
`LOCAL_PEERPID` from the peer socket's `last_pid`, which the kernel re-stamps
whenever a different process operates on that socket, so a descriptor inherited
across `fork`/`exec` or passed over `SCM_RIGHTS` changes the reported peer.
Services therefore capture the peer before parsing a request and re-read the
kernel answer before every decision that grants authority; a drift is a typed
rejection. Because a connection outlives the moment it was authorized, that
means every request on a leased control connection, every frame of a live data
stream including the deferred page an observation stream releases after its
wait, and a timed re-check while a leased connection is silent — an exclusive
lease held by a descriptor inherited from an exited daemon would otherwise block
recovery. A peer that exited
without being reaped is not live either: a zombie keeps its process id and
start identity, so liveness is asked of the process record rather than inferred
from identity alone. An in-place `exec` stays indistinguishable, because it preserves both
the process id and the kernel start time, and executable identity remains the
launch-claim path's concern rather than the transport's.

`LOCAL_PEERTOKEN` was evaluated as the stronger alternative and rejected. The
kernel resolves it through the same `last_pid`, so it does not detect a
descriptor hand-off either; `audit_token_t` is absent from `libc`, its field
layout is undocumented, and `libbsm` has been deprecated since macOS 11. The
shared process start identity already supplies process-reuse protection on both
targets.

A private identity report is accepted only from the process it names or from a
descendant of it. That is the shape every shipped hook already has — Codex and
Claude run their hook as a child of the agent whose id they report, and the
pinned Hermes plugin reports from the agent process — and it keeps an unrelated
command in the same terminal from rewriting another process's identity, which
matters because the PTY root's environment carries the runtime id and the
private socket path. The stricter `peer == subject` binding belongs to the
explicit in-process identity mode in
[#52](https://github.com/zajca/pohunek/issues/52), which can require it on a
wire shape of its own without breaking child hooks. Note that #98's test list
also asks for "a child claiming a parent PID" to be rejected while its required
behavior asks for existing child hooks to keep working; those cannot both hold
for the shipped integrations, and this RFC records the reading that preserves
them.

The public `session.report_native_id` fallback, which a hook uses when the
private worker socket is unreachable, carries no kernel peer binding. It keeps
its existing runtime, ordering, expiry, and provider rules, and hardening it is
separate work.

### launchd supervision

The daemon and every worker generation are separate sibling launchd jobs in the
owner's `gui/<uid>` domain. Restarting or upgrading the daemon preserves the
live worker PID, child identity, PTY, and output drain. The backend lives in
`crates/platform/src/supervisor/launchd/` and implements the same `Supervisor`
and `DaemonSupervisor` contracts as the systemd transient-unit backend; one
daemon lifecycle engine drives both (see the
[durable session workers RFC](durable-session-workers-rfc.md), sections 8 and
15).

| Job | Label | Definition | Key properties |
|-----|-------|------------|----------------|
| Daemon (the only login agent) | `io.github.zajca.pohunek.<ns>.daemon` | `~/Library/LaunchAgents/<label>.plist` | `RunAtLoad`, `KeepAlive={SuccessfulExit=false}`, `ThrottleInterval`, `ExitTimeOut`, versioned `pohunekd --service-config <abs>` |
| Worker generation | `io.github.zajca.pohunek.<ns>.worker.<session-id>.<generation>` | `<state>/pohunek/launchd/<label>.plist` (directory `0700`, file `0600`) | `RunAtLoad`, no `KeepAlive`, `ExitTimeOut`, `AbandonProcessGroup=false`, `NumberOfFiles` limits, stdout/stderr in `<log_dir>/launchd/`, `ProcessType` omitted (Standard) |

`<ns>` is the first 12 hex characters of SHA-256 over the UID and the canonical
state and runtime roots; labels of another product, another namespace, or with
extra or malformed segments are never loaded, inspected, or retired. Plists are
serialized by the `plist` crate and written atomically through the trusted
directory; worker definitions never enter `~/Library/LaunchAgents`, so launchd
cannot resurrect a stale session at login. launchd refuses definitions on
external volumes; that is a typed error (`ExternalVolume`) rather than a
fallback location. `SMAppService`, `SMJobSubmit`, and `launch_msg` FFI are
rejected: the backend only runs the absolute `/bin/launchctl` with an argv, a
deadline (`service.toml` `launchctl_command_ms`), and a 16 KiB cap on each of
stdout and stderr.

Job presence comes only from the exit status of
`launchctl print gui/<uid>/<label>`. Human-readable output is never parsed or
matched; it is kept only as bounded diagnostics. The status table was recorded
on GitHub-hosted macOS 14.8.9 and 15.7.9 runners (uid 501, Aqua session):

| Status | Meaning | Observed for | Mapped to |
|--------|---------|--------------|-----------|
| 0 | success | `print`, `bootstrap`, `bootout` | success / present |
| 3 | `ESRCH` | `bootout` of an absent label | `NotFound` |
| 5 | `EIO` | `bootstrap` of an already loaded label | `AlreadyRegistered` (after a `print` probe) |
| 37 | `EALREADY` | an operation in progress on the label | `Race` |
| 112 | domain not found | `print`/`bootstrap` in `gui/<unknown uid>` | `DomainUnavailable` |
| 113 | service not found | `print` of an absent label | absent / `NotFound` |

Every other status, and termination by a signal, is an `Operation` error, and a
deadline overrun is `Timeout`. State, PID, and identity come from Pohunek's own
evidence: the private definition, the worker journal, Darwin process inspection
(PPID 1, same UID, executable equal to the definition's, argv carrying the
session ID and generation, start identity), and the authenticated private
handshake. More than one matching process is `InvalidData`, and a change during
observation is `Race`. A loaded job without a matching process reports
`Unknown` with no process: launchd keeps a `RunAtLoad` job without `KeepAlive`
loaded after its process exits, so that observation covers a job not spawned
yet, a process that does not match, and an exited one, and it never proves the
job ended. The daemon proves a worker's death only from its journal (the
journaled worker PID not running with its start identity) and retires a job
that never produced a worker after its own initialization deadline. Worker
readiness comes solely from the private socket;
there is no `NOTIFY_SOCKET` on Darwin.

**The `SIGKILL` gap.** On `bootout`, launchd sends the job's main process
`SIGTERM` and `SIGKILL` after `ExitTimeOut`, but with
`AbandonProcessGroup=false` it only sends `SIGTERM` to the rest of the process
group once the main process is gone, and never `SIGKILL`s it; a member that
ignores `SIGTERM` outlives the job (observed on macOS 15). The backend closes the
gap in two layers. `retire` captures the job's process-group members (launchd
makes the main process the group leader) and records their PIDs, start
identities, and `ExitTimeOut` durably in `.<label>.retirement` (`0o600`)
before `bootout`, then sends survivors `SIGTERM` and, once `ExitTimeOut` has
passed since `bootout` started, `SIGKILL`, checking each member's start
identity before every signal: the same bound systemd's `KillMode=control-group`
applies. If retirement is interrupted after `bootout`, the next `retire` of the
same job loads that record, merges any newly matched live members, finishes the
survivors, and removes the record only once every member is confirmed gone; a
corrupt or unsafe record fails closed before `bootout` or any signal. Members forked after the capture,
processes that left the group, and descendants of a crashed worker are handled
by the daemon's reconciliation marker sweep: when worker death is proven, every
same-user process whose `POHUNEK_RUNTIME_ID` marker equals exactly the lost
generation's runtime ID gets `SIGTERM`, then after `[sweep] grace_ms` `SIGKILL`,
each preceded by a start-identity check. On macOS the sweep is the primary
cleanup of such processes; on Linux it is a backstop. Uncertain evidence kills
nothing.

Failed or cancelled supervisor operations reconcile observed state before
retrying, so an uncertain commit cannot create a duplicate generation, and an
unavailable launchd (`gui/<uid>` missing, `launchctl` timing out) is reported as
`runtime_supervision_unavailable` without killing anything.

Workers receive only an allowlisted base environment from the daemon
(`service.toml` `[environment] allowlist`) and strip launchd variables
(`XPC_SERVICE_NAME`, `XPC_FLAGS`, `__CFBundleIdentifier`, `LaunchInstanceID`), so
an agent never sees the bare launchd `PATH` or the worker's own supervision
environment. `pohunek service install` gives the daemon job a `PATH` resolved by
one policy (bounded non-interactive login-shell discovery with the trusted
fallback directories it lacks appended, or that fixed fallback directory list
alone when discovery fails) and records it in `service.toml`; see the environment-resolution guide in
`docs/knowledge/guides/environment-resolution.md` (#102).

### Worker lifetime

The supported scope is the logged-in GUI session. Boot-before-login, root
services, privileged helpers, and `user/<uid>` headless domains are out of
scope.

- Closing a terminal or locking the screen is safe: every worker keeps its PID,
  PTY, and child.
- Logout or reboot ends the `gui/<uid>` domain and with it every job.
- After the next login launchd starts only the daemon agent. Reconciliation
  finds each worker's job absent while its journal still said live, sweeps the
  generation's leftover processes, and reports the session `lost` with
  `runtime_lost`. No worker is restarted automatically and no old generation
  is resurrected.
- Explicit native recovery (`session.resume`) stays a lifecycle action that
  starts a new generation.

Hosted CI cannot log out or reboot, so the manual procedure
`scripts/acceptance/macos-launchd-lifetime` records structured evidence for
screen lock, terminal close, logout/login, and reboot in
`docs/acceptance/100-launchd-lifetime.json` (schema in
`docs/acceptance/README.md`). The #100 lifetime item stays open until that
evidence from real hardware is committed. Every automatable launchd scenario
runs against the real `gui/<uid>` domain on the macOS CI runner, where a missing
domain is a hard failure rather than a skip.

### PTY portability

PTY work retains `portable-pty` and the existing attach protocol. Readiness is
one `poll(2)` implementation shared by both targets rather than a backend per
kernel, so the ordinary Linux gate exercises the same code the macOS runner
does and the two cannot drift apart. Cancellation is a self-pipe that is never
drained: once armed it stays readable, so the reader thread and every later
resize or attach snapshot all observe a forced output close rather than only the
first waiter.

The PTY root is its session's leader, and when it exits XNU drains the
controlling terminal, hangs up its foreground group and revokes every open
reference to it (`proc_exit`). On Darwin, then, descendants lose the terminal
the moment the root exits: output ends after the root's trailing bytes, and a
descendant that ignores the hangup keeps running detached. That is the standing
a Linux process has once it closes its terminal, so the post-exit drain window,
which exists for descendants still holding the PTY, only ever engages on Linux.
`tcflow` output suspension on the terminal device works natively, but the
snapshot quiescence barrier differs in one respect. Linux refuses PTY writes
while output is suspended, so every byte the terminal accepted stays readable
on the master. XNU keeps accepting writes into a suspended terminal's output
queue up to its high-water mark (about 2 KiB) and hides that queue from the
master (`ptcselect`/`ptcread`), so a blocking read issued after readiness was
reported would sleep until output resumes, and a drain that stopped at the
first empty read would let those old-geometry bytes cross the boundary. The
worker therefore keeps the master non-blocking on both targets, so a read never
parks with the ordering gate held, and at a resize or snapshot boundary it
counts the hidden queue with `TIOCOUTQ` on the terminal. When bytes are held,
it briefly lets output flow under the same gate, reads exactly the counted
bytes into the terminal model, and suspends output again before the geometry
changes; bytes the child writes after the count are live output, as they are
for a Linux writer that blocked on the suspension. If the counted bytes do not
arrive within a bounded settle window, the resize or snapshot fails with a
retryable error and changes nothing. The Darwin process
backend reports an exited but unreaped process with its identity, as procfs
does, which is what lets a stop prove the retained root still owns its process
group before signalling it.

Readiness classification is deliberate rather than inherited: cancellation wins
over output, a hangup arriving together with buffered bytes still delivers
those bytes, hangup and error send the caller to read — which is where end of
stream and I/O failures are surfaced — and a descriptor the kernel reports as
invalid is a typed failure instead of a wake that would repeat forever. Output
quiescence, bounded backpressure, replay ordering, read-after-exit drain, input
deduplication, and resize ordering are invariants.
The subprocess launcher remains an integration harness, never production
durability.

## Clients, integrations, and distribution

Agent integration install/status/doctor/uninstall behavior must be real on
macOS, including no-clobber transactions and rollback. A missing runtime is not
a passing compatibility test. Client work includes a deliberate shell/PATH
policy, terminal launch, native key bindings, Keychain-backed credentials,
notifications, browser, and clipboard integration. The GUI keeps the existing
headless `gui-core` split.

The owner WebUI remains the Bun gateway with private binding, origin,
WebSocket, and reconnect protections, but its code, packaging, and acceptance
are owned by `zajca/pohunek-work` ([#415](https://github.com/zajca/pohunek/issues/415)).
This repository ships the daemon protocol, the `WsTransport` SDK client, and a
loopback test relay in `@pohunek/testkit/bun-relay`; it does not ship the web
gateway or SPA. Core release artifacts are native, ad-hoc signed, and carry a
GitHub build-provenance attestation; they are distributed through a Homebrew
formula and direct download (see the decision record below).
`zajca/pohunek-work` signs the `.app` bundle it publishes, because casks are
quarantined. Gatekeeper behavior, upgrades with live sessions, and uninstall
behavior are part of release acceptance, not follow-up polish.

### Decision record: ad-hoc signed core artifacts (2026-10-03)

Core macOS artifacts (`pohunek-cli-<v>-aarch64-apple-darwin.tar.gz` and
`pohunek-daemon-<v>-aarch64-apple-darwin.tar.gz`, each with a `.sha256`) are
ad-hoc signed (`codesign --sign -`, identifier
`io.github.zajca.pohunek.<name>`), record `signing adhoc` in the `MANIFEST`, and
carry a GitHub build-provenance attestation like every other release asset
(`gh attestation verify <file> --repo zajca/pohunek`). They are distributed
through the `zajca/homebrew-pohunek` formula and direct download. Developer ID
signing and notarization are out of scope for core.

Reasons:

- No Apple Developer account exists to issue a Developer ID certificate or a
  notary API key.
- A release job that requires those credentials and fails closed when they are
  missing kept every release run red and never published a macOS archive. A
  fallback that signs only when the secrets exist would be fail-open.

Costs, accepted and documented in the
[macOS install runbook](../knowledge/runbooks/install-on-macos.md):

- An ad-hoc signature has no stable designated requirement, so macOS may ask
  again whether `pohunek` may access its `pohunek-relay` Keychain items after an
  upgrade; "Always Allow" applies to that build only.
- A file downloaded through a browser carries `com.apple.quarantine` and
  Gatekeeper blocks it because it is not notarized. Homebrew formula installs and
  `curl` downloads set no quarantine attribute.

Public macOS support still requires the acceptance gate below.

## Dependency and target audit

The #95 lockfile review records these relevant versions: `portable-pty` 0.9.0,
`nix` 0.28.0/0.29.0, `rustix` 0.38.44/1.1.4, Iced 0.14.0, Keyring 3.6.3,
`zbus` 4.4.0/5.16.0, and `reqwest` 0.12.28 with rustls. Keyring's Secret
Service backend and systemd D-Bus dependencies are Linux-only; Keyring's
Apple-native backend selects Security Framework on Darwin. Iced's Wayland and
Linux theme-detection features are Linux-only while the portable renderer stays
available. File locking still uses reviewed OS primitives rather than a new
cross-platform locking dependency.

Native CI runs on a pinned Apple Silicon macOS runner label, verifies
`uname -m`, uses the locked graph, treats warnings as errors, and compiles/tests
`pohunek-platform` (including the real-launchd suite), `pohunek-paths`, the
portable filesystem contract, `pohunek-session-worker`,
`pohunek-service-config`, `pohunek-daemon`, and `pohunek-cli` with the macOS 14
deployment target, after requiring the `gui/<uid>` launchd domain. The `plist`
crate is a macOS-only dependency of `pohunek-platform`; `zbus` is Linux-only. Full application and release
gates are added with their real native backends; shared contract CI must not
masquerade as complete host support.

## Delivery model

The GitHub tracker orders the work from the completed shared platform and secure
path foundations through native process and peer identity, PTY portability,
launchd, integrations, clients, distribution, and final native acceptance.
These are work items within one complete release scope. The owner decision
in the status line supersedes the rule that no merge advertises partial macOS
support. macOS on Apple Silicon is supported; the open items of #100 and
#102-#105 are ordinary follow-ups.

## Release acceptance

The final gate exercises local create/attach/input/resize/stop, terminal and UI
closure, graceful and forced daemon restart, upgrade, worker failure isolation,
PID reuse, forged identity reports, unsafe paths, concurrent installers, disk
failures, logout/reboot, sleep/wake, NetBird outage and reconnection, native GUI,
owner WebUI (accepted in `zajca/pohunek-work` against this repository's release),
all supported agents, and install/upgrade/uninstall with live
sessions. It records OS, architecture, hardware, deadlines, and resource use,
including at least 20 concurrent sessions and five simultaneous attaches.

Missing native hardware, launchd login context, or pinned
agent runtime is a visible open gate, never a green skip. The owner decision in
the status line supersedes the rule that public macOS support waits for #105.
