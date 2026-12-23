---
type: Guide
id: guide/remote-hosts
title: Remote hosts
description: Use host discovery and host-qualified targets to inspect and operate Pohunek across configured overlay peers.
source_kind: manual
intents: [setup, project, debug, help]
---

# Remote Hosts

This guide documents the current protocol-v4 owner path over configured
overlays. The [optional team relay](../concepts/team-relay.md) lives in its own
repository and provides no remote-host enrollment, routing, attach, or
team client; it does not alter the owner path described here.

## Overlay configuration

A host works over one overlay provider, or over NetBird and Tailscale together
(see [Run NetBird and Tailscale together](tailscale.md#run-netbird-and-tailscale-together)).
Without configuration that is NetBird on TCP port 18722. The optional owner-private file
`~/.config/pohunek/overlays.toml` (`$XDG_CONFIG_HOME/pohunek/overlays.toml`)
sets the provider and the port for the CLI, the daemon and Rust clients alike:

```toml
providers = ["netbird"]   # or "tailscale"
port = 18722
status_timeout_secs = 10  # optional
read_connect_timeout_ms = 1500  # optional; read-only connect and resolution, 100..=10000
read_deadline_ms = 3000         # optional; per-request read-only deadline, 100..=60000
connecting_stale_secs = 10      # optional; how long a Connecting peer stays dialable, 1..=120
```

- `read_connect_timeout_ms` and `read_deadline_ms` bound one single-shot
  read-only call (`session list`, `session inspect`, `session screen`,
  `session detection`, `host inspect`, `host governance inspect`,
  `notifications list`, `health`/`status`, `project list`). The connect value
  defaults to 1500 ms and the per-request deadline to 3000 ms; a deadline
  shorter than the connect timeout is refused, and a paged read spends the
  deadline per page, not as one total. Every other command that names a host
  keeps the 5 s client defaults and is never cut at the read budget: waiting and
  streaming calls, mutations, and the own-overlay-name check before dispatch. A
  local command, read or mutation, never loads `overlays.toml`. A peer that
  accepts the connection and never answers ends with `request_timeout` at the
  read deadline; a provider that outlasts the connect budget during the
  resolution of a read fails with its own `<provider>_state_unavailable` code,
  not with a daemon timeout.
- A peer whose provider state is `Disconnected`, or `Connecting` for longer than
  `connecting_stale_secs` (default 10 s, measured on the provider's last status
  update against the time the snapshot was taken), fails before dialing with
  `host_unreachable` and the observed state in the message. `Idle` peers stay
  dialable: the dial wakes them. One CLI invocation reads the provider status
  once and shares it across every host it resolves; a command that outlives
  `connecting_stale_secs` reads it again, and the daemon always reads it fresh.
- The three keys are additive: an older binary refuses an `overlays.toml` that
  sets one of them (`deny_unknown_fields`) and its daemon will not start, so a
  rollback must drop them from the file first.

- `providers` lists one or both ids, `netbird` and `tailscale`, each at most
  once; the list order is the registry order. An empty list, an unknown id and
  a repeated id are refused with `overlay_configuration_invalid`. With both ids
  on Linux, `pohunek doctor` warns about the Tailscale firewall rule
  ([guide](tailscale.md#run-netbird-and-tailscale-together)).
- `port` is optional and must be in `1..=65535`; it is the port the daemon
  listens on and the CLI dials, on every host that reads the file.
- `status_timeout_secs` is optional, in `1..=120`, default 10: the longest the
  provider status command (`netbird status --json`, `tailscale status --json`)
  may run. A command still running then is killed and reaped with any process it started, and the probe fails
  as `<overlay>_state_unavailable` ("did not answer within"), so a wedged
  overlay daemon cannot hang host listing, discovery, `--host` resolution or the
  daemon's listener retry, which tries again on its next attempt. The host
  resolution and discovery budgets are never shorter than this deadline plus
  two seconds, so the provider is reported unavailable rather than the whole
  operation timing out. The probe is also killed with its helpers when the
  CLI is interrupted or exits. The group is sent `SIGKILL` in up to three passes on the
  deadline and cancel paths, and in one pass by the supervisor when the CLI
  dies or the command ends; on macOS a process that forks at the very instant
  of a signal can escape the passes. A `--host` command probes the provider
  twice (is the name this machine, then resolve the peer), so a wedged
  provider costs it up to two of these deadlines.
- A peer address that the status lists for another peer or for this machine
  (for Tailscale, any address of a node) is not used for routing. Selecting any of those peers (or the address) is
  `overlay_host_ambiguous` with every peer that lists it; `host list` and
  `host discover` show them as `candidate` records without an address and with
  `reason = address_ambiguous`.
- `host.discover` is hard-bounded at 1500 peer records: above the bound, or when
  the reply would exceed one control line, the daemon answers
  `host_discover_too_large`, and a peer-supplied field over its cap (`name`
  63 B, `fqdn` 253 B, `peer_id` 64 B, `daemon_version` 32 B) is omitted and
  named in the record's `reason` (`identity_too_large`,
  `daemon_version_too_large`) instead of being echoed. The local record's
  `reason` is a probe code instead: `local_probe_timeout`, `local_probe_failed`
  or `local_daemon_error` (the probe's error detail stays in the daemon's WARN
  log).
- When nothing exists at `overlays.toml`, the defaults apply and the directory
  is not inspected (a symlinked or group-writable `~/.config` is fine): there
  is no configuration to trust, and a writer in an unsafe directory can only
  make a file appear, which is then refused, or delete it, which falls back to
  the NetBird default. When anything exists at that path (file, symlink, FIFO),
  every component of the directory path (`~/.config` included) must be a real
  directory, not a symlink, owned by you or root and not writable by other
  accounts. The file must be a regular file owned by you with mode
  `0600`, UTF-8, at most 64 KiB, with no unknown key.
- Any violation is `overlay_configuration_invalid`; the message names the file
  and a line number, never a value from it. `pohunekd` exits with the same code
  before it takes a lock or touches its store.
- The daemon reads the file at start, so restart it after a change (restart
  the service unit with the service manager; live workers keep running).
- `POHUNEK_REMOTE_PORT` overrides `port` in the process that sees it, for
  development and tests. A service-started daemon does not receive it; put a
  port both sides must use in the file.
- `pohunek doctor` checks the configured overlay and compares the file with the
  running daemon; see [Diagnostics](#diagnostics).
- With `providers = ["netbird"]` the owner can also list static peers under
  `[netbird.static_peers.<name>]`, each with `address`, `fqdn` and `host_id`;
  see [Static peers](#static-peers).
- A daemon of an older release ignores the file and binds the environment value
  or 18722, and so does a client of an earlier release (a CLI on another host,
  a Rust client pinned to an earlier tag such as the `pohunek-work` gateway).
  Upgrade every client and restart every daemon before you set `port`, or those
  clients dial a port nothing listens on; a pinned client adopts the file when
  it bumps its pin.

### Static peers

With `providers = ["netbird"]` the owner can list static peers under
`[netbird.static_peers.<name>]`, each with `address`, `fqdn` and `host_id`.
The entries are used only while NetBird withholds its detailed status from
this account (NetBird 0.83+ restricted overview, daemon status `Connected`);
when the full status is available it wins and the table is cross-checked
(a table that contradicts it fails as `overlay_configuration_invalid`).
Before any other request the client asks `host.governance.inspect` and
requires the reported host id to equal the pinned one; a mismatch is
`host_identity_mismatch` and the connection drops. A raw address never
matches the table, and static peers never appear in `host discover` or
`host list`. `[netbird]` takes `subnet` (an IPv4 network inside `100.64.0.0/10`,
from `100.64.0.0/10` itself to `/30`), and `[netbird.static_peers.*]`
is required with it. The host id is required; at most 32 entries. The key
must be a lowercase DNS label other than `local`, and the {key, first fqdn
label} sets of two entries must be disjoint. The distinctness of `address`,
`fqdn` and `host_id` across entries is likewise required; the `fqdn` is a
lowercase DNS name of at least two labels, at most 253 bytes, with no
trailing dot. The `address` must lie inside the subnet and not be the
network or broadcast address. Error messages name the entry key and never
a value from the file.

The trust anchor is the owner-chosen `host_id`: it names the exact daemon
that must answer at the static `address`, verified by
`host.governance.inspect` before any other request.

- **Accounts that do not own the connection.**
  1. Why: NetBird 0.83+ gives peers and this host's address only to the
  profile's single owner and root. Group ownership does not exist. On a
  headless host nobody owns the default profile (NetBird auto-claims it
  only for a console user), so every non-root account is restricted.
  `netbird profile list --show-owner` shows the owner.
  2. Static peer (recommended for a service account): find the subnet and
  the peer `fqdn` from `netbird status --json` run as the owning account
  (or from the Dashboard's settings); the host id from `pohunek host
  governance inspect local --json` on the peer. On the peer the selector
  is `local`. The pin compares the host id the dialled daemon reports with
  `host.governance.inspect` against the pinned one before any other
  request; a different id is refused as `host_identity_mismatch`. The pin
  does not protect against a different mesh member that took the pinned
  address and reports the pinned host id itself (the id is self-reported
  and not detected). `host_identity_mismatch` means the dialled daemon
  does not report the pinned host id: run `pohunek host governance inspect
  local` on the peer and correct the `address`/`host_id`. The static-peer
  table covers only connections this account opens: this account's own
  `pohunekd` still has no NetBird address and serves local-only, which
  `pohunek doctor` reports as its `overlay_netbird_listener` check with no
  listener address.
  3. Give the connection to the account that needs it with `sudo netbird
  profile claim <profile> --owner <account>`: that account becomes the
  only owner. It can then connect, disconnect and reconfigure the NetBird
  connection, and the previous owner loses full status. Use it when that
  account is the only user of the connection, or when its daemon must
  serve over NetBird. See the [profile
  ownership](https://docs.netbird.io/client/profile-ownership)
  documentation.
  4. `NB_DISABLE_PROFILE_OWNERSHIP=true` with `--allow-group` removes
  NetBird's isolation between local users (NetBird: single-user devices
  only). Pohunek does not recommend it.
  5. Holding NetBird below 0.83 drops NetBird's local IPC authorization and
  is not a supported fix.

### Diagnostics

- `pohunek doctor` runs one `<overlay>_cli` check for each configured overlay
  (`netbird_cli` with the default). A provider CLI that is missing or untrusted
  is a `fail` when `overlays.toml` lists the provider, with the fix in the
  detail (install it, or remove the provider from the file and restart the
  daemon), and a `warn` for the NetBird default of an absent file.
- The daemon adds `overlay_<overlay>_listener`: the port it was configured with
  and the listener address the provider reports now. It is the provider's state,
  not proof that the daemon has bound the address; the daemon log says
  `serving control protocol over overlay` once it has.
- `overlay_config` compares the file with the running daemon. A change to
  `overlays.toml` applies after a daemon restart, so a difference reads
  "restart the daemon to apply". A `POHUNEK_REMOTE_PORT` in your shell changes
  the port the CLI would use and is named in the warning.
- A refused or timed-out connection to a resolved peer reports
  `host_unreachable` with the overlay, the address and the port that were
  dialled, for example `overlay netbird at 100.64.0.8:18722`. When the overlay is
  known the hint adds that the remote host's `overlays.toml` must list it: a host
  whose daemon works over another overlay does not listen on this one.

Remote behavior is host-aware. The CLI uses `--host <host>` for commands that
target a host, and session targets can use `<host>/<session-id>`.

Opt-in dynamic shell completion (`pohunek setup completions <shell> --dynamic`)
uses the same model. Host candidates come from the owner-private discovery
cache. Every reachable remote has a provider-qualified
`<overlay>:<address>` candidate; a short name is offered only when exactly one
reachable route owns it. Completion never resolves a collision by choosing the
first cache record. For a session target, an explicit `host/id` prefix wins,
then `--host`, then `local`; completion performs a bounded live `session.list`
query and emits no diagnostics when discovery or a daemon is unavailable.
Static completion is the default and performs no discovery or daemon I/O.

Use these commands for orientation:

- `pohunek host discover --json` to enumerate configured overlay peers and probe
  daemons. Each record carries its overlay, optional provider peer identity,
  address, and that overlay's effective daemon port. Address-less peers remain
  visible as candidates instead of being discarded. This machine is listed first
  as a record with `"local": true` for each overlay that reports its identity; a
  consumer that fans out to all hosts adds the explicit local target through its
  Unix socket and skips that record, so this machine is contacted once. A remote
  `--host` is resolved once per operation that opens several connections
  (`attach`, `assistant`, `session output`, `session wait`, and every
  `session <action> <name>` command that looks the session name up first) and
  pinned to the peer identity it selected, so a renamed short name is never followed midway; a
  peer with no peer id and no FQDN fails with `host_identity_unpinnable`.
  A static peer (owner-configured in `overlays.toml`, see [Static peers](#static-peers))
  is never
  listed by these commands; it is resolved on demand by `--host` only.
- `pohunek host list --json` to list known live peers. These commands need the
  local overlay CLI/state, but do not connect to local `pohunekd`; a short
  owner-private cache avoids repeated probing, and `--refresh` bypasses it.
  Status loading and peer probes are bounded by a complete discovery deadline.
- `pohunek host inspect <host> --json` to inspect one host's daemon
  capabilities.
- `pohunek host governance inspect <host> --json` to read the selected daemon's
  safe stable host identity and local governance state. The route selector is
  not the returned `HostId`; preserve each for its separate purpose. This call
  is read-only and does not imply that the remote host is enrolled with a relay.

Remote session creation should use a registered project or an explicit
repository path valid on the remote host. Non-local starts preserve the existing
confirmation model; non-interactive remote starts require `--yes`.

Durable notifications keep the same host-authoritative model. Each daemon owns
only its local notification store, and cross-host notification views are
client-side fan-out. `pohunek notifications list --all-hosts` queries the local
daemon plus reachable daemon peers discovered directly from local overlay state, then
renders per-host successes and structured per-host errors. The matching watch
command with `--all-hosts` opens one subscription per reachable host and streams
notification create, update, and delete events as they arrive. Its `--session`,
`--kind`, and `--status` (or `--unread`) filters run client-side on every host's
stream.

A remote daemon outage does not imply that its sessions stopped. Per-session
workers continue on that host, but clients cannot attach until the replacement
daemon completes reconciliation and becomes ready. After reconnection, inspect
`runtime.state`, `worker_id`, and `worker_instance_id`; `live` with the same runtime id
is continuity, while `lost` means the remote PTY generation is gone.

`pohunek notifications list` and `watch` fan out with `--all-hosts`; there are
no per-record actions, policy or retention commands to target a host.

The assistant design keeps the same boundary. A remote assistant must use the
bundle of the assistant context package installed on the remote host, and that
bundle must be readable by the selected remote agent profile.

The Hermes operator uses the same direct overlay path but never performs host
discovery on a model's behalf. Its policy allows only explicitly listed hosts;
a wildcard requires explicit install-time confirmation. See
[Hermes operator](hermes-operator.md#access-policy-and-targets).

Unqualified names that resolve in more than one overlay fail closed
(`overlay_host_ambiguous`); the `recover` hint offers `<overlay>:<name>` for
each overlay that matched exactly one peer, followed by the `peer~` and `fqdn~`
selectors. `pohunek host list` shows OVERLAY and FQDN columns and keeps the rows
of one machine on two overlays next to each other, unmerged (stable host
identity is #81). Clients
keep the overlay-qualified stable peer identity and discovered port for display,
caching, reconnects, and external attach. Each new connection re-resolves that
identity through current provider state; only control and raw attach opened by
one SDK client reuse its exact selected socket endpoint. The explicit
`<overlay>:<selector>@<port>` form carries the discovered port without trusting
a cached IP. Generated selectors encode typed identities as unpadded base64url:
`peer~<base64url>` for provider peer IDs and `fqdn~<base64url>` for the fallback.
Providers must resolve the requested identity field explicitly, so an FQDN can
never fall through to a colliding peer ID or short name. This keeps raw `/`, `+`,
`=`, and `@` characters out of target and exact-port grammar.
A socket-address literal cannot bypass current overlay membership. NetBird uses
`publicKey` or legacy `pubKey` as `peer_id`; when absent, `peer_id` stays null
and clients fall back to FQDN. A client that tunnels to remote peers should force a
new local-daemon discovery before each remote tunnel upgrade and refuse an
identity that no longer owns the cached address. A bare IPv6 literal such as
`fd00::2` remains an unqualified selector; only an explicit configured-overlay
prefix such as `netbird:fd00::2` qualifies it. A failure in one configured
overlay does not hide healthy peers from another overlay; discovery reports an
error only when every provider fails.

The TypeScript SDK resolves a host route by asking the local daemon:
`host.resolve` applies the same selector rules as the CLI and returns this
machine (`local`, the empty route or its own overlay name) or one peer with an
identity-pinned route, so the SDK holds no copy of the rules. The method is
served on the local Unix socket only. `resolveHost`, `connectHost` and the remote
form of `attachRaw` use it (`docs/public-api.md`, TypeScript SDK).

## Moving a session to another host

Sessions move between hosts that reach each other over an overlay; an SSH host
is not a target. Both hosts allow it once: the sending one with `pohunek move
allow-to <host>` in the repository, the receiving one with `pohunek move
allow-from <host>`. `pohunek session move <host>` asks for the first and prints
the second. With `allow-to <host> --prepare` the sender also sends each finished
turn ahead, so that `pohunek session take-over` on the receiver can start the
session while the sender is off. `pohunek
session move --help` lists the options.

A command that `pohunek` prints about a moved session is complete: it names the
host with `--host`, or reads `on <host>, run: <command>` when that host takes it
only from itself (`move allow-to`, `move allow-from`, `session take-back`,
`session take-over`). Pairing a host again, after a reinstall, replaces its
earlier entry, and what that entry allowed is added again with `--project`.

## SSH hosts

A machine the owner already reaches with `ssh` needs no overlay. The
owner-private file `~/.config/pohunek/hosts.toml`
(`$XDG_CONFIG_HOME/pohunek/hosts.toml`) names the transport of such a host:

```toml
[[host]]
name = "box"                  # typed after --host
transport = "ssh"
ssh_host = "box.example.net"  # the ssh destination
ssh_user = "owner"            # optional; becomes owner@box.example.net
ssh_port = 2222               # optional; passed as -p
options = ["IdentitiesOnly=yes"]   # optional; must be an admitted key, see below
```

A `transport = "overlay"` entry is also accepted and behaves exactly like an
unconfigured name. Every connection of an SSH host runs

```text
ssh -T -o BatchMode=yes -o StrictHostKeyChecking=yes -o ConnectTimeout=<s> \
    [-p <port>] [-o <Key=Value>...] <destination> pohunek bridge
```

and `pohunek bridge` on that machine forwards its standard streams to the
machine's owner-only daemon socket. The remote daemon therefore accepts an
ordinary local owner connection: no listener, no new wire verb and no new
authentication mode exist for SSH, and the only access control beyond the
socket's own permissions is the SSH server's. Discovery is unchanged — `host
discover` and `host list` list overlay peers only — and an SSH host is never
resolved through an overlay, while `--all-hosts` fan-outs do include every host
configured as SSH.

**Host key policy.** The two `-o` values above are always sent first, OpenSSH
keeps the first value it is given, and a command-line value wins over
`~/.ssh/config`, so neither `BatchMode` nor `StrictHostKeyChecking` can be
switched off by `hosts.toml` or by your own config.

That is the whole of the guarantee. `ssh` still reads the rest of your
`~/.ssh/config` for the destination, and a trust key set there —
`KnownHostsCommand`, `UserKnownHostsFile`, `GlobalKnownHostsFile`,
`HostKeyAlias`, `RevokedHostKeys`, `HostKeyAlgorithms`, `ProxyCommand`,
`ProxyJump` — is honoured, and can change which key
`StrictHostKeyChecking=yes` accepts or where it is looked up. This client does
not read, police or override that file: whoever sets such a key there has
decided what that `ssh` trusts, and this transport's pinning does not reach it.


The `options` list is an allowlist of keys that cannot influence which host key
the `ssh` client trusts: `ConnectionAttempts`, `ServerAliveInterval`,
`ServerAliveCountMax`, `TCPKeepAlive`, `IdentityFile`, `IdentitiesOnly` and
`CertificateFile` (`pohunek_client::ADMITTED_OPTION_KEYS`).
Every other key is refused when the file is read with `ssh_option_not_allowed`,
which names the key and never a value from the file; that includes
`StrictHostKeyChecking`, `BatchMode`, `UserKnownHostsFile`,
`GlobalKnownHostsFile`, `KnownHostsCommand`, `HostKeyAlias`, `RevokedHostKeys`,
`VerifyHostKeyDNS`, `CheckHostIP`, `UpdateHostKeys`, `HostKeyAlgorithms`,
`ProxyCommand` and `ProxyJump`. There is no opt-in: a denylist of trust keys
would go stale with the next OpenSSH release, so the list is built the other way
round. A key the transport emits itself is refused the same way: `ConnectTimeout`
is derived from the caller's connect budget and sent first, so an entry value
would be shadowed without a word. A host this account does not know yet is added
to the file `ssh` reads for it — by default `~/.ssh/known_hosts` — after the
fingerprint is verified out of band; this client never trusts a key on the
owner's behalf and never writes `known_hosts`.

The file follows the `overlays.toml` rules: absent means no configured host and
nothing is inspected; when it exists, the directory path holds no symlink and is
owned by you and not writable by other accounts, and the file is a regular file
owned by you with mode `0600`, UTF-8, at most 64 KiB, no unknown key, at most 64
entries. A refusal is `host_configuration_invalid` and names the file and at
most a line number. A local command never reads the file, and a host configured
as SSH never consults the overlay, so neither a broken overlay nor a broken
`hosts.toml` can break the other route. A missing `ssh` client is
`ssh_unavailable`.

The account of the SSH session must own the remote daemon's socket, and the
release's `pohunek` binary must be on that session's `PATH`, because the ssh
server runs `pohunek bridge` there.

```bash
pohunek --host box session list
pohunek --host box attach s-01J00000000000000000000000
pohunek notifications watch --all-hosts
```

An SSH host answers every command as an overlay peer does, including `--json`,
the `attach` menu, `Ctrl-]`, the automatic reattach after a dropped stream and
the per-host `--all-hosts` output.

## macOS hosts

A Mac is a first-class host on the same direct overlay path; there is no
macOS-specific routing, bridging, or relay mode.

- **Finding the `netbird` CLI.** The daemon (a launchd job) and the CLI (a shell) each locate `netbird` in their own
  process: first the process `PATH`, then the trusted install directories
  (`/opt/homebrew/bin`, `/usr/local/bin` among them). An executable another
  account could replace is never used; a user-owned directory the `admin` group
  can write, such as the stock Homebrew `bin`, is accepted (see
  [environment resolution](environment-resolution.md)). `pohunek doctor` reports `netbird_cli`
  through the same lookup. Its warning has several causes: read the detail. A
  "not installed" detail means no `netbird` exists on the search path; an
  "unusable: found <path> but not trusted: <reason>" detail means a candidate
  was found and refused, so fix the ownership and permissions the reason
  names. A "local netbird state is unavailable" or "no netbird address resolved"
  detail means the CLI was found but is not logged in, its daemon is down or it
  did not answer in time. When the daemon answers, the entry reads
  `local: ...; daemon: ...` and the worse status wins: read each side, because
  a warning from one process does not prove the other cannot find the CLI.
  On nix-darwin, `/run/current-system/sw/bin/netbird` is accepted when the
  `current-system` link and its macOS system directory have trusted ownership;
  Pohunek then runs the verified canonical target.
- **Tailscale.** With `providers = ["tailscale"]` the host works over a
  tailnet. Pohunek runs `tailscale status --json` (found like the `netbird` CLI
  above; on macOS a stock Homebrew prefix's CLI is found, the App Store and
  standalone builds are refused, and a running `tailscaled` and the listener
  are not verified, see the [Tailscale guide](tailscale.md)); it
  never enables Tailscale because its CLI is installed. The daemon listens on the
  node's IPv4 address and only while Tailscale is `Running` on a kernel
  interface: userspace networking (`tailscaled --tun=userspace-networking`) has
  no interface to bind. Discovery and host resolution report it as
  `tailscale_state_unavailable`; the listener has no address
  (`tailscale_listener_address_missing`), and `pohunek doctor` names userspace
  networking as the reason in `tailscale_cli` and `overlay_tailscale_listener`.
  See the [Tailscale guide](tailscale.md). Peers
  that are expired, not in the network map or flagged `ShareeNode` (nodes of
  users you shared a machine to) are not selectable; nodes other users share
  into your tailnet are; tagged peers are. Name a peer by its short MagicDNS name, its
  full name, `tailscale:<name>` or its node ID. The remote listener has no
  authentication beyond reachability, so tailnet ACLs decide who can reach it.
  Allow TCP on the configured port between your hosts.
- **The listener.** The daemon binds its overlay listener only to the address
  the overlay reports for this host and re-binds when that address changes. The
  Unix socket stays available while the VPN is down, starting, or
  reconnecting; local clients are unaffected.
- **Sleep and wake.** Nothing runs while the Mac is asleep; its sessions
  continue after wake. Remote clients see the connection drop, retry with a
  capped exponential backoff, and resynchronize from a fresh snapshot. A
  request that failed while the host was unreachable is never replayed on the
  new connection, so a session is not created twice and committed input is not
  sent again. After wake, compare `worker_instance_id` before and after: the same id
  is continuity.
- **Troubleshooting.** Run `netbird status` (or `tailscale status`) in the same
  shell. Without an `overlays.toml` the NetBird default is not retried: if the
  daemon logged `overlay CLI missing; listener disabled`, fix the CLI lookup
  above and restart the daemon. For an overlay listed in `overlays.toml` the
  daemon logs `overlay CLI missing; serving local-only and retrying` and binds as
  soon as the CLI is found. For a VPN that was not ready, wait one retry
  interval and look for `serving control protocol over overlay`.
  - **NetBird 0.83 non-owner account.** Run `netbird profile list --show-owner`;
    then follow the static-peer or `netbird profile claim` path in the section
    above and read the `recover` text of `netbird_state_restricted`.

The future public team relay does not replace this direct overlay model and does
not require NetBird. After host enrollment and transport work land, an enrolled
`pohunekd` will initiate its own userspace WireGuard link and all control and
attach streams to one relay. Independently
approved `HostShare` records can expose bounded project, profile, operation, and
resource capacity to multiple teams. Local and direct-overlay sessions remain
owner-only and never appear through the relay; only sessions created through a
share are eligible. Until the host-link, routing, and team-client work described
in the relay repository (see the [team-relay concept](../concepts/team-relay.md))
lands, use only the owner commands documented above for remote hosts.
