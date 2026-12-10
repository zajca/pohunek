---
type: Guide
id: guide/tailscale
title: Tailscale overlay
description: Run Pohunek hosts over a tailnet instead of NetBird, on Linux and, for the CLI lookup, on macOS with Homebrew, the selectors that name a peer, and the error codes that explain a failure.
source_kind: manual
intents: [setup, debug, help]
---

# Tailscale Overlay

NetBird is the default overlay. Tailscale is a supported opt-in overlay with the
same direct owner path: `pohunekd` listens on the node's tailnet address, the
CLI and the SDKs dial it, and no relay or SSH bridge is involved. This guide
covers what differs from NetBird. [Remote hosts](remote-hosts.md) covers
everything the two overlays share (discovery, `--host` routes, diagnostics).

## Turn it on

A host works over one overlay, or over NetBird and Tailscale together ([Run
NetBird and Tailscale together](#run-netbird-and-tailscale-together)). Write the owner-private
`~/.config/pohunek/overlays.toml` (`$XDG_CONFIG_HOME/pohunek/overlays.toml`),
mode `0600`, in a directory only you can write:

```toml
providers = ["tailscale"]
port = 18722              # optional, 1..=65535
status_timeout_secs = 10  # optional, 1..=120
```

The daemon reads the file at start. Restart it after a change: restart the
service unit, and live workers keep running. Set the file on every host the
CLI reaches and on the host that runs the CLI: a client and a daemon that
configure different overlays or ports do not find each other. A host that still
runs the NetBird default does not listen on the tailnet.

Pohunek never starts, stops or logs in Tailscale. It only runs
`tailscale status --json` and reads the node's own state and its peers.

## Install the Tailscale client

- **Linux.** Install the distribution package, start `tailscaled` and join the
  tailnet with `tailscale up`. Reading status needs no `--operator` setting, so
  the account that runs `pohunekd` needs no extra Tailscale permission. The
  `tailscale` binary must be on the `PATH` of the process that runs `pohunekd`;
  Linux has no fallback directories. A service-started daemon uses the `PATH`
  of its service manager: when the client lives in `/usr/local/bin`, make sure
  that directory is on it, and check the `tailscale_cli` entry of `pohunek
  doctor`, which reports what the daemon itself finds.
- **macOS (Apple Silicon, Homebrew).** `brew install tailscale` installs the
  command-line client. In a stock Homebrew prefix, where `bin` and `Cellar` are
  owned by you, belong to the `admin` group and are not writable by others,
  Pohunek finds the client in `/opt/homebrew/bin` and runs it: the link, its
  keg directory and the binary all have to pass the trust rule (see
  [environment resolution](environment-resolution.md)). A prefix whose `bin` or
  `Cellar` is owned by root or another account and writable by the `admin`
  group (such as an MDM-managed Homebrew), or a daemon that runs as root, still
  gets `tailscale_cli_missing`.
  The lookup, `pohunek doctor` and `host list` were checked against a Homebrew
  `tailscale` on a real Mac with no `tailscaled` running: `tailscale_cli` is
  `warn` with "local tailscale state is unavailable", `host list` fails with
  `tailscale_state_unavailable` instead of `tailscale_cli_missing`, and the
  daemon logs "overlay state unavailable; serving local-only". Pohunek does not
  start `tailscaled`: run it yourself (the formula needs a root service) and
  join the tailnet. No part of a running `tailscaled` is verified on macOS,
  neither the client side (status, peers, `host list`, `--host`) nor the
  listener on the tailnet address; that check needs a root `tailscaled`. The App
  Store and standalone builds are refused, because their command-line tool
  lives below `/Applications`, a root-owned directory the admin group can
  write: `host list` fails with `tailscale_cli_missing`, the doctor reports
  `tailscale_cli` as `fail`, and the daemon binds no listener. A Mac keeps
  working over NetBird and reaches Tailscale hosts only through a Linux host.
  Tracked in [#1583](https://github.com/zajca/pohunek/issues/1583).
- **Headscale and other control servers.** Pohunek reads only the local client's
  status, so a self-hosted control server needs no Pohunek setting. Point the
  client at it (`tailscale up --login-server=<url>`) and keep the rest of this
  guide. The 0.37 acceptance run used Headscale v0.29.5 with Tailscale 1.104.2
  clients on Linux (`docs/acceptance/1112-tailscale-overlay.json`).

## What the host must look like

The daemon binds only the node's own tailnet IPv4 address (`100.64.0.0/10`,
never the ChromeOS block or the service addresses), and only while Tailscale is
`Running` on a kernel interface. In every other state the Unix socket keeps
working, nothing is bound on the overlay and the daemon retries.

- **Userspace networking is not supported.** `tailscaled
  --tun=userspace-networking` has no interface, and a dial to a `100.64.0.0/10`
  address would leave through the default route, where that range can belong to
  an unrelated network. Pohunek treats the node as having no address. Run
  `tailscaled` with a TUN device.
- **The node must be logged in and running.** `NeedsLogin`, `NeedsMachineAuth`,
  `Stopped`, `Starting` and any state a newer client adds all leave the
  listener without an address; the daemon binds as soon as the state changes.
- **The node needs an IPv4 address.** An IPv6-only node has no listener.

## Name a peer

All forms below work for `--host`, and for the SDK's host routes:

| Selector | Meaning |
|---|---|
| `build-2` | the short MagicDNS name (first label) |
| `build-2.tail1234.ts.net` | the full MagicDNS name, without the trailing dot |
| `tailscale:build-2` | the same, restricted to this overlay |
| `nABCDEF1CNTRL` | the stable node ID; it survives re-keying |
| `100.64.0.8` | a node address, accepted only when the current status lists it for exactly that peer |

A peer is selectable when it is in the network map, its key has not expired,
and Tailscale assigned it an address from its range. A tagged peer is
selectable. `HostName` is never used, because the OS hostname is not unique and
not authenticated. An ambiguous name is refused with the candidates listed.

`ShareeNode` marks a node that belongs to a user this tailnet shared a machine
to. Those nodes are not selectable. A machine another tailnet shared into this
one carries no such flag and is selectable like any other peer.

An offline peer is listed without an address and can still be named
explicitly, so the failure names the peer instead of "unknown host".

## Access control

The listener authenticates nothing beyond overlay reachability. The tailnet
policy is the access control: allow TCP on the configured port only between the
devices you own, and nothing else reaches the daemon.

Add rules like these to the `acls` of your existing policy file (do not replace
the file: a policy that holds only this rule cuts every other tailnet service,
SSH included). `autogroup:self` covers only devices owned by a user, never
tagged ones, so a tagged host needs its own rule with a narrow `src`:

```json
{
  "action": "accept",
  "proto": "tcp",
  "src": ["autogroup:member"],
  "dst": ["autogroup:self:18722"]
},
{
  "action": "accept",
  "proto": "tcp",
  "src": ["tag:pohunek-clients"],
  "dst": ["tag:pohunek-hosts:18722"]
}
```

Replace `18722` with the `port` of `overlays.toml` and the tags with your own.
Without `"proto"` a rule also opens UDP. A tailnet with the default allow-all
policy already reaches the port from every device, including devices of other
members and shared machines: tighten it before you rely on it. Headscale policy
files use a different dialect; consult its documentation for the same rules.

## Run NetBird and Tailscale together

One host can run both overlays. List both ids; the order is the registry order,
which is also the order of discovery results and doctor rows. Listing an id
twice, an unknown id or an empty list is refused with
`overlay_configuration_invalid`.

```toml
providers = ["netbird", "tailscale"]
port = 18722
```

- **One port, one listener per overlay.** `port` is shared. The daemon binds
  each overlay's own node address on that port and retries an overlay whose CLI
  or address is missing without stopping the other.
- **Linux drops NetBird traffic while the Tailscale rule is active.** The
  Tailscale client on Linux installs a firewall rule that drops traffic from
  `100.64.0.0/10` that is not Tailscale traffic, and NetBird addresses are in
  that range. Remove the rule with the tailnet policy node attribute
  `disable-linux-cgnat-drop-rule` (see [Tailscale's CGNAT
  interoperability](https://tailscale.com/docs/reference/cgnat-interoperability)
  for the policy-file entry), or start Tailscale with `--netfilter-mode=nodivert`,
  which takes precedence and leaves all firewall management to you. Either way
  this removes Tailscale's anti-spoofing protection for `100.64.0.0/10`: keep
  reverse-path filtering enabled (`sysctl net.ipv4.conf.all.rp_filter`).
  macOS and Windows install no such rule. Pohunek does not change firewall rules.
- **Doctor warns, never fails, on Linux.** `pohunek doctor` and `daemon.doctor`
  report one `overlay_coexistence` warning whenever both ids are configured. The
  check cannot tell whether the rule is active because reading the firewall rules
  needs root; it is reported even when the Tailscale CLI is missing. macOS never
  reports it.
- **A name on both overlays fails closed.** `--host box` fails with
  `overlay_host_ambiguous` and the hint names `netbird:box` and `tailscale:box`
  (each offered only when that overlay holds exactly one `box`) next to the
  `peer~` and `fqdn~` identity forms. `netbird:box` and `tailscale:box` dial that
  overlay's address.
- **Two records per machine.** A machine that is on both overlays is two
  records in `host list`, each with its own route; the OVERLAY and FQDN columns
  tell them apart. Pohunek does not merge them (stable host identity is
  [#81](https://github.com/zajca/pohunek/issues/81)), so `--all-hosts` fan-out
  reaches that machine once per overlay.
- **One failing provider hides nothing else.** With one overlay down (CLI
  missing, stopped, unreadable) `host list` and `host discover` list the other
  overlay's peers and print `note: overlay <id> is unavailable (...)` on stderr;
  `--json` stdout stays a bare array. Such a partial listing is not cached, so a
  recovered overlay shows up on the next call. An unqualified name that only the
  healthy overlay knows still resolves there, with the same note: qualify the
  selector (`tailscale:box`) when the name could belong to the other overlay.
- **An address both overlays report is withheld.** Both control planes assign
  from `100.64.0.0/10`. When a peer of one overlay lists an address that a peer
  or this machine of the other overlay lists, discovery shows the peer as an
  address-less candidate (`reason = address_ambiguous`) and
  both the bare name and `<overlay>:<selector>` for it are refused with
  `overlay_host_ambiguous`; change the address assignment on one overlay.
- **`[netbird]` static peers** are accepted whenever `netbird` is in `providers`.

## Troubleshooting

Start with `pohunek doctor`: it reports `tailscale_cli`, `overlay_tailscale_listener`
and `overlay_config`, and names the reason a node has no usable address.

| Code or check | Cause | Fix |
|---|---|---|
| `tailscale_cli_missing` | no trusted `tailscale` on the search path; the message reads "not found on PATH" when none exists, or names the first candidate that was found and refused (`found <path> but not trusted: <reason>`), and the doctor `tailscale_cli` detail says the same | install the client, or fix the ownership and permissions the reason names; on Linux put it on the daemon's `PATH`; on macOS use the Homebrew formula, not the App Store or standalone build |
| `tailscale_state_unavailable` | `tailscale status` failed, did not answer within `status_timeout_secs`, printed something unreadable, or the node is not running on a kernel interface | read the message: start `tailscaled`, log in, or stop using userspace networking |
| `tailscale_listener_address_missing` | the node has no IPv4 address Pohunek may bind | the same causes; the message names the reason |
| `host_unknown` | the peer is expired, not in the network map or a `ShareeNode` | check `tailscale status` on this host |
| `overlay_host_ambiguous` | two peers match the name, or two peers list the same address | use the node ID or the full name; when two nodes list the same address no selector helps, the peers show in `host list` as candidates with `reason = address_ambiguous` until the tailnet lists the address for one node only |
| `host_unreachable` | the peer was resolved but its daemon port did not answer | start the daemon on the peer, check the peer's `overlays.toml` port and the tailnet policy |
| `overlay_configuration_invalid` | `overlays.toml` is unsafe or malformed | the message names the file and the line |
| `overlay_config` warning | the running daemon uses another overlay or port than the file | restart the daemon |

`pohunek host list --refresh --json` shows exactly what the CLI selected and
the address it would dial.
