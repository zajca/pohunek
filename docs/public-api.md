# Pohunek Public API

This document is the public API contract for the daemon control protocol and the
Rust SDK surface that speaks it.

Status: versioned public API, pre-1.0 stability. Breaking changes are allowed
before 1.0, but they must be reflected in the protocol version and this document.

Source of truth:

- Wire types and method constants: `crates/protocol`
- Rust SDK transport API: `crates/client`
- Assistant launch orchestration and host connection types
  (`HostConfig`, `ConnectionOptions`, `connect_client`, `AssistantError`):
  `crates/assistant`
- Daemon dispatch behavior: `crates/daemon/src/api`

## Status: Shipped Protocol 5 and the Separate Team Relay

### Shipped now: protocol 5 owner paths

Protocol 5 is the implemented contract. Local clients connect through the
owner-only Unix socket, direct remote clients connect through a configured
overlay such as NetBird, and browser clients can use a transparent WebSocket
relay speaking the transport contract described below (the web control center,
an external `zajca/pohunek-work` client, ships its own). All three routes retain
the existing owner trust domain. Such a relay maps one WebSocket to one
daemon connection; it is not a team service, authentication authority, state
aggregator, or public `pohunek-relayd` implementation.

Version 4 also ships host-local stable identity and safe governance inspection.
It does not ship a relay connection, relay-local transport, enrollment or owner
mutation RPC, team WebUI, share API, or public transfer API. Existing local,
direct-overlay and owner-path browser relay paths remain owner-only
and unchanged.

### Optional team relay

The optional team relay is developed in its own repository
([`pohunekd/pohunek-relay`](https://github.com/pohunekd/pohunek-relay)); its HTTPS API, wire types, and client library
are documented there and are not part of this contract. The relay's host-link
and team API are not part of the shipped protocol-v4 contract either: the
coordinated protocol-v4 cutover tracked in the relay repository will add the
authenticated host link, `HostShare` coordinates, immutable session origin,
atomic host snapshots, and host-initiated attach streams. There will be no v4
relay compatibility shim and no change to the direct-owner trust domain.

The external owner-mode transparent browser transport (the web control center
backend in `zajca/pohunek-work`) stays supported alongside a separate typed
team-relay client. Existing names, including `WsTransport.relay`, describe
shipped SDK API and do not imply that the team relay has shipped.

## Compatibility Model

The current public protocol version is `5` (`PROTOCOL_VERSION`). A daemon of this
build accepts exactly that version (`SUPPORTED_PROTOCOL_VERSIONS` is `5..=5`,
`MIN_PROTOCOL_VERSION` is `5`). The Rust client, the CLI and the TypeScript SDK
of this build advertise the same window (`CLIENT_PROTOCOL_VERSIONS`).

**Announced break (protocol 5).** Protocol 5 removed `notification.update`,
`notification.delete`, `notification.policy.get`, `notification.policy.set` and
`notification.retention.prune` and the error code `notification_kind_disabled`,
which no shape adapter can express, so it raised the accepted minimum instead of
adding an adapter. A daemon, CLI, SDK and plugin of protocol 5 must be upgraded
together, and a client or hook that announces protocol 3 or 4 receives
`daemon/version_mismatch`. A session launched before the upgrade carries
`POHUNEK_PROTOCOL_VERSION=4` for its life, so its managed hooks are refused
until the session is relaunched; their attention reports are lost meanwhile.
Run `pohunek service upgrade`, then relaunch the sessions that should keep
reporting.

Requests carry `v: {minimum, maximum}`. The first valid response selects the
highest overlapping version as an integer `v`, and that selection is fixed for the
lifetime of the connection. Subscription events use the same selected version.
A non-overlapping range returns `daemon/version_mismatch`.
`daemon.health` and `host.inspect` report the version negotiated for the asking
connection in `protocol_version`.

The `session.list` predicates `metadata_eq`, `metadata_has` and `spawned_by` are
available to every client of the window, and so are the tree predicates
`top_level` (sessions with no `spawned_by`, plus orphans whose spawner is
absent from the listed set) and `has_spawned_by` (every session that carries
any `spawned_by` attribution). Every `session.list` answer reports the
direct-child count as `children` on each entry: the sessions of the answer
whose `spawned_by` names the session, counted over the unfiltered list so a
filtered view keeps full counts. `children` is list-only: `session.inspect`,
events and stored records never carry it, and an absent `children` means
unknown (a daemon that predates the tree predicates, which reports
`session_list_tree_filters_supported` as absent or false). The CLI exposes the
predicates as repeatable
`session list --meta-eq key=value` and `--meta-has key` options,
`--spawned-by <session-id>` and `--top-level`. They combine with `--filter` and each other using
AND semantics; equality splits at the first `=` and opaque keys or values may
be empty.

`session.list` answers sessions ordered by id. `SessionListParams` accepts
`limit` (at least 1) and `cursor`, the `id` of the last session of the previous
page: a page holds the first `limit` matching sessions whose id sorts after
`cursor`, and a page shorter than `limit` is the last. Filters and `children`
apply to the whole set before paging. A result whose sessions do not fit one
control line answers `runtime/session_list_too_large`, with a recovery hint to
request fewer sessions with `limit` and continue with `cursor`; both fields are
additive, so a daemon of this release serves clients that send neither as long
as the set fits one response. A caller that omits `limit` and must list a
growing set pages: the Rust SDK `Client::session_list` (and so `pohunek session list`)
follows `cursor` with pages of 200 sessions and halves the page size when the
daemon answers `session_list_too_large`. A daemon that predates paging ignores
`limit` and answers the whole set at once; the client recognizes it by a page
that starts at or before the cursor and takes that page as the complete, current
set. The walk is bounded on the client: `session_list_cursor_repeated` (a page
that ends at or before its cursor) and `session_list_walk_limit` (more than
100000 sessions or 64 MiB collected) are client-raised `daemon`-class errors,
never daemon replies. The TypeScript SDK `client.call("session.list")` performs the same walk: the same page size, the same recognition of a daemon that predates paging, and the same client-raised bounds.

The window is bounded. When a later bump adds a previous version to it, the
adapters translate shape only (renames and moved fields, and withholding events
and enum values the older version never defined). A semantic change (a new
required parameter, a removed method or event, a changed error code or meaning)
cannot be adapted: it raises the accepted minimum as well and is announced as a
break in the release notes, as protocol 5 did. See `docs/architecture.md`
"Protocol versioning".

Within one protocol version a daemon of a newer build can answer with an enum
value an older Rust client does not know. The Rust client and the CLI decode
daemon responses and events tolerantly: `ErrorClass` has a hidden variant
`Unknown`, which prints as and serializes to `"unknown"`, so an error with a class
the client does not know still reports the daemon's `code`, `msg` and `recover`,
and `--json` emits `{"class": "unknown", ...}`. The daemon never emits `unknown`
and rejects it in params. The TypeScript types do not list the variant. The
per-enum policy is in `docs/architecture.md` "Unknown enum values from a newer
daemon".

Protocol v3 was the coordinated overlay-routing boundary (`HostRecord.address`
became an optional IP-only value with required `port` and `overlay`), and
protocol v4 renamed the public worker instance identifier from `runtime_id` to
`worker_instance_id` (`RuntimeId` keeps its agent-runtime meaning). Neither
spelling of an earlier version is accepted any more.

Notification hooks deliver through the worker socket when
`POHUNEK_WORKER_SOCKET_PATH` is set and fall back to the daemon socket otherwise;
the worker's `notification_create` and `prompt_accepted` hook requests are additive to the private
worker protocol, so a worker that predates them simply refuses them. Managed hook assets carry the current `EXPECTED_INTEGRATION_VERSION` (`crates/protocol/src/integration.rs`) as `POHUNEK_INTEGRATION_VERSION` and send the `{minimum, maximum}` range of the protocol their session launched with; installed hooks of an earlier version keep working unchanged on protocol 5 sessions.

Clients should call `daemon.health` after opening a control connection to learn
the daemon build version and protocol version, but `daemon.health` is not a
special unauthenticated handshake. It is an ordinary request and is negotiated
like every other method.

Within a negotiated public version, additive changes do not require a bump only
where the containing contract is explicitly open. New methods and error codes
are additive; older daemons return `daemon/method_not_found` for unknown
methods. Optional fields retain their documented omission behavior. Envelope,
observation, native-report, and capability objects are strict: the daemon
rejects unknown fields in them. A client keeps the unknown keys of the session
capabilities it reads. Changing their accepted shape requires the appropriate
negotiated-version treatment. `RuntimeRef` values are deliberately an open
value namespace, not an open object shape.

Non-additive wire changes require a protocol version bump. Examples: changing a
required field name or type, removing a field, changing enum string values,
changing an existing method's result shape, or changing attach stream framing.

## Transports

The daemon exposes the same protocol on two transports, and a client either
dials its owner-only socket directly or reaches it through one of two remote
routes:

| Transport | Endpoint | Security boundary |
|---|---|---|
| Local | Unix socket at the configured runtime path | Owner-only socket directory and mode |
| Remote (overlay) | One TCP listener per configured overlay, bound to that provider's validated local member address and port, which must also be the address the provider reports at bind time. The provider and the port come from the owner-private `overlays.toml` (see "Overlay configuration" below); without the file the host works over NetBird on port 18722 | Overlay reachability and provider policy. NetBird is the default provider and Tailscale a supported opt-in provider. The listener authenticates nothing beyond overlay reachability, so the overlay's policy (NetBird policies, tailnet ACLs) is the access control |
| Remote (SSH) | No listener at all. The client runs the owner's `ssh` client and, on the remote machine, the real `pohunek bridge`, which forwards the SSH channel byte for byte to that machine's owner-only Unix socket. The client side adds no wire verb, no request field and no authentication mode: the remote daemon accepts an ordinary local owner connection, so this transport has the **local** security boundary, narrowed by the SSH server's own authentication and host key policy | The remote account owns the daemon socket and runs the bridge; SSH authentication, the SSH server's policy and the owner's strict host key settings decide who gets there. An SSH host is explicit owner configuration in `hosts.toml` (see "Host configuration" below), never an overlay peer, so discovery neither finds nor lists it |

**Audit log.** Every request that changes a session writes one `info` entry on
the `audit.session_change` tracing target of the daemon log: `session.new`,
`session.stop`, `session.resume`, `session.remove`,
`session.remove_accepting_unconfirmed`, `session.remove_tree`, `session.input`, `session.detach`,
`session.set_metadata`, `session.rename`, `session.retention.sweep`, `session.adopt`,
`session.move`, `session.move_cancel`, `session.take_back`, `session.keep`,
`session.take_over`, `move.allow_target`, `move.allow_source`, `handover.check`,
`handover.prepare_complete`, `handover.prepare_drop`, `handover.stage`,
`handover.commit`, `handover.resolve`, `handover.supersede`,
`session.remove_discarding_work`, `sandbox.take`, `sandbox.setup`,
`project.set_sandbox` (a waiver included), and the
opening of an attach stream (the entry `kind=attach.stream`, written when the
stream is redeemed; the keys typed on it are not logged one by one), and a refused
attach redeem (`kind=attach.stream`, `outcome=refused` with the denial `reason`; the
token is not consumed). Read-only
requests and `session.resize` write none. An entry has `transport` (`remote` or
`local`), `peer`, `kind`, `session` (the session the request names, the one the result
creates, or for `session.detach` the one the stream belongs to while the stream is
pending or active; a detach of an already closed or unknown stream has none), `outcome`, `error_code`, and the
`claimed_origin_session` / `claimed_origin_daemon` markers the caller declared.
`outcome` is `ok` or `error`; an `error` after the input was already written, such as a post-send
acknowledgement timeout, does not mean it was not delivered. A request the session
rights denied writes `outcome=refused` with the denial `reason`, the caller's
`caller_class` and `caller_session`, and `request_id` in place of `transport` and
`error_code` (and it carries no claimed-origin markers); the refusal of a raw
attach prelude writes the same fields without a `request_id`, because no request
precedes it.
On the remote transport `peer` is the TCP address of the overlay connection; the
listener has no client authentication of its own, so that address is the only
attested identity, and a browser reaching the daemon through a WebSocket relay
appears as the relay's address. On the local socket `peer` is the kernel-attested
`pid` and `uid` of the connecting process, or `unattested` without one. The
claimed origin markers are declared by the caller and are not verified. An entry
never contains input text, keys, environment values, or attach stream ids. An entry is written when the request finishes, so a waited input is logged after
its wait and entries can be out of delivery order. The
entries are written at `info` level through the daemon's non-blocking log
writer, so a log filter below `info` for this target drops them, and a saturated
writer can lose lines. To find who answered a dialog, filter the daemon log for `audit.session_change`
and the session id.

The local runtime path is a shared host/client contract, not a wire-protocol
field. A valid absolute `XDG_RUNTIME_DIR` resolves the application root to
`$XDG_RUNTIME_DIR/pohunek` on Linux and macOS. Linux fails fast when it is
absent. macOS instead uses `/private/tmp/pohunek-<effective-uid>` when the
variable is absent; `TMPDIR` does not select this default. An explicit empty,
relative, or otherwise malformed value is rejected rather than treated as
absent. The root must be an effective-UID-owned real directory with exact mode
`0700`; the daemon socket is `<runtime-root>/daemon.sock` with mode `0600`.
Unsafe symlinks, foreign entries, wrong types or modes, and encoded socket paths
that exceed the native Unix-socket limit are errors and are never repaired,
deleted, or truncated implicitly.

The Rust daemon, CLI, workers, and hooks use this shared resolver, and the
TypeScript SDK (`@pohunek/sdk`) implements the same contract: both are driven by the cases in
`crates/platform/fixtures/runtime-paths.json`.

The JSON control stream is newline-delimited UTF-8 JSON. One JSON value is sent
per line. The current daemon and Rust SDK cap control lines at 1 MiB.

When the daemon stops, a control or remote connection answers the request lines
it has already read (a bounded number), and any line that arrives after the signal while it is being served, with the
daemon-class `daemon_shutting_down` (stamped with the connection's negotiated
version) and then closes; the line is not dispatched. A watched wait in flight
gets the same reply, an event subscription or attach stream ends as a normal
close, and a mutating request already running completes and is answered before
the connection closes. A client that cannot read the code, such as one on an
older protocol, sees an ordinary daemon error followed by the end of the
connection.
The daemon ends every line it writes with a newline, and it can stop in the
middle of an event it is writing. A client therefore treats bytes at the end of
the stream that have no terminating newline as a closed connection and drops
them: they are neither an event nor a parse error. The Rust client and the
TypeScript SDK do this; a client written by hand has to as well. A client from
before this rule may report the fragment as an unparseable line before it sees
the end of the stream.

Raw terminal bytes are never multiplexed onto a JSON control connection. Attach
uses a separate connection described in "Attach Stream".

The TypeScript SDK also supports a transparent WebSocket relay transport
(`WsTransport`) for browser and Bun/Node clients that cannot dial Unix sockets
or daemon TCP directly. Browser code imports the browser-safe
`@pohunek/sdk/browser` entry; the root `@pohunek/sdk` entry additionally
exposes Bun/Node socket transports. A relay is not a daemon protocol endpoint
and does not aggregate state. It is a pure one-WebSocket-to-one-daemon-connection
tunnel:

- `GET /daemon/<host>/control` upgrades to a WebSocket whose text frames are
  control lines. The relay writes each frame's UTF-8 bytes plus the daemon's
  newline delimiter to one daemon control connection, and sends each daemon
  newline-delimited response/event line back as one text frame.
- `GET /daemon/<host>/attach` upgrades to a WebSocket whose binary frames are
  opaque attach bytes. The relay forwards bytes unframed to/from one raw daemon
  connection.
- The relay enforces the 1 MiB control-line cap in both directions and closes
  the WebSocket on oversize input. It does not parse JSON, multiplex sessions,
  discover hosts, or retain protocol state.
- The `<host>` URL segment is resolved only through the relay's own host
  catalog. Unknown, stale, or unreachable hosts are rejected during upgrade.
- Bind policy is the relay host's concern. A production relay should bind
  fail-closed to the owner overlay (for NetBird and Tailscale, an address in
  `100.64.0.0/10`); wildcard addresses such as `0.0.0.0` and `::` are never
  valid.

This transparent WebSocket framing contract is pre-1.0 transport
infrastructure. It remains the owner browser path alongside the future
team surface; it is not the accepted public team-relay contract.
`@pohunek/testkit/bun-relay` ships `startTestRelay`, a loopback-only,
Bun-only implementation of it used by the SDK transport tests.

## Envelopes

### Request

```json
{"v":{"minimum":4,"maximum":4},"id":"req-7f3","method":"session.list","params":{}}
```

Fields:

| Field | Type | Required | Notes |
|---|---|---:|---|
| `v` | object | yes | Inclusive `{minimum, maximum}` range. Endpoints are non-zero integers, `minimum <= maximum`, and unknown range fields are rejected. |
| `id` | string | yes | Correlation id. The response echoes it. |
| `method` | string | yes | One of the public method names below. |
| `params` | JSON value | no | Method-specific params. Missing defaults to `null`. |
| `origin_session_id` | string | no | Session containing the caller process. Must be paired with `origin_daemon_id`. |
| `origin_daemon_id` | string | no | Daemon instance paired with `origin_session_id`. Must be paired with it. |

For parameterless methods, send `params: null` or omit `params` unless a method
documents another defaultable object.

Origin markers are either both absent or both present, non-empty, bounded, and
restricted to unescaped ASCII identifier characters. Managed children inherit
the pair; the Rust SDK propagates inherited origin (unless its options select
`OriginSource::Omitted`) and the TypeScript SDK
propagates an explicitly configured `ConnectOptions.origin` to normal,
subscription, and dedicated connections. When both markers identify the target
as the caller's own origin session, the daemon returns
`runtime/plugin_self_target_denied` for exactly `session.stop`,
`session.resume`, `session.remove`, `session.remove_accepting_unconfirmed`,
`session.remove_tree`, `session.resize`, `session.set_metadata`, `session.rename`, and
`session.input`. Read-only methods,
including observation, remain available.

Independently of those markers, the daemon places the kernel-attested peer of
every local connection and checks the callers that run inside a session's
process tree. Those callers, and only those, are limited for `session.stop`,
`session.resume`, `session.remove`, `session.remove_accepting_unconfirmed`,
`session.remove_tree`, `session.rename`, `session.set_metadata`,
`session.input`, `session.resize`, `session.attach`, `session.detach` and the
redeem of a minted attach stream: the target must be a
descendant of the caller's session along `spawned_by`, or, for `session.input`
only, the caller session's parent while the parent's activity is not
`blocked`. Any other target returns `runtime/session_right_denied`; the message
ends in `reason=not_descendant`, `parent_blocked`, `owner_only`, `owner_terminal_only`, `profile_limited`, `origin_mismatch`,
`spawn_profile_not_allowed`, `unknown_caller` (a peer of
another user, or one the kernel no longer attests) or `unattributed_caller` (no
session root attributes the peer while a live session has no verified root). `session.new` from inside a
session records that session as `spawned_by` whatever markers it sends; markers
naming another session are `origin_mismatch`, and so is a daemon instance the
caller's tree never held (a marker names the instance that started the caller,
so a session that outlived a daemon restart keeps spawning), and a profile
outside the caller profile's `[rights] spawn_profiles` is
`spawn_profile_not_allowed`.
`session.adopt`, `session.take_back`, `session.keep`, `session.take_over`,
`move.allow_target`, `move.allow_source`,
`package.create_profile`, `package.create_preset`,
`package.remove_profile`, `package.bind_profile` and `package.setup_resolve` are owner only
(`owner_only`); `session.resume` of a descendant needs a profile its caller's
`spawn_profiles` allows. `session.retention.sweep` from a `Session(X)` caller
sweeps only that session's own subtree (a named id outside it is not examined
and not reported, like an unknown id); `Owner`, `OwnerShell` and remote overlay
callers sweep with owner rights, while `Unknown` and `Unattributed` callers are
refused with `unknown_caller` / `unattributed_caller` even for `dry_run`. A target the daemon does not
hold keeps its own `session_not_found`. Callers outside every session tree, in a
`shell` runtime session that no session spawned, and remote overlay connections keep owner rights; a shell a session spawned has the rights of its own tree. A
process that leaves the tree keeps owner rights too; see the Security Model of
the architecture document. Each refusal writes a refusal line (caller class and
session, peer pid and uid, method, target, reason, request id; never params),
also for a method that has no request line.
No protocol version changes. The lifecycle reports
`session.report_agent`, `session.release_agent`, and `session.report_native_id`
are explicitly allowed because hooks must report their own session; the public
native-id report is the necessary local fallback when the owner-private worker
claim cannot be delivered. The owner-private worker claim is additionally bound
to kernel peer identity — the worker accepts a report only from the process it
names or from a descendant of that process, and never from a request field —
while this public fallback admits only the session's PTY root itself, attested
by the kernel peer of its local connection, refuses every report for an
`identity-v1` session with `native_report_unattested`, and then applies its
runtime, ordering, expiry, and provider rules. This is a narrow server-side confused-deputy guard
inside the existing single-operator trust boundary, not per-session
authentication or a broader mutation policy.

### Caller rules

Every method has one caller rule, and a method without one is not served. The
rules are a guard rail within one operator's trust boundary, not a sandbox: a
process that leaves the session tree has owner rights.

| Rule | Methods | A caller inside a session's process tree |
|---|---|---|
| Read-only | every method that changes nothing | allowed |
| Session target | the `session.*` lifecycle, input and attach methods listed above | the target rule above |
| Own tree | `session.retention.sweep`, `worktree.remove`, `project.remove` with `prune_worktrees` | reaches its own descendants only |
| Spawn | `session.new` | parent attested, `spawn_profiles` applied |
| Owner only | `session.adopt`, `session.take_back`, `session.keep`, `session.take_over`, `move.allow_target`, `move.allow_source`, `sandbox.take`, `sandbox.setup`, `sandbox.login.list`, `sandbox.login.remove`, `session.remove_discarding_work`, `project.hook_scripts`, `project.set_sandbox` and the profile-file package methods listed above, and `project.remove` of a project set to require a sandbox | `owner_only` |
| Owner or itself | `session.move`, `session.move_cancel` | a session may name itself and no other: `owner_only` |
| Owner terminal | `project.answer_hooks`, `sandbox.login.add` | `owner_terminal_only`, also for an owner's shell; a remote connection gets `local_only_method` |
| Host-mutating | the methods listed below | `profile_limited` when the session's profile limits its rights |
| Peer | `handover.*` | the handler serves only a peer daemon over an overlay: `move_peer_not_allowed` |
| Open by design | `session.report_native_id`, `session.report_agent`, `session.release_agent`, `notification.create` | allowed, because session hooks run inside the tree |

The host-mutating methods are `package.install`, `package.link`, `package.set_enabled`, `package.select`,
`package.uninstall`, `plugin.index.apply`, `integration.install`,
`integration.uninstall`, `command.run`, `project.add`, `project.rename`,
`project.remove` and `assistant.materialize`. A session's profile limits its
rights when its `[rights]` table sets `spawn_profiles` (an empty list included)
or the daemon cannot read the profile. Such a session is refused with
`reason=profile_limited`, a `dry_run` request included. A session launched from
a bare runtime name has no profile, so it is not limited, also while the
package of its runtime is disabled. A session whose profile
sets no limit, the owner and the owner's shells (an `owner_equivalent` session
among them) keep these methods; `unknown_caller` and `unattributed_caller`
callers are refused.

`worktree.remove` and `project.remove` with `prune_worktrees` delete a worktree
for a session caller only when every session that holds it — as its owner,
through its `worktree_path`, or because its launch directory or current
directory lies inside the worktree (canonical paths compared by component) — is
the caller's own session or one of its descendants; a worktree of the caller's
own live session stays `worktree_in_use`. A worktree of any other session
(including an in-flight launch or external session), or of a session the daemon
no longer holds, is refused with `reason=not_descendant`. A refused prune
removes no worktree and keeps the project record.

### Response

Successful response:

```json
{"v":4,"id":"req-7f3","ok":{"status":"ok"}}
```

Error response:

```json
{
  "v": 4,
  "id": "req-7f3",
  "err": {
    "class": "daemon",
    "code": "method_not_found",
    "msg": "unknown control method: example.missing"
  }
}
```

Exactly one of `ok` or `err` is present.
The integer `v` is the highest overlapping version selected by the first
response and cannot change on later responses on the same connection.

### Event

Events are pushed only after a successful `subscribe` request. They are also
newline-delimited JSON, one event per line:

```json
{"v":4,"event":"agent_state","session_id":"s-42","activity":"blocked","source":"osc_title"}
```

Event payload fields are flattened at the top level beside `v`, `event`, and the
optional `id`.

## Public Methods

All params and result type names below refer to structs exported by
`crates/protocol`. JSON field names are the Serde field names of those structs.

| Method | Params | `ok` result | Notes |
|---|---|---|---|
| `daemon.health` | `null` | `{status, daemon_version, protocol_version}` | Liveness and version probe. |
| `daemon.doctor` | `null` | `DaemonDoctorResult` | Runs daemon-local checks. Non-null params are `daemon/bad_request`. Each check is `{name, status, detail}`: `name` is the stable code and `detail` carries the remediation. Both platforms report `worker_executable` for the active supervision's worker, including a bounded capability probe of its readable journal schema and overlapping private protocol range; an older worker without capability reporting is `warn` (unverified), while a missing, unsafe, malformed or incompatible required worker is `fail`. Linux also reports `bin:git`, `bin:codex`, `bin:claude`, the socket, state and log directory writability checks, one `<overlay>_cli` check per configured overlay (`netbird_cli`, `tailscale_cli`) and `schema_version`; macOS adds `runtime_dir_private`, `socket_path_length`, `filesystem_access`, `login_shell`, `launchd_domain`, `desktop_notifications` and `keychain`. It also reports configured profile checks as `agent_profile_<name>`, optional provider checks as `agent_runtime_codex`, `agent_runtime_claude` and `agent_runtime_hermes`, embedded manifest checks as `agent_manifest_embedded_<runtime>` for the runtime compiled in (`agent_manifest_embedded_shell`; Codex, Claude Code and Hermes ship only as packages, so no embedded Codex, Claude or Hermes manifest is checked), and host override checks as `agent_manifest_override_<name>`. Configured profiles fail when they cannot resolve securely, their package runtime is unavailable, their executable is missing, a version-manager shim names no installed release, or the provider's existing pinned version rule rejects it. An absent unconfigured optional provider warns. Embedded manifests are parsed from the daemon's canonical sources; host overrides use the same bounded, contained loader and precedence as launch. An invalid referenced override fails, an invalid unreferenced override warns, and an empty override is valid and disables detection. Details are fixed and redacted. The daemon also reports Codex, Claude and Pi hook readiness as `agent_integration_<provider>` for runtime homes and `agent_integration_<provider>_profile_<name>` for configured profile homes. Current hooks are `ok` (a `pi-launch-hook-v1` home has no expected assets, so it is `current` and `ok` whenever the home resolves); missing or outdated hooks and an active install lock are `warn` (the detail of Claude hooks older than integration version 16 adds that a session whose `SessionStart` hook was killed before it reported keeps no native reference until the reinstall); malformed or unsafe provider state is `fail`. An `integration.doctor` finding of severity `warning` (for the Claude package 2.4.0, whose hooks are injected per launch: hooks an earlier install left registered, the user's `disableAllHooks`, a `settings.json` that cannot be inspected) makes the check `warn` with that finding's remediation as its detail (`pohunek integration uninstall --agent <runtime>`, removing the key, repairing the file), never an `integration install`. A local request checks each distinct launch home using the same integration inspector as `integration.doctor`; a remote request checks runtime homes only, preserving the local-only boundary for profile-derived homes. Configured Hermes profiles receive `agent_integration_hermes_profile_<name>` with `warn` and an explicit unverified detail because their hook lifecycle is CLI-managed and the daemon has no config-home inspection policy. No home path, profile environment value, provider config text or parser output is returned. `<overlay>_cli` is `ok` with the address the provider reports for this host, `warn` when the provider's state is unavailable or reports no address, and, when the provider CLI is missing or untrusted, `fail` for an overlay that `overlays.toml` lists and `warn` for the NetBird default of an absent file. The daemon also reports one `overlay_<overlay>_listener` check per configured overlay (`overlay_netbird_listener`, `overlay_tailscale_listener`): its detail starts with `port=<n>;` and states the listener address the provider currently reports, which is the provider's state and not proof that the daemon has bound it; `warn` when the provider reports none. A daemon that predates these checks reports none. `metadata_store_rejected_lines` is `ok` when the metadata store holds no line this build cannot load, `warn` with the count (and how many may pin a package) otherwise, and `fail` when the store cannot be read; it never carries a line's text. `catalog_trust_anchor` is `ok` when the release's catalog trust anchor is loaded, `warn` when the installation ships none, and `fail` when it cannot be trusted. `plugin_index_channel`, reported only when the anchor is loaded, is `ok` when the plugin index channel file beside it is loaded, `warn` when there is none, and `fail` when it cannot be trusted. `plugin_index` is `not_used` when no stored index and no official package, `not_refreshed` when an official package is installed but no stored index, `current`/`stale` by the 24 hour refresh window, `package_index_expired`, `package_index_invalid`, `package_index_state_unreadable`, `package_revoked` when an official digest is no longer listed (fail for the selected digest of an id; warn for an unselected one that a profile pin or retained session still references; an unselected unreferenced one is not reported; names id and version), `runtime_id_reserved_by_official` when a local package holds a reserved runtime id (warn). A host whose sandbox was set up reports `sandbox`, `ok` when a sandboxed session can start and `warn` otherwise; a daemon that runs no sandboxed sessions reports none. Both platforms report `memory_bounds` and `memory_pressure`. On Linux `memory_bounds` compares the effective systemd memory limits of the session slice and of live workers with `[memory_bounds]`, and `memory_pressure` reports the watcher level, `MemAvailable`, free swap and PSI `avg60`; on macOS `memory_bounds` is `ok` with "launchd enforces no per-job memory bound" and `memory_pressure` reports "not sampled on this platform". Hook interpreter readiness (`python3`) is reported by `integration.doctor`, not here. `overall` is `fail` only for required failures. A check status a newer daemon defines reads as `unknown` on the Rust client and the CLI, ranks like `warn` when checks are merged (never `ok`), and keeps the daemon's other checks visible. |
| `sandbox.status` | `null` | `SandboxStatus` | Whether this host can run sandboxed sessions. `state` is `off` (this daemon does not run them: `aarch64` Linux and macOS, or a test registry without a sandbox), `unavailable` (something of the host is missing; `what` names it and `remedy` is one step), `not_set_up` or `ready` (with `version` of the monitor). A `not_set_up` answer lists in `downloads` what a setup still has to fetch: `url`, `sha256`, `bytes`, `packing` (`plain`, `zstd` or `tar_gzip`) and the `files` it provides with their names, archive members, digests and sizes. The call installs and records nothing. A host that was set up and whose kernel, processor or sandbox files changed since answers `not_set_up` until the next setup, or the next session, which runs the checks again by itself; a damaged installed file is listed in `downloads` again. A daemon that runs sandboxed sessions also gives `limits` (`cpus`, `memory_mib` and `disk_mib` of a new session's machine), `image` (SHA-256 of the root image a new session boots) and, for a host kernel older than the upstream fixes of known escapes from a KVM guest, `kernel_warning`. |
| `sandbox.take` | `SandboxTakeParams` | `SandboxTakeResult` | Owner only. Creates or fast-forwards `branch` (default: the session's) in the session's repository with the commit that came out of its sandbox, or with the snapshot when `uncommitted`. `preview` answers with the counts and file lists and writes nothing; `expected` (the preview's `state`, or the one a refusal prints) asks for no newer export and makes the take refuse with `sandbox_result_changed` when the work or the branch moved. Refusals: `sandbox_branch_checked_out`, `sandbox_branch_diverged`, `sandbox_take_needs_confirmation` (files tools run by themselves, without `accept_auto_run_files`), `session_not_sandboxed`, `sandbox_import_refused` (the last export did not come out and no earlier one holds work), `invalid_branch` (also a name that cannot be created beside an existing branch), `sandbox_take_failed`. A branch that a worktree is rebasing counts as checked out. Files tools run by themselves include those of the commits when `uncommitted`, and whatever a link with such a name leads to inside the tree; commits in between the ends are not examined, which `notes` says. An export that cannot be taken in now leaves the recorded result to be taken, which `notes` says too. Outcomes: `preview`, `created`, `fast_forwarded`, `replaced`, `already_taken`, `nothing`. A branch that names exactly the snapshot an earlier take with `uncommitted` wrote is replaced by a later take when the commit taken then is an ancestor of the new tip and nothing holds the branch (no worktree, rebase, bisect or `--update-refs`); the outcome is `replaced`, the old snapshot id is in `state.branch_at` and in a note, and the take without `uncommitted` while loose files remain adds that those files left the branch and `--uncommitted` brings them. Any other branch that holds what the tip does not build on is `sandbox_branch_diverged`, and a branch a worktree holds, in any way, is `sandbox_branch_checked_out`. A hand-made branch that stands at exactly the recorded snapshot id is replaced the same way, and because the record holds one take and no branch name, a take to a second branch leaves the first to diverge as before. A changed link which tools follow out of the repository or into or through a submodule, or which cannot be followed, and a changed submodule with such a name, are asked about at every take, and `notes` says that what lies behind them was not examined. Each list names at most 200 files, with the number of the others in `omitted`. Every file name is quoted, with its exact bytes beside it in hexadecimal; a name too long for the answer is shown shortened in its middle and carries no bytes. |
| `sandbox.setup` | `SandboxSetupParams` | `SandboxStatus` | Owner only, on the local control socket (`local_only_method` otherwise). Installs the files that `source_directory`, an absolute directory on the daemon's host, holds under the names `sandbox.status` gave, then checks the host. A file whose size or SHA-256 is not the pinned one is refused with `daemon/sandbox_unavailable` and not installed; a daemon that does not run sandboxed sessions refuses with the same code. `source_directory` may be omitted when no download is listed. |
| `sandbox.login.add` | `SandboxLoginAddParams` (`name`, `source`, `protocol?`, `origin?`, `extra_paths?`, `auth?`, `models?`, `no_key?`, `replace?`, `secret?`, `expect?`, `accept_claude_terms_risk?`, `from_package?`) | `SandboxLoginAddResult` | Registers the credential a sandboxed session may use to reach its model provider. Owner only, from outside every session, on the local control socket: a session or the owner's shell gets `runtime/session_right_denied` (`reason=owner_terminal_only`), and a remote connection gets `local_only_method` before the params are read, so a secret never crosses the relay. The add is two steps. A request that names neither a secret nor a confirmation digest answers with `outcome: "proposed"` and a `SandboxLoginProposal`: the resolved `origin`, the `addresses` the daemon would reach, the `paths` the guest may take and the `digest` of all of it (64 lowercase hex digits of a SHA-256, with no `sha256:` prefix); a `claude_subscription` source also carries `terms_version` and `terms_text` while `accept_claude_terms_risk` is not set. The second request carries the `digest` in `expect` plus the secret (or `no_key`), and a `digest` that does not match the candidate is refused with `sandbox_login_needs_confirmation`, whose `recover` names the digest to pass. A saved login answers `outcome: "saved"` with its `SandboxLoginSummary`; nothing ever returns the secret or its length. `name` is 1 to 128 bytes of ASCII letters, digits, dots, underscores or dashes without a leading dot. `source` is `api_key` (a bare `https://` origin, the credential stored), `gateway` (an `https://` or `http://` origin; `no_key: true` stores no credential and the proxy sends no credential header and scans no answer), `claude_subscription` (origin `https://api.anthropic.com`, no secret, only the accepted-terms acknowledgement) or `openai_plan`, which this release refuses with `sandbox_login_refused` and names `--api-key` and `--gateway`. `from_package` names an installed runtime package whose `[[sandbox.proposal]]` entry supplies `origin`, `protocol`, and base `extra_paths` (merged before any caller-supplied `extra_paths`, without duplicates); it cannot be combined with `origin`, `protocol`, `no_key`, or a source other than `api_key`, and nothing is stored until the owner confirms the proposal digest. `secret`, when present, must hold 6 to 8192 visible ASCII bytes; the wire type is `SandboxSecret`, zeroized on drop, whose `Debug` and errors never show the value or its length. `protocol` is `anthropic`, `openai_responses`, `openai_chat` or `gemini` (the source's default when omitted: `anthropic` for `claude_subscription`, `openai_responses` otherwise; `claude_subscription` accepts only `anthropic`); `models` names the models the login advertises and `extra_paths` the routes it allows beyond the protocol's. An `api_key` or `claude_subscription` origin may only resolve to public addresses (a non-public one is `sandbox_login_refused` naming the address and its class); a `gateway` origin is resolved at every connection inside the sandbox and connects only to the addresses the owner confirmed at the add, a link-local, multicast or unspecified address being refused at the add. An existing name without `replace` is `sandbox_login_exists`; `replace` stores a new login with a new `id`. A daemon that runs no sandboxed session answers `daemon/sandbox_unavailable`, and a store that cannot be written or read fails with `sandbox_login_refused`. |
| `sandbox.login.list` | `null` | `SandboxLoginListResult` | Lists every stored login sorted by name as `logins`, each a `SandboxLoginSummary`: `id` (the stable login identifier the plan carries), `name`, `source`, `protocol`, `origin`, `models`, `created_at` (RFC 3339) and `last_used_at` (omitted when not recorded yet; this release records no use). The list never carries a secret or its length. Owner only, on the local control socket: `runtime/session_right_denied` (`reason=owner_only`) from inside a session, `local_only_method` from a remote connection, `daemon/sandbox_unavailable` on a daemon that runs no sandbox, and `sandbox_login_refused` when a store directory or login file cannot be read. |
| `sandbox.login.remove` | `SandboxLoginRemoveParams` (`name`) | `SandboxLoginRemoveResult` | Removes one stored login by name: `{name, removed: true}`, or `removed: false` when no login of that name exists. Removing a login drops its credential from the store, and a session the supervisor still runs with it loses its token and its connections (see "Sandbox logins" of the architecture docs). Owner only, on the local control socket, with the same refusals as `sandbox.login.list`. |
| `host.inspect` | `HostInspectParams` or `null` | `HostCapabilities` | Capability snapshot for the daemon's host. Presence and path of every agent program are resolved on each call; the version probes behind `runtimes[].version` and `supported` come from a probe cache (see "Version probe"), so a result may be older than the cache lifetime. The inventory is built off the daemon's async runtime. `HostInspectParams.skip_runtime_probes: true` answers only the feature flags, `daemon_version`, `git_available`, `host_hooks`, `runtime_api` and `runtime_features`, with empty `supported_agents` and `runtimes`, and resolves and probes no agent program; a client that only gates a request on a capability flag sends it (the CLI does for `session new --cwd`, `--from-remote`, `--fetch-ref`, `--no-repo-hooks` and `--input-ack-timeout-ms`). `host_hooks` reports, per lifecycle event (`pre_create`, `post_create`, `pre_remove`, `post_remove`, `session_start`, `session_stop`, `agent_state`), whether the host-global hook layer has a script (`<config_dir>/hooks/<event>` is a file) that runs when the event fires, for every session including one started with `skip_repo_hooks`; it names no path and no content, every event is `false` when the layer is disabled, and it is read at the time of the answer, so a script added or removed later changes what runs. A daemon that predates the field omits it: unknown, not "no scripts". `runtime_api` (the `runtime_api` generation this core accepts in a runtime package descriptor, `1`) and `runtime_features` (the ids of the runtime features the core implements, in registry order, the ids a descriptor may list in `requires`) are answered with `skip_runtime_probes` too; both are optional on the wire and travel together. A daemon that predates them omits both, which a client reads as unknown (decide on `runtime_api` being absent, never on `runtime_features` being empty); `pohunek plugin compat` reports that case as `plugin_compat_unsupported`. A daemon that predates the parameters ignores them and answers the full inventory, so such a client must accept a complete answer; a client that sends no parameters always gets the full inventory. The Rust method type keeps `()` parameters (the full inventory) and `Client::host_inspect_with` sends `HostInspectParams`; the TypeScript SDK types the parameters as `HostInspectParams | null`. |
| `host.discover` | `HostDiscoverParams` or `null` | `Vec<HostRecord>` | Enumerates peers from configured overlay transports and classifies daemon reachability. The reply is hard-bounded at 1500 peer records and checked against the control-line limit: above either bound the daemon answers `runtime/host_discover_too_large` instead of a frame the client refuses. Peer-supplied record fields are capped at build time (`name` 63 B, `fqdn` 253 B, `peer_id` 64 B, `daemon_version` 32 B): an over-cap field is omitted and reported through the record's bounded `reason` code (`identity_too_large`, `daemon_version_too_large`), never echoed. The local record's `reason` is a probe code instead: `local_probe_timeout`, `local_probe_failed` or `local_daemon_error`. |
| `host.resolve` | `HostResolveParams` (`{route}`) | `HostResolution` | Resolves a host route as `--host` accepts it against this daemon's own overlay view: `{target: "local"}` for `local`, the empty route and this machine's own overlay name, or `{target: "remote", address, port, pinned_route, overlay, peer_id?, fqdn?}` for one peer. `pinned_route` (`<overlay>:peer~<id>@<port>`, or `fqdn~` without a peer id) selects the same peer after a name or address change. Same rules and typed errors as `Client::connect` (`host_unknown`, `overlay_host_ambiguous`, `overlay_host_unavailable`, `host_identity_unpinnable`). Served on the local Unix socket only: over the overlay it answers `method_not_found`. |
| `host.governance.inspect` | `null` | `HostGovernanceStatus` | Owner-safe, read-only snapshot of the daemon's stable host identity and local governance state. Explicit `null` and omitted params both succeed; every non-null JSON value returns `daemon/bad_request`. The method never changes enrollment, ownership, or sessions. On unavailable governance it returns the fixed redacted `daemon/host_governance_unavailable` error; reload or restart the daemon, then retry. A `quarantine` reason a newer daemon defines reads as `unknown` on the Rust client and the CLI; the status cross-check still requires a quarantine reason exactly when the enrollment is quarantined. |
| `session.new` | `SessionNewParams` | `SessionNewResult` | Starts an agent PTY session. With initial `input`, a write the agent does not read for the configured stall bound (`[input] write_stall_timeout_ms`, 3000 ms by default) fails with `session_input_stalled`; part of the input may already have been written, and `session.new` then rolls the session back: the create fails with that error and the session is removed, not left running. With `input` and `input_ack_timeout_ms` (`1..=8000`; without `input`, `bad_request`; outside the range, `session_input_invalid_wait` or `session_wait_limit_exceeded`), the daemon delivers the input like a waited `session.input` and reports `prompt_delivered`: `true` when `working` activity followed the submit within the window (process-sourced activity does not count on a session whose manifest declares a program status source) (counted from the moment the submit was acknowledged and recorded), `false` when it did not, or when the runtime changed, the session ended or the daemon began shutting down first, or the delivery ended after Enter's send began; the session is kept and `applied_input` stays `true` either way. Delivery that fails before Enter's send began, or with `session_input_stalled`, keeps the rollback above. The agent must not report `blocked`: a blocked agent fails the create like any waited input, except for a runtime whose native reference uses the hook handshake (Claude in this release): when the grace expires while the agent is `blocked`, the create keeps the session, holds the initial input in the daemon (never written to the PTY yet), and succeeds with `prompt_delivered: false` and `SessionInfo.initial_input: {state: "pending"}`; only a non-empty `input` is ever kept (an empty prompt is a no-op like no prompt and rolls back instead). The deferred prompt is delivered exactly once when the session publishes `input_ready`, the signal that releases the initial input of a create that was not kept, and the session's recorded activity no longer reads `blocked`: the watcher claims the deferred prompt under the sessions lock before the write and resolves the outcome from that claim, so a delivery never leaves the prompt `pending`. The outcome is `delivered` when the write succeeded and `dropped` with reason `delivery_failed` when it failed on a still-running session; a stop or exit that lands while the delivery owns the write is recorded on the claim and wins, so the prompt ends as `dropped` with reason `session_stopped` or `session_exited` whether or not the write completed. A stop or exit of a still-pending prompt, or its removal, ends it as `session_stopped`/`session_exited`, and a daemon restart drops it as `daemon_restart` (the restarted daemon holds no prompt text; the kept record is a committed session, never an uncommitted create, both for a missing worker and for the live adoption that carries the same drop reason), visible as `SessionInfo.initial_input: {state: "dropped", reason}`; the prompt text is never persisted. Clients check `HostCapabilities.session_new_input_ack_supported` first, because a daemon without it drops the field silently; the Rust and TypeScript clients extend the `session.new` response budget by the window plus `MAX_SESSION_WAIT_MS`. Before session, worker, or worktree creation, the program a bare or profile-based launch names must resolve to an executable on the daemon's `PATH`, or the call fails with `agent_binary_missing`; this refusal's message and recover hint name only the program's file name. A bare host-shell session is the exception: it launches the configured shell command, which its launch resolves and reports with the same code. A runtime that declares a version probe (runtime packages that declare one) then requires the isolated, bounded probe to accept that executable; a rejected release, unparseable output, a version-manager shim with no installed release, a failing or timed-out probe, or a parser this daemon does not compile in returns `agent_runtime_unsupported`, also before session, worker, or worktree creation; its message names the parsed release and the supported range, says that the output did not parse, or says the version manager has no installed release of the agent, and never carries probe output (see "Version probe"). With `project` or `repo` and no `branch`, an optional `cwd` is the directory the session starts in: an absolute path of an existing directory on the daemon's host, inside the project checkout or anywhere else; the session starts with the reference's project association (what a later cwd change does to it is described below). A relative path, a missing path or a path that is not a directory fails with `bad_request` naming the path before anything is created; without `cwd` the session starts in the project checkout. With neither `project` nor `repo`, `cwd` selects the project by detection and, when it is an absolute existing directory, is where the session starts, even below the checkout root; the CLI's own default for a start without `--cwd` is the root of the work tree around its directory. With `branch` the session starts in its worktree, and `cwd` only selects the repository when neither `project` nor `repo` is given. With `branch`, the optional `branch_source: "remote"` takes the branch from `origin` instead of the local branch: the daemon fetches `refs/heads/<branch>` into a private ref and, by how the local branch relates to the fetched commit `R`, creates the branch at `R` (no local branch), uses it (equal), fast-forwards it with a compare-and-swap ref update (behind), uses the local head and adds a `branch_ahead_of_remote` warning naming both commits (ahead), or refuses with `branch_diverged` (diverged: the message names the local, remote and merge-base commits and the local branch is left untouched). `on_diverged: "backup_reset"` instead keeps the local head as `refs/heads/backup/<branch>-<first 12 hex digits of its commit>` and resets the branch to `R`, both in one step that applies neither when the branch moved meanwhile (`worktree_add_failed`, the message states the concurrent move); a taken backup name (a ref at that name, or one above or below it) fails with `backup_ref_exists`, unless the ref already holds the local head, which is then reused; a failed update is classified by the refs it left, so a reset that a concurrent identical request applied first succeeds, and any other position is `worktree_add_failed` naming the backup that holds the old head; any later failure of that request (the worktree add, or a branch that moved again before the checkout) names the backup ref in its message, because the old head is reachable only through it. A branch that would move while another worktree or the main checkout has it checked out, or is in the middle of a rebase or bisect that started on it, or is listed in the `update-refs` of a rebase running in another worktree (`git rebase --update-refs` moves the other branches of its stack when it ends), fails with `worktree_branch_in_use` before any ref changes (the check runs again under the repository's worktree lock before the move, which excludes only the daemon's own concurrent worktree adds). A `branch` that git expands rather than names, such as `@{-1}`, fails with `invalid_branch`. A missing `origin`, or an `origin` without that branch (a tag of the name does not count), fails with `remote_branch_not_found`, and any other failed fetch with `branch_fetch_failed`; neither is a warning, and a refused request leaves no worktree, binding or session. `branch_source` requires `branch`, excludes `base_branch`, and `on_diverged` requires `branch_source: "remote"` (`bad_request`); absent or `"local"` keeps the behavior of an existing local branch described below. The result then carries `worktree_source` `{ref, commit, fast_forwarded_from?, backup_ref?}`: `ref` is `origin/<branch>`, or `refs/heads/<branch>` for an ahead branch whose local head was used. The upstream configuration of the branch is not changed. A daemon that predates the options ignores both and checks out the stale local branch, so a client checks `session_new_branch_source_supported` in `HostCapabilities` before it sends either (the CLI and `pohunek assistant` refuse with `session_new_branch_source_unsupported`); a result without `worktree_source` from a daemon that was not checked means the option was ignored. A daemon that honors `cwd` for a project-bound session advertises `session_new_cwd_supported` in `HostCapabilities`; one that does not ignores it, so a client checks the flag before it relies on `cwd` (the CLI requires it for every explicit `--cwd`). The daemon stores the canonical form of the directory, and a session started by reference in a directory outside every repository holds its create-time association (the project; `repo` and `branch` are not part of it) in memory: it keeps it while the observed cwd provably lies outside every repository (`git` reports no repository and no parent holds one; also on return from another repository, whose association it follows meanwhile, and across a stop and resume in the same daemon run), and an observed cwd the daemon cannot classify, such as a missing directory or a `git` that fails, clears it. Every other session, including one started inside a repository and any session after a daemon restart, follows its cwd as `session_updated` always did. A session whose worker socket could never be bound (the published `control.sock` path or the longer staged bind path beside it exceeds the platform `sun_path` limit) fails with configuration-class `worker_socket_path_invalid`, naming the path and the limit, before anything is written or launched. A worker job that ends before accepting connections fails the call with `worker_exited_before_ready` as soon as the service manager shows the job ended, carrying the worker's exit status where the supervisor retains it, instead of waiting for the worker connect deadline (`worker_connect_failed`). A launch whose working directory is no longer a directory (a worktree removed after it was bound) is refused by the worker before the agent spawns, and the call fails with runtime-class `session_cwd_missing` whose `recover` hint reads `the working directory <absolute path> does not exist; nothing was started` (for the assistant working directory `<data_dir>/assistant` it adds that `pohunek assistant` creates it); the create is compensated as below, so no agent runs outside its working directory. A create that fails after binding a worktree is compensated once its runtime is proven ended (checkout and binding, then the durable record); a compensation that cannot finish (for example a checkout locked with `git worktree lock`) still fails the call with its original error, keeps the record, and lists the session as `reconnecting` with reason `create_compensation_pending` while the daemon retries the compensation with the supervision backoff, until the session leaves with `session_removed`. A session launched from a host profile freezes the keyed revision of that profile into its resume binding; when the host cannot read or create its revision key the create fails with `agent_profile_revision_unavailable` before anything is written (a session without a profile needs no key). Optional `metadata` is written atomically with the session (see the `metadata` field note under `SessionInfo` below); the CLI exposes it as repeatable `--meta key=value`. A session may also carry the reserved `pohunek.attention.children=isolate` pair (the manual `--meta` key is gated the same way): the flag lives on the parent, is validated against the single accepted value `isolate` (`bad_request` otherwise, like on `session.set_metadata`), may also be set or cleared later with `session.set_metadata`, and a daemon without `session_attention_isolation_supported` is refused by clients before anything is created. A session created with initial input into a runtime whose `[input]` table declares `ready = "screen_idle"` writes that input only once the agent's rendered prompt box shows it reads input; the enable of bracketed paste does not count. The wait uses the host's full `input.initial_startup_grace_ms` even when the request omits `extended_input_ready_wait`; a request that sets it waits up to the runtime's longer `[input] startup_grace_ms` when one is declared (the Hermes package declares 30000 ms). The grace is an upper bound: the input is written as soon as readiness shows. If no readiness is observed by the deadline, or the daemon begins shutting down first, nothing is written to the PTY, the call fails with `session_input_not_ready` (runtime class; a deadline names the session's last observed activity, and the grace unless the activity is blocked, and a shutdown names the shutdown instead), and, unless the blocked-keep rule above applies, the session is removed as for any failed initial-input create (a removal that cannot finish is completed by reconciliation). A runtime whose existence check declares how its agent moves its store refuses a launch that would move it out of reach with `agent_native_store_relocated` before anything is spawned, and with `native_store_check_task_panicked` if that check crashes (see "Native session references"). When the host lists `post-create` in `service.toml` `[hooks] required`, a worktree create whose `post-create` hook fails (a script that exits non-zero, outlives the hook timeout, cannot be spawned or waited on) fails with `hook_required_failed` (runtime class) instead of a `hook` warning. The first failing script ends the hook, so a repository script after a failing host script does not run; the `msg` names the event, the layer (`host` or `repository`), the script and how it ended (exit status, timeout), the scripts that did not run because of it, and the hook's stderr tail as the `hook` warning carries it. When the create had already reset a diverged local branch (`branch_source: remote`), the `msg` also names the backup ref that keeps its previous head. The create is then rolled back like any failed create: no PTY starts, no initial input is injected, `session-start` does not fire, the `pre-remove` and `post-remove` hooks run, and no session record, binding or worktree directory remains; the created branch is kept. A reused worktree runs no `post-create`, so `required` does not apply to it. A required hook that outlasts the client's request timeout ends the call with the outcome-unknown error while the daemon rolls the create back: inspect `session list` before retrying. A client of any protocol version in the window receives the code as an ordinary error code; a previous release's daemon ignores `required` and keeps the warning behaviour. A repository hook script runs only when the owner allowed its content for the project. With `ask_repo_hooks: true` from the owner on the local socket, outside every session, a create that could run a script without an answer fails with `hook_answer_needed` before any hook, branch, checkout or session exists, and `details.hook_review` (`HookReview`: `project_id`, `scripts`, `answerable`, `kept_branch?`, `backup_ref?`, `requires_post_create?`) carries the scripts; `backup_ref` names the ref that keeps the head of a branch this create had already reset; `requires_post_create` says the create cannot go without a script it asks about, so a client offers no start without them; the client records the answer with `project.answer_hooks` and repeats the request, with the flag after an allowing answer and without it otherwise. The flag is not part of the `client_request_id` fingerprint, and a refused create frees the key. Every other caller's flag has no effect: the create runs without the unanswered scripts and carries a `hook` warning naming their events. A script that exists only in the checkout is asked about after the checkout, which is then removed; `kept_branch` names a new branch that stays. When the required `post-create` of the repository may not run and nobody is asked, the create fails with `hook_required_not_allowed` before anything is made; its `recover` names `pohunek project hooks <project> --commit <commit>`. Optional `secret_env` (a map of variable name to string value) fills the secret slots of the launched host profile: the profile's `secret_env = ["NAME", ...]` key declares the names a caller may fill and every declared name is required, so the names come from the host profile and only the values from the request (see "Secret session environment"). A request naming a variable the resolved profile does not declare fails with `secret_env_not_declared`, a launch that leaves a declared name unfilled with `secret_env_missing`, and a malformed map with `secret_env_invalid`, all before anything is created; none of the three quotes a name or a value. Clients check `HostCapabilities.session_new_secret_env_supported` first, because a daemon without it drops the field silently and would start the agent without its credential (the Rust client raises `session_new_secret_env_unsupported` without sending the request). Optional `client_request_id` makes the call idempotent: 1 to 128 bytes of `[A-Za-z0-9._:-]`, anything else fails with `bad_request` before anything is written or claimed. The key is scoped to the daemon, not to a caller (the typed caller scope of #223 will qualify it), and is claimed for the whole registry right after the parameters validate, before the agent, its executable or any target is resolved, so two requests that share a key cannot both create and an exact repeat never fails because a profile changed or a binary went missing. The daemon persists the key and a fingerprint of the request on the session's record (`metadata.jsonl`, store schema 14) and never reports either on `SessionInfo`. The fingerprint is `v1:` and the SHA-256 of the typed parameters in a fixed order; it covers every parameter except the key itself, `cols` and `rows` (they come from the caller's terminal, so a retry after a resize repeats the request) and the `secret_env` values (only the sorted slot names are covered, so no digest of a credential is persisted); it is never computed over the received bytes, and `name` is covered as sent, before the daemon trims it. A key whose create settled and whose fingerprint matches returns the session as it is now with `replayed: true`: nothing is created, no hook runs and no input is injected, `applied_input` is `true` when the retry carries `input` (a create that kept its record delivered its input, or it was rolled back), and `worktree_source` and `prompt_delivered` are absent because they are facts of the first response and are not persisted (a client must not read the absence as a failed acknowledgement when `replayed` is set). A key whose fingerprint differs, including the same key with another `agent`, `input` or `metadata`, fails with `session_request_conflict` (runtime class) and creates nothing; a request that differs only in `cols`, `rows` or a `secret_env` value is a replay, so the existing session keeps its original credentials. A key whose create has not settled fails with `session_request_in_progress` (runtime class, `recover`: retry the same request) while the create task runs, which includes the wait for the acknowledgement of an initial input, and while the session's record still carries its create or initial-input marker (the deferred-prompt marker of a kept create is not one: its replay returns the session), as for a `create_compensation_pending` session, or still holds the key without a live session (a removal that has not deleted its record); it clears when the create settles, the compensation finishes or the record is gone. Both errors name the session in `msg` and in `details.session_id`. A create that was rolled back frees the key, so a retry creates; so do `session.remove`, retention and a finished compensation, because the key lives on the record and dies with it. If two records carry one key (a hand-edited store), the key answers `session_request_conflict` naming the older session and the daemon logs a warning. A daemon that does not advertise `HostCapabilities.session_new_request_id_supported` drops the key silently and a retry would create a second session, so the Rust client and the TypeScript SDK check the flag on the connection that carries `session.new` and fail with `daemon/session_new_request_id_unsupported` without sending it, and a raw client must check the flag itself. Optional `context_package_digest` (the `content_hash` of `assistant.materialize`) pins the context package whose files the session reads by path, which is how `pohunek assistant` keeps its knowledge bundle for the life of the session. The daemon does not trust the value: under the package launch guard it requires an installed, enabled package of id `pohunek.context.assistant` at that digest, selected or not, whose root verifies, and otherwise fails with `assistant_package_missing` before anything is created. The digest is recorded in the session's resume binding (store schema 18) and joins the digests that block `package.uninstall` while the session is live, lost or resumable, until `session.remove` or retention removes the record; it is part of the `client_request_id` fingerprint only when present. A daemon that does not advertise `HostCapabilities.session_new_context_pin_supported` drops the field silently and leaves the files unpinned, so a client checks the flag before sending it (the Rust assistant launcher sends it only when the `host.inspect` it prepared from advertises it, and the Rust client and the TypeScript SDK check the flag again on the connection that carries `session.new`: a daemon replaced by an older release in between fails the call with `daemon/session_new_context_pin_unsupported` without sending it). Optional `fetch_ref` (`source_ref` plus `commit`) fetches one extra ref from `origin` into the worktree's repository without checking it out, before any hook runs: the daemon requires a worktree session (`branch`), so without `branch` the call fails with `bad_request`; the source ref must be a full ref on `origin` (`refs/` prefix, `git check-ref-format`, no leading `-`/`+`), the commit a full lowercase hex id (40 or 64 digits), anything else failing with `bad_request` before anything is created. The daemon fetches `source_ref` into a private ref without writing `FETCH_HEAD` (git older than 2.29 fails the fetch with `fetch_ref_failed`), without recursing into submodules and without moving a remote-tracking ref (configured `remote.origin.fetch` refspecs are ignored), checks that it peels to `commit` (`fetch_ref_not_found` when there is no `origin` or it has no such ref, `fetch_ref_commit_mismatch` when the ref peels to another commit — the message and `details` name `expected_commit`, `fetched_commit` and `source_ref` — and `fetch_ref_failed` for any other fetch failure), and promotes the commit to the daemon-chosen `refs/pohunek/sessions/<session_id>/fetched` once the checkout stands, before the post-create hook, so the commit is visible to the agent and the hooks; the session ref then lives as long as the worktree binding: a refused or failed request leaves no session, binding, worktree, temp ref or session ref behind, and binding cleanup (including `session.remove`) deletes the session ref. The fetch runs after base and `branch_source` resolution, so it is independent of `branch_source: remote`, and a required `post-create` hook that fails afterwards still compensates the session ref away. The first response reports `fetched_ref` `{ref, source_ref, commit}`; a replay (`replayed: true`) and the stored `SessionInfo` never carry it. A daemon that does not advertise `HostCapabilities.session_new_fetch_ref_supported` drops the field silently, so a client checks the flag before sending it (the Rust client and the TypeScript SDK fail with `daemon/session_new_fetch_ref_unsupported` without sending it, like the older gates). Optional `agent_options` (option id to choice id, at most 16 entries, each id 1 to 64 bytes of `[A-Za-z0-9._-]` not starting with `.` or `-`, anything else `bad_request` before anything is resolved) selects one choice per option of the profile's `[options]`; an option it does not name takes its default, and the values a choice adds to the launch come from the profile file only. A selection naming an option the profile does not declare fails with `agent_option_unknown`, a choice its option does not declare with `agent_option_choice_unknown`, and any selection for a bare runtime or a profile without options with `agent_options_not_declared`; a preset resolves to its parent with the merged selection (the parent's defaults, the preset's choices, then `agent_options`), and any selection for a `locked` preset fails with `agent_options_locked`. After the launch probe accepts the program, every selected choice's `min_runtime` is compared with the probed release: a lower release fails with `agent_option_choice_unavailable` and a runtime that reports no version fails closed with the same code; floors are checked at create only, a resume relaunches the recorded launch. All of these refuse before any worker, record or worktree exists and name ids only. The result's `session.agent_options` reports every option's resolved choice, defaults included. The selection is covered by the `client_request_id` fingerprint as sent (absent when empty, so older fingerprints keep matching). A daemon that does not advertise `HostCapabilities.session_new_agent_options_supported` drops the field silently and launches every default, so a client checks the flag before sending a non-empty selection (the Rust client and the TypeScript SDK fail with `daemon/session_new_agent_options_unsupported` without sending it). Optional `skip_repo_hooks: true` runs none of the in-repo hook layer (`.pohunek/hooks/<event>` and the legacy `.pohunek/setup`) for any lifecycle hook of the session, for its whole life: `pre-create`, `post-create`, `session-start`, `agent-state`, `session-stop`, `pre-remove` and `post-remove`, also after a resume, a daemon restart and in a create's rollback; the in-repo layer is never looked up, so no file or link shape of the checkout changes that, and the host-global layer still runs. It suits a checkout whose content the caller does not trust, such as a pull-request head. The switch also covers submodules: no program configured in a submodule runs for the session. The session reports it as `skip_repo_hooks: true` (persisted on the session record, the resume binding and the worktree binding, store schema 21), and the request fingerprint of a keyed create includes it, so a repeat that differs only in the switch is `session_request_conflict`. When `hooks.required` lists an event the host-global layer has no script for, a switched create fails with `configuration/hook_required_skipped` before any hook, fetch or git command runs and before anything is created; the same code ends a create whose host script is gone by the time its post-create step runs, which is then rolled back. The switch also runs none of git's own hooks for the session, neither a hook of the hooks directory nor a hook the configuration names (`hook.<name>.command`, git 2.54 or newer), and no fsmonitor hook: every git command the daemon runs for it takes `-c core.hooksPath=/dev/null -c core.fsmonitor=false` and turns off every configured hook and every filter driver the configuration it sees defines, listed just before the command (a Git LFS file stays a pointer file), and its `session.diff` passes `--no-textconv` (external diff drivers are off for every `session.diff`). The agent and the host-global hook scripts get `core.hooksPath=/dev/null`, `core.fsmonitor=false` and the off settings of every configured hook their own git sees in the session's directory as more `GIT_CONFIG_COUNT` pairs appended behind the pairs their environment already sets (git 2.31 or newer), listed when they start; their own git still applies filter, textconv and external diff drivers. An agent environment that sets `GIT_CONFIG_PARAMETERS` or a `GIT_CONFIG_COUNT` that is not a decimal number, in which git cannot list the configured hooks, or that names a hook whose name is not UTF-8 fails the create with `configuration/git_hooks_env_conflict`, which is then rolled back, and a relaunch with the same code; the error names the variable or hook, never a value. A host-global hook script whose configured hooks cannot be listed does not run and is reported as not spawned. The switch is not inherited by a session started later in the same checkout (a child or an in-place session), so a client passes it to each. A daemon that does not advertise `HostCapabilities.session_new_skip_repo_hooks_supported` drops the field silently and runs the repository's hooks, so a client checks the flag before sending it (the Rust client and the TypeScript SDK fail with `daemon/session_new_skip_repo_hooks_unsupported` without sending it). |
| `session.list` | `SessionListParams` or `null` | `Vec<SessionInfo>` | Lists sessions; filters use AND semantics. `session.list` rows may carry `attention_isolated_by` (never on `session inspect`): the id of the nearest ancestor flagging `pohunek.attention.children=isolate` above the row (no flagged ancestor, or a broken parent chain, reports no value). A client that shows one state derives it from `state` and `runtime.state` (a `lost` runtime is `crashed`, proven or not; the Rust `SessionInfo::condition()` and the TypeScript `sessionCondition(info, { listed: true })` give the same answer, and the answer is never sent on the wire); the recovery outlook of a crashed session needs `capabilities.resume` and `capability_refusals.resume`, which only list and inspect responses carry. Each entry also carries the activity cursor (`activity_epoch`, decimal-string `activity_revision`) of the returned snapshot once activity was recorded, so a client can order buffered `agent_state` events against it: a buffered event naming the snapshot's runtime (`worker_instance_id` and `runtime_generation`) and the same epoch whose revision is not greater is older than the snapshot. Events and stored records never carry the cursor. Metadata filters are available to every client of the window. |
| `session.inspect` | `SessionId` | `SessionInfo` | `SessionId` is a JSON string, e.g. `"s-1"`. Like `session.list`, the response carries the activity cursor of the returned snapshot once activity was recorded. An inspect response additionally carries `attach_ownership` (#2533) when any client is attached: the current `owner` (with `client_label`, `since_ms`, `owner: true` and `connected`, which is `false` while a disconnected owner's grace period runs) and every attached `clients` entry, each with the `stream_id` its `session.attach` returned (the `owner` entry has none). The field is absent with no attached client, absent from list rows, stored records and events, and absent from daemons that predate it. For a sandboxed session, `sandbox.refused` lists the last 16 destinations its network refused since its last launch, newest last, each with `host`, `port` (absent for a name asked about) and `reason`; `host` is the guest's own text. Only an inspect response carries it. |
| `session.stop` | `SessionId` | `SessionStopResult` | Stops a live session (the entry stays in `list`); it ends `stopped` with its root's exit. When a process outside the session's process group keeps the PTY open past the stop deadline, the worker force-closes the PTY output and the stop still succeeds with `SessionInfo.output_force_closed` set, because output written after the close is not retained. Before it records that exit, the worker sweeps every same-user process carrying the runtime's `POHUNEK_WORKER_INSTANCE_ID` marker (`SIGTERM`, then `SIGKILL` after the stop grace) and, while only processes whose environment cannot be read remain, re-reads the process table for up to the stop grace; if it still cannot prove every such process gone, it faults the runtime instead, the stop fails with `worker_operation_failed`, nothing is signalled that it could not attribute, and the session's runtime becomes `lost` (`runtime_lost_cleanup_unconfirmed` when the daemon's own sweep cannot confirm either). A stop whose root exit cannot be observed fails. A worker that stopped the runtime's processes but has not committed its terminal outcome within its 10 s wait refuses the stop as retryable; the daemon sends the same stop once more, which waits up to another 10 s for the commit, and fails with `worker_operation_failed` only when the commit is still pending after that, leaving the stop intent to decide the outcome once it lands. A `conflict` session is stopped by the identity its record names, only after the recorded generation's journal names the recorded worker and the service manager's job under that generation is that worker's: `session_runtime_conflict` (no recorded generation or worker), `runtime_identity_mismatch` (no journal names the recorded worker, or the job is not that worker's), `runtime_supervision_ambiguous` (journals unreadable, no job holds the still-running worker process, or the ownership-marker sweep cannot confirm every marked process exited), `runtime_supervision_unavailable` (job cannot be inspected). A refusal leaves the record unchanged. A session that already ended, which includes a lost runtime whose end was proven (it presents as `failed`), returns `{stopped: false}`. A `lost` runtime whose end was not proven, a `reconnecting` one and an `incompatible` one are refused with `session_runtime_lost`, `session_runtime_reconnecting`, and `worker_protocol_incompatible`. The call is not cancelled when the client hangs up. The Rust and TypeScript clients wait up to 90 minutes on a dedicated connection and report an elapsed deadline as `session_stop_outcome_unknown`; a repeated stop of a stopped session returns `{stopped: false}`. A worker that leaves the stop unanswered is ended through its service manager once the daemon proved the recorded identity (the proof failures are the `conflict` codes above), and the stop commits `stopped`; a stop behind an exchange the worker did not answer is refused with the retryable `session_runtime_reconnecting` after the daemon closed the connection, and a repeated stop ends the session once the daemon classified the worker. |
| `session.resume` | `SessionResumeParams` (a bare `SessionId`, or `{session_id, accept_profile_change?, recovery_note?, ask_repo_hooks?}`) | `SessionResumeResult` | `ask_repo_hooks` works like on `session.new`, for the scripts of the session's directory and repository. Explicitly recovers a terminal or lost logical session from captured native recovery metadata, reusing the logical session id but starting a new worker generation (a new native service job) with a new runtime id. The previous generation must be proven ended first; two generations of one session are never live at once. A lost runtime with `runtime_lost_cleanup_unconfirmed` requires a fresh, confirmed sweep of the exact runtime its journal names before a new generation is minted. A `runtime_lost` runtime whose loss carries `loss_cause` `user_manager_lost` resumes without that fresh sweep: the daemon discharged an earlier sweep blocked only by unreadable-marker processes because the user manager that held the worker was proven gone. When proving the previous runtime ended, missing or mismatched supervision evidence, or a sweep that still cannot prove the marked processes gone, returns `runtime_supervision_ambiguous` with a recovery hint and leaves the logical session recoverable for a later retry. When same-user processes whose environment cannot be read are the only obstacle, the error `msg` lists them (`pid`, start identity, command name; at most eight, then `and N more`; command names escaped as for `session.remove`) and no environment values are included. The call is not cancelled when the client hangs up, so a client that stopped waiting cannot tell whether the resume still completes: inspect the session before retrying. Before any recovery write or worker launch, recovery resolves the frozen program again and fails with `agent_binary_missing` when it no longer resolves to an executable; a runtime that declares a version probe (Hermes included) then revalidates that executable and returns `agent_runtime_unsupported`, with the same message as `session.new`, when the probe rejects it. Live, reconnecting, conflicting, or incompatible runtimes are rejected; a hook runtime without a native claim returns `native_identity_missing`, and one with a claim that was not verified as its launch process returns `native_identity_unverified`; an unreadable durable record, or absent, unreadable, ambiguous, or worker-id/instance-mismatched native generation evidence returns `native_identity_evidence_unavailable` before launch; a hook runtime whose tested worker journal carries a newer conversation switch that this daemon cannot verify refuses recovery with `native_identity_uncertain` instead of silently resuming the older verified target; other sessions without native metadata return `not_resumable` or `agent_not_resumable`. A Claude conversation id whose transcript cannot be found or verified under the effective Claude config home returns `agent_native_reference_missing` before a worker launches. A session launched from a host profile relaunches only while the profile still has the revision frozen into the session (see "Frozen profile revision" below): an edited profile, or a legacy session that never froze one, returns `agent_profile_changed`; a profile that no longer resolves returns `agent_profile_missing`; a host that cannot read its revision key returns `agent_profile_revision_unavailable`. An adopted built-in session whose profile differs only by the migration pin (`package` and `digest` keys) resumes and forks without the decision. `accept_profile_change: true` is the owner's decision to relaunch under the current profile and freeze its revision; it is accepted on the local control socket only and a remote caller gets `agent_profile_change_local_only` before anything is resolved. The bare id shape stays valid on every protocol version of the window and never accepts a change. Before anything launches, the declared existence check refuses with `agent_native_store_relocated` when the agent's store moved out of reach since the launch, and with `agent_native_reference_missing` when the conversation is not found (`native_store_check_task_panicked` when the check itself crashes). Daemon restart never calls this method automatically. A session with recorded option choices (`agent_options`) resumes with exactly those choices; a recorded choice the profile no longer declares fails with `agent_option_choice_missing`, also with `accept_profile_change`. A resume of a lost runtime also writes the crash-recovery note described under [Host-wide loss recovery](#host-wide-loss-recovery): the answer carries `SessionInfo.recovery_note` and never waits for the note, and `recovery_note: false` turns it off for this call. |
| `session.loss_groups` | `SessionLossGroupsParams` or `null` | `SessionLossGroupsResult` | Read-only. Lists lost sessions by loss group: `groups` (oldest first, each `LossGroup` with `id`, `first_detected_at`, `last_detected_at`, `earliest_ended_at` when recorded, `causes`, `members` in detection order, and `recoverable` when a preflight ran) and `ungrouped` (selected lost sessions with no recorded group). Params `{since?, group?, session_ids?, preflight?}` take at most one selector: `since` (RFC 3339, detected at or after that time), `group` (one group id) or `session_ids` (at most 256 ids); with none, every lost session is selected. With `preflight: true` every selected session also gets one `members` entry (`RecoveryCandidate`) from the same pre-launch checks `session.resume` runs, including the native transcript check, so `outcome` (`would_recover` or `not_recoverable`) matches what a resume would do. `reason` is the error code the resume would return; it is set for `not_recoverable`, and on a `would_recover` member it is an advisory `runtime_lost_cleanup_unconfirmed` when the fresh marker sweep, which the dry run does not perform, is still needed. `relaunch` (set only with `not_recoverable`) is a hint to start a new session with the same agent and working directory through `session.new`; it creates a new session id and is not an action. `native_session_id`, `native_session_path`, `native_last_activity_at`, `loss_group`, `loss_detected_at`, `name`, `agent`, `cwd` and `loss_message` describe the member. The method writes nothing, is not owner-only, is not audited and is cancelled when the client hangs up. A daemon without it answers `method_not_found`; clients check `HostCapabilities.session_loss_groups_supported` first, and the Rust client and the TypeScript SDK refuse with `daemon/session_loss_groups_unsupported` without sending. |
| `session.remove` | `SessionRemoveParams` | `SessionRemoveResult` | Evicts a session from the registry, stopping it first if still live. Unknown id is `session_not_found`. A `reconnecting` or `incompatible` runtime, or a `conflict` whose reason is `runtime_supervision_ambiguous`, is retired through the service manager by the exact worker generation its record names, and every worker the session's journals record for that generation must then be gone, before the record is deleted. A `conflict` for any other reason (a resume-binding conflict such as `resume_binding_shape_mismatch` included) whose record names a worker generation, a worker and a worker instance is removed only after the daemon proves its recorded identity: the generation's journal must name the recorded worker and the service manager's job under that generation must be that worker's, with the refusals of `session.stop` (`runtime_identity_mismatch`, `runtime_supervision_ambiguous`, `runtime_supervision_unavailable`), and the removal intent is persisted before the generation is retired. A `reconnecting` or `incompatible` record that names no generation fails with `session_runtime_reconnecting` or `worker_protocol_incompatible`, and a `conflict` that names no generation or worker fails with `session_runtime_conflict` unless the caller consents through `session.remove_accepting_unconfirmed` (a conflict that names a generation but no worker is refused even with consent); a retirement the service manager cannot complete fails with `runtime_supervision_unavailable`; a still-running worker journaled under another generation fails with `runtime_identity_mismatch`; unreadable session journals or a journaled worker still running after the retirement fail with `runtime_supervision_ambiguous`. The record is kept in every refused case. Every removal then sweeps the processes carrying the session's runtime ownership markers (every runtime its record or a journal of its generation names); a runtime named only by the record is signalled only when its process also carries this session's marker. A missing session marker leaves removal retryable even with `session.remove_accepting_unconfirmed`. A sweep that cannot confirm every marked process exited fails with `runtime_supervision_ambiguous` after the removal intent was recorded, keeping the session listed so a retried removal, or the next daemon start, finishes it. When same-user processes whose environment cannot be read are the only obstacle, the error `msg` lists them (`pid`, start identity, command name; at most eight, then `and N more`) and `recover` tells the operator to inspect and end the ones belonging to the session and retry; no environment values are included. It always refuses on an unconfirmed sweep; `session.remove_accepting_unconfirmed` is the consent variant. Worktree cleanup is best-effort: the result reports `worktrees_removed` for checkouts that are gone and `worktrees_failed` for an owned checkout whose `git worktree remove` failed, whose binding is dropped regardless, so the leftover directory needs manual cleanup. A failing, timed-out or not allowed worktree `pre-remove` or `post-remove` hook never blocks the removal; the result's optional `warnings` (omitted when empty) carries a `hook` warning that names the event, because the session record is gone once the call returns. This is an explicit operator removal and is deliberately not subject to the retention sweep's unsaved-work hold. The call is not cancelled when the client hangs up; an elapsed client deadline is `session_remove_outcome_unknown`. The removal's stop waits for a pending terminal commit like `session.stop`. A worker that stops answering the removal's stop ends it with `worker_operation_failed` and keeps the record; a removal behind a connection the daemon closed after an unanswered exchange fails with the retryable `session_runtime_reconnecting`. While a move is bringing the session to this host it is refused with `runtime/session_moving`. Its params are `SessionRemoveParams`: the bare id, or `{session_id, lose_newer_work}`. A superseded copy of a moved session that alone holds newer work is refused with `runtime/session_remove_newer_work` (the message names the session, the other host and how old the state that host started from is, `recover` names the session by id, and the details carry `owner_host`) unless `lose_newer_work` is `true`; the other host is then told that the work is gone. An object without `lose_newer_work` is `bad_request`. |
| `session.remove_accepting_unconfirmed` | `SessionRemoveParams` | `SessionRemoveResult` | Removes a session exactly like `session.remove`, except that when the marker sweep of its runtimes is unconfirmed solely because same-user processes with unreadable environments may belong to them, it proceeds instead of refusing with `runtime_supervision_ambiguous`. The daemon never signals those processes; it logs each accepted process at `warn` once the sweep lets the removal proceed, before any cleanup, and lists the set in `accepted_unconfirmed_processes` (`pid`, `start_identity`, optional `command`; the field is omitted when empty). The list is deduplicated and holds the first 64 accepted processes; when more were accepted, `accepted_unconfirmed_total` carries the full count (the field is omitted otherwise, and a reader that does not know it ignores it) and the daemon log names every one. A removal with more than 1024 candidates is refused with a count of at least the candidates found before anything is deleted, because every accepted process is logged. Each `command` is a kernel command name with every character outside ASCII letters, digits, space and `._-+:@/` escaped as `\u{..}` and long names shortened with `...`, so it is safe to print. Consent covers this one call only: nothing stores it, a retried removal needs it again, and the reconciliation finalizer and the retention sweep never have it. Every other unconfirmed reason (a signalled process still running, a sweep error, a missing supervision configuration) and every other refusal of `session.remove` still applies with the same error codes. A process among the accepted ones that does carry the runtime marker keeps running unsupervised after the worktree, logs and record are deleted. A daemon without this method answers `method_not_found`. Its client deadline and outcome-unknown error are those of `session.remove`. The consent also covers a `conflict` whose durable record names no part of a worker generation (no service id, generation or executable; no journal or job can prove it): the removal then skips the identity proof, never retires a job, and sets `identity_proof_skipped` in the result (omitted when `false`; a reader that does not know it ignores it). The decision is taken from the classification of the entry, so a partial, malformed or foreign generation is not skipped for as long as that entry stays in memory; the classification is not persisted, and a rewritten record no longer shows the generation. Before it skips the proof the daemon refuses, keeping the record, the worktree and the journals, when a worker may still run: a worker answers or claims the session's runtime slot (`runtime_identity_mismatch`), a non-terminal journal of the session names a worker process that still runs (`runtime_identity_mismatch`), or the slot or the journals cannot be read (`runtime_supervision_ambiguous`). It then sweeps by ownership marker the runtime the record names (also requiring the session marker) and every runtime any journal of the session names, across all generations and within each journaled worker's bounds; an unreadable or mismatched journal refuses with `runtime_supervision_ambiguous`. The journals are kept for the startup collection. A record that names no runtime and has no journal has nothing to sweep. A `conflict` that names a generation is never removed without the proof. Takes the same `SessionRemoveParams` and refuses the loss of newer work the same way. |
| `session.adopt` | `SessionAdoptParams` (`session_id`, `new_parent`) | `SessionAdoptResult` | Owner only: gives `session_id` the parent `new_parent` (`spawned_by` with this daemon's id), persists it and emits `session.updated`. A caller inside a session's process tree gets `runtime/session_right_denied` (`reason=owner_only`). A loop (`new_parent` is the session or one of its descendants), a session as its own parent, and a session inside a `session.remove_tree` cascade in progress are `runtime/session_adopt_refused` (`reason=cycle`, `self_parent`, `tree_removal_in_progress`). Unknown ids are `session_not_found`; an external session is read-only. A daemon that predates the method omits `session_adopt_supported`. |
| `session.move` | `SessionMoveParams` (`session_id`, `to`, `plan_only`, `end_background`, `unattended`) | `SessionMoveResult` (`move_id`, `blockers`, `warnings`, `repository`, `retry_max_ms`) | The owner, or a session naming itself (placed by its process): that one asks, and the daemon carries the move out after its turn, at once when the `send` entry has `session_may_move = "allow"`, else after the owner sends the same call (`awaits`: `approval` or `turn_end`; `own_session` in the plan). Moves an idle session in a worktree of its own to the host `to`, a `host_id` of the `send` list of `move.toml`. A daemon that does not offer moves answers `session_move_unsupported`; `host.inspect` advertises `session_move_supported`. `plan_only` reports the blockers and warnings and changes nothing. Otherwise the call answers once the move started; the session's `custody` tells how far it is. A blocker is `move_blocked`, naming all of them, and nothing is stopped. Each finding says in one line what to do next; `on_target` marks one the other host found. A finding may also carry `names` (the paths or names it is about, never file content) and `count`. Content that cannot move is one blocker for each reason: `git_operation_in_progress`, `detached_head`, `no_commit`, `unmerged_paths`, `sparse_checkout`, `nested_repository`, `dirty_submodule`, `special_file`, `path_not_utf8`, `too_many_private_files`, and `limit_exceeded` when the changes are above the `[move]` limits, which is told before the agent is stopped. A session that runs in a sandbox is `sandboxed_session` and stays on its host; a target whose project or repository requires a sandbox answers `sandbox_required`, at the move and at a take-over, because a moved session runs on the host. Warnings of the content: `ignored_stay`, `stashes_stay`, `unpushed_branches_stay`, `submodules_stay`, `submodule_commits_stay`, `lfs_stay`, and `untracked_credentials` (untracked files whose name is that of a credential travel with the session; a file listed in the repository's `info/exclude` (`git rev-parse --git-path info/exclude` names it) does not). Work the agent left running is one `background_work` blocker per task, and `end_background` moves anyway: that work ends with the stop and is not started again. `unattended` says nobody sits at a terminal, so a question the agent may ask on the target blocks the move. A plan also answers for a host the `send` list lacks (`target_not_allowed`) and for a target that does not accept this host (`source_not_allowed`), and a busy agent does not hide the other blockers. `repository` is the identity the `send` list uses; `retry_max_ms` is the longest wait between two asks of a host that owes an answer. Errors: `move_peer_not_allowed`, `move_peer_unreachable`, `move_config_invalid`. A plan for a request that ends background work answers one `background_work_ends` warning per task until it is approved. |
| `session.move_cancel` | `SessionMoveCancelParams` (`session_id`) | `SessionMoveCancelResult` (`move_id`) | The owner, or the session itself. Withdraws a move that has not started. Errors: `move_not_cancellable`. |
| `session.take_back` | `SessionTakeBackParams` (`session_id`, `confirm`) | `SessionTakeBackResult` | Owner only, local control socket only: returns the ownership of a moved session to this host when the other host cannot answer. `confirm: true` accepts that the other copy may run until it learns of the take-back and that work done there is not included. The session stays stopped; `session.resume` starts it. Errors: `session_take_back_refused` (`reason=unconfirmed`, `not_moved`, `move_running`), `session_take_back_local_only`, `session_not_found`. |
| `session.keep` | `SessionId` | `SessionKeepResult` (`session`) | Owner only. Stops saying that another host has newer work of the session. Nothing is deleted on either host; newer work reported again shows it again. |
| `session.take_over` | `SessionTakeOverParams` (`session_id`, `confirm`) | `SessionTakeOverResult` (`peer`, `name`, `captured_at`, `age_seconds`, `session`) | Owner only, local control socket only: starts a session here while the host that owns it does not answer, from the newest state this host holds: a move of that host staged completely and never committed, else what it sent ahead. A move of that host with no outcome is ended. Without `confirm` it answers the plan: how old the state is. With it the session is owned here at a higher epoch and started, and the other host is told as soon as it can be reached. Nothing takes over on its own. Errors: `session_take_over_refused` (`reason=source_answers`, move the session instead; `owned_here`; `move_running`; `not_prepared`; `preparation_changed`; `revoked`; `failed`; `outcome_unknown`), `session_take_over_conflict` (another host claims the session), `session_take_over_local_only`, `session_move_unsupported` and the refusals of the import. A client gives it the response budget of a creation; an elapsed deadline of a confirmed one is `session_take_over_outcome_unknown`. |
| `session.prepared` | `null` | `SessionPreparedResult` (`sessions`) | Read only, local control socket only: the sessions of other hosts this host could take over, each with `session_id`, `name`, `peer`, `captured_at` and `age_seconds`. |
| `move.peers` | `null` | `MovePeersResult` (`send`, `receive`) | The move allow-list of this host, read from `move.toml`. A file that is unsafe or not of the schema answers `move_config_invalid`. |
| `move.allow_target` | `MoveAllowTargetParams` (`peer {host_id, overlay, peer_id}`, `projects`, `session_may_move`, `on_lid_close`, `prepare`) | `MovePeersResult` | Owner only, local control socket only: admits a move target, replacing the entry of the same peer. Errors: `move_allow_local_only`, `move_config_invalid`. `prepare` names repositories of `projects` whose sessions are sent to the host after each finished turn, ahead of a move; a repository is prepared for one host. |
| `move.allow_source` | `MoveAllowSourceParams` (`peer {host_id, overlay, peer_id}`) | `MovePeersResult` | Owner only, local control socket only: admits a host that may move sessions here. Errors as above. |
| `handover.check` | `HandoverCheckParams` (`move_id`, `session_id`, `source_host_id`, `requested_by`, `epoch_to`, `repository`, `branch`, `head`, `agent`, `agent_options`, `launch_args_digest`, `binding`, `program_version`, `size_bytes`, `unattended`, `skip_repo_hooks`, `hook_scripts`, `filters`) | `HandoverCheckResult` (`host_id`, `blockers`, `warnings`, `limits`, `haves`, `branch`, `prepared_commit`) | Peer daemons only, admitted by the live `receive` list. `prepared_commit` is the capture the caller sent ahead that this host still holds. Answers every finding at once. The one thing it changes: an incoming move of the same session that has had no outcome for longer than `[move] max_age_days` is revoked and its data removed, the same way the expiry does it; a younger move stays. `hook_scripts` names each repository hook script of the moving worktree by event and SHA-256, and this host judges them by its own project permission, which a move never carries or changes. A blocker with an unknown `code` still blocks. `filters` names the git filter drivers the source applies to files of the worktree; one the repository here does not configure is the blocker `filter_not_configured`. Codes: `epoch_stale`, `session_owned_here`, `project_not_registered`, `project_ambiguous`, `agent_unavailable`, `profile_runtime_differs`, `runtime_unavailable`, `profile_uses_secret_env`, `move_runtime_unsupported`, `runtime_older`, `login_missing`, `cwd_too_long`, `move_too_large`, `move_running`, `branch_unusable`, `staging_full`, `disk_full`, `staging_unreadable`, `projects_unreadable`, `launch_environment_unavailable`, `agent_probe_failed`, `folder_trust_missing` (the agent's configuration records no trust for the main checkout), `folder_trust_unknown` (it cannot be read, or the package does not say where it is; both are a warning for a move its owner waits for and a blocker otherwise), `hook_required_not_allowed` (`hooks.required` of this host lists `post-create` and the script is not allowed here), `hook_required_skipped` (it is listed, the session skips repository hooks and the host has no script), and the launch errors of the program. Warnings: `repo_hooks_off` (names the events whose script would not run here), `package_differs`, `launch_arguments_differ`, `branch_renamed`, `program_not_probed`, `version_not_compared`, `login_not_checked`, `login_unconfirmed`, `commits_not_listed`. |
| `handover.open` | `HandoverOpenParams` (`move_id`, `session_id`, `source_host_id`, `requested_by`, `epoch_to`, `part`, `size`, `sha256`, `restart`) | `HandoverOpenResult` (`stream_id`, `received`, `sha256`, `complete`) | Peer daemons only, admitted by the live `receive` list. Opens one part of a move: `manifest` first, then `bundle` and `conversation-<index>` exactly as the manifest names them. A second connection sends `{"attach": <stream_id>}`, reads a `HandoverStreamReply` line, writes the bytes after `received` and reads a second line. The id is used once, expires like an attach id and serves only the peer it was made for. A cut part is kept: a new `handover.open` answers `received` and the digest of those bytes, and `restart` sends it from the start. A newer stream of the same move stops the older one. Errors: `move_blocked`, `move_revoked`, `part_not_in_manifest`, `digest_mismatch`, `limit_exceeded`; on the stream also `move_stream_not_found`, `move_stream_expired`, `move_stream_replaced`, `move_stream_idle`, `move_stream_cut`, `move_peer_not_allowed`. |
| `handover.prepare` | `HandoverPrepareParams` (`checkpoint_id`, `session_id`, `source_host_id`, `epoch`, `part`, `size`, `sha256`, `restart`) | `HandoverOpenResult` | Peer daemons only, admitted by the live `receive` list. Opens one part of a capture sent ahead of any move; the parts travel like those of `handover.open`. A `manifest` of another checkpoint replaces the one on its way. Errors: `prepare_refused` (this host owns the session, has a newer copy or is receiving it), `prepare_superseded`, `prepare_limit` (the captures this host holds are at `[move] max_prepared_bytes`), `unexpected_link`, `project_not_registered`, `part_not_in_manifest`, `digest_mismatch`, `limit_exceeded` and the stream errors of `handover.open`. |
| `handover.prepare_complete` | `HandoverPrepareCompleteParams` (`checkpoint_id`, `session_id`, `source_host_id`, `manifest_digest`) | `HandoverPrepareCompleteResult` (`prepared_commit`) | Peer daemons only, admitted by the live `receive` list. Keeps the arrived capture without a ref: nothing lists or sends it, and no file, branch or session appears. It replaces the one held before. Idempotent. Errors: `prepare_superseded`, `prepare_refused`, `missing_part`, `missing_prerequisite`, `broken_bundle`, `unexpected_link`. |
| `handover.prepare_drop` | `HandoverPrepareDropParams` (`session_id`, `source_host_id`) | `HandoverPrepareDropResult` (`dropped`) | Peer daemons only: the host that sent it, or one the `receive` list admits. Releases everything held of the session. |
| `handover.stage` | `HandoverStageParams` (`move_id`, `session_id`, `source_host_id`, `manifest_digest`) | `HandoverStageResult` (`branch`, `renamed`) | Peer daemons only, admitted by the live `receive` list. Imports the received branch, worktree and conversation and prepares the session without registering it. Idempotent; a refusal leaves the host as it was. Errors: `move_blocked`, `move_revoked`, `digest_mismatch`, `move_peer_not_allowed` and the refusal of the content (`missing_part`, `missing_prerequisite`, `broken_bundle`, `invalid_manifest`, `unsafe_path`, `limit_exceeded`, `branch_exists`, `path_exists`, `conversation_exists`, `broken_conversation`, `cwd_too_long`). |
| `handover.commit` | `HandoverStageParams` | `HandoverResolveResult` (`outcome`) | Peer daemons only, admitted by the live `receive` list. The commit point: writes the staged session, owned by this host at the move's epoch, and then starts its agent. `outcome` is absent when the answer could not be made durable. An error (`move_not_staged`, `digest_mismatch`, `epoch_stale`) does not settle the move: the source asks `handover.resolve`. |
| `handover.resolve` | `HandoverResolveParams` (`move_id`, `session_id`, `source_host_id`, `epoch_to`, `received`) | `HandoverResolveResult` (`outcome`) | Peer daemons only: the source a move records, or a host the `receive` list admits. Answers the durable outcome of a move; a move this host has not committed, also one it has never heard of, is written as `revoked` first. `outcome` is absent when the answer could not be made durable, and the caller asks again. `received` says the source has recorded the commit; only then may the target forget the move in time. Errors: `move_peer_not_allowed`. |
| `handover.supersede` | `HandoverSupersedeParams` (`move_id`, `session_id`, `source_host_id`, `epoch`, `owner`, `checkpoint_id`, `newer_work_dropped`) | `HandoverSupersedeResult` (`effect`, `epoch`, `owner`, `newer_work`) | A claim that `owner` owns the session at `epoch`, from a host that is the other end of a recorded move. A higher epoch stops this copy and keeps its files (`superseded`); the same epoch with another owner is `conflict` and stops nothing; the same epoch and owner, or a lower epoch, changes nothing. The result carries the highest epoch and owner the receiver knows, which the caller applies by the same rules. `checkpoint_id` names the capture the caller took the session over from, when no move connects the two. `newer_work_dropped` says the caller removed its copy that held newer work. `newer_work` in the result says the receiver keeps work newer than what the caller started from. |
| `session.remove_discarding_work` | `SessionRemoveDiscardingWorkParams` (`session_id`, `accept_unconfirmed_cleanup`) | `SessionRemoveResult` | Owner only. `session.remove` that also deletes work of the session's sandbox that was not taken out. Every other removal method refuses such a session with `sandbox_work_not_taken`, and keeps it. A sandboxed session's disk is deleted only after every process of its sandbox is gone; otherwise the removal fails with `sandbox_unavailable` and keeps the record. |
| `session.remove_tree` | `SessionRemoveTreeParams` (`session_id`, `accept_unconfirmed_cleanup`) | `SessionRemoveTreeResult` | Removes a session together with its descendants, deepest first: the root plus every session whose `spawned_by` chain leads to it, enumerated from a snapshot and re-read before each removal, so a child added mid-cascade is kept with reason `descendant_added` (like `session_added_during_sweep`) and keeps its ancestors. The tree is bounded: more than 64 sessions is refused with `bad_request` before anything is removed. An unknown root is `session_not_found` and an external root is `session_external_read_only`, both before anything is removed. Every descendant goes through the normal `session.remove` safety with one exception: a live descendant is kept with reason `live` and is never stopped. A descendant with a held worktree is kept with reason `worktree_held` (consent never waives the hold), an `external` descendant is kept with reason `external`, and a generationless `conflict` is kept with reason `not_removable` without consent and removed with `identity_proof_skipped` under `accept_unconfirmed_cleanup: true`; a failed descendant removal, and a failed root removal after descendants were removed, are reported once as `refused` with the error while earlier nodes stay removed. A kept or refused node keeps its ancestors with reason `descendant_kept`. Only the named root follows `session.remove` exactly, including stopping a live root. The result counts `removed`, `kept` and `refused` and lists one row per walked node with `session_id`, `parent`, `depth`, `outcome` (`removed`, `kept`, `refused`), `keep_reason`, `hold`, `removal` and `error`. A `keep_reason` or `hold` a newer daemon defines reads as `unknown` on the Rust client and the CLI; an unknown `hold` stays a hold and is never read as `None`. A daemon without this method answers `method_not_found`; clients check `HostCapabilities.session_remove_tree_supported` first (the Rust client and the TypeScript SDK refuse without sending). |
| `session.attach` | `SessionAttachParams` | `SessionAttachResult` | Mints a one-shot attach stream id. The optional `ownership` (#2533) selects the attach's role: `auto` (the default when absent) owns the session when it has no live owner, `take` claims it even when another client owns it, `viewer` never owns it. The result's `is_owner` reports the resolved role (absent from daemons that predate it). The optional bounded `client_label` (1..=64 printable bytes) is shown by `session.inspect` and is the stable client claim: inside the owner grace window an `auto` attach whose label matches the disconnected owner's re-claims the role. The optional `stream_format: "framed"` and `resume` point (`worker_instance_id`, decimal-string `runtime_generation`, decimal-string `after_offset`) ask for the framed, offset-resumable attach stream (#2536); `resume` without `stream_format: "framed"` is `bad_request`, a resume point naming another worker life is dropped at mint and re-checked at redeem, and the result echoes `stream_format: "framed"` only when the daemon will frame the stream — a live runtime identity exists and the worker negotiated the resume-capable protocol version (absent means the stream is raw, so a client that offered framing falls back to raw bytes against a daemon or worker that predates it). |
| `session.detach` | `SessionDetachParams` | `SessionDetachResult` | Cancels an active attach stream. After a worker stream failure, the first call returns its optional typed `error` and consumes that short-lived result; unknown or already-consumed streams return `detached: false` without `error`. A caller inside another session's tree that has no right over the stream's session gets the same `detached: false` without `error` (identical to an unknown stream, so the id is not enumerated) and the stream stays live; the refusal is audited server-side. Owner and own-session callers keep the same result. |
| `session.claim_ownership` | `SessionClaimOwnershipParams` (`stream_id`) | `SessionClaimOwnershipResult` | Promotes an already redeemed attach stream to the session's owner in place, so a viewer keeps its connection, its output history and its screen instead of detaching and attaching again with `take` (#2911). The displaced owner stays a client and becomes a viewer exactly as a `take` demotes it, the settled chain below the claimer is dropped as a redeemed `take` drops it, and no undisplaced token or displaced-owner entry is created (#2661, #2664). The result reports `is_owner`: `false` for a stream that is not an active attach of a session, shaped exactly like a refused claim so a guessed stream id reveals nothing. The caller needs the same right over the stream's session as `session.detach` reads; a refusal answers the same `is_owner: false` and is audited. The caller reports its own size with a stream-attributed `session.resize` afterwards, which the daemon now accepts because the stream owns the session. A daemon that predates the method answers `method_not_found`; check `session_claim_ownership_supported`. |
| `session.resize` | `SessionResizeParams` | `SessionResizeResult` | Resizes the PTY on the control connection. An attach-attributed resize carries `attach` with its stream id (#2533) and is refused with `not_attach_owner` when that stream is not the session's owner; the PTY is left untouched. Absent `attach` keeps the control-plane resize, which is attributed to no attach and always applies. |
| `session.input` | `SessionInputParams` | `SessionInputResult` | Injects text using agent-specific input framing. Hermes accepts at most `MAX_SESSION_INPUT_BYTES` UTF-8 bytes, permits LF and tab but rejects other C0/C1 controls without rewriting them. Hermes (through `text_policy = "hermes_safe_text"`) and a runtime whose descriptor declares `[input] refuse_while_blocked = true` (the Pi package, whose dialogs replace its editor) return `session_input_blocked` for fire-and-forget input while the activity is `blocked`; so does a runtime whose native reference uses the hook handshake (Claude in this release) for input that arrives while `blocked` and before its hook reported the native session (a pre-handshake answer to a dialog the agent drew itself); input with `wait` is refused for every runtime with `session_agent_blocked`; the error carries a `recover` hint that names `session.attach` (`pohunek attach`), the interactive way to answer the dialog. The refusal is absolute for `session.input`: there is no caller option that targets a dialog. Unsafe or oversized Hermes text returns `session_input_rejected`. Every per-session input holds one gate through its complete framing transaction, preventing waited/waited and waited/fire-and-forget interleaving. Zero-delay input sends one worker plan with a body fragment and a separate submit fragment; delayed-framing input, waited or fire-and-forget, sends two single-fragment plans (body, then submit) with the daemon-side submit delay between them. Body and Enter are never merged into one paste burst. With `wait`, every Rust/TypeScript typed call path, including generic `Client.call`, routes through the dedicated helper, normalizes absent `until` to `[]` before wire validation, and rejects `timeout_ms` outside `1..=8000` before transport. The daemon deduplicates targets, acquires a waiter permit, starts the overall deadline before the input gate, and rejects blocked activity with `session_agent_blocked` both before the gate and at the causal boundary, independently of provider fire-and-forget policy. Waited input on nonzero-delay framing is daemon-paced: the daemon writes the body as one worker plan, waits out the submit delay, re-checks activity and the runtime identity under the session lock, and only then writes Enter as a second plan, capturing the runtime-scoped activity revision boundary immediately before Enter's send starts. The session input gate stays held across both writes, so no other input to the session interleaves. Ordering guarantee: the submit is written only after the body was flushed and acknowledged and at least the submit delay later, and no byte of another writer lands inside a fragment. The worker control connection is released once the body is acknowledged and is not held during the delay, so other control requests such as resize, stop and observation are served while the delay runs, and attach input may land between the two plans. A worker terminal-query reply (DA1, DSR 5, CPR, OSC 7501 probe) may land there too: the submit delay is a pause, and a reply to a query the program asked during it is written when it was asked, as during a fragment's `delay_after`. Only two fragments of one plan that follow each other without a delay are closed against replies. Fire-and-forget input succeeds when the agent's process ended after the text was delivered, because Enter then has nothing to reach. A control plan carrying its own `delay_after_ms` between fragments keeps the same rule: other control plans never interleave with it, and the worker's PTY lock is released while the delay runs. If the agent turned `blocked` during the delay, or the deadline or a daemon shutdown arrives before Enter is claimed, Enter is not written and the call fails with `session_input_not_submitted`; fire-and-forget input to a runtime that refuses input while blocked (Hermes, Pi) re-checks only the activity under the session's input rules before it writes Enter (the typed text may remain in the agent's input box and cannot be retracted); a replaced or exited runtime fails with `session_runtime_changed` or `session_not_running` and never receives Enter. A deadline or shutdown that arrives before the body is written, and a deadline no longer than the submit delay, write nothing and fail with `session_input_timeout` or `daemon_shutting_down`. On nonzero-delay framing an `idle` target (explicit, or through the default `idle` and `blocked` targets) is satisfied only by `idle` evidence that follows `working` evidence above the boundary, because the prompt box reads as `idle` until Enter is written; use `--until working` to confirm that the agent started on the input. Zero-delay framing acquires the exclusive worker write reservation before capturing runtime-scoped activity revision evidence immediately before send. Timeout or shutdown before send cancels the reservation and writes no bytes. After send begins, the exchange is cancellation-shielded and retains the session input gate until the late ACK is consumed. Matching evidence above that lower bound and observed through the fixed deadline succeeds, including evidence between PTY plan flush and worker ACK. After the plan is sent delivery outcome may be unknown, so callers inspect the session and do not retry blindly. Bounded evidence history retains the maximum wait window, so a later same-activity report cannot erase valid pre-deadline evidence. The result includes `activity`, `activity_source`, `runtime`, `activity_epoch`, decimal-string `activity_revision`, and `submitted: true` (Enter was written and matching evidence followed; absent for fire-and-forget input and from daemons that predate the field, so SDK helpers do not require it); SDK helpers require all five and return `session_input_wait_contract_mismatch` when a same-version daemon ignores `wait` or omits evidence, except for the prompt-only success below. `wait.allow_prompt_accepted: true` (the CLI sets it for every `--until` or `--timeout` wait) lets the Claude `UserPromptSubmit` hook report answer a `working` target when no `working` activity was observed: the result then has `prompt_accepted: true`, `submitted: true`, `runtime` and `activity_epoch`, and no `activity`, `activity_source` or `activity_revision`, because no activity was observed; SDK helpers accept that shape only from a caller that opted in and asked for `working`. An opted-in result of a Claude session on worker protocol 8 or newer whose hook schema admits the prompt action carries `prompt_accepted` (`false` when only activity answered); the field is absent otherwise (other runtimes, an older worker), where the timeout keeps the generic wording; a daemon that predates the field ignores the option and answers on activity alone. A report counts only when the hook started after the worker wrote the plan that carries Enter, for the submission's own runtime, before the deadline, and when the agent was not `working` at the boundary (a busy agent queues the input and its own `working` evidence answers). It never answers an `idle` target, nor the `working` evidence that delayed-submit framing requires before `idle`. A turn the agent starts on its own between the Enter write and the agent reading Enter makes the wait succeed on that report, so an acceptance means the prompt was submitted or queued. On a session whose manifest declares a program status source (`[program_status]`: Claude, Codex, Pi), `working` evidence from the process watcher (`activity_source: "process"`, output the terminal produced such as the startup banner or the composer repainting the typed text) never answers a `working` target and never counts as the `working` evidence that delayed-submit framing requires before `idle`; program status records, hook reports, and title or screen rules after the write still do. Sessions whose manifest declares no program status source keep the process signal. When neither activity nor an acceptance follows Enter, the wait ends with `session_input_timeout`, whose message names both for an opted-in `working` wait. Clients deduplicate by `(activity_epoch, runtime, activity_revision)`. Runtime exit returns `session_not_running`; a lost runtime returns `session_runtime_lost` (also when its proven loss made the session `failed`); replacement returns `session_runtime_changed`; external sessions return `session_external_read_only`; shutdown cancels delivery or waiting. A write the agent does not read for the configured stall bound (`[input] write_stall_timeout_ms` in `service.toml`, 3000 ms by default; the bound restarts after every byte the PTY accepts) fails with `session_input_stalled`, and the write may have delivered part of its plan, so the caller inspects the session before resending. The dedicated connection adds fixed response headroom beyond the overall deadline. |
| `session.screen` | `SessionScreenParams` | `SessionScreenResult` | Reads one bounded, rendered, runtime-bound terminal snapshot, with the optional `links` found on it, without acquiring attach ownership or resizing the terminal. |
| `session.detection` | `SessionDetectionParams` | `SessionDetectionResult` | Read-only detector diagnostic. Returns the complete supported region-kind set and current text previews for regions required by the session's active manifest. A region a newer daemon defines is dropped from `supported_regions` on the Rust client and the CLI, and a preview of such a region shows `kind` `unknown`. The optional `status` object (absent from an older daemon) reports `state_source`, `probe_answered`, `record_present` and `record_state` of the OSC 7501 record, the release `gate` (`declared`, `open`, `reason` of `not_declared`, `at_or_above`, `below` or `version_unknown`, `runtime_version`, `authority_from`), `last_evidence_age_ms`, and the optional `fallback` object (absent unless the detector arbitrates under a stale-record fallback): `record_state` (the held record's state), `record_age_ms` (the record's age when the fallback began), `rule_id` (the winning screen rule) and `screen_state` (the activity that rule reads). A client that predates the field ignores it. After a daemon restart `runtime_version` is the lowest release the package accepts, when that opens the gate, otherwise absent. The optional `explain` section (since 0.47.0, no protocol bump) says why the detector holds its activity; see the `session.detection` section below. |
| `session.read` | `SessionReadParams` | `SessionReadResult` | Reads bounded text from the current rendered terminal without attaching. `lines` accepts `1..=1,000`, defaults to that ceiling, and keeps the newest rendered rows. The complete serialized result is capped by `MAX_SESSION_READ_RESPONSE_BYTES`; byte truncation keeps the newest UTF-8 text and sets `truncated`. ANSI is a reserved request value that v2 always rejects. A `source_used` a newer daemon defines reads as `unknown` on the Rust client and the CLI; `source` in params stays strict, so `unknown` is `bad_request`. |
| `session.output` | `SessionOutputParams` | `SessionOutputResult` | Reads a newest retained tail or continues from an exact runtime-scoped output cursor. A request with `wait_ms` uses a dedicated connection with bounded-wait headroom, and is answered with `daemon_shutting_down` when daemon shutdown starts during the wait. |
| `session.search` | `SessionSearchParams` | `SessionSearchResult` | Searches the retained output rings of live sessions with a regex. `pattern` (1 to 1024 UTF-8 bytes) compiles as a bounded byte regex; a pattern that does not compile fails with `session_search_pattern_invalid` before any scan. `session_ids` (at most 128 distinct ids) names the targets; an empty list searches every live managed session in id order, while an explicitly named session without a live managed runtime fails the call (`session_not_found` / `session_terminal_unavailable`). `max_hits_per_session` (default 64, ceiling 256), `max_hits` (default 128, ceiling 256) and `timeout_ms` (default 10000, ceiling 30000) bound the work. Each scan runs on the session's own worker over a snapshot of its ring (one transient copy at most the ring's history budget, 10 MB by default and host-configurable, so the memory bound beside the CPU and time bounds is one ring copy per concurrent scan, at most 8 in flight), on a dedicated data stream off the worker's control connection, so input, resize and event forwarding never wait behind a search; the scan is checked against the remaining deadline between matches. A scan that fails, belongs to a runtime replaced mid-scan, belongs to a worker that predates the method, or would start after the deadline is skipped, never fatal. `hits` are ordered by session id then offset, each with the match `offset` (the cursor a client jumps to with `session output`), the containing line's `line_start`/`line_end`, and an at-most-128-byte excerpt clipped at a UTF-8 character boundary; the serialized result never exceeds 512 KiB (`MAX_SESSION_SEARCH_RESULT_BYTES`), with hits dropped from the end when a pathological excerpt escaping would exceed it. `sessions_with_more` lists the sessions whose ring may hold more matches than reported (hit cap, overall cap, deadline, response budget, or a scan never started because the overall cap stopped the fan-out), `total_cap_hit` and `deadline_hit` are the global flags, and `skipped` carries a skip `reason` (`search_unsupported`, `runtime_changed`, `scan_failed`, `deadline_truncated`; an unknown reason from a newer daemon decodes tolerantly on clients and displays as `unknown`). The whole call uses a dedicated connection whose budget is the deadline plus headroom, is cancelled on client hangup, and is answered with `daemon_shutting_down` when daemon shutdown starts during the search. |
| `session.wait` | `SessionWaitParams` | `SessionWaitResult` | Performs one bounded long poll for state, activity, metadata, terminal, output, or runtime change. It always uses a dedicated connection, and it is answered with `daemon_shutting_down` when daemon shutdown starts during the wait. A `reason` a newer daemon defines reads as `unknown` on the Rust client; `pohunek session wait` exits non-zero with `session_wait_reason_unknown` (under `--json` the error document is the only output), because it cannot say whether the condition matched. |
| `session.wait_turn` | `SessionWaitTurnParams` | `SessionWaitTurnResult` | Waits for the next turn event (`turn_completed`, `turn_error`, `agent_blocked`, `approval_required`, `exited`) of one or more sessions after an opaque cursor, bounded by an agent-chosen timeout under a daemon ceiling; a timeout returns per-session progress. It always uses a dedicated connection. See [Turn Waits](#turn-waits). A `reason` a newer daemon defines reads as `unknown` on the Rust client and the CLI; the result keeps its cursor and progress, so chained waits continue. |
| `session.report_agent` | `SessionReportAgentParams` | `SessionReportAgentResult` | Hook callback for nested agents running inside an existing session. It records an active-agent claim, optional process binding (`pid`, confirmed by an optional `pid_start_identity`), and optional active native metadata without changing launch identity or resume binding; ignored reports return `recorded: false`. Claims are reconciled with process facts and can be auto-released when no live backing process remains. Accepts the optional `retryable_admission` flag described under Retryable admission. |
| `session.release_agent` | `SessionReleaseAgentParams` | `SessionReleaseAgentResult` | Hook callback that clears a matching active nested-agent report and restores the session's default detector identity. Claude `SessionEnd` hooks use this as the clean-exit fast path; non-current releases return `released: false`; process-backed auto-release uses the same clear path. Accepts the optional `retryable_admission` flag described under Retryable admission. |
| `session.report_native_id` | `SessionReportNativeIdParams` | `SessionReportNativeIdResult` | Hardened public fallback for launch-agent resume metadata. Reports are runtime- and process-bound, ordered, expiring, and provider-matched; ignored reports return `recorded: false`. The caller is attested with its kernel peer credentials before any session state is read: only the session's PTY root itself is admitted, and a caller that fails the attestation (a remote connection, a descendant of the root, another user, or a root whose session uses the `identity-v1` schema) gets the error `native_report_unattested` (see the native-id report attestation rules below the schema section). The owner-private worker claim path is preferred. This is not the nested-agent active identity callback. Accepts the optional `retryable_admission` flag described under Retryable admission. |
| `session.set_metadata` | `SessionSetMetadataParams` | `SessionSetMetadataResult` | Merges owner-controlled metadata. Values must not contain secrets. The edit is written to the session's durable record before the session shows it, so it survives a daemon restart; a refused write fails with `session_store_failed` and changes nothing. |
| `session.rename` | `SessionRenameParams` | `SessionRenameResult` | Sets or clears a session's owner display name (`name: null` clears). Cosmetic; the daemon trims it and rejects an over-long name (more than 128 bytes) and a name holding a control, format, line or paragraph separator character (a bidirectional override such as U+202E, a zero-width character), the same character rule as a background-task label, with `bad_request` and the message `session name must not contain control, separator, or format characters`. `session.new` applies the same rule to its `name`. The rule validates input only: a name persisted before it existed is loaded, listed and served unchanged and is replaced by a rename (or cleared with `name: null`); the store is never rewritten on load. |
| `session.diff` | `SessionDiffParams` | `SessionDiffResult` | For a sandboxed session there is no worktree: `sandbox` is present and `diff` has two parts, each under a line starting with `#`: the commits, from the commit the session started from (or the fork point of `base`, a name the host repository knows) to the last commit that came out, and the uncommitted changes from there to the snapshot. Renames show as a removal and an addition. Files tools run by themselves take their room in the size cap first; a file that does not fit is skipped and named in `note`, which costs no later file its place. Attributes, external diffs and text conversions take no part, and `note` says what is missing (nothing came out yet, the export or the snapshot failed, folders left out). The file content is the guest's: quote control characters before writing it to a terminal. For a session with `skip_repo_hooks`, a submodule appears in the short form, only when its commit moved: uncommitted work inside it is not marked `-dirty`. Computes a unified diff of a session's worktree against a base ref. `base: null` defers to the worktree binding's recorded base branch, then the repository default. A session without a bound worktree returns `session_no_worktree`; a hostile explicit `base` (empty, leading `-`, or a control character) returns `invalid_branch`; a `base` that cannot be resolved to a merge-base against `HEAD` returns `session_diff_base_unresolved`. Incomplete git output (a pipe still open 250 ms after git exits, or more than 8 MiB on either captured stream) returns `session_diff_failed` rather than a partial successful diff. See `SessionDiffResult` under Core Payloads for the response size cap and truncation semantics. |
| `session.retention.sweep` | `SessionRetentionParams` or `null` | `SessionRetentionResult` | Runs one retention sweep under the stored policy TTLs, or reports the selection when `dry_run` is true. It works whether or not automatic sweeps are enabled, never exceeds the policy's own per-sweep removal cap, and never selects an `external` session or one in `conflict`/`incompatible` runtime state (a conflict is removed only on an operator's request, never by a timer). A matched session whose pohunek-owned worktree has an uncommitted change, an untracked file, commits contained in no other branch/remote/tag, or a state git cannot report is **held**, never removed: it is counted in `held`, excluded from `eligible`, and carries the `hold` reason (`worktree_uncommitted`, `worktree_untracked`, `worktree_unpushed`, `worktree_unknown`) on its candidate. A session whose sandbox holds work that was not taken out is held the same way, with `sandbox_work`. One sweep inspects at most 64 checkouts; a matched session beyond that bound is held as `worktree_unknown` and inspected by the next sweep. `worktrees_cleaned` counts only checkouts confirmed gone from disk; a checkout that survived its removal is reported in `worktrees_failed`. The `pohunek session retention sweep` CLI exits non-zero when `failed` or `worktrees_failed` is above zero. A `reason` or `hold` a newer daemon defines reads as `unknown` on the Rust client and the CLI; an unknown `hold` stays a hold and is never read as `None` (free to remove). The params carry an optional selector: `spawned_by` narrows the sweep to the direct children of that session (orphans whose parent is gone included), `session_ids` to the named sessions (at most 256); exactly one selector may be set, otherwise the sweep is refused with `bad_request`, and a selector that names nothing selects nothing. Every TTL, hold, budget and dry-run rule applies unchanged to the narrowed set. A sweep from a `Session(X)` caller selects only X's strict descendants, with or without a selector: a named id outside the subtree is not examined and not reported, like an unknown id. A selector travels only to a daemon that advertises `HostCapabilities.session_retention_selector_supported` (clients refuse it against an older daemon before the request is sent, and a protocol-3 daemon is refused likewise). |
| `subscribe` | `SubscribeParams` or `null` | `{subscribed: true}` then event stream | Consumes the connection into a one-way event stream. `null` or `{}` subscribes without a heartbeat. `{heartbeat_ms}` asks for a `heartbeat` event whenever the stream has been quiet that many milliseconds; a daemon that advertises `subscribe_heartbeat` in `host.inspect` accepts it, within the advertised `min_ms..=max_ms`, and answers a value outside them with `daemon/heartbeat_out_of_range` without subscribing (the connection stays a request connection). A client sends `heartbeat_ms` only to a daemon that advertises the capability; an older daemon ignores `subscribe` params. Params that are not `null` or an object are `daemon/bad_request`; an unknown key in the object is ignored. |
| `integration.install` | `IntegrationInstallParams` or `null` | `IntegrationInstallResult` | Installs agent hooks for active-agent state, native session id capture, provider-managed subagent lifecycle, and notifications into the config home of the selected runtime(s). Each report carries `cleanup_incomplete`, the quarantine paths of replaced originals whose deletion did not finish after the install committed (empty when cleanup completed). `profile` selects the config home a host profile launches with and `all_profiles` every distinct home of the runtime (see "Config homes and host profiles"); both are local-only, exclusive, and unknown fields return `bad_request`. With `all_profiles` a home that fails is listed in `failed` (`{agent, home, error}`) while the others still install, and the result is not atomic across homes. Without `all_profiles` every selected home is resolved before the first write, so a home that does not resolve refuses the request with nothing written. Without `agent` on a host where no served runtime has daemon-managed hooks (a clean host: Hermes is CLI-run and the shell has no handler) the request fails with `runtime/integration_no_managed_runtime`, whose hint names the install of each official package with daemon-managed hooks (Codex, Claude Code) that nothing serves and then `pohunek integration install --agent <runtime>`; the Hermes operator plugin is installed by the CLI with its own target flags and is never named. A runtime whose handler installs nothing persistent (Muse, Claude through `claude-launch-hook-v1`, Codex through `codex-launch-hook-v1`, and Pi through `pi-launch-hook-v1`) reports an install with an empty `hook_path` and no config paths; its hooks are set up for each launch. With `skill: true` each installed home also gets the bundled agent skill at `<skills dir>/pohunek/SKILL.md` plus the marker `<skills dir>/pohunek/.pohunek-managed` (`{"schema":1,"skill":"pohunek","sha256":"<hex of SKILL.md>"}`), written after that home's hooks; `SKILL.md` is byte-identical to `pohunek agent-skill`. The skills directory is the runtime descriptor's `[agent_skill]` (`root` `config_home` or `user_home`, `dir`); every component below the root is opened without following links and must be owned by the daemon user and not group- or world-writable. The report's `skill` is `{state, found, path, error?}`: `state` is `created`, `unchanged`, `refreshed` or `refused`, `found` the condition before the install. A skill that is `foreign` (no valid marker), `modified` (edited since) or `unsafe` is `refused` and left as found, with `error` carrying `integration_agent_skill_foreign`, `integration_agent_skill_modified` or `integration_agent_skill_unsafe`; the hooks result is independent. A named runtime (by `agent` or `profile`) that declares no skill location refuses the whole request with `integration_agent_skill_unsupported` before any write, whether the runtime has no `[agent_skill]` table or no daemon-run hook handler at all; a host profile pinned to a package version without the table is named in the message and its recovery; without a named runtime such runtimes are skipped. A location every home shares (`user_home` root) is written once per request. Send `skill` only when `host.inspect` reports `integration_agent_skill_supported`; an older daemon rejects the unknown parameter. |
| `integration.status` | `IntegrationStatusParams` or `null` | `IntegrationStatusResult` | Returns a read-only per-agent report for managed Codex, Claude and Pi hooks: availability, expected and present asset paths, inspected registration paths, installed and expected versions, aggregate health (`not_installed`, `current`, or `outdated`), typed recovery (`none`, `reinstall`, or `repair_configuration`), and non-secret warnings. On the Rust client and the CLI an install state or recovery a newer daemon defines reads as `unknown`: never `current`, and the recovery hint is generic (upgrade the client). `null` selects every runtime the daemon serves through a daemon-run hook handler; unknown parameter fields return `bad_request`. `profile` and `all_profiles` select profile config homes (local-only; see "Config homes and host profiles") and label each report with `home`. `current` requires exact managed executable permissions and exactly one registration under each installer-owned event. Inspection is size-bounded and runs outside the Tokio request task. It never mutates provider configuration. For a runtime whose handler installs nothing persistent (Muse), `current` means the config home's settings and the managed hooks file they select build a valid overlay; a managed hooks file named only by a profile `[env]` or the service environment is checked at launch, not here. For `claude-launch-hook-v1`, `current` with no expected asset paths is the normal state; hooks an earlier `claude-hook-v1` install left in the home are listed in `registration_paths` (its `settings.json` registration) and `present_asset_paths` (its scripts), with a warning naming `pohunek integration uninstall`, and a `settings.json` that cannot be inspected makes the report `outdated` with `repair_configuration`. For `codex-launch-hook-v1`, `current` with no expected asset paths is likewise the normal state; hooks an earlier `codex-hook-v1` install left in the home are listed in `registration_paths` (its `hooks.json` registration) and `present_asset_paths` (its scripts), with a warning naming `pohunek integration uninstall`, a `features.hooks = false` the user set is a warning that the daemon never overrides, and a `hooks.json` or `config.toml` that cannot be inspected makes the report `outdated` with `repair_configuration`. For `pi-launch-hook-v1`, `current` with no expected asset paths is likewise the normal state; the handler installs nothing in the Pi config home, so the home is never inspected for drift. Each report also carries `skill`: `{state, path?, installed_sha256?, expected_sha256, shared}` with `state` `absent`, `current` (marker, file and this build agree), `stale` (marker and file agree, another Pohunek version wrote them), `modified` (file differs from its marker), `foreign` (a `pohunek` skill directory or file without a valid marker), `unsafe` or `unsupported` (the runtime declares no location); `shared` is true when every home of the agent shares the location. It never feeds `state` or `recovery`. A runtime without a daemon-run hook handler still answers `agent_not_installable` to `integration.status`. |
| `integration.uninstall` | `IntegrationUninstallParams` (`agent` required) | `IntegrationUninstallResult` | Removes exactly the assets and registrations the installer owns for Codex and Claude, as one rollback-protected transaction under the installer lock: registration first, then Codex trust records, then marker-carrying scripts. A Pi home has no persistent hook asset, so `uninstall` reports `not_installed` and changes nothing. User hooks, the Codex hooks feature flag, the hooks directory, and the lock file are left alone; a symlink, directory, FIFO, or unmarked file at a managed script path is preserved and reported in `preserved_paths`. Each report carries `state` (`removed`, `not_installed`, or `unchanged` when `skill_only` removed only the skill and left the hooks without inspecting them), `removed_paths`, `updated_paths`, `preserved_paths`, and `cleanup_incomplete` (quarantined originals whose deletion did not finish after the removal committed). `agent` names the one agent to remove and is required: a missing agent, unknown fields, and `null` params return `bad_request`, so removal never widens to every agent and a failure cannot leave one agent removed without a report. `profile` selects one profile's config home and `all_profiles` every distinct home of that agent, one transaction per home with failures listed in `failed` and no atomicity across homes (local-only; see "Config homes and host profiles"); an absent `agent` is still `bad_request` with either. Ownership is judged on the inode that is deleted, and a provider file whose content, mode, or inode changed since it was read is a collision. The same re-verification runs before any rollback, so a file another writer changed is kept there too rather than replaced by the original. Every rollback or cleanup outcome that leaves data in quarantine is reported with its true path, as `integration_recovery_required` during a rollback and as `cleanup_incomplete` after commit. A registration file the removal wrote that another writer changed before the scripts are removed, or before the removal completes, is also a collision: it is re-verified (inode, mode, complete content), the other version is kept, and the removed scripts are moved back. Collisions, interrupted rollbacks, and concurrent installers return `integration_destination_collision`, `integration_recovery_required`, and `integration_install_in_progress`. `skill_only: true` removes only the agent skill and leaves the hooks (`state` is `unchanged`); a named runtime that declares no skill location or has no daemon-managed hook integration answers `integration_agent_skill_unsupported` (see `integration_agent_skill_unsupported` in the error table for the message). Without it the skill is removed together with the hooks. Each report's `skill` is `removed`, `not_installed`, `left_foreign` (no valid marker, or an unsafe path) or `kept_shared` (a marked skill in a location every home shares, when the request names one `profile`); only a skill whose marker is valid is removed, SKILL.md first and the marker last, then the empty `pohunek` directory. Send `skill_only` only when `host.inspect` reports `integration_agent_skill_supported`. |
| `integration.doctor` | `IntegrationDoctorParams` or `null` | `IntegrationDoctorResult` | Read-only diagnosis of the managed Codex, Claude and Pi hooks: per agent `ok`, the status report (absent while an operation is running), and findings with a stable snake_case `code`, `severity` (`info`, `warning` or `error`; only `error` makes `ok` false), `summary`, and `remediation`. A code or severity a newer daemon defines reads as `unknown` on the Rust client and the CLI, which render it as such and re-emit `"unknown"` under `--json`; the exit status stays driven by `ok`. Only the absence expected of a not-installed integration is informational: an unsafe, symlinked, or group-writable config path is an error even when nothing is installed. Codes cover absent agents and hooks, config-root, asset, registration, provider-config, and Codex feature/trust drift, `displaced_original_left_behind` (a quarantined original from an earlier install or removal remains in the agent config directory) and `quarantine_scan_incomplete` (the bounded scan could not cover every entry, so it is an error and the diagnosis is never clean), and `operation_in_progress` (info: another install, uninstall, or doctor holds the installer lock, so nothing is read or scanned for that agent, `status` is absent, and the doctor stays `ok`; the doctor takes the lock non-blocking without creating the file and holds it for its whole inspection, so an installer arriving meanwhile gets `integration_install_in_progress`), `unsafe_installer_lock` (error: the lock file is not a regular owner-private file, so every install and uninstall fails), `install_drift`, `legacy_hooks_installed` (warning: a runtime whose hooks are injected at launch still has the hooks of an earlier `integration install` registered in its config home, so its launches inject nothing and those hooks are used instead; the remediation is `pohunek integration uninstall --agent <runtime>`, with `--profile` for a profile's home), `claude_hooks_disabled` (warning: the user's Claude settings set `disableAllHooks`, so no hook reports; the daemon never overrides the key and the remediation is removing it), and three informational `python3` notes that never fail the doctor or change its exit code, because the daemon cannot know the agent's `PATH`: `hook_runtime_python_found` (the first executable `python3` behind an absolute entry of the daemon's own `PATH`), `hook_runtime_missing` (none found; relative and empty entries are skipped), and `hook_runtime_macos_shim` (the first one is the `/usr/bin/python3` stub, recognized through any alias, with no Command Line Tools or Xcode behind it); the probe never runs an interpreter and the remediation is to verify `python3` on the agent's `PATH`, and `hook_socket_path_invalid` (daemon or worker socket path over the platform limit). The runtime notes apply only to an agent whose hooks are installed. `null` selects every runtime the daemon serves through a daemon-run hook handler; unknown fields return `bad_request`. `profile` and `all_profiles` diagnose profile config homes (local-only; see "Config homes and host profiles"); each diagnosis carries `home`, and the recovery commands in its findings name `--profile` for a profile's home. |
| `assistant.materialize` | `AssistantMaterializeParams` | `AssistantMaterializeResult` | Resolves the selected, enabled context package `pohunek.context.assistant` on the daemon host and persists the launch snapshot beside it. The result carries the package root's bundle directory (`bundle_path`), the package version and digest (`version`, `content_hash`), the concept index and the text of the prompt contract (`prompt_contract`, empty from a daemon that predates the package-based bundle), and the assistant listing (`listed`: the version the daemon's verified stored plugin index lists for its own core and platform, or `{unavailable: <cause>}` with cause `no_stored_index`, `expired`, `unverified`, `not_listed`, `not_listed_for_core` or `not_listed_for_platform`; absent from a daemon that predates the listing, after which a client shows no outdated note). An optional `request_id` makes the snapshot path a function of the id and keeps the first snapshot. A launch passes `content_hash` to `session.new` as `context_package_digest`, so the files stay installed while the session exists. Without the package the method answers `assistant_package_missing`, whose remedy names `pohunek assistant setup` (which installs the version the signed plugin index lists through daemon verification) or, when the official index lists no package for the daemon's core, says the package is not available for that core yet. A concept `type` a newer daemon defines reads as `unknown` on the Rust client; an `intents` element it defines is dropped. |
| `notification.create` | `NotificationCreateParams` | `NotificationCreateResult` | Creates a host-local attention notification. Dedupe may return `created: false` with an existing or upgraded record. `agent_blocked`/`approval_required` with `attention:<session_id>` are deferred: the result still reports `created: true` with a minted id, but the record is held pending until `attention_debounce_secs` elapses; see Notification lifecycle. `turn_completed`, `error` and every other kind are accepted and not stored (`created: false`); an admitted hook report becomes a turn event. Accepts the optional `retryable_admission` flag described under Retryable admission. |
| `notification.list` | `NotificationListParams` or `null` | `NotificationListResult` | Lists attention records with exact-match filters and cursor pagination. |
| `project.list` | `ProjectListParams` or `null` | `Vec<ProjectInfo>` | Lists known projects on the target host. A `source` a newer daemon defines reads as `unknown` on the Rust client and the CLI; `--filter source=` still accepts only `auto` and `manual`. Without `limit` and `cursor` the projects are ordered by label, then id. `limit` (at least 1) and `cursor` (the `id` of the last project of the previous page) select one page of the projects ordered by id; a page shorter than `limit` is the last. A result that does not fit one control line answers `runtime/project_list_too_large` with a hint to page. The Rust SDK `Client::project_list` and `pohunek project list` page the whole set themselves, 200 projects at a time, halving the page on `project_list_too_large`; the client-raised `daemon`-class errors `project_list_cursor_repeated` (a page that ends at or before its cursor) and `project_list_walk_limit` (more than 100000 projects or 64 MiB collected) bound the walk. A daemon that predates paging ignores both fields and answers the whole set in label order; the client recognizes it by a page longer than the page size, a first page that is not in ascending id order, or a later page that starts at or before the cursor, and takes that page as the complete, current set. The client sorts the walked set by label, then id, so the output order does not depend on the paging. The `session.list` walk is the same walk. The TypeScript SDK `client.call("session.list")` and `client.call("project.list")` perform both walks the same way. Pages follow the immutable id, so a rename during a walk neither hides nor repeats a project; a listing is still not a snapshot, and a project registered or removed during a multi-page walk can be missing from it or present. |
| `project.candidates` | `ProjectCandidatesParams` or `null` | `ProjectCandidatesResult` | Read-only proposal of repositories the user works in; registers nothing. `sources` is empty or `["pohunek"]` for the host's pohunek sessions, `["history"]` or both for agent CLI history metadata (naming `history` is the consent to read it). Each `ProjectCandidate` carries exactly `repo_root`, `origin` (userinfo removed; omitted when unset), `last_used_at`, `sessions` (per agent `{owned, history}`), `registered` and `exists`; `ProjectCandidatesResult` adds `dropped` and `limits_reached` (omitted when empty). See [Project candidates](#project-candidates). |
| `project.add` | `ProjectAddParams` | `ProjectInfo` | Registers a host-local git project path. An optional custom `name` is capped at `MAX_PROJECT_NAME_BYTES` (128) UTF-8 bytes; an over-cap name is refused with `bad_request` naming the cap, so one record cannot exceed the control line (#2580). |
| `project.show` | `ProjectShowParams` | `ProjectShowResult` | Shows a project plus live worktree state. Each `ProjectWorktree` reports `owned` when pohunek created it; `owner_session_id` names the session it was created for and stays after that session stops; `session_id` names a live (non-terminal) session running in it. Each of the two ids is omitted, never `null`, when it does not apply: `owner_session_id` on a worktree pohunek does not own, `session_id` when no live session runs there. Clients older than `owner_session_id` ignore it. |
| `project.rename` | `ProjectRenameParams` | `ProjectInfo` | Sets a custom display label, capped at `MAX_PROJECT_NAME_BYTES` (128) UTF-8 bytes; an over-cap name is refused with `bad_request` naming the cap and never echoed (#2580). |
| `project.set_sandbox` | `ProjectSetSandboxParams` | `ProjectInfo` | Owner only. Sets whether the project's sessions must run in a sandbox; `required: false` also sets aside the repository's policy file (`ProjectInfo.sandbox_waived`). `required: true` is refused with `sandbox_unavailable` by a daemon that runs none. Otherwise a repository's `.pohunek/sandbox.toml` with `required = true` requires one. A `session.new` for a required repository is sandboxed whatever it asked; a program that would start on the host, a resume included, is refused with `sandbox_required`, and so is an unreadable, oversized, linked or unknown-key policy file. |
| `project.remove` | `ProjectRemoveParams` | `ProjectRemoveResult` | Removes a project record and optionally owned worktrees. A session caller is bound by the [caller rules](#caller-rules): `profile_limited` under a limiting profile, and a prune reaches only its descendants' worktrees. A prune leaves the worktree of a copy of a moved session that may hold newer work and names the session in `newer_work_worktrees`; `session.remove` with `lose_newer_work` removes it. |
| `project.hook_scripts` | `ProjectHookScriptsParams` (`reference`, `checkout?`, `commit?`) | `HookReview` | Read only. The hook scripts of the main checkout, of `checkout` or of the revision `commit`, each with its `event`, `path`, `state` (`new`, `changed`, `allowed`, `declined`, `unusable`, and `checkout_only` for a script of `commit` that git rewrites on checkout, without digest or content), `sha256`, `content_base64`, `reason` and `required`; `answerable` says whether this caller may answer. A `commit` that names no commit is refused. Owner only: a session without an `owner_equivalent` profile gets `runtime/session_right_denied` (`reason=owner_only`). A daemon without the method answers `method_not_found` and runs every repository script. |
| `project.answer_hooks` | `ProjectAnswerHooksParams` (`reference`, `hooks: [{event, sha256}]`, `allow`) | `ProjectInfo` | Records the answer on repository hook scripts: `allow: true` allows the named content, `false` declines it (not kept for a required `post-create`). `event` is a hook event name, `sha256` the digest of the script's bytes as 64 lowercase hex digits; anything else is `bad_request`. The daemon reads no file. A project keeps the 64 newest entries of each answer. Owner only, from outside every session, on the local socket: a session or owner's shell gets `runtime/session_right_denied` (`reason=owner_terminal_only`), a remote connection `daemon/local_only_method`. |
| `project.prompt` | `ProjectPromptParams` | `ProjectPromptResult` | Resolves a prompt template without rendering it. A `layer` a newer daemon defines reads as `unknown` on the Rust client and the CLI. |
| `project.action` | `ProjectActionParams` | `ProjectActionResult` | Resolves one action recipe plus prompt content. A `provider` a newer daemon defines reads as `unknown` on the Rust client and the CLI, never as `none`, which stays the provider-less kind. |
| `project.actions` | `ProjectActionsParams` | `ProjectActionsResult` | Lists available project actions after layer shadowing. The resolved list is hard-bounded at 3200 actions and the reply is checked against the control-line limit: above either bound the daemon answers `runtime/project_actions_too_large` instead of a frame the client refuses. Config names (action, template, prompt, agent, profile, …) are capped at 128 bytes; an over-cap name is refused with `runtime/invalid_name` and never echoed, so the error reply stays frameable. Compatibility: names longer than 128 bytes (up to the 250-byte file-name bound a profile file can have) were accepted before this change and stop loading after it — rename such files to a name of at most 128 bytes. |
| `worktree.remove` | `WorktreeRemoveParams` | `WorktreeRemoveResult` | Removes one owned worktree binding, refusing live sessions unless forced by the method contract. The worktree of a copy of a moved session that may hold newer work is refused with `session_remove_newer_work`; only `session.remove` with `lose_newer_work` deletes it. A session caller reaches only its descendants' worktrees (`session_right_denied`, `reason=not_descendant`). |
| `package.list` | `null` | `PackageListResult` | Local-only. Lists installed runtime packages in ascending digest order with the registry `generation` and per-package health. The registry holds at most `MAX_PACKAGES` (1024) packages (`crates/package/src/registry.rs`), and a `PackageInfo` record is text-free (digest, id and version bounds, enum fields), so a full registry's reply stays below one control line (`MAX_CONTROL_LINE_BYTES`, 1 MiB). See [Runtime Package Methods](#runtime-package-methods). An `origin`, `fault` or `selection_blocked.reason` a newer daemon defines reads as `unknown` on the Rust client and the CLI; an unknown origin keeps the official-downgrade guard of `plugin update` engaged, and an unknown block reason keeps the package marked as selection blocked. |
| `package.inspect` | `PackageInspectParams` | `PackageInspectResult` | Local-only. Returns one installed package record and what its runtime descriptor declares. |
| `package.setup_resolve` | `SetupResolveParams` | `SetupResolveResult` | Local-only and owner-only. Resolves one setup entry of the selected, enabled version to its verified program path and fixed arguments; the daemon never runs the program. See [Runtime Package Methods](#runtime-package-methods). |
| `package.doctor` | `PackageDoctorParams` or `null` | `PackageDoctorResult` | Local-only. Verifies every installed package root and reports faults, unregistered roots and pinned digests that are not installed. A finding `kind` a newer daemon defines reads as `unknown` on the Rust client and the CLI; the finding is kept, so `plugin doctor` still exits non-zero. |
| `plugin.index.apply` | `PluginIndexApplyParams` | `PluginIndexApplyResult` | Local-only. Verifies the staged plugin index, raises the index marks and stores the document byte-exact. `index_path` absolute. `repair_state` (default `false`) permits replacing a damaged or unsupported-schema `index-state.json`: the fetched document is verified against the marks, revocations and reserved runtime ids of the stored verified copy (a document below it is `package_index_rollback`), the new state (the larger sequences, the united ids) is committed atomically, and the damaged bytes are kept as a same-mode copy `index-state.json.damaged-<unix-ts>[-<n>]`, never deleted or replaced. A state file with the wrong mode or owner is never repaired. Returns `{sequence, schema_version, expires_at, entries, stored_at}`. Errors: `package_index_invalid`, `package_index_expired`, `package_index_rollback`, `package_index_channel_missing`, `package_index_state_unreadable`, `package_registry_failed`, `package_busy`. |
| `package.install` | `PackageInstallParams` | `PackageInstallResult` | Local-only. Installs a runtime package archive under explicit-digest or catalog trust, or previews it with `dry_run`. A `status` a newer daemon defines reads as `unknown` on the Rust client and the CLI. |
| `package.link` | `PackageLinkParams` | `PackageInstallResult` | Local-only. Copies a developer package directory into content-addressed storage and installs it disabled and unselected. |
| `package.set_enabled` | `PackageSetEnabledParams` | `PackageChangeResult` | Local-only. Enables or disables an installed package for fresh launches. |
| `package.select` | `PackageSelectParams` | `PackageChangeResult` | Local-only. Selects the installed version bare requests of its package id resolve to. |
| `package.uninstall` | `PackageUninstallParams` | `PackageUninstallResult` | Local-only. Removes an installed package that no session or host profile pins. |
| `package.bind_profile` | `PackageBindProfileParams` | `PackageBindProfileResult` | Local-only. Pins a host agent profile to an installed package under the package lifecycle authority, or previews the change with `dry_run`. A `status` a newer daemon defines reads as `unknown` on the Rust client and the CLI and is never treated as `unchanged`: `plugin profile migrate` still asks for consent. |
| `package.create_profile` | `{profile, base, home?, program?, args?, secret_env?, options_toml?, replace?, dry_run}` | `{status, profile, base, package?, runtime?, home_env?, text, file_digest, previous?}` | Local-only. Creates the host agent profile `profile` (file name under the agents directory without `.toml`). `program` (absolute path of an owner-owned executable, written as the profile's `program`; checked as listed under `package_profile_program_invalid`) replaces the base program of the launch. `base` is `shell` or a package-served runtime; a package-served base is pinned to the one selected, enabled package serving it (`package_profile_target_invalid` otherwise), and `package` and `runtime` are absent for `shell`. `home` is an absolute path written as `[env] <config_home.env> = "<home>"`, where the variable comes from the base runtime's descriptor and `home_env` names it; the profile `[env]` holds nothing else, and there is no `env` parameter. `args` become `args`, `secret_env` becomes `secret_env` (names only). The text is validated through the resolution a launch uses before anything is written. `replace` is the `sha256:<64 hex>` digest of the existing file's bytes: required when the name exists (`package_profile_exists` without it, `package_profile_digest_mismatch` when it is not the file's digest, checked again immediately before the rename), refused with `package_profile_not_found` when the name does not exist. A new file is staged at 0600 and moved onto its name without replacing anything; a replacement is one `rename(2)`. The agents directory is created at 0700 when missing, except in a dry run. `status` is `preview` (dry run), `created` or `replaced`. `text` is the exact file content and `file_digest` its digest; `previous` is the digest of the replaced file. Runs under the same exclusive authority as `package.uninstall`, so an uninstall of the target either precedes the create (`package_profile_target_invalid`) or is refused with `package_referenced`. Send it only when `host.inspect` reports `package_create_profile_supported`; an older daemon answers `method_not_found`. `options_toml` is TOML text whose only root key is `options`, a table: the `[options.<id>]` tables are written after `secret_env` and before `[env]` and validated with the load rules of a launch, so a choice that names a secret slot, a reserved or credential-style env key, or a credential literal is refused with `package_profile_unusable`, as is text with another root key; the error never quotes the text. Send `options_toml` only when `host.inspect` reports `package_create_profile_options_supported`; the params are strict, so an older daemon refuses the field. |
| `package.create_preset` | `{profile, parent, options?, locked?, replace?, dry_run}` | `{status, profile, base, text, file_digest, previous?}` | Local-only. Creates the preset `profile` of the full host profile `parent`: the file holds `[preset] parent = ...`, `locked = true` when set, and `[preset.options]` with the `options` (option id to choice id). It is validated through the preset resolution of a launch, so a parent that is not a full profile file (missing, a bare runtime, another preset, or `profile` itself) or a choice the parent does not declare is refused with `package_profile_unusable`. `base` reports the parent's base runtime; `package`, `runtime` and `home_env` are absent. `replace`, `dry_run`, the 0600 publish and the exclusive authority are those of `package.create_profile`. Send it only when `host.inspect` reports `package_create_preset_supported`; an older daemon answers `method_not_found`. |
| `package.remove_profile` | `{profile, digest}` | `{profile, file_digest}` | Local-only. Removes the host profile or preset file `profile` when `digest` is the `sha256:<64 hex>` digest of its current bytes (`package_profile_digest_mismatch` otherwise, also when the file changes before the unlink; the file is left as found). The file is read with the profile acceptance rule (`package_profile_unusable` for a symbolic or hard link), compared again immediately before it is moved aside under a temporary name bound to its inode, compared once more there and moved back if it changed, then unlinked, and the directory is synchronized. A name without a file is `package_profile_builtin` for a built-in runtime, `package_profile_package_runtime` for a runtime an installed package serves, and `package_profile_not_found` otherwise. A name over the 128-byte cap whose file is on disk answers `invalid_name` instead of `package_profile_not_found`, because a file that is on disk must not read as absent. A profile that a starting or running session uses is `package_profile_in_use`; a profile that a preset names as `[preset] parent` is `package_profile_has_presets`. Both compare the file a name opens now (device and inode, following an in-tree symbolic link and the volume's name lookup), not only the name, and `profile` must be the stored entry name byte for byte (`package_profile_not_found` for another spelling on a case-insensitive volume). An interrupted removal leaves the file under a rewrite temporary or a `.pohunek-remove-*` quarantine name; the next create or removal sweeps both. Runs under the same exclusive authority as `package.uninstall`: no resume resolves and no create commits a session of the profile meanwhile, and a create that resolved the profile before the removal is refused with `agent_profile_not_found` before it records anything. A stopped session that froze the profile's revision follows the missing-profile rule of `session.resume` (`agent_profile_missing`). `file_digest` is the digest of the removed file. Send it only when `host.inspect` reports `package_remove_profile_supported`; an older daemon answers `method_not_found`. |
| `command.run` | `CommandRunParams` | `CommandRunResult` | Runs one command an installed package declared, once, and returns its stdout. Served on the local socket and, for a `peers` command, on remote overlay connections. See [Package Commands](#package-commands). |

`status` exists as a method constant in `crates/protocol` but is not a supported
daemon method in this API version. It returns `daemon/method_not_found`.

`HostCapabilities` advertises `terminal_read_supported`,
`output_read_supported`, `session_wait_supported`,
`session_wait_turn_supported`, `session_search_supported`, `session_new_cwd_supported`,
`session_new_branch_source_supported`,
`session_new_input_ack_supported`,
`session_new_secret_env_supported`, `session_new_request_id_supported`,
`session_new_context_pin_supported`, `session_new_fetch_ref_supported`, `session_new_agent_options_supported`, `session_new_skip_repo_hooks_supported`, `session_new_sandbox_supported`, `session_attention_isolation_supported`, `session_list_tree_filters_supported`, `session_retention_selector_supported`, `session_remove_tree_supported`, `session_loss_groups_supported`, `session_adopt_supported`, `session_move_supported`, `session_screen_links_supported`, `session_claim_ownership_supported`, `package_install_commands_supported`, `package_install_index_supported`, `package_install_index_context_supported`, `package_index_apply_supported`, `package_bind_profile_expected_supported`, `package_create_profile_supported`, `package_create_profile_options_supported`, `package_create_preset_supported`, `package_remove_profile_supported`, `package_setup_supported`, `package_create_profile_program_supported`, and `integration_agent_skill_supported` independently. The optional `subscribe_heartbeat` object `{min_ms, max_ms}` is present only on a daemon that accepts `heartbeat_ms` on `subscribe`; the bounds are the `[subscriptions]` keys `heartbeat_min_ms` and `heartbeat_max_ms` of `service.toml`. The optional `attach_default_ownership` is the role a client asks for on its first attach of a session, from the `[attach] ownership` policy of `service.toml`: `"take"` under `last_wins` and `"auto"` under `sticky` (see "Attach ownership"). A daemon that predates the field omits it, and the client then asks for `auto` as it always did. Clients must check the relevant

flag instead of assuming that a reachable daemon or an attach-capable session
supports every observation method. A daemon that predates `session.wait_turn`
omits `session_wait_turn_supported`, which decodes as `false`; it answers the
are live host-local probes: `agent` is the selected profile or base name and
optional `agent_base` is the `RuntimeRef` of the runtime behind it. Optional
`version` and `supported` are a provider policy, not generic availability:
their absence means that no version policy applies. The daemon builds the
inventory from its runtime registry: a runtime whose definition names a
version-probe parser reports a policy, and a present runtime with a policy
always reports `supported` as `true` or `false`. Clients derive launchability
from the entry alone: `available` and (`supported != false` or
`version_untested`); an entry with no `supported` has no policy, and no
runtime name or `agent_base` is special-cased. An unavailable runtime with a
policy omits both fields.

Optional `version_untested` (only `true` travels) marks a forward-compatible
release (#2917): at or beyond the declared `below` but in the same major as
`min`, so the daemon launches it untested while `supported` stays `false`
(outside the declared range). The session carries a
`runtime_version_untested` warning naming the probed release and the declared
range. A client or daemon that predates the field keeps the previous refusal.

Optional `config_home_id` on a `runtimes` entry is an opaque, non-secret
identifier of the config home a launch of that entry gives its agent, so a
client can group the entries of one account without learning a path. It is
reported for the bare runtimes that declare a `[config_home]` and for each host
profile of such a runtime, resolved by the same rule as the integration
lifecycle and the transcript observer (the declared variable from the launch
base environment overridden by the profile's `[env]`, else the default below
`HOME`). Two entries carry the same value exactly when their homes are one
directory: the canonical path when the directory exists, else the path with its
`.` components removed (a path with `..` through a missing directory keeps its
own identity), so a symlinked alias shares the id and a home that is created
later may change it. The value is 32 lowercase hex digits, a truncated HMAC of
the directory under the host's `profile-revision.key` secret with its own
domain, so it is stable across calls and daemon restarts of one host, differs
between hosts, cannot be checked against a guessed path without the key and
reveals neither the path nor any environment value. It is safe in a relay or
remote `host.inspect` answer for that reason, and it is not comparable across
hosts. The field is absent for a runtime without `[config_home]` (`shell`,
`hermes`), an unavailable pinned profile, a home that cannot be resolved (a
relative or non-UTF-8 value) and a host whose key cannot be read or created;
`host.inspect` never fails because of it. The first call on a host with a state
directory creates the key record if no relay approval has yet. A daemon that
predates the field omits it. For Hermes (served by its official package),
`available: false` omits both fields, while an installed unparseable or
non-`0.20.0` executable reports `supported: false`. The daemon independently
enforces the same policy immediately before every Hermes launch or recovery
rather than trusting a potentially stale inventory response. The probe clears
ambient environment state except the launch `PATH` and uses private temporary
HOME, XDG, temporary and working directories. Its executable is resolved and canonicalized once;
the exact absolute path is then passed to the worker without a second PATH
lookup. The single-operator trust boundary still permits the same owner to
replace that canonical file between probe and exec; eliminating that residual
would require an fd-based execution contract. An absent `agent_base` is compatible with legacy custom
profile inventory, but a present historical label (a value outside the runtime-id
grammar) is presentation-only and not launchable.

Optional `display_name` on a `runtimes` entry is the profile's `display_name`
key, shown by pickers instead of the agent name; it is absent for bare
runtimes, unlabelled profiles and unresolvable pins. Optional `audience` on a
`runtimes` entry is the profile's `audience` key (`owner`, `agent` or
`hidden`); absent means `owner`, so profiles without the key keep showing in
owner pickers, and a daemon that predates the field omits it. An audience
value a client does not know decodes tolerantly to `unknown`. Neither field
enters the profile revision (see below), and neither changes launchability:
clients still derive that from `available` and `supported != false` alone.

Optional `options` on a `runtimes` entry lists the options the profile
declares, in option-id order: each `AgentOption` is `{id, label, default,
choices}` and each `AgentOptionChoice` is `{id, label, available, reason?,
min_runtime?}`, choices in choice-id order. It is absent for bare runtimes,
profiles without options and unresolvable pins. A choice is `available: false`
when it declares `min_runtime` and the entry's `version` is lower (`reason:
"runtime_too_old"`) or the entry reports no version at all (no version probe,
the host shell, a probe that gave none: `reason: "runtime_version_unknown"`);
`min_runtime` is reported as the profile wrote it. A reason a client does not
know (`AgentOptionUnavailable`) decodes tolerantly to `unknown`. Only ids,
labels and availability are reported: the args and env a choice adds stay in
the profile file. A daemon that predates the field omits it.

### Runtime Package Methods

The `package.*` methods manage the runtime packages installed on the host the
daemon runs on. They are local-only: the daemon serves them on its local Unix
control socket and refuses them on a remote overlay TCP connection with
`local_only_method`, because installing a package extends the owner's launch
authority on that machine. They are additive: the protocol version does not
change. A package is addressed by `digest` (`sha256:` plus 64 hex characters),
the content address of its verified archive. Payloads never carry file
contents, package paths or secret values.

Shared payloads:

- `PackageInfo`: `digest`, `package` (`{id, version}` from the runtime
  descriptor), `origin` (`official`, `explicit_digest` or `link`), `enabled`,
  `selected`, `installed_at_unix_seconds`, optional `runtime_id`, optional
  `fault`, `referenced` (a live, lost or resumable session or a host
  profile pins the digest), optional `selection_blocked`
  (`{reason, retained}`: why an installed, unselected package cannot be
  selected yet; see "Compatibility-gated selection" below) and `revoked`
  (omitted when false: a recorded catalog revoked the digest of this official
  package; see "Revoked package digests" below).
- `PackageFault`: `root_missing`, `root_modified`, `root_unsafe`,
  `root_unreadable`, `descriptor_missing`, `descriptor_invalid`,
  `identity_mismatch`, `runtime_not_claimable`, `runtime_conflict`. `fault` is
  absent when the root verified and the descriptor loaded.
- `PackageRuntimeInfo`: `runtime_id`, `display_name`, `program`, `args`,
  `resumable`, `prompt_argument` and the optional `launch_args`
  (the arguments appended at a fresh launch to pass the generated reference) and
  `resume_args` (templates in which `{reference}` marks the reference slot), `version_probe`, `integration_handler` and `hook_schema` (the
  core-owned handler and hook schema ids of the descriptor's `[integration]`
  table, absent for a runtime without one). The program, the
  fixed arguments and every template are exactly what the daemon can put in
  the argv of a process it launches as the owner (the first prompt is appended
  when `prompt_argument` is true and the prompt neither starts with `-` nor is a
  single bare word; such a prompt is pasted after readiness instead, never put in
  the argv, see `prompt-arg-dash-paste-v1` and `prompt-arg-word-paste-v1`), so all of it can be reviewed before an
  install. A descriptor carries no environment values, setup commands or hooks.
- `CommandInfo`: `name` (`[a-z][a-z0-9-]{0,31}`), `program` (package-relative
  path of a manifest file with the executable bit), `args` (fixed literal
  arguments, at most 64) and `expose` (`local`, or `peers` for every overlay
  peer the overlay policy admits). A descriptor exports at most 16 commands in
  `[commands.<name>]` tables, gated by the runtime feature
  `package-commands-v1`; a call supplies no argument, environment or input of
  its own. `package.install` and `package.link` list them so the owner reviews
  and consents to the program, arguments and exposure before the install. An
  argument may contain Unicode format characters (bidirectional controls,
  zero-width characters); a client that shows arguments for consent escapes
  them, as the CLI does.
  `command.run` calls one (see [Package Commands](#package-commands)).
- `PackageTrust`, a tagged object: `{"kind":"explicit_digest","digest":...}`
  requires the archive digest to equal `digest` and never authorizes an
  official runtime alias; `{"kind":"catalog","catalog_path":...}` names a
  signed catalog at an absolute path on the daemon host;
  `{"kind":"index","index_path":...}` names a signed plugin index at an
  absolute path on the daemon host. A client sends the `index` kind only to a
  daemon that reports `package_install_index_supported`; an older daemon
  rejects it at params decoding. A plugin index of schema 2 may also authorize a
  context package (`pohunek.context.*`, no runtime and no commands) through the
  same kind; a client resolves one only against a daemon that reports
  `package_install_index_context_supported`, `package_index_apply_supported`, because a daemon that reads schema 1
  only refuses the document, and the daemon authorizes a context archive only
  through a `context` entry and a runtime archive only through a `runtime`
  entry.

| Method | Params | Result | Behavior |
|---|---|---|---|
| `package.list` | `null` | `{generation, packages[]}` | `generation` counts committed registry changes. |
| `package.inspect` | `{digest}` | `{package, runtime?, commands?, commands_only?, setup?}` | `runtime` is absent when the descriptor cannot be loaded and for a package that exports commands only. `setup` lists the descriptor's setup entries (`{name, program, args, description}`) and is absent when there are none. `commands` lists the exported `CommandInfo` (name, program, arguments, exposure) and is absent when there are none or the descriptor cannot be loaded, so an owner can review the exposure after install. `commands_only` is `true` when the descriptor loaded and exports commands only; a reply without it says nothing about the descriptor, so a client reads a missing `runtime` as "descriptor unavailable" and never infers a commands-only package. An older daemon omits `commands`, `commands_only` and `setup`. |
| `package.setup_resolve` | `{package, setup}` | `{package, setup, digest, root, program, args}` | Local-only and owner-only: a session caller is refused by the rights check, and any other transport (overlay or relay) is refused with `command_setup_not_local`. Resolves the selected, enabled version of `package` (an installed package id), checks the entry `setup` against the descriptor, re-verifies the package root against the archive digest and returns the absolute `program` and the fixed `args`. The daemon never runs the program; `pohunek plugin run` does ([runtime package guide](knowledge/guides/runtime-packages.md#declaring-package-setup-entries)). Errors: `command_package_not_installed`, `command_not_selected`, `command_setup_not_declared`, `command_package_disabled` and `command_unavailable`. |
| `package.doctor` | `{package?}` or `null` | `{generation, findings[]}` | `package` restricts the report to one package id. A finding is `{kind, digest, package?, fault?, referenced}`; `kind` is `fault`, `unregistered_root` (a root on disk without a record; installing the same archive again adopts it after verification), `pinned_not_installed` (a session or host profile pins a digest the registry does not record), `selection_blocked` (an installed, unselected package that cannot be selected until a retained reference to an incompatible version of the same package is gone; `blocked_by` is that digest) or `revoked` (an installed official package whose digest a recorded catalog revoked; `referenced` tells whether a session or profile still pins it, and `running_sessions` lists the sessions that still run from it, omitted when empty). An unreadable revocation file makes `package.doctor` fail with `package_revocations_unreadable`. A finding carries `blocked_by?` besides the fields above. An empty list means everything verified. |
| `package.install` | `{archive_path, trust, enable, select, dry_run, accept_commands?}` | `{status, package, runtime?, commands?, setup?, reloaded}` | Setup entries (`setup`, absent when there are none) follow the `commands` rules: a local-authority archive that declares them is refused with `package_commands_client_unsupported` unless `accept_commands` is `true`, while an official catalog or index archive needs no opt-in. All parameters except `accept_commands` are required. A local trust (`explicit_digest`) refuses any package id inside the `pohunek.` namespace with `package_id_reserved` before anything is written, a package without a runtime included: that namespace installs from the catalog or the index only. `runtime` is absent for a package that exports commands only (it serves no runtime and cannot be launched as a session); `commands` lists the exported `CommandInfo` and is absent when there are none. `accept_commands` (default `false`, omitted when `false`) is the client's statement that it shows every exported command for consent: a descriptor that declares `[commands]` (command-only or together with a runtime) is refused with `package_commands_client_unsupported` before anything is written, a dry run included, unless it is `true`. Send it only when `host.inspect` reports `package_install_commands_supported`; an older daemon rejects the unknown parameter. A catalog-trusted archive must export a runtime: a package that exports commands only is refused with `package_untrusted`, because a catalog entry binds a runtime id, and an official package that declares commands is refused the same way until the release install paths show commands for consent. An index-trusted archive follows the same rules and is installed with the `official` origin; the daemon verifies the index (signature, freshness, the per-host sequence and revocation marks it persists before the install, and the key ids revoked by the anchor, by catalogs and by earlier indexes), looks the raw archive digest up in it before decompressing anything, and then requires the entry to bind package id `pohunek.runtime.<runtime_id>`, runtime id and version and to list this platform and a core range that admits this core. Refusals: no channel file beside the anchor is `official_trust_unavailable`; a channel that cannot be trusted is `official_trust_anchor_invalid`; an unreadable or oversized index file is `package_source_unreadable`; an index below the recorded sequence or revocation marks is `package_index_rollback`; any other index or entry that fails verification, an unlisted digest, or a package that declares commands is `package_untrusted`; the runtime ids `shell`, `codex`, `claude`, `hermes` and `pi` are `package_runtime_not_claimable`; an unusable or excluding core range or an unlisted platform is `package_incompatible`. `archive_path` is absolute on the daemon host. `status` is `preview` (dry run, nothing changed), `installed`, `already_installed` (recorded with a verified root) or `root_restored` (recorded, root was missing and extracted again). A package that is already recorded keeps its recorded `enabled`, `selected` and origin: `enable`, `select` and `trust` apply to a new record only. With `select: true`, a package whose integration is incompatible with a retained version of the same package is still installed, but unselected: the call succeeds with `package.selected: false` and `package.selection_blocked` set (a dry run reports the same). |
| `package.link` | `{directory, dry_run, accept_commands?}` | `{status, package, runtime?, commands?, setup?, reloaded}` | Copies the directory into content-addressed storage and installs it disabled and unselected; the daemon never loads the directory itself. A directory whose descriptor names a package id inside the `pohunek.` namespace is refused with `package_id_reserved` before anything is written, a package without a runtime included. `accept_commands` works as for `package.install`. |
| `package.set_enabled` | `{digest, enabled}` | `{package, reloaded}` | Disabling blocks fresh launches only; a session already pinned to the digest still resumes. Enabling first proves the package root verifies and the package may serve its runtime id, so it cannot create a runtime id conflict. |
| `package.select` | `{digest}` | `{package, reloaded}` | Bare requests of the package id resolve to this version afterwards. The same root and runtime id checks as enabling apply. Refused with `package_integration_incompatible` while a retained reference uses a version of the same package whose integration is not compatible (a different handler or hook schema; `claude-hook-v1` and `claude-launch-hook-v1`, and `codex-hook-v1` and `codex-launch-hook-v1`, with the same schema are compatible); nothing changes. |
| `package.uninstall` | `{digest, remove_modified}` | `{digest, reloaded}` | Refused with `package_referenced` while a session or host profile pins the digest (a session pins the runtime package it was launched from and the context package named by its `context_package_digest`), and with `package_retention_uncertain` while a `metadata.jsonl` line that may pin a package cannot be read (the line is kept; `pohunek doctor` reports the rejected lines). `remove_modified: true` removes only a root that fails verification; a verified root is refused with `package_root_intact`. |
| `package.bind_profile` | `{profile, digest?, expected_previous?, dry_run}` | `{status, profile, base, previous?, package, runtime, reloaded}` | `profile` is the file name under the agents directory without `.toml`; a profile file on disk under a name over the 128-byte cap answers `invalid_name`, never `package_profile_not_found`. `expected_previous` is the pin the caller expects the profile to hold now: `"unpinned"` or `{"pinned": {"digest": "sha256:..."}}`. When the profile's current pin differs (a profile with only one of its `package` and `digest` keys holds no pin), the call is refused with `package_profile_pin_changed` before the target is resolved and nothing is written, a dry run included; absent means no condition. Send it only when `host.inspect` reports `package_bind_profile_expected_supported`, `runtime_api` (`1`, from `SUPPORTED_RUNTIME_API`), `runtime_features` (from `RUNTIME_FEATURES`); an older daemon rejects the unknown parameter. The comparison reads the same file text the write replaces, so a pin made between the caller's read and the write is refused, not overwritten. With `digest` the installed package of that digest must serve the profile's base runtime and load without a fault; without it the target is the one selected, enabled package serving the base. Only the `package` and `digest` keys are rewritten, every other byte is kept, and the new file replaces the old with one `rename(2)` so the profile name never stops resolving; a profile edited after it was read is left as found. `status` is `preview` (dry run, the pin would change), `bound` or `unchanged` (already pinned; nothing written). `previous` is the digest pinned before. `reloaded` is `true` only for `bound`: profile files are read at every resolution, so the pin is live at once. Runs under the same exclusive authority as `package.uninstall`, so an uninstall of the target either precedes the bind (`package_profile_target_invalid`) or is refused with `package_referenced`. A pin of a version whose integration differs from the selected version of its package, or from another referenced version (a session or another profile's pin; the pin being replaced does not count), is refused with `package_integration_incompatible`, because the pin would be a retained reference that coexists with an incompatible selected version. |

Compatibility-gated selection. An integration handler owns one active asset set
per runtime, and sessions launched from an older version keep reporting through
that version's handler and hook schema until they end. The integration of a
package is the pair of its handler id and hook schema id, or none. Two versions
of one package are compatible when their integrations are equal, or when they
share the hook schema and their handlers are `claude-hook-v1` and
`claude-launch-hook-v1`, or `codex-hook-v1` and `codex-launch-hook-v1` (a
launch of the latter of a pair injects nothing while the former's hooks are
registered); any other difference, including one side
having no integration, is incompatible. A version whose integration cannot be determined
(its root or descriptor is unreadable) is treated as incompatible; a descriptor
that predates `hook_schema` resolves through the schema its handler drives. A
package is *held back* while a retained digest of the same package (a live, lost
or resumable session, or a host profile pin; the same set that blocks
`package.uninstall`, widened to every installed version while an unreadable
`metadata.jsonl` line may pin a package) has a different integration: `package.select` is refused
with `package_integration_incompatible`, `package.install` with `select: true`
installs it unselected, and the selected version keeps serving, with no fallback
to another package. A retained pin still resolves from exactly its pinned digest.
The state is not stored: `package.list`, `package.inspect` and `package.doctor`
derive `selection_blocked` from the registry and the retained set at the moment
of the call, so it survives a daemon restart and clears on the first listing
after the last such reference is gone (session removed, profile unpinned or
rebound, old version uninstalled). Nothing selects the package then; the owner
selects it explicitly. Selection changes commit under the exclusive lifecycle
authority, and a launch that resolved the previously selected version before a
selection committed is refused with `runtime/runtime_package_changed` (retry the
request) instead of pinning the version that was just replaced; a digest a host
profile pins launches whatever is selected. While an unreadable `metadata.jsonl`
line may pin a package, every installed version counts as retained, including
the pin a `package.bind_profile` rebind replaces.

Revoked package digests. Every successful `Registry::record_catalog` (a
`package.install` with catalog trust, `pohunekd ensure-official-runtimes`, and
through it `plugin install --release`) adds the `revoked_digests` of the
catalog to `<plugins>/revoked-digests.json`, a file of its own beside
`catalog-state.json` (schema 1, accumulate-only, `0600`, at most 16384 digests;
`catalog-state.json` keeps its schema, so a release without this file still
reads the registry after a rollback, and does not enforce the set). The
revocation applies to catalog-authorized (`official`) packages only; a package
installed by explicit digest or linked is the owner's own trust decision. A
catalog that omits a digest an earlier one revoked does not resurrect it, and a
replayed older catalog changes nothing. A revoked digest serves no fresh
launch (`session.new`, a host profile pinned to it included), no resume or
relaunch of a stored session, no `package.select`, no enabling and no
`package.bind_profile`: each fails with `package_revoked`, and the selection is
never moved to another version on its own. A session already running from the
digest keeps running and stays controllable; `session.list` flags it with a
`hook` warning whose `detail` starts with `package_revoked` and `package.doctor` reports the package as
`revoked`. A revocation file that cannot be read fails closed for official
packages (`runtime_incompatible` at launch) and is never replaced.

Install and link validate the package in memory before anything is extracted:
`runtime.toml` is parsed from the verified archive, and the package identity
(id and version) comes from that descriptor. `shell` is never claimable. The
official aliases (the reserved runtime ids other than `shell`) are served only
by a package the signed catalog authorizes as official for that exact package
id, runtime id and archive digest; such a package serves the alias while it is
installed, enabled and selected. The daemon compiles none of Codex, Claude Code and Hermes in, so
`codex`, `claude` and `hermes` are each served by the official package or not
at all, and disabling or uninstalling the package leaves the alias unserved: a
host without it answers a bare `codex`, `claude` or `hermes` with
`agent_profile_not_found`, an unpinned host profile over it with
`runtime_not_installed` (`runtime_incompatible` with a doctor recovery while the
installed official package of that runtime, `pohunek.runtime.<runtime>`, cannot
be loaded), and `integration.install` for `codex` or `claude` with
`runtime_not_installed`, each with a recovery hint naming
`pohunek plugin install runtime/packages/<runtime>.tar.zst --catalog
runtime/runtime-catalog.json` from the extracted release archive (and, for the
profile, `pohunek plugin profile migrate <name>` after it). `integration.status`,
`integration.doctor` and `integration.uninstall` that name `codex` or `claude`
work without the package: the core-owned handler keeps the config home of the
earlier built-in (`CODEX_HOME`, else `~/.codex`; `CLAUDE_CONFIG_DIR`, else
`~/.claude`), so hooks pohunek installed there are reported and removed (only
the entries it owns); `profile` and `all_profiles` reach the homes of host
profiles over that runtime through each profile's own `[env]`, although such a
profile does not resolve; without `agent`, status and doctor cover only served
runtimes. A runtime id served by a
loaded package of a different package id is a conflict. A claim of an alias by
an explicit-digest or linked package is answered with
`package_runtime_not_claimable`, and so is a descriptor that names `shell`; a
catalog that names `shell` or does not authorize the alias for the archive is
`package_untrusted`. The package that serves an alias is the selected, enabled
official package whose `runtime_id` is that alias in `package.list` and
`package.inspect`; no such package means nothing serves it.

A session launched from the built-in runtime of an official alias this daemon
does not compile in (the built-in Codex, Claude Code or Hermes of an earlier
release, pinned or from a record without a launch binding) while nothing serves
the alias is refused with `runtime/runtime_builtin_removed` on resume and
every mutation (input, attach, resize, rename, metadata); only stop and remove
still work. Its recovery hint names the official package install and the
new-session fallback. Once the official package serves the alias, it adopts a
session whose launch pin names that package id, live or stopped; the package
version may differ. The adopted session accepts input again, and resume
runs through the package when it honors the session's recovery contract (the same
native reference kind and a hook-reported reference). The relaunched run is pinned to the
package digest. A session whose contract the package cannot honor, and a
session record that names no package, are refused with
`runtime/runtime_served_by_package`, whose recovery hint names the one
migration (start a new session with `pohunek session new --agent <runtime>`,
which the official package serves; no command rebinds the session to another
runtime source), and the stored binding is kept unchanged. `session list` and `session inspect` report resume as false,
with its refusal code in `capability_refusals`, when the session's recovery
resolution refuses it. A session pinned to a runtime
source the daemon does not serve otherwise (a built-in of a runtime id that is
not an official alias, a package digest that is not installed) is refused with
`runtime/runtime_not_installed`. Stop and remove still work. A session the
daemon launched keeps the definition it was launched from while that daemon
runs. A built-in pin that the installed official package adopts is served by
that package, live or stopped. A session adopted at startup whose pin the daemon
does not serve is observed only through its launch-time facts: the generic shell manifest (a
manifest override of the session's host profile still applies), the input
framing persisted at launch, and the hook schema its worker journaled. Hook
reports and processes naming its own runtime are not attributed through the
package that serves the runtime id now: `session.report_agent` and
`session.release_agent` for that runtime are ignored (logged at INFO as
`session.callback.unserved_pin`), and the public socket admits a hook report (a
notification, for example) only by the schema the session's worker journaled,
the rule the worker applies on its own socket. This holds until a daemon
restart adopts the session again, also when the pinned source is served again
in between (the package uninstalled, for example). A recovery binding whose
launch spec the store migration left unresolved is completed only from the
definition its pin names; while the pin is not served it stays unrepaired and
the session carries a `native_recovery` warning.
A worker of a release before 0.34.0 journals no hook schema, so a live session
whose worker journaled an active identity on such a pin cannot have it verified:
the upgrade preflight reports it `would_not_be_adopted` with
`worker_identity_unverified`, and startup does not adopt it (the identity import
fails with `active_identity_provider_invalid` and the runtime is reported as a
`conflict`).
Catalog trust fails closed with
`official_trust_unavailable` on a host without a trust anchor and with
`official_trust_anchor_invalid` on a host whose anchor cannot be trusted. The
daemon reads the anchor once at startup from `runtime-catalog-anchor.json` in
the directory of its executable (public keys, validity windows and revoked key
ids; see the runtime catalog concept page); the file must be a regular,
non-linked, size-bounded file that only the daemon's user or root can write,
under directories only they can write. `daemon.doctor` reports the state as the
`catalog_trust_anchor` check: `ok` when loaded, `warn` when absent, `fail` when
untrusted. With a loaded anchor, the `plugin_index_channel` check reports the
plugin index channel file (`plugin-index-channel.json`, read from the same
directory under the same file policy) the same way: `ok` when loaded, `warn`
when absent (installs by id are off), `fail` when it cannot be trusted. A
channel fault never affects catalog installs.

A catalog install checks the catalog signature, the persisted high-water
sequence and revoked key ids, then that an entry binds the package id, runtime
id, version and digest and supports this core version and platform; before the
package is published it persists the catalog's sequence and revocations, and a
failure to do so is answered with `package_registry_failed` with nothing
installed, enabled or reloaded.

After each committed change the daemon rebuilds its runtime registry and
reports `reloaded`. Every mutation holds the lifecycle guard, so launches never
interleave with it. A modified root makes enable, select and uninstall fail with
`package_root_invalid`; reinstall the package or uninstall it with
`remove_modified`.

Errors use the error contract below. Every code has fixed message and
`recover` text that carries no path, package content or caller-supplied value.

| Code | Class | Meaning |
|---|---|---|
| `local_only_method` | `daemon` | The request arrived on a remote overlay connection. |
| `package_archive_invalid` | `runtime` | The archive is not a valid canonical package archive, breaks a limit or has another digest than the trust names. |
| `package_source_unreadable` | `runtime` | The archive file, package directory or catalog could not be read or is not an absolute path. |
| `package_untrusted` | `runtime` | The trust does not authorize the archive, including a catalog-trusted archive that exports commands only (a catalog entry binds a runtime id). |
| `package_index_invalid` | `runtime` | The staged plugin index is invalid or unverifiable. Nothing is stored. |
| `package_index_expired` | `runtime` | The staged plugin index is expired. |
| `package_index_rollback` | `runtime` | The plugin index sequence or revocation sequence is below the recorded high-water mark, at `plugin.index.apply` or at an index-trusted `package.install`. |
| `package_index_channel_missing` | `runtime` | The host has no plugin index channel file, so no index can be verified. |
| `package_index_state_unreadable` | `runtime` | `index-state.json` is damaged, of an unsupported schema, or has the wrong mode or owner. Local installs, links and index applies are refused (fail-closed). `pohunek plugin index refresh --repair-state` repairs a damaged or unsupported file; fix the mode or owner first for the third case. |
| `package_revoked` | `runtime` | A recorded catalog revoked the package digest. `session.new`, `session.resume`, a relaunch, `package.select`, `package.set_enabled` (enable) and `package.bind_profile` refuse it, and `package.install --catalog` refuses a revoked digest even when a later catalog lists it. The `recover` text names `pohunek plugin select`. Nothing is changed and the selection is never moved on its own. |
| `package_revocations_unreadable` | `runtime` | The recorded revoked package digests (`revoked-digests.json`) cannot be read: official packages are refused, catalogs cannot be recorded and `package.doctor` fails with this code. The `recover` text names the repair (fix the file's mode or owner, or restore a copy; a damaged file, or one a newer release wrote, is cleared by removing it and installing the latest release catalog again, which records its revocations anew, while a revocation that no later catalog repeats is lost); the daemon never replaces the file. |
| `package_commands_client_unsupported` | `runtime` | The descriptor declares `[commands]` and the request did not set `accept_commands`; nothing was recorded, a dry run included. |
| `official_trust_unavailable` | `configuration` | The host has no catalog trust anchor, so an official package cannot be authorized. |
| `official_trust_anchor_invalid` | `configuration` | The host's catalog trust anchor exists but cannot be trusted (unsafe location, permissions or ownership, or invalid content), so an official package cannot be authorized. |
| `package_incompatible` | `runtime` | The package does not support this core version or platform. |
| `package_descriptor_invalid` | `runtime` | The package's runtime descriptor is not a valid runtime definition. |
| `package_id_reserved` | `runtime` | The package id is inside the official `pohunek.` namespace, which installs only from the signed release catalog or the signed official plugin index. A local install (`explicit_digest` or `link`) of such an id is refused before anything is written, a package without a runtime included; a catalog- or index-authorized install of the same id is accepted. |
| `package_runtime_not_claimable` | `runtime` | The package claims a runtime id it may not serve. A local (`--sha256`/`link`) package declaring an id the verified stored official index has reserved is also refused with this code; an unreadable `index-state.json` refuses with `package_index_state_unreadable` instead. |
| `package_runtime_conflict` | `runtime` | Another package or a built-in runtime serves the runtime id. `details.holder` names the installed package that holds it, and is absent when a built-in runtime serves it. |
| `package_not_installed` | `runtime` | The digest is not installed. |
| `package_identity_installed` | `runtime` | The package id and version are installed from another archive. |
| `package_identity_conflict` | `runtime` | The digest is installed under another package identity. |
| `package_referenced` | `runtime` | A session or host profile still pins the digest. |
| `package_retention_uncertain` | `runtime` | A `metadata.jsonl` line that may pin a package cannot be read, so `package.uninstall` cannot prove the digest unreferenced. The line stays in the store until it is moved by hand into the quarantine file (see [Rejected Store Lines](#rejected-store-lines)). Listing, inspecting and doctor still work; selecting, binding and integration updates judge every installed version while the line stays unreadable. |
| `package_root_invalid` | `runtime` | The recorded package root fails verification. |
| `package_root_intact` | `runtime` | The recorded package root verifies, so it is not removed as modified. |
| `package_registry_busy` | `daemon` | Another writer holds the package registry. |
| `package_registry_failed` | `runtime` | The package registry or its storage failed. |
| `package_limit_reached` | `runtime` | The registry holds the maximum number of packages. |
| `package_reload_failed` | `daemon` | The change was committed but the runtime registry was not rebuilt. |
| `package_profile_not_found` | `runtime` | The host has no agent profile of that name. |
| `package_profile_unusable` | `runtime` | The profile fails the daemon's profile acceptance rule, is a symbolic or hard link, or is not valid TOML. |
| `package_profile_base_builtin` | `runtime` | The profile's base runtime is the built-in `shell`, so there is no package to pin. |
| `package_profile_target_invalid` | `runtime` | The package is not installed, is faulted, does not serve the base runtime, or is not the unique selected package. |
| `package_profile_changed` | `runtime` | The profile changed while it was being rewritten and was left as found. |
| `package_profile_pin_changed` | `runtime` | The profile's current pin is not the one `expected_previous` named; nothing was written. |
| `package_profile_exists` | `runtime` | The profile name exists and `replace` was not given; nothing was written. |
| `package_profile_digest_mismatch` | `runtime` | `replace` (create) or `digest` (remove) is not the digest of the existing profile file, or the file changed before the rename or the unlink; nothing was changed. |
| `package_profile_credential_literal` | `runtime` | An argument, the home path or the program looks like a credential literal; nothing was written. The error names no value. |
| `package_profile_program_invalid` | `runtime` | `program` is not an absolute path of plain components of at most 4096 bytes naming a regular executable file (not a symbolic link) owned by the effective user or root and not writable by its group or others; nothing was written. |
| `package_profile_home_invalid` | `runtime` | `home` is not an absolute path of plain components, or the base runtime declares a `config_home.subdir`; nothing was written. |
| `package_profile_home_unsupported` | `runtime` | The base runtime declares no `[config_home]`, so it takes no `home`. |
| `package_profile_dir_unsafe` | `runtime` | The agents directory or one of its ancestors is a symbolic link or is not private to the owner; nothing was written. |
| `package_profile_builtin` | `runtime` | `package.remove_profile` named a built-in runtime such as `shell`, which has no profile file; nothing was removed. |
| `package_profile_package_runtime` | `runtime` | `package.remove_profile` named a runtime an installed package serves, which has no profile file; disable or uninstall the package instead. Nothing was removed. |
| `package_profile_in_use` | `runtime` | `package.remove_profile` named a profile that a starting or running session uses; nothing was removed. |
| `package_profile_has_presets` | `runtime` | `package.remove_profile` named a profile that a preset names as its parent; remove the presets first. Nothing was removed. |
| `package_integration_incompatible` | `runtime` | The package's integration handler or hook schema is not compatible with another version of it that is still referenced or selected, or that an unreadable `metadata.jsonl` line may reference; nothing changed. |
| `integration_agent_skill_unsupported` | `configuration` | The named runtime has no skill the daemon can install: it declares no `[agent_skill]` location, or it has no daemon-managed hook integration (a runtime without a daemon-run handler such as Pi, or Hermes). For a runtime without an `[agent_skill]` table, the message names the runtime's display name, with the host profile in parentheses (`Claude Code (profile work)`) when a profile pins a version without the table; for a runtime without daemon-managed hooks, the message names the runtime id or `profile <name>`. The message carries no request value other than that runtime or profile name; nothing was written. |
| `integration_agent_skill_foreign` | `configuration` | A skill named `pohunek` exists in the skill location without a valid ownership marker; it was left as found (in an install report's `skill.error`). |
| `integration_agent_skill_modified` | `configuration` | The installed skill was edited since Pohunek wrote it; it was left as found (in an install report's `skill.error`). |
| `integration_agent_skill_unsafe` | `configuration` | A link, a foreign owner or a group- or world-writable directory lies on the skill location, or the skill could not be written safely; nothing was followed (in an install report's `skill.error`). |
| `runtime_feature_unsupported` | `runtime` | The descriptor's `requires` names a runtime feature this core does not implement, or the descriptor (or the detection manifest it names) uses a key or compiled parser or handler id of a feature it does not list in `requires`; nothing was recorded. |

### Rejected Store Lines

A `metadata.jsonl` line no loader accepts (a record of a newer or damaged
daemon) is kept in the file through every rewrite, and package gates fail
closed while a line that may pin a package stays (`package_retention_uncertain`).
The protocol has no method that edits the store. The count is reported by the
`metadata_store_rejected_lines` check of `daemon.doctor`, and the
[runtime package recovery runbook](knowledge/runbooks/runtime-package-recovery.md)
describes the manual remedy: with the daemon stopped, move the line, keeping its
text, into the owner-private quarantine file `metadata.rejected.jsonl` next to
the store. The daemon never reads, interprets or deletes that file. The other
records are rewritten as any store write rewrites them: grouped by kind, blank
lines dropped, and the lines that stay rejected kept as stored after them.

### Package Commands

`command.run` runs one command a package declared in its descriptor (see the
[runtime package guide](knowledge/guides/runtime-packages.md#declaring-package-commands)).
The call names a package id and a command; it carries no argument, environment
variable, working directory or input.

| Method | Params | `ok` result | Notes |
|---|---|---|---|
| `command.run` | `{package, command, timeout_ms?, max_output_bytes?}` | `{package, command, digest, output, duration_ms}` | Params are strict: an unknown field (`args`, `env`, `cwd`, `stdin`) is `bad_request` and nothing starts. `package` is the package id; the call resolves to the selected version, so `package` in the result is the id and exact version that ran and `digest` names its archive. `timeout_ms` and `max_output_bytes` are 1 to `MAX_COMMAND_TIMEOUT_MS` (60000) and 1 to `MAX_COMMAND_OUTPUT_BYTES` (128 KiB); absent means the ceiling, a larger value is lowered to it and zero is `bad_request`. `output` is the program's stdout verbatim and valid UTF-8. |

The daemon runs the declared program once, as the owner:

- the program is a file of the package root, which is verified against the
  archive digest again before every run; the arguments are the descriptor's
  literals;
- the environment is cleared and holds only `PATH` (the one agent launches
  inherit), `HOME`, `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, `XDG_DATA_HOME`,
  `XDG_STATE_HOME`, `XDG_RUNTIME_DIR`, `TMPDIR`, `LANG=C` and `LC_ALL=C`; the
  home and XDG paths are a private scratch directory removed after the run,
  which is also the working directory; stdin is closed and stderr is discarded;
- the program runs in a process group of its own. The group is killed when the
  deadline passes, when stdout exceeds the cap (checked while the program
  runs), after the program exits (so a background child does not survive) and
  when the daemon shuts down or the caller disconnects. A program that calls
  `setsid()` or double-forks leaves the group and lives until the daemon's unit
  stops;
- one run per package command and four runs across the host at once, over every
  transport: a call over a limit fails with `command_busy` at once and nothing
  queues. A run keeps its slot until its process group is gone;
- a call resolves in this order: package installed, version selected, command
  declared, exposure, enabled, root verified, limits, run. The exposure gate
  reads the commands from the descriptor the daemon holds for the selected
  digest and is decided by the transport of the connection: the local socket
  may call any declared command, an overlay connection only a `peers` command
  (`command_not_exposed` otherwise). No program path is built and nothing
  starts before it. The method is not served on a relay path.

Errors are fixed text without a path, a value or program output:

| Code | Class | When |
|---|---|---|
| `command_package_not_installed` | `runtime` | No version of the package is installed. |
| `command_not_selected` | `runtime` | Versions are installed and none is selected. |
| `command_not_declared` | `runtime` | The selected version declares no command of that name, or the package exports no commands. |
| `command_not_exposed` | `runtime` | An overlay caller named a `local` command. |
| `command_package_disabled` | `runtime` | The selected version is disabled. |
| `command_busy` | `runtime` | The command already runs, or four runs are in flight. |
| `command_failed` | `runtime` | The program exited non-zero or was ended by a signal the daemon did not send; `details.process_exit` carries `exit_code` or `signal`. |
| `command_timed_out` | `runtime` | The deadline passed and the group was killed. |
| `command_output_too_large` | `runtime` | Stdout exceeded the cap and the group was killed. |
| `command_output_not_utf8` | `runtime` | Stdout is not valid UTF-8. |
| `command_unavailable` | `runtime` | The package root fails verification, a recorded catalog revoked the digest of a catalog-authorized package (or the revocation set cannot be read), the run could not be set up, or the daemon is shutting down. |
| `command_setup_not_declared` | `runtime` | `package.setup_resolve` names a setup entry the selected version does not declare. |
| `command_setup_not_local` | `runtime` | `package.setup_resolve` arrived on a remote overlay or relay connection; a setup entry runs only from the owner's local terminal. |
| `command_unsupported` | `daemon` | Produced by a client, never by a daemon: a daemon of the current protocol version that predates `command.run` answered `method_not_found`, or the connection's version is below the one `command.run` needs (`daemon_protocol_too_old`, which the current one-version window does not reach). A daemon of another protocol version fails earlier with `version_mismatch`. |

The log line of a run names the package, version, digest, command, transport,
duration, outcome, exit status or signal and the number of output bytes, never
the output.

### Daemon Runtime Configuration

`POHUNEK_OBSERVE_EXTERNAL_AGENTS` is an opt-in daemon environment flag. Accepted
true values are `1`, `true`, `yes`, and `on`; accepted false values are `0`,
`false`, `no`, `off`, or an unset variable. When true, the daemon watches the
operator's Claude and Codex transcript trees and same-user process table for
agents started outside pohunek. The transcript trees are the `projects` (Claude)
and `sessions` (Codex) directories of every config home the host launches those
agents with: each runtime's own home and the home of every host profile of it,
resolved as a launch resolves it (see "Config home"). The set is re-read on every
reconciliation pass, so a profile added, edited or removed is followed without a
daemon restart, and homes that resolve to one canonical directory are watched
once. A profile whose home does not resolve or has no transcript tree yet is
skipped and logged once at `debug`; a tree that cannot be inspected (permissions,
I/O error) stays a root, keeps its indexed transcripts and degrades the watcher; a transcript below a root that left the set
leaves the index. An observed external session is still matched to a candidate by
agent base alone, never attributed to a profile. The directory of a profile-derived
home is private: an external session matched to a transcript below one omits
`native_session_path`, and the watcher's log lines name such a root by a label,
not its path. The daemon's own process
environment steers nothing unless the launch allowlist forwards the variable. The
corresponding `SessionRegistryConfig` setting is `observe_external_agents`,
default `false`.

Observation limits are validated together when the session registry starts.
Defaults are 783,240 raw output bytes, an 8,000 ms output wait, an 8,000 ms
session wait, 200 rows, 500 columns, a 1,048,418-byte serialized screen result,
128 global waiters, and 8 waiters per session. Turn waits have their own limits:
a 5-minute default duration, a 30-minute ceiling, 128 global and 8 per-session
turn waiters, and a 1,024-event journal. Values must be non-zero, must not
exceed the shared protocol ceilings (the turn-wait ceiling at most
`MAX_SESSION_WAIT_TURN_MS`, one day), the per-session waiter caps must not
exceed their global caps, and the turn-wait default must not exceed its
ceiling. Invalid combinations fail fast with
`runtime/observation_limits_invalid`; the daemon does not silently substitute
defaults.

## Core Payloads

This section names the high-value fields clients commonly branch on. The full
wire shapes are the exported `crates/protocol` structs.

### `HostRecord`

- `overlay`: required stable transport ID used to qualify peer identity.
- `peer_id`: optional stable provider peer identity; absence is preserved.
  NetBird uses `publicKey` or legacy `pubKey`, never the mutable peer IP.
- `address`: optional dialable IP address without a port. `null` keeps an
  address-less or rejected-spoof candidate visible but non-dialable.
- `port`: required effective daemon port for this overlay route.
- `local`: optional boolean, serialized only when `true`. The record is the
  machine that enumerated the hosts, not a peer; its `peer_id` is `null` and its
  class comes from a health probe of its own overlay address. A reader that
  predates the field ignores it and shows the record as one more host.
- `reason`: optional string, serialized only when set. A `local` record whose
  probe failed carries the probe error next to `unreachable`; it is never set on
  a peer record.
- `name` and `fqdn`: optional display selectors, never sufficient by themselves
  to bypass collision checks.
- The flattened host class remains `candidate`, `reachable_daemon`,
  `unreachable`, or `version_mismatch`. A peer is `reachable_daemon` when it
  answers a health probe inside the protocol range the asking client advertised
  (a current Rust client or CLI: `5..=5`), and `version_mismatch` when it answers
  outside it. `host.discover` classifies for the range of the asking request.

### `HostGovernanceStatus`

`host.governance.inspect` has no parameters: explicit `params: null` and
omitted `params` both succeed under the general parameterless-method rule.
Every non-null JSON value, including an object, array, string, number, or
boolean, returns the canonical `daemon/bad_request` error. Its result is a
strict, public-safe object with exactly these six required fields. All six keys
are always present. `host_id` and `approval_key_reference` are always non-null
canonical IDs; only `enrollment`, `owner`, `owner_revision`, and `quarantine`
are conditionally nullable according to the lifecycle invariants below. Unknown
or missing fields are not a valid result:

- `host_id`: the daemon's stable opaque `HostId`. It is distinct from a CLI
  or overlay route selector and from every other typed identity.
- `enrollment`: `null` for a never-enrolled host, otherwise the one local
  enrollment's relay ID, status, and canonical non-zero enrollment revision.
- `owner`: `null` for a never-enrolled host, otherwise exactly one tagged
  principal or team owner. Co-ownership is not representable.
- `owner_revision`: `null` exactly when both `enrollment` and `owner` are
  `null`; otherwise a canonical non-zero decimal string.
- `quarantine`: `null` unless the enrollment status is `quarantined`; then it
  contains the explicit quarantine reason.
- `approval_key_reference`: the required public reference to the host approval
  verification key. It is safe to inspect but is not signing material.

The public result never contains an approval private key or seed, a proposal,
transfer outcome, signature, nonce, retired-enrollment summary, relay
credentials, or other private persistence data. The daemon validates all of
those local records before publishing the snapshot. IDs are opaque canonical
values and must not be parsed for routing or authorization meaning. Revisions
are checked monotonically by the local governance state; JavaScript clients
receive their decimal strings rather than lossy numbers.

If the daemon cannot safely obtain the retained governance snapshot, the method
returns exactly `daemon/host_governance_unavailable` with the fixed message
`host governance status is unavailable` and recovery hint `reload or restart
the daemon, then retry`. It does not reveal a state path, raw I/O error, record
contents, key material, proposal, nonce, signature, or previous snapshot.

### Native reference strategies

A runtime definition declares in `[native_reference]` how core obtains the native
session reference that resume consumes. The table is required.

| `strategy` | Reference source | Resume |
|------------|------------------|--------|
| `none` | none | frozen off; requires `resume.supported = false` |
| `hook` | a validated integration report (process-bound, ancestry, sequence and expiry checked) | on once a report arrived; requires a supported resume; may declare `[native_reference.existence]` for an id-kind reference |
| `assigned` | generated by core and passed to the agent at launch | on from the first moment; requires a supported resume |

The built-in `shell` declares `none`; the official Codex, Claude Code and
Hermes packages declare `codex`, `claude` and `hermes` = `hook`.

### Config home

A runtime may declare where its agent keeps its configuration, hook registration
and conversations, apart from `[integration]` because the home concerns every
runtime:

```toml
[config_home]
env = "CLAUDE_CONFIG_DIR"
default = ".claude"
```

`env` names the variable the agent reads to relocate its home (upper-case, not
in the reserved `POHUNEK_` namespace) and `default` is the directory below the
user's home used while the variable is unset or empty (a relative path of plain
components: no `..`, no absolute path, no glob or shell characters, bounded).
Both keys are required and unknown keys are refused (`descriptor_invalid`). The
daemon-run integration handlers install into this home, so a runtime that names
one needs the table. The official Codex and Claude Code packages declare it;
any package may too. Pi keeps declaring its conversation root under `[native_reference.existence]`.

An agent whose variable holds a parent of its home, such as `XDG_CONFIG_HOME`,
declares the optional `subdir`, a directory below the variable's value (runtime
feature `config-home-subdir-v1`, so the descriptor lists it in `requires`; see
"Runtime features" in the runtime packages guide):

```toml
requires = ["config-home-subdir-v1"]

[config_home]
env = "XDG_CONFIG_HOME"
subdir = "muse"
default = ".config/muse"
```

`subdir` follows the `default` rule (a relative path of plain components,
bounded) and joins the variable's value only: while the variable is set the
home is `$XDG_CONFIG_HOME/muse`, and while it is unset or empty the home is
`default` below `HOME`, which stays the complete path. A relative or non-UTF-8
variable value is a typed error (`agent_config_dir_invalid`) and never falls
back to `default`, unlike the XDG specification. Two runtimes that reach one
directory through one integration handler are ambiguous by their resolved path,
not by `env`, so the same `env` with different `subdir` values is not.

### Launch environment

A runtime may declare flag environment variables its launches and its
version probe get (runtime feature `launch-env-v1`, listed in `requires`):

```toml
requires = ["launch-env-v1"]

[launch_env]
ACME_NO_AUTO_UPDATE = "1"    # runtime id `acme`
```

The table holds at most 16 string entries and its pairs are behaviour flags.
A name must start with the runtime's own namespace, derived from `runtime.id`:
upper case, `-` and `.` mapped to `_`, then `_` (`muse` gives `MUSE_`), with at
least one character after it. The core allowlist outside the namespace is empty.
A runtime whose namespace begins with a refused prefix, so a variable of the
loader, the owner's tools or an interpreter, package-manager, privilege or
network tool the agent runs (`BASH_ENV`, `NODE_OPTIONS`, `SUDO_ASKPASS`,
`PYTHONSTARTUP`, `CURL_CA_BUNDLE`) cannot be set by a descriptor, has no usable
`[launch_env]`. The prefixes are `POHUNEK_`, `LD_`, `DYLD_`, `XDG_`, `LC_`,
`SYSTEMD_`, `DBUS_`, `WAYLAND_`, `DISPLAY_`, `SSH_`, `GPG_`, `GNUPG`, `AWS_`,
`AZURE_`, `GOOGLE_`, `GCLOUD_`, `CLOUDSDK_`, `OCI_`, `ALIBABA_`, `ALICLOUD_`,
`DIGITALOCEAN_`, `HCLOUD_`, `TERRAFORM_`, `TF_`, `VAULT_`, `ANSIBLE_`, `GIT_`,
`GH_`, `GITHUB_`, `GITLAB_`, `DOCKER_`, `KUBE`, `HELM_`, `PODMAN_`, `BUILDAH_`,
`CONTAINER_`, `CONTAINERS_`, `CONTAINERD_`, `COMPOSE_`, `HTTP_`, `HTTPS_`, `FTP_`, `ALL_`, `NO_`,
`SOCKS`, `CURL_`, `WGET_`, `REQUESTS_`, `SSL_`, `OPENSSL_`, `GNUTLS_`, `NSS_`,
`SSLKEYLOGFILE`, `BASH_`, `ZSH_`, `SH_`, `ZDOTDIR`, `SUDO_`, `NODE_`, `NPM_`,
`YARN_`, `PNPM_`, `JAVA_`, `JDK_`, `PYTHON`, `PIP_`, `PERL`, `RUBY`, `GEM_`,
`CARGO_`, `RUST`, `GO_`, the Go variables `GOFLAGS`, `GOPATH`, `GOROOT`,
`GOPROXY`, `GONOSUMDB`, `GONOPROXY`, `GOSUMDB`, `GOINSECURE`, `GOPRIVATE`,
`GOTOOLCHAIN`, `GOCACHE`, `GOMODCACHE`, `GOENV` and `GOWORK`, `CGO_`, `LUA_`,
`DOTNET_`, `NUGET_`, `MSBUILD`, `PHP_`, `PHPRC`, `COMPOSER_`, `BUNDLE_`,
`CONDA_`, `UV_`, `BUN_`, `DENO_`, `GRADLE_`, `MAVEN_`, `GLIBC_`, `MALLOC_`,
`NIX_`, `GUIX_`, `HOMEBREW_`, `PYENV_`, `RBENV_`, `NVM_`, `VOLTA_`, `ASDF_`,
`MISE_`, `RSYNC_`, `CCACHE_`, `SCCACHE_`, `CMAKE_`, `ELECTRON_`, `SVN_`,
`BORG_`, `RESTIC_`, `HEX_` and `R_`. A prefix without a trailing `_` (such as `PYTHON`, `RUST` or `GOPATH`)
matches any runtime id that starts with those letters (`python3`, `rustc`,
`gopath-agent`); `goose` is unaffected, because only `GO_` and the exact Go
variable names are listed. Entries such as `GOFLAGS` or `PHPRC` therefore
reserve runtime ids; no declarable name can equal them. The list grows only
through an issue naming a concrete `<NAMESPACE>_*` variable whose value from the
closed set below runs code, turns off verification, sets a credential or names a
file. Inside the namespace a name is refused when it is
a service-manager variable the worker never passes to an agent
(`NOTIFY_SOCKET`, `INVOCATION_ID`, ...), the variable the same descriptor reads
its `[config_home]` or `[native_reference.existence]` root from, secret-shaped
(any `_`-separated word after the namespace is `KEY`, `KEYS`, `TOKEN`, `TOKENS`,
`SECRET`, `SECRETS`, `PASSWORD`, `PASSWD`, `PASSPHRASE`, `PASSPHRASES`,
`CREDENTIAL`, `CREDENTIALS` or `AUTH`), or location-, identity- or code-shaped (any such word is `PATH`,
`PATHS`, `DIR`, `DIRS`, `DIRECTORY`, `FOLDER`, `HOME`, `ROOT`, `FILE`, `FILES`,
`SOCK`, `SOCKET`, `SOCKETS`, `URL`, `URLS`, `URI`, `HOST`, `HOSTS`, `SERVER`,
`ADDR`, `ENDPOINT`, `REGISTRY`, `PROXY`, `COMMAND`, `CMD`, `BIN`, `BINARY`,
`EXECUTABLE`, `SCRIPT`, `OPTS`, `OPTIONS`, `ARGS`, `FLAGS`, `EXEC`, `SHELL`,
`EDITOR`, `HOOK`, `HOOKS`, `PLUGIN`, `PLUGINS`, `MODULES`, `LIB`, `LIBS`,
`PRELOAD`, `CERT`, `CERTS`, `CA`, `KEYRING`, `PROFILE`, `CONF`, `CONFIG` or
`ID`, or a longer word ending in `PATH`, `DIR`, `FILE`, `HOME`, `ROOT`,
`FLAGS`, `OPTS`, `CONF`, `CERT` or `CERTS`, such as `TMPDIR` or `LIBPATH`; `PI_PATHOLOGY`
is fine and `PI_LOG_DIR_MODE` is not; these word lists are a second layer, not
a complete vocabulary, because `0` and `1` are also valid file names), so a
public descriptor cannot redirect or blank owner or core state. Each value is
exactly `0`, `1`, `true` or `false` (case-sensitive, never empty, never
expanded); a program, path, host, port or credential cannot be a value, and
widening the set needs a new feature id. A refusal is `descriptor_invalid` and names the field, never a
name or a value. The pairs are not persisted: each launch (a new session, a
resume) reads them from the definition that serves it. A launch applies
them first, then the session's private `TMPDIR`, then the host profile's
`[env]`, the runtime contributor's pairs, the reserved `POHUNEK_*` values, then
the request's `secret_env` values. A slot that collides with an earlier layer
is refused before the worker socket, the record or any worktree exists, and the
outcome depends on the layer: a slot naming a variable of the profile's `[env]`,
the session's `TMPDIR` or a reserved `POHUNEK_*` name fails when the profile
loads (`invalid_profile`, naming the slot); a slot naming a runtime
contributor's variable fails the launch with `invalid_profile` naming the slot;
a slot naming a descriptor `[launch_env]` variable or the runtime's
config-home variable fails at match with `secret_env_not_declared`. The worker
re-asserts `POHUNEK_*` last (a slot can never name one). The version probe applies the descriptor pairs after clearing its
environment; a profile entry reaches the launch only. A program the user starts
by hand inside a shell session gets no descriptor environment. A built-in
descriptor digest covers the table only while it holds a pair.

### Session name arguments

A runtime may hand the session name to its agent at launch (runtime feature
`naming-launch-args-v1`, listed in `requires`; `runtime_api` stays 1):

```toml
requires = ["naming-launch-args-v1"]

[naming]
launch_args = ["--name={session_name}"]
```

The table holds 1 to 8 tokens, each at most 1024 bytes without control
characters. Exactly one token holds `{session_name}` once, in one of two shapes.
The joined shape ends a `-<flag>=` token (`--name={session_name}`), so the name
is one argv element with its flag and a dash-leading name is never an option.
The pair shape is the whole token directly after a flag token
(`["--name", "{session_name}"]`), for an agent that reads the value from the next
element; a name that starts with `-` then omits the whole group (a WARN names the
session, never the name), so it can never be read as an option. Every other brace,
a placeholder in any other place (first, after `--`, `-`, `--x=y` or a non-flag
token), text after it, and the placeholder in `runtime.args` are refused at install
(`descriptor_invalid`, naming the field and never a token). The arguments are
rendered per launch from the name that launch uses (`session.new` `name`; the
current name on resume), after the
frozen and contributor arguments and before the native reference and prompt
arguments, and are never persisted: no store or protocol change. No name, or a
stored name that fails the session-name rule, omits them. A descriptor without
`[naming]` keeps its digest.

### Session placement

A runtime declares how its agent stays out of a shared host daemon (runtime
feature `placement-v1`, listed in `requires`; `runtime_api` stays 1):

```toml
requires = ["placement-v1"]

[placement]
mode = "in_process"
keep_local_args = ["--no-daemon"]
```

`mode` is required: `in_process`, or `owned_server`, which is refused
(`descriptor_invalid`) because this core has no backend for it. An `in_process`
table declares at most one of `keep_local_args` (1 to 8 literal tokens, each at
most 1024 bytes without control characters and without `{session_name}`) and
`keep_local_handler = true` (the runtime's integration handler contributes the
launch input; a handler without one is `descriptor_invalid`). The tokens are
added to every create and resume launch after the frozen and contributor
arguments and before `[naming]`'s, omitted when the frozen arguments already
hold all of them, and never persisted. A descriptor that lists `placement-v1`
without `[placement]` is `descriptor_invalid`; `[placement]` without the feature
in `requires` is `runtime_feature_unsupported`; a descriptor that does not list
the feature keeps its digest and its behavior.

A runtime whose agent starts helper processes that leave the PTY's POSIX session
declares them under the feature `placement-owned-helper-v1` (listed in
`requires` beside `placement-v1`):

```toml
requires = ["placement-v1", "placement-owned-helper-v1"]

[placement]
mode = "in_process"
owned_helpers = [{ executable = "opencode-pty", argv1 = "daemon" }]
```

`owned_helpers` holds 1 to 4 entries. `executable` is an exact file name of 1 to
64 bytes of `[A-Za-z0-9._-]` other than `.` and `..`, and `argv1` is the exact
`argv[1]` of the helper, the argument that follows the program name, of 1 to 256
bytes without control characters. Both are literals: no pattern, no prefix, no
path. The worker matches only a process the kernel started as that program and
gave that argument at `argv[1]`: the executable is the file name of the
process's `argv[0]` or its kernel task name, and nothing past `argv[1]` is read.
A helper the runtime runs through an interpreter shows
`[interpreter, script, argument, ...]`, so its `argv[1]` is the script and the
declaration never matches it; such a process stays reported, and the descriptor
must declare the program that actually runs. An empty list, more than four
entries, a repeated
entry or an entry outside those bounds is `descriptor_invalid`; the key without
`placement-owned-helper-v1` in `requires` is `runtime_feature_unsupported`. The
declaration takes part in the descriptor digest of a built-in runtime and is
never persisted in a session record.

The worker of a runtime that declares `[placement]` reports a process of the
session's generation that left the PTY's POSIX session and is named for the
provider or holds a listening socket. A process that is a declared helper, or
that descends from one, is not reported while its parent chain still reaches the
PTY child's session: the helper belongs to the generation through its own parent
and ends with it. A helper whose owner ended is reparented away from the session
and is reported again, so the declaration cannot excuse a daemon that outlives
the session. The check re-reads the start identity of every process its walk
rested on — the candidate, the matched helper and the process that anchored the
chain in the session — and reports the process when one of them changed, so a
reused process id never excuses it. `session.inspect` of a
live session
carries it as `placement` (`SessionPlacement`: `outcome`, an open string with
the documented values `clean`, `escaped` and `unobservable`, and `processes`,
`{pid, comm}` ordered by pid and bounded at 8, empty unless `escaped`); the field
is absent for a session whose runtime declares no placement, a session that is
not live, and every list entry, stored record and event never receive it. `unobservable` means the host withheld the PTY
child's session or the process table, or a process that carries the generation's
marker could not be classified, so the generation is not reported clean.
`daemon.doctor` adds one `session_rights` check. It is `ok` and its detail
states that processes that leave a session tree keep owner rights and names the
placement mode: `ancestry+cgroup` when the service manager runs each worker as a
systemd user unit, otherwise `ancestry`. It is `fail` and names the sessions
while a live session has no verified root process, and `warn` and names the
sessions whose runtime the daemon does not adopt but whose recorded worker keeps
attributing its processes to the session, and `warn` for the sessions whose
refused runtime has no worker identity, whose processes keep owner rights.

`daemon.doctor` adds one `placement_escape` check over the live sessions: `warn`
naming the sessions and processes for an escape, `warn` for `unobservable`, `ok`
otherwise. The check signals nothing. Human `session inspect` adds a `placement`
row (`placement_escape: <pid> (<comm>), ...` for an escape).

### Trusted checkout arguments

A runtime may add arguments to a launch only for a checkout the operator owns
(runtime feature `checkout-trust-args-v1`, listed in `requires`; `runtime_api`
stays 1):

```toml
requires = ["checkout-trust-args-v1"]

[runtime]
trusted_checkout_args = ["--trust-workspace"]
trusted_checkout_paths = [".muse", ".agents"]
```

`trusted_checkout_args` holds 1 to 8 literal tokens without `{session_name}`.
`trusted_checkout_paths` is required with it: 1 to 16 relative,
normalized `/`-separated paths of at most 256 bytes, with no empty, `.`, `..` or
`.git` component and no backslash, colon or control character, none equal to or
inside another (compared per component, ignoring ASCII letter case). A violation, one
key without the other, or a key without the feature is refused at install
(`descriptor_invalid`, `runtime_feature_unsupported`; the diagnostic never reflects
an entry). At `session.new` and `session.resume` the daemon
appends the arguments after the frozen, contributor and `[naming]` arguments and
before the native reference and prompt arguments, only when the project's stored
`origin_url` is a GitHub repository in one of the two exact forms
(`https://github.com/<owner>/<repo>[.git]`, `git@github.com:<owner>/<repo>[.git]`;
scheme, host and owner are case-insensitive) whose lower-cased `owner/repo` is in
`service.toml` `[checkout_trust] trusted_repositories`, the launch directory holds a
`.git` entry, and the files on disk under every declared path are exactly the blobs (by
content object id, with executable bits) that the tree of the commit `HEAD` names on
`https://github.com/<owner>/<repo>.git` holds there. The daemon fetches that commit
(one commit, trees only, https only, objects verified) into a private bare repository below the worker state root
(removed when the evaluation ends, or at the next daemon start when a stalled evaluation outlived the daemon)
and runs no git command against the checkout, so its refs, index, objects and
configuration cannot influence the answer; symbolic links, submodules, special files,
untracked or ignored files, letter-case collisions, an entry on disk that differs from a
declared component only by letter case, and a declared path that the file system opens
under another spelling (case or normalization folding) refuse. Any error, timeout or
missing fact withholds the arguments, the git calls and the on-disk walk of one
evaluation share a 30 second deadline (a launch also stops waiting for an evaluation
stalled in a file system call at that deadline, and refuses a new evaluation of
that directory with a `checkout_trust.failed` warning until the stalled one ends), and a
failure logs one `checkout_trust.failed` warning. The arguments are
evaluated at every launch and never persisted. The directory and project a session was
created in are persisted (store schema 16, no protocol change): `session.new` evaluates
the predicate on its launch directory, and `session.resume` evaluates
it on that create-time directory and project, never on the session's current ones, and
append the arguments only when the relaunch directory is byte-equal to the create-time
directory. A session whose current directory moved (an OSC 7 hint or the focus process)
therefore relaunches there without the arguments, and a session stored before schema 16 has none, so it resumes
without the arguments until it is created again; each withheld relaunch logs one
`checkout_trust.failed` warning. A run of the arguments in the descriptor's `args` or a
host profile's `args` is dropped from every launch, so only the predicate adds it. A descriptor
without the keys keeps its digest.

### Secret session environment

A host profile can declare variables whose values come from the `session.new`
request instead of the profile file, for a credential that differs per session
(a metering token) and must not be stored on the host:

```toml
# agents/metered.toml
base = "shell"
secret_env = ["METER_TOKEN"]
```

The profile owns the names and the request supplies the values, so a remote
caller cannot choose which variable the agent process gets. Every declared name
is required on every launch of the profile: a launch without all of them fails
with `secret_env_missing`, so the agent never falls back to credentials it finds
on the host. A slot is checked when the profile loads and a bad one makes it
`invalid_profile` (the message names the key, never a value): a portable
upper-case environment name, at most 16 of them, none twice, none starting with
`POHUNEK_`, `LD_` or `DYLD_`, none on the service-manager denylist, none of
`TERM`, `TMPDIR`, `PATH`, `HOME`, `USER`, `LOGNAME`, `SHELL` or `LANG`, and none
that is also a key of the profile's `[env]`. When a request is matched, a slot
equal to the runtime's own `[config_home]` variable or one of its `[launch_env]`
names cannot be filled (`secret_env_not_declared`). Values are 1 to 16384 bytes
without NUL, at most 16 entries.

The values travel in the request and reach the agent once, in the worker's
private `Initialize` message; the daemon does not persist them. They appear in
no `session.list`, `session.inspect`, event, notification, metadata, journal,
log or error text, and the typed parameter prints only an entry count. Because
nothing is kept, `session.resume` of a session whose profile
declares slots fail with `secret_env_missing`, and so does a relay-origin launch
of such a profile. A slot name is a code-execution decision of the profile owner: declaring an interpreter hook such as `NODE_OPTIONS`, `BASH_ENV` or `GIT_SSH_COMMAND` lets every caller that may start the profile run code. `"secret_env": null` is refused with `secret_env_invalid`; omit the field instead. The agent process holds the values in its environment for its
lifetime, like a profile `[env]` value: same-user readers of
`/proc/<pid>/environ` and the agent's own children see them.

### Transcripts

A runtime may declare where below its config home the agent writes JSON Lines
conversation transcripts and which compiled parser reads them; the external
observer watches that tree of every config home the host launches the runtime
with:

```toml
[transcripts]
parser = "jsonl-head-v1"
dir = "sessions"
```

`parser` is a closed set compiled into core (`muse-session-v1` and
`cline-session-v1` have sections below; `jsonl-head-v1`: the first session
id, transcript path and absolute working directory in the first 32 records or
64 KiB, skipping a line that is not JSON or not UTF-8, with `session_id` before `sessionId`, `conversation_id` and
`conversationId`). `dir` follows the `[config_home]` `default` rule (relative,
plain components, no `.` or `..`, no empty segment, bounded). The table requires
`[config_home]`; an unknown parser, an unsafe `dir`, a missing or unknown key,
or a missing `[config_home]` is `descriptor_invalid`. The official Codex
package declares `sessions` and the official Claude Code package declares
`projects`; a runtime without the
table contributes no transcript root. With the runtime feature
`transcripts-head-paths-v1` (listed in `requires`), `jsonl-head-v1` also takes
`id_path` and `cwd_path`, each a list of one to three plain object keys
(`A-Za-z0-9_`, at most 32 bytes each), and reads the native session id and the
absolute working directory at those paths of the file's first line only; a
top-level key of any record wins, and the official Codex package declares
`["payload", "id"]` and `["payload", "cwd"]`. A longer, empty or unsafe path, a
non-list value or another parser is `descriptor_invalid`; a path without the
feature is `runtime_feature_unsupported`. Trees of two different runtimes that are
the same directory or nested in each other are attributed to neither; the
daemon logs the warning `external.transcript_roots.ambiguous` with code
`transcripts_ambiguous_owner`.

#### Transcripts outside the config home

A runtime that keeps its session logs outside the config home names the root
itself (runtime feature `transcripts-data-root-v1`, listed in `requires`):

```toml
requires = ["transcripts-data-root-v1"]

[transcripts]
parser = "muse-session-v1"
root_env = "XDG_DATA_HOME"
root_home = ".local/share"
dir = "muse/sessions"
max_depth = 4
```

`root_env` and `root_home` come together and follow the `env` and `default`
rules of `[config_home]` and its resolution (the variable of a host profile's
`[env]` over the daemon's base environment, else the default below `HOME`; a
relative value is `agent_config_dir_invalid`); with them the table needs no
`[config_home]`. `max_depth` (1 to 6) is the number of directory levels below
`dir` the observer lists and watches. A date-sharded tree is never walked below its session
directories. `muse-session-v1` reads only a log at
`YYYY/MM/DD/<uuid>/session.jsonl` below `dir`, framed (`children[].record_json`)
or bare, within the first 32 lines (64 KiB): the first
`runtime.session.metadata` record gives the session id (`stream.id`, equal to
the `<uuid>` directory name) and the absolute working directory
(`payload.record.workspace_root`). Logs nested below a session and logs at
other depths are not sessions. A pass visits the highest directory names first,
so the newest sessions are indexed when a tree outgrows the per-pass entry
bound. On Linux the watcher keeps a live watch on every date directory and on
the newest 1024 session directories of each dated root (newest first; a new
one evicts the watch registered longest ago), and the periodic pass reaches the older sessions, so a large store
never takes the backend-wide watch budget from other runtimes. On both backends (inotify on
Linux, the recursive FSEvents watch on macOS) a change event the backend reports for a session log
indexes it, wherever the pass stopped. These keys are refused without the feature
(`runtime_feature_unsupported`), and a `root_env` or `root_home` without its
partner, an unsafe path or a `max_depth` out of range is `descriptor_invalid`.

A hook runtime whose conversation is `<reference>/<file_name>` below a
date-sharded tree declares `dir_name = "{reference}"` in
`[native_reference.existence]` (same feature) next to `check = "file"`,
`root_env`/`root_home`, `dir`, a plain `file_name` and `max_depth`, the number
of levels the scan descends below `dir`; the named directory is an entry of
the directory reached after that many levels (`dir/YYYY/MM/DD` for 3). It is accepted only
with `strategy = "hook"` and an id-kind reference and without `name_match`,
`store_env`, `store_max_depth` or `relocating_*`. Recovery returns
`agent_native_reference_missing` when no regular `<reference>/<file_name>`
exists there; no symlink is followed. The declaration is not stored with a
session, so the stored shape of an assigned reference is unchanged.

#### Cline session manifests

With the runtime feature `transcripts-cline-session-v1` (listed in `requires`) a
descriptor names `parser = "cline-session-v1"` and a `dir` below `[config_home]`
(`data/sessions` for Cline); the parser adds no key. It reads only a file at
`<id>/<id>.json` below `dir`: one JSON object of at most 64 KiB whose
`session_id` equals the `<id>` directory name and holds no `__` (a subagent id),
and whose `cwd`, when absolute, is the working directory. `*.messages.json` files
are never opened; a larger, malformed or non-object manifest is not a session. A
pass visits the highest directory names first, which is age order for the ids
Cline generates (`<13-digit millisecond time>_<5 characters>`), so the newest
sessions are indexed when a store outgrows the per-pass entry bound. An agent
outside any Pohunek session is attributed through it; a shell session reports its
own active agent, and the rescan skips the processes the session owns. A profile that sets only
`CLINE_DATA_DIR` moves the store out of reach of `[config_home]` and is not
followed, and the `project.candidates` history source lists no Cline session. The
parser id without the feature is `runtime_feature_unsupported`; with
`id_path` or `cwd_path` it is `descriptor_invalid`.

### Hook schemas

A runtime that reports lifecycle hooks (identity, release, notification,
subagent) declares an integration in its descriptor. The package names only
the compiled handler and the hook schema its reports follow; it never carries
schema contents:

```toml
[integration]
handler = "codex-hook-v1"
hook_schema = "identity-subagent-v1"
```

Both keys are required. The schemas are a closed set compiled into core:
`identity-v1` (identity report and release, notification) and
`identity-subagent-v1` (the same plus subagent start, stop and snapshot). Installing or
parsing a descriptor refuses an unknown schema id, an unknown handler id, and a
handler/schema pair the handler does not drive (`descriptor_invalid`). A
runtime without `[integration]`, such as Pi, has no schema, so its sessions
admit no hook report. The official Codex and Claude Code packages use
`identity-subagent-v1`, `hermes` uses `identity-v1`, and the shell, which can
host Codex and Claude Code in the foreground, uses `identity-subagent-v1`.

A schema declares the provider ids that may report, the admitted actions, the
native-reference kinds (`id`, `path`), the process-ancestry matcher, the
launch-process rule, whether a nested provider may become the active identity, the optional subagent claim
fields (`parent_id`, `agent_type`, and the `outcome` of a stop), and the
subagent sequence rule (a record's phase is the phase implied by the
highest-sequence claim admitted for its id: a start newer than a terminal
record reopens it, a stop newer than a running record ends it, a newer start
for a running record or a newer stop for a terminal one changes no phase but
advances the record's journaled sequence, except a newer stop of a provider that
reports every completed turn (`codex` in `identity-subagent-v1`), which records
one more completed turn of a terminal record with a new revision and the stop's
time as its update and finish time, and a claim not newer than that
sequence is ignored; the journaled sequence is capped at the worker's own
`CLOCK_MONOTONIC` reading when the claim arrives, so a far-future claim cannot
make the subagent's later genuine claims stale, while comparisons use the
claim's own sequence), the subagent providers whose stop is
admitted only after a recorded start (`claude` and `muse` in
`identity-subagent-v1`), and the providers whose every stop is a completed turn
(`codex`). Both lists are keyed by the reporting provider, so they also cover a
Claude or Codex in a shell session's foreground. A schema that admits subagent
operations must declare the sequence rule; one without it admits no subagent
record on either side. The worker applies the declared matcher, launch-process
rule, field set and sequence rule when a hook reports, and the daemon applies
the matcher to the
imported identities, the provider set, the field set and the outcomes (a
failed or cancelled subagent needs the `outcome` field) to the imported
subagents, and the nested-provider rule to identities and releases. The
sequence order itself is checked by the worker only, because the inspect
snapshot carries no claim sequence for subagents. The worker orders identity
claims and releases per reported process (its pid and kernel start identity):
a claim or release must be newer than every claim and release the worker
accepted for that same process, and reports naming different processes are
never compared, so a report naming one process, even at `u64::MAX`, cannot
make a report naming another process stale. A hook reaches the worker as a
descendant of the agent it reports, so under `NamedForProvider` a descendant's
report naming an ancestor is that ancestor's report and is ordered with it;
under `FrozenRootEntrypoint` and `RootInProcess` only the root itself may name
the root. This
binding is not an authentication boundary: every process in the agent's PTY
subtree runs as the owner, so under `NamedForProvider` any process the launch
process starts can file the launch process's report, and on the worker path
only the root rules bind the root's report to the
root's own kernel peer (see the trust boundary in the
[architecture](architecture.md)). Across
processes the latest accepted claim, in arrival order at the worker, is the
active identity, and the worker's imported active claim carries that process's
own sequence, which can be lower than the previous import's. The launch
process's native reference is ordered only by reports naming the launch
process. A release answered `ok: false` because its process is not the active
identity still orders that process's later-delivered claims. The worker
remembers the sequence of every live reporting process and never evicts one:
the mark of a process that exited (including one its parent has not reaped
yet), or whose pid now names another start identity, is pruned when room is
needed, and the PTY root and the launch process are always kept. When live
reporting processes besides those two fill the worker's bound (16), a report
from a further process is refused (`ok: false`, logged as
`worker.identity.rejected` with reason `identity_reporters_exhausted`) until
one of them exits. Before the launch identity exists, a launch agent's report
with a native reference is verified as a launch claim even then, and is kept
only when it establishes the launch identity, which pins its process; when the
verification is deferred, only its pending launch claim is kept, so the retry
can still establish it. The sequence contract of a worker
claim is therefore a value strictly increasing across every hook event that
reports the same process. Every hook event runs its own short-lived
interpreter, so the shipped Codex and Claude hooks read the host's system-wide
monotonic clock in nanoseconds (`CLOCK_MONOTONIC`) with Python's
`time.clock_gettime_ns(time.CLOCK_MONOTONIC)` rather than
`time.monotonic_ns()`, which is defined only within one process (Apple's
Python 3.9 on macOS counts it from interpreter start). The Hermes reporter
stamps its claims in its long-lived plugin process from `time.monotonic_ns()`,
kept strictly increasing by a counter. The launch-process rule decides which process may
set the launch identity, and the worker alone applies it; the daemon holds an
imported launch identity to the core ancestry matcher. `identity-subagent-v1`
uses `NamedForProvider` (the earliest process at or below the PTY root whose
executable is named for the provider or is a native-installer release image
`<provider>/versions/<release>`, or its declared hook-helper child), which
is also the core default for a session without a schema, never reached because
such a session admits no hook report. `identity-v1` uses `FrozenRootEntrypoint`:
only the PTY root, reporting in process, whose report's kernel peer must be the
root's PID and start time, so a report naming the root from any other process,
a descendant included, is refused; and only while its command line, executable
and entrypoint files match what the worker froze before spawning it, which the
worker rechecks for every later native reference of the root. `identity-prompt-v1`
uses `RootInProcess`: also the PTY root alone, reporting in process, whose
report's kernel peer must be the root's PID and start time, and only while the
root still has the PID and start identity the worker started, which the worker
rechecks for every later native reference. It pins no image or command line, so
a root that replaces its own program in place keeps the launch identity. The public
`session.report_native_id` fallback applies the same rule by attestation: it is refused for every report of a session on this schema (see the native-id report attestation rules below the schema section). Core keeps peer binding,
expiry, and self-target validation for every schema; a schema only chooses
which of the other rules applies and with which finite enumeration. The daemon
sends the
resolved schema id to the worker in `Initialize.hook_schema` (an additive
optional field of the private worker protocol), the worker journals it as
`hook_schema` and returns it in its inspect snapshot, and the daemon validates
the imported identity, release, and subagent state with it. A schema the
worker journaled always outranks the one the session's pinned runtime resolves
to. A worker that predates the field journals none; the daemon then validates
its state with the schema its session's pinned runtime resolves to (for a
package whose descriptor predates `hook_schema`, the schema its handler drives
when exactly one does). A report from an asset set newer than a session's
schema (a subagent hook reaching a session on `identity-v1`) is refused, and
the reports of an older asset set stay admitted by a newer schema.

The schema is also enforced on the public socket, the fallback the managed
hooks use when the worker refuses a report. `session.report_agent`,
`session.release_agent` and `session.report_native_id` answer `recorded: false`
/ `released: false` for a session whose runtime has no schema, whose schema
does not admit the action, or whose provider is not admitted, and
`notification.create` answers `hook_not_admitted` for a create that
names a session and a hooked provider (`shell`, `codex`, `claude`, `hermes`, `muse`, `cline`) on
such a session. The provider is judged by the name the record would be stored
and ranked under (control characters dropped, whitespace collapsed), and a
create whose raw provider only normalizes to a hooked provider (for example
`" codex"`) is refused with `hook_not_admitted` whatever the session's schema.
`notification.create` also answers `hook_not_admitted` for such a hooked
provider when the daemon holds no session with the reported id and no launch
in flight reserves it, so such a report is never stored as a provider-ranked
record for an id that cannot be checked against a hook schema (a report during
a session's launch is judged by the schema its worker enforces, like one for a
held session); the refusal is final even with `retryable_admission`. A create from any
other producer for an unknown session id is stored, and the three identity
reports keep ignoring an unknown session. A session's own runtime is always an
admitted provider for identity reports. A `notification.create` whose
`provider` is the held session's own runtime, spelled verbatim, is judged by
that runtime's hook schema like a listed provider's: when admitted it is a hook
claim stored with `hook_admitted: true`, and when it is not admitted it is
stored unmarked and ranked as a user/external source instead of being refused
(the ranking paragraph that defines `hook_admitted` lists the cases). For a
session without a served launch pin the create waits up to
`worker_connect_deadline` for a reconnecting worker, as the next paragraph
describes.

**Retryable admission.** A session without a served launch pin is admitted by
the schema its live worker journaled, and the public socket waits for that
worker up to `worker_connect_deadline` (10 s by default) before it refuses. The
managed reporters give the daemon socket only 0.5 s, so they would have left
long before the refusal. `notification.create`, `session.report_agent`,
`session.release_agent` and `session.report_native_id` therefore accept an
optional `retryable_admission: true`. With it, and only when the sole reason is
that the worker could not report its schema, the daemon waits just
`hook_admission_wait` (250 ms) and answers the daemon-class error
`hook_schema_unavailable` (recovery: the session's worker is reconnecting;
retry the report) on all four methods. A schema denial keeps today's answer
(`hook_not_admitted`, or `recorded: false` / `released: false`) even with the
field, so it stays final. Without the field nothing changes: the full wait and
the old answers. The field is additive and omitted when false. Because
`session.report_native_id` rejects unknown fields and both daemon generations
speak protocol 5, the protocol version cannot gate it: a daemon sets
`POHUNEK_HOOK_ADMISSION_RETRY=1` in the environment of every session it
launches (new and resumed), and a reporter sends the field only when
that is set, so a session launched by an older daemon never sends it. A session
launched by this daemon keeps the variable if the daemon is later downgraded,
and the older daemon then rejects its native-id reports with `bad_request`;
downgrading under live sessions is outside the supported upgrade direction.
The managed reporters retry a refusal with `hook_schema_unavailable` (the
worker route first, then the daemon, with the same identifiers) until the
deadline of `POHUNEK_HOOK_RETRY_DEADLINE_MS` after the invocation started, and
treat every other answer as final. An agent hook that retries blocks its turn
for at most that deadline, and only while the session's worker is unreachable.
No other public wire shape changes.

**Native-id report attestation.** `session.report_native_id` is attested before any session state is read. The daemon takes the kernel peer of each local Unix connection once, when it is accepted (`SO_PEERCRED` on Linux, `LOCAL_PEERCRED` with `LOCAL_PEERPID` on macOS, with the process start identity read at that moment); a remote TCP connection carries no peer. A report is admitted only when all of these hold: the peer is present; its user is the daemon's user; its process id and start identity are the ones the report names; and the peer is still that process when the report is decided, checked again immediately before the native reference is written. The report then goes through the ordinary checks, and only the session's PTY root can pass them. A report that fails the attestation, or any report for a session whose hook schema takes its launch identity only from the worker (`identity-v1`, `FrozenRootEntrypoint`, even from the root itself), returns the error `native_report_unattested` (class `runtime`), and its message names no request value. The recovery hint says to report the native reference through the worker hook socket from the launch process. A report that passes the attestation but fails a later check keeps the existing `recorded: false`. Each refusal writes one `warn` log record, `session.native_report.unattested`, with a `reason` of `no_peer`, `peer_uid`, `peer_not_root`, `peer_identity_changed` or `frozen_root_schema`; the record carries the session id and no request value. Hook processes are children of the agent, so the shipped Claude and Codex hooks' daemon fallback is refused, and the Hermes reporter's fallback is refused by the `identity-v1` rule; a native reference is recorded through the worker hook socket. No protocol version changes.

Rule for runtime packages without an integration handler: such a package gets
terminal launch and activity detection. It gets resume only when its
agent CLI accepts a caller-chosen session id and the definition declares
`strategy = "assigned"`; with `hook` or `none` it is not resumable. A package
cannot obtain a reference through `session.report_native_id`, because that
method accepts only a report from the launch process itself; an `assigned`
runtime that declares an integration also takes reported references (see
below).

`assigned` takes, in addition to a supported `[resume]` with
`reference_kind = "id"` (core can generate an id, not a path):

```toml
[native_reference]
strategy = "assigned"
launch_args = ["--session-id", "{reference}"]   # passed at launch
assigned_prefix = "ses_"                        # optional; feature-gated

[native_reference.existence]                     # required, explicit
check = "file"                                   # or "none"
root_env = "PI_CODING_AGENT_DIR"                 # config home variable
root_home = ".pi/agent"                          # used when the variable is unset
dir = "sessions"                                 # directory below the root
file_name = "_{reference}.jsonl"                 # exactly one {reference}
name_match = "ends_with"                         # or "exact"
max_depth = 1                                    # directory levels below dir
store_env = "PI_CODING_AGENT_SESSION_DIR"        # optional; names the store itself
store_max_depth = 0                              # required with store_env
relocating_args = ["--session-dir"]              # optional; refused at launch
relocating_settings = [                          # optional; refused at launch
  { base = "root", path = "settings.json", key = "sessionDir" },
  { base = "cwd", path = ".pi/settings.json", key = "sessionDir" },
]
```

- `launch_args` follows the same whole-token `{reference}` rules and bounds as
  `[resume] args`. At launch the daemon generates a fresh hyphenated UUID (never
  taken from a client or user), appends the rendered `launch_args` after the
  runtime's fixed arguments and before the initial prompt argument, and stores
  the reference in the session and its recovery binding before the agent starts.
  Resume uses the declared `[resume]` argv with that
  reference; the start flag is never repeated on resume.
- `assigned_prefix` (runtime feature `assigned-reference-prefix-v1`, listed in
  `requires`) puts a literal in front of the generated tail, for an agent that
  accepts only its own id shape: 1 to 8 bytes of `[a-z_]`. Core then generates
  `<prefix><hyphenated uuid>`, for example
  `ses_0199d0a2-7f3a-7c1e-9b02-1c2d3e4f5a6b`, and stores, passes and resumes that
  whole value, which stays one argv token. An empty prefix, one over eight bytes
  or one with a byte outside `[a-z_]` is `descriptor_invalid`, as is the key
  next to a strategy that generates nothing (`hook`, `none`); the key without
  `assigned-reference-prefix-v1` is `runtime_feature_unsupported`. A runtime
  without the key generates a bare hyphenated UUID, as before.
- `check = "none"` skips the existence check before a resume, so a conversation
  the agent dropped is relaunched as a fresh one under the same id: degraded,
  never destructive. It is the check to declare for an agent that keeps its
  conversations in a database rather than in files of their own.
- The binding records a provenance: `assigned` for a generated reference,
  `reported` for one a validated report delivered (also the value for records
  written before the field existed). An assigned reference is not identity
  evidence: it creates no ordering key and takes no part in ancestry, sequence,
  expiry or pid-identity validation, which stay mandatory for reports. Any
  write of the stored reference by a validated report labels it `reported`, so
  the provenance is never stale.
- An assigned reference goes stale when the user changes conversation inside the
  agent (for example `/clear` or an in-session resume), and it names nothing
  when the agent never wrote the conversation. Before `session.resume`
  launches anything, the declared `existence` check runs against
  the frozen declaration. `check = "none"` skips verification and relaunches
  from the reference unchecked. `check = "file"` lists directories below the
  config home (the environment variable named by `root_env`, else `root_home` below `HOME`;
  both are read from the environment the agent is launched with: the daemon's
  allowlist-filtered base environment, overridden by the session's profile
  environment, so a variable or `HOME` the agent would not see is not used), descends at most `max_depth` levels below `dir`
  (at most 4) visiting at most 50 000 entries, and matches regular files whose
  name equals (`exact`) or ends with (`ends_with`) `file_name` with the
  reference substituted. It runs no shell and expands no glob. It opens the
  root once and reads every directory through descriptors opened relative to
  their parent without following symlinks, so a symlink, or a directory swapped
  for one during the scan, is never entered and fails closed. `root_env`, `root_home`,
  `dir` and `file_name` accept only plain components (ASCII letters, digits,
  `.`, `_`, `-`), so no path, `..`, glob or `POHUNEK_*` variable is
  expressible. A missing conversation, an unset or relative root, an
  unverifiable reference or a store over the entry bound fails closed with
  `runtime/agent_native_reference_missing`; recovery never falls back to another
  runtime, to the shell or to "continue latest". The `ends_with` form matches any
  file whose name ends with the rendered text, so the template must start with
  the separator the agent writes (`_` above).
- The optional relocation keys describe how the agent can move its store, in
  the agent's own order of precedence. When the launch environment sets the
  variable named by `store_env` (an upper-case name outside `POHUNEK_*`) to a
  non-empty value, that directory is the store: the scan starts there, skips
  `root_env`/`root_home`/`dir`, and descends `store_max_depth` levels (at most
  4; required exactly when `store_env` is set). `relocating_args` lists option
  names (`-` then ASCII letters, digits and `-`) that move the store; a launch
  whose program arguments contain one, as a token or as `option=value`, is
  refused. `relocating_settings` lists JSON settings files (`base` `root` for
  the config home or `cwd` for the launch directory, `path` a relative path of
  plain components) and a top-level `key`; while the `store_env` variable is
  unset, a file whose key holds a value the agent acts on (anything but
  `null`, `false`, `0` and `""`), or a path that is not a regular file that
  parses as JSON (opened without blocking, bounded to 1 MiB, a UTF-8 byte
  order mark is skipped), refuses the launch;
  an absent file, or a `root` setting below an unresolvable config home, sets
  nothing. Both lists hold one to 8 entries. A first launch (`session.new`) of a
  runtime with native recovery runs this refusal before anything is spawned,
  and `session.resume` runs it against the session's
  arguments and working directory before the existence check; a variable that
  is set to a relative path is refused the same way. The refusal is
  `runtime/agent_native_store_relocated`. At a first launch its `recover` hint
  names the `store_env` variable when one is declared (for a relocating
  argument, which wins over the variable, it says to remove the argument). At
  resume the launch passed the same refusal, so something changed
  since (a setting or argument appeared, or the variable the launch had is
  gone after a daemon restart or an accepted profile edit), and the hint says
  to undo that change: remove the setting or argument, or restore the variable
  to the absolute path the session was launched with and accept the profile
  change. A crash of the check itself is
  `daemon/native_store_check_task_panicked`, and nothing is launched. The keys are frozen with the rest
  of the declaration, so a session launched before they were declared keeps
  searching only the declared store.
- A hook runtime may declare the existence check recovery runs on an id-kind
  reference under `[native_reference.existence]` (same shape as the `assigned`
  declaration; a path-kind hook reference cannot carry one). Before
  `session.resume` launches, the declared check runs with the
  same rules as below. The official Claude Code package declares it: its hook reference is
  checked against a regular transcript file in the `projects` tree below the
  runtime's effective declared config home. An absent or unverifiable file
  returns `runtime/agent_native_reference_missing` without a new worker
  generation; a crash of the check returns
  `daemon/native_store_check_task_panicked`, also before anything launches.
- A host profile on an `assigned` base inherits the assignment; one that
  restates `[resume]` is rejected with `invalid_profile`, and
  `resumable = false` switches recovery off (no reference is generated).
- A reported reference always supersedes an assigned one. An `assigned`
  runtime that also declares an `[integration]` handler and hook schema may
  report, and the report replaces the stored value and sets the provenance to
  `reported` in the session, its durable record and its resume binding, so a
  `/clear` or in-session resume inside the agent is followed instead of
  leaving a stale id. Two reports reach the daemon. `session.report_native_id`
  replaces the reference when it passes the caller attestation and the usual process-identity, expiry and
  sequence checks (a refused report leaves the assigned reference in place). The
  worker's launch claim replaces it even when the value is equal, which only
  confirms it, and the worker's journaled native reference replaces it: the
  worker keeps the latest reference reported by the verified launch process
  (below a wrapper process, the provider process it verified) with its hook
  sequence, independently of the active claim's lease and of a release, so a
  switch made while the daemon was down is still read when it returns. The
  reference must name the runtime itself, never a nested process, carry the
  declared reference kind and be newer than the last worker report accepted for
  the runtime generation. The worker verifies the reporting peer once it has
  read the report, before it waits for session state, so a reporter that
  exits after the read keeps its report unless it is itself the named process
  and has been reaped by then; a reporter that exits (or, on macOS, closes its
  connection) or is replaced before the read is refused. Because the peer check comes first, a
  report whose connecting peer is outside the named process's subtree is
  logged as `peer_outside_subject` even when its runtime generation also does
  not match; a peer inside the subtree still gets the generation verdict
  (`runtime_mismatch`). The wire answer is the same generic refusal either way. The shipped reporters nevertheless
  wait for the answer on the connection they sent the report on, up to the
  announced retry deadline, because the worker is slow to answer and the
  socket timeout must not turn a queued report into a lost one; they never
  resend. The journaled reference is trusted by its generation binding (the record's own worker instance and the verified launch process), never by whether that process or its wrapper is still alive; an exit, an explicit stop and a lost worker read the generation's final snapshot before they commit. A public report is ordered against the worker's journaled claim at acceptance: the daemon inspects the worker first, and the observed claim is older than the report whether or not it was imported yet (a worker that cannot be inspected makes the report retryable). A worker that crashed or is unreachable still hands over the reference of its own generation's journal when the session is classified, stopped or reconciled. A report of the launch process that arrives while the
  worker is still verifying it is kept and promoted with the claim, and a
  session whose runtime ended while the daemon was down imports the journaled
  reference too, when it belongs to the record's own worker instance and the
  verified launch process. A worker that journals no such reference is read
  through its launch and active claims instead, for as long as the active
  claim's lease lasts. Every replacement carries an ordering key, and a
  recovered session keeps the key of the reference it recovers. Sequences are compared only within one transport and one runtime generation
  (worker claims and the public reports of the shipped hook reporters are
  stamped from different clocks), so a public report is never stale because of a worker claim or the
  other way round, and a recovered or restarted generation starts fresh: its
  first launch claim supersedes the reference it was relaunched with. A report
  older than the stored one of its own transport, an expired or overlong
  claim, or a claim from another runtime never replaces a reference, and
  an assigned value never replaces a reported one: relaunches, daemon restarts
  and rebinding start from the stored reported reference. Resume then
  launches with the reported reference. The existence check of an `assigned`
  runtime applies to its reported id as well, so a reported conversation whose
  file is gone is refused with `agent_native_reference_missing`. A `hook` runtime uses the same generation, verified launch
  process, provider, frozen kind and sequence checks for the worker's journaled
  native reference, so an in-agent conversation switch can replace its first
  immutable launch claim. A package without an integration cannot send a report, so its
  reference stays `assigned`.
- The values in the example are those of the repository's `pi` package
  (`runtime-packages/pi`), verified against a real Pi. Verify any other
  runtime's flag and on-disk layout before declaring them.

### Version probe

A runtime definition may declare a version probe in `[runtime]`:

```toml
version_probe = { parser = "semver-v1", args = ["--version"], min = "1.0.0", below = "2.0.0" }
```

`parser` names a compiled parser. `semver-v1` is data-driven: `args` (one to
four tokens) is the probe argv, and `[min, below)` is the supported release
range, so a package update can move the range without a daemon release. The
official packages declare `min` as their tested minimum (the verified release,
except Pi, which accepts from 1.0.0 and is verified on 1.4.0, with the 1.0.2 captures kept as the previous release; Claude's and Codex's `min` is the verified release) and `below` as
the next major release (codex `[0.164.0, 1.0.0)`, claude
`[2.1.309, 3.0.0)`, hermes `[0.20.0, 1.0.0)`, pi `[1.0.0, 2.0.0)`), because hosts
update the agent CLIs independently of pohunek. The
declaration is rejected unless `args` and `min` are present, `min` is below
`below` when `below` is declared, and each bound is exactly `MAJOR.MINOR.PATCH`
(for `semver-revision-line-v1`, also `MAJOR.MINOR.PATCH-R<n>[.<m>]`; for
`semver-prerelease-line-v1`, always a release, never a pre-release); `below`
alone is rejected. Omitting `below` declares an open-ended range `[min, ..)`:
every release from `min` on is supported, so a later major release is admitted
until the package is updated. An official package always declares `below`:
the next major of `min`, never the next minor, so a new upstream major is
admitted only by a reviewed package release, not by silence. A descriptor
that omits `below` lists the runtime feature `version-probe-open-range-v1`
in `requires`; without it the package is
refused with `runtime_feature_unsupported`, and a core that predates the feature
refuses the package for the same reason before it reads the probe. A release
below `min` is refused with a message that names the minimum (`reports version
0.9.9, below its runtime's supported minimum 1.0.0`) and the same `recover` hint
as a closed range. A release at or beyond `below` in the same major as
`min` is forward-compatible (#2917): the daemon launches it untested, the
inventory entry carries `version_untested: true` while `supported` stays
`false`, and the launched session carries one `runtime_version_untested`
warning naming the probed release and the declared range. Below `min`, a
different major than `min`, a pre-release of `below`, and every other probe
failure stay refused. `below` means the highest tested release, not the
highest allowed one. A runtime package can mark exact known-broken releases
in `version_probe.deny` (runtime feature `version-probe-deny-list-v1`): a
denied release is refused wherever it stands, and the refusal names the
deny list. The daemon
compiles only the data-driven `semver-v1`, `semver-line-v1`,
`semver-revision-line-v1` and `semver-prerelease-line-v1` parsers; a
descriptor that names any other parser id still parses, but its runtime reports
`supported: false` and a launch is refused with `agent_runtime_unsupported`.

`semver-line-v1` is the same data-driven parser for a runtime whose banner
wraps the release in fixed text. It additionally requires `line`, a literal
template `PREFIX{version}SUFFIX` with an optional trailing ` {annotation}`
(`{version}` exactly once; 1 to 128 printable ASCII bytes; no other braces; no
leading or trailing space; the prefix must not end in a digit or `.`, the
suffix must not start with a letter, a digit, `.`, `-` or `+` (a letter would
join the pre-release token); at least one literal character next to
`{version}`). The official runtimes read as
`codex-cli {version}` (`codex-cli 0.160.0`), `{version} (Claude Code)`
(`2.1.309 (Claude Code)`) and `Hermes Agent v{version} {annotation}`
(`Hermes Agent v0.20.0 (2026.8.3)`). The trimmed first output line (at most
256 bytes) must match the whole template; later lines are ignored. The
template is literal text, not a pattern, and is matched without backtracking.
`line` is accepted only by the three line parsers (`semver-line-v1`,
`semver-revision-line-v1` and `semver-prerelease-line-v1`) and each of them
requires it; an invalid template is rejected when the package is validated,
naming `runtime.version_probe.line`. Under `semver-line-v1` a pre-release and
build suffix (`0.160.0-rc.1`) never matches: this grammar reads a bare
`MAJOR.MINOR.PATCH`, so such a runtime is unsupported; a runtime that reports
one declares `semver-prerelease-line-v1` below.

`semver-revision-line-v1` (runtime feature `version-probe-revision-v1`, so the
descriptor lists it in `requires`) reads the same `line` templates but its
release token is `MAJOR.MINOR.PATCH-R<n>` or `MAJOR.MINOR.PATCH-R<n>.<m>`
(canonical digits, at most 64 bytes in all, and `n` and `m` below 2^32). The revision is a number, not a
pre-release: the order is `(MAJOR, MINOR, PATCH, n, m)` with an absent part as
0, so `1.4.13` equals `1.4.13-R0` and `1.4.13-R2` precedes `1.4.13-R2.1`, and
`min` and `below` accept both forms (`min = "1.4.13"` supports `1.4.13-R2`;
`1.4.12-R9` is below it). It requires `line` like `semver-line-v1`. The
existing parsers stay strict, and `AgentRuntime.version` stays an opaque string
that reports the release as printed (`"1.4.13-R2"`), read by `host.inspect` and
the launch gate through the same grammar.

`semver-prerelease-line-v1` (runtime feature `version-probe-prerelease-v1`, so
the descriptor lists it in `requires`) reads the same `line` templates with a
release token of `MAJOR.MINOR.PATCH` optionally followed by a semver
`-<prerelease>` suffix: dot-separated identifiers of ASCII alphanumerics and
`-`, none empty, a numeric one without a leading zero
(`codex-cli 0.171.0-alpha.13.2`). It requires `line` like `semver-line-v1`.
The suffix orders by ordinary semver precedence, so a pre-release sorts before
the release it leads to and the range keeps its meaning: `min` and `below` are
releases, `0.164.0-alpha.1` is below `min = "0.164.0"`, `0.171.0-alpha.13.2`
lies inside `[0.164.0, 1.0.0)`, and `1.0.0-alpha.1` is outside it. Excluding the
whole pre-release line of `below` is a deliberate range rule, not an accident
of pre-release precedence: `below` is the first unsupported release, so a
pre-release is compared with it by the release it leads to, and every
pre-release that leads to `below` is unsupported like `below` itself. The range
is never widened for a pre-release of an older release.
A pre-release refused only because it precedes `min` is refused with a message
that names the suffix and the release it leads to (`reports version
0.164.0-alpha.1, a pre-release of 0.164.0 that sorts below its runtime's
supported minimum 0.164.0`) whose `recover` hint says the release itself is
supported; every other refusal keeps the `agent_runtime_unsupported` messages
above. Build metadata (`+...`) never matches, and the `min_runtime` floor of a
profile option choice stays a release or a revision.

Before `session.new` and `session.resume`, and for the `host.inspect` runtime inventory
(`version`, `supported`), the daemon resolves the program once, runs it with the
declared argv, and parses the trimmed first line of its standard output as one
release (ASCII digits only, no leading zeros, no build suffix; a semver
pre-release suffix only under `semver-prerelease-line-v1`; bare for
`semver-v1`, inside the `line` template for the line parsers).
Standard error is discarded. The probe runs with a cleared environment, a
private `HOME`, XDG and temporary directories and a private working directory,
a 2 second deadline and a 4 KiB output cap. The only values forwarded from
outside are the launch `PATH` and the runtime's `[launch_env]` pairs (`launch-env-v1`), so an
interpreter script such as `#!/usr/bin/env node` resolves the interpreter from
the same `PATH` that the default agent environment allowlist forwards to the
launched agent (an allowlist without `PATH` leaves the agent without one), and a
program whose version command is slow unless a launch flag is set sees that flag
during the probe. Nothing else is forwarded: the probe never sees the user's
home, config home or settings, and the deadline is the daemon's, not a package
field. The launched path is the lexical path the trusted resolver returned,
so `argv[0]` keeps the configured name; a symlink is never resolved away
before launch or probe. When that path is a version-manager shim (a symlink
whose target is the `mise` manager under another name), the daemon first asks
the manager which installed executable the shim would run (`mise which
<name>`, with the owner's location variables, `MISE_OFFLINE=1` and
`MISE_AUTO_INSTALL=0`, starting in `/` under its own
deadline), then probes that executable in the private sandbox; the
launch still execs the shim link, and the inventory `path` is the launched
link path. The lookup starts in `/`, whose only ancestor is itself, so it
reads the owner's global/system selection: no project directory above the
lookup changes which installed tool mise names. A program that does not resolve to an executable refuses the launch with
`agent_binary_missing` before any probe runs. Every other refusal is
`agent_runtime_unsupported`, and the launched path is the one validated.
Its message tells the cases apart without echoing probe output: a
release outside the range names the parsed release and the declared
`[min, below)` (`reports version 1.0.0, outside its runtime's supported range
[0.164.0, 1.0.0)`); output that exits successfully but does not match the
grammar says the output does not match the runtime's declared format; a
version-manager shim with no installed release says the version manager that
provides the selected agent executable has no installed release of it, with a
`recover` hint to run the agent once in a login shell (the version check never
installs or updates a tool); a
failing probe, or a parser id this daemon does not compile in, keeps the
generic message. A probe that runs to its deadline without exiting is
also `agent_runtime_unsupported`, with its own message (`the selected agent
executable's version check did not finish within 2 seconds`) and a `recover`
hint that says the version command must finish offline in the cleared
environment and suggests a launcher whose version command answers without the
network. The first three carry a `recover` hint. A probe cut short by the
shortened budget of `pohunek doctor` or an upgrade preflight is not this case:
it reports that the budget was exhausted. `pohunek
doctor` reports the release, unparseable-output, deadline and no-installed-release cases in the
profile and optional-runtime checks.

The `host.inspect` inventory reads its probes through a daemon-wide cache. A
cache entry is keyed by the lexical probed path (the link itself, never the
canonical target) or, for a version-manager shim, the manager-named
executable, plus file identity
(device, inode, size, modification and change time), the probe arguments and
the `PATH` the probe sees, and stores the raw output or the failure; the
supported range and the output grammar are applied on every read. A link
probed under its own path therefore never shares its target's entry. The
`mise which` lookup behind a shim is uncached: every inventory runs it again.
An inventory
runs each distinct probe once, in parallel, and concurrent inventories share
that run. A program replaced, relinked or touched has a new identity and is
probed again at once; an unchanged program is probed again only after
`inventory.probe_cache_ttl_ms` (a failed probe after
`inventory.probe_failure_ttl_ms`), so an interpreter or dependency upgraded
under an unchanged script is noticed after at most that lifetime. The probe
spawns without `pre_exec`, so its cost does not grow with the daemon's memory;
its output is read from a pipe and a probe that writes more than the 4 KiB cap
is ended as failed. Launch-time validation (`session.new`, `session.resume`) never reads the cache.

### `SessionInfo`

Important fields:

- `id`: stable session id.
- `external`: optional bool. `false` means a normal pohunek-owned PTY session;
  `true` means an opt-in observed external agent. External sessions are
  read-only: attach, input, resize, stop, remove, rename, metadata updates, and
  resume return `runtime/session_external_read_only`.
- `capabilities`: required `SessionCapabilities` object with `resume` and
  `fork` booleans. `resume` is frozen for the logical session and derives from
  the frozen native-session launch spec (reference kind, resume argv); `fork` is
  always `false`. Clients must use these flags
  instead of inferring provider behavior from `agent` or `agent_base`. Records
  that predate the field load both flags as `false`. `session list` and
  `session inspect` report a flag as `false`, even though the frozen value is
  `true`, when the session's recovery resolution refuses it at the time of the
  request: the runtime it was launched from is not served, its package fails
  verification, or the serving runtime cannot honor the frozen launch spec.
  Refusals that depend on the session's current state (a live runtime) or on
  checks of one request (a changed profile, the native reference) come only
  from the operation itself. Host profiles declare the
  spec in `[resume]` (`reference_kind`, `args`); see the
  agent-profiles concept page. The capability object itself is unchanged in
  this release: it stays strict, and the refusal reasons ride in
  `capability_refusals`.
- `capability_refusals`: optional `{resume?: string}` object on
  `session list` and `session inspect` responses, present only when the daemon
  cleared a frozen `true` capability. Each value is the error code
  `session.resume` returns for that recovery resolution (for example
  `runtime_served_by_package`, `runtime_builtin_removed`,
  `runtime_not_installed`, `runtime_incompatible` or `agent_not_resumable`), derived from the same recovery resolution that
  clears the flag, so for a refusal of that resolution the listing and the
  operation name the same reason. A frozen
  `false` capability carries no reason. Stored records, events and other
  results never carry the field. The object is open: clients ignore operations
  they do not know. Human
  `session list` output adds a `refused <id>: resume=<code>` line,
  and `session inspect` a `capability_refusals` row.
- `name`: optional owner-set display name; absent means the session is shown by
  its id. Set at `session.new` and changed via `session.rename`.
- `agent`: profile name.
- `agent_display_name`: optional display label from the session's profile
  `display_name` key, read live on `session list` and `session inspect`; absent
  means the session is shown by its agent name. A session whose profile is
  missing, unresolvable or unlabelled carries no label.
- `agent_options`: optional map of option id to choice id: the choice each
  option of the session's profile launched with, defaults included. Absent for
  a bare runtime and a profile without options. It is persisted on the session
  record and the resume binding (store schema 20), so `session.new`,
  `session.list`, `session.inspect` and events report the same map. A resume
  records the choices its profile resolution took: the recorded ones, and the
  default of an option the record lacks (an option added to the profile since,
  which a relaunch the owner accepted with `accept_profile_change` resolves).
  The map therefore always matches the frozen profile revision. Such a
  relaunch applies the added choice's env but keeps the frozen arguments, so
  that choice's arguments take effect only in a fresh session.
- `initial_input`: optional `{state, reason?}` object, present only on a
  session created with initial `input`. `pending` means the create kept the
  session while the agent was `blocked` and the daemon still holds the prompt
  (nothing written to the PTY yet); `delivered` means the deferred prompt was
  written exactly once after the session published `input_ready` and its
  activity no longer read `blocked`; `dropped` means it will
  never be delivered, with `reason` one of `daemon_restart` (the daemon
  restarted while the prompt was deferred; the text is never persisted, so it
  is gone), `session_stopped`, `session_exited` or `delivery_failed` (the
  write failed on a still-running session). Session events carry the field
  too. A daemon that predates the
  field omits it. Human `session show` prints it as an `initial_input` row.
- `recovery_note`: optional state of the crash-recovery note of the last
  `session.resume`, or of the note of a move (see "The note of a move"),, present only on the response of that call, on
  `session.list`, on `session.inspect` and on session events, and only while the
  resumed runtime is live. `pending` means the resume answered and the delivery
  is still running; `prefilled` and `submitted` say how the note reached the
  agent's prompt, `blocked` that an approval dialog outranked it, `not_ready`
  that no editable prompt appeared within the grace, `refused` that the note was
  unsafe to type, `disabled` that the note is off, `template_invalid` that the
  configured template names an unknown variable (the answer of the resume
  carries it at once, because no delivery is started for such a template) and
  `failed` that the write failed. A value a newer daemon defines reads as `unknown` on the Rust client.
  The state is never stored: a session record on disk has no `recovery_note`,
  and after a daemon restart the field is empty until the next resume settles
  one. See [Host-wide loss recovery](#host-wide-loss-recovery).
- `skip_repo_hooks`: `true` when the session was started with
  `skip_repo_hooks` and runs none of the in-repo hook layer for any of its
  lifecycle hooks, and none of git's own hooks (the hooks directory and the
  hooks the configuration names, `hook.<name>.command`) and no fsmonitor hook:
  the daemon's git commands for the session run with
  `core.hooksPath=/dev/null` and `core.fsmonitor=false` and with every
  configured hook and filter driver turned off (and its `session.diff` with
  `--no-textconv`), and the agent (on every launch) and the host-global hook
  scripts get the two settings and the off settings of the configured hooks
  they see as more `GIT_CONFIG_COUNT` pairs behind the pairs their
  environment already sets; their own git still applies filter drivers. Absent
  (false) otherwise. Set at creation and never changed, it is
  persisted (store schema 21), so a resume and a daemon restart keep it, and
  `session.new`, `session.list`, `session.inspect` and events report it. A
  daemon that predates schema 21 refuses such a store at startup instead of
  reading the session without the switch. A
  session started later in the same checkout (a child, an in-place session)
  does not inherit it; a client passes `skip_repo_hooks` to each such session.
- `sandbox`: optional `SessionSandbox` object, present on `session.list`, `session.inspect` and session events for a session that runs in a sandbox. It carries `provider`, `kind`, `network`, `attestation`, `image` (the SHA-256 of the root image the session was created with), `base_commit`, `branch`, `fully_exported`, and the optional `result` of the last complete export. Resuming a sandboxed session keeps its original network policy recorded at creation rather than re-applying updated `[sandbox]` `network`, `names`, or `ports` settings from `service.toml` (start a new session to apply a new policy). The optional `login` names the stored login the session may use to reach its model provider (absent when the session names none); the session reads it at start and at every resume, and a login the owner removed or replaced is refused with `sandbox_login_not_enabled` or `sandbox_login_refused` (see `session.new`). The inspect response alone also carries `login_use` `{requests, refused}`: the counters of the session's login proxy, `requests` the requests it forwarded and `refused` the requests it refused or cut, counted from the session's start, with neither side ever carrying a byte of the credential. `login_use` is absent on list rows, stored records and events, and absent from an inspect of a session without a login.
- `agent_base`: the `RuntimeRef` of the runtime backing the session, for
  example `shell`, `codex`, `claude`, or `hermes`; a historical label outside
  the runtime-id grammar remains presentation-only.
- `active_agent`: optional runtime agent profile currently active inside the
  session. Present for nested agents reported through hooks or inferred from
  process facts.
- `active_agent_base`: optional `RuntimeRef` of the runtime backing
  `active_agent`.
- `active_agent_pid`: optional process id backing `active_agent`. When present,
  the daemon validates it with kernel process-start identity and auto-releases
  the active agent if that exact process exits. Foreground reconciliation uses
  the terminal PGID as the primary selection hint; structured daemon diagnostics
  report the selected `focus_pid` and `foreground_pgid` when either changes.
- `active_agent_session_id` / `active_agent_session_path`: optional native
  metadata for the active nested agent. These fields are display/runtime
  metadata only and do not make the parent session resumable as that nested
  agent.
- `subagents`: provider-managed child agents observed through current Claude
  and Codex lifecycle hooks. Each item contains `id`, optional `parent_id`,
  `provider`, optional `agent_type`, `lifecycle`, optional coarse `activity`, a
  decimal-string `revision`, worker timestamps, and optional terminal time.
  Multiple children may run concurrently. The bounded recent history survives
  daemon/client reconnects; running children become `lost` when the owning PTY
  runtime ends. A terminal child returns to `running` with a new `revision` when
  its provider starts it again (a resumed or self-woken Claude background
  agent): `finished_at_ms` is cleared, `started_at_ms` keeps the first run's
  time, and `updated_at_ms` marks the reopen. A Codex child that completes
  another turn (a follow-up or a resumed turn, each ending in a stop) stays
  `completed` with a new `revision`, and `updated_at_ms` and `finished_at_ms`
  mark that turn. A delayed claim older than the
  latest one the worker admitted for a child never changes that child. A
  Claude `SubagentStop` without a
  recorded start (the prompt-suggestion helper Claude runs after every main
  turn) produces no item; a Codex one records a completed child. At the end of
  every Claude main-agent turn the rows of that Claude process are reconciled
  against Claude's own list of running background tasks. The list only settles
  rows it proves ended: a running row missing from this list whose newest
  listing by the same process falls within its run and is older than this
  list becomes `completed`, and any other missing running row becomes
  `completed` only when the list holds no task that can host an unlisted
  agent and the same process's newest list is older than this one and newer
  than the row (Claude builds a list before the hook reads its clock, so only
  an earlier list proves the agent had started). A list older than that
  newest evidence, delivered out of order, settles nothing from it. A listed row is left unchanged, whether running or terminal; a
  self-woken agent reopens through its own start. A completed row keeps its own
  claim sequence, so a resume start ordered before the list still reopens it,
  and a row with a newer claim than the list is never touched. A reconciled row
  has the same shape as any other; the reason is only in the worker log. A row
  whose Claude process never ends another main turn stays `running` until its
  own stop or the end of the runtime (`lost`). No prompt, result, transcript path,
  or raw hook payload is exposed. Subagent rows carry lifecycle fields only; the
  sanitized task label and shell program name appear in `background` instead.
- `background`: optional latest snapshot of the agent's background tasks, or
  absent or `null` when no snapshot is held: no agent has reported one, or the
  snapshot was cleared because the runtime ended, the reporting Claude process
  exited or released its session (except for `/clear`), it started or resumed a
  session, or another agent process started one. It holds a decimal-string
  `revision`, `observed_at_ms` (the worker's observation time, from which clients
  render the snapshot age), and `items`. Each item has `id`, `kind`, `status`,
  optional `agent_type` (subagent items), optional `label` (control and format
  characters removed, whitespace collapsed, bounded), optional `program` (shell
  items: the program name only, never its arguments or the full command line),
  `first_seen_ms`, and `last_seen_ms`. `kind` is one of `subagent`, `workflow`,
  `shell`, `monitor`, `mcp_task`, `teammate`, `dream`, `auto_mode_scan`,
  `memory_import`, `cloud_session`, or `other`; `other` carries the provider's
  task type in `provider_kind`. `status` is `running`, `pending`, or `other`.
  `first_seen_ms` is pohunek's first observation, not a start time: the task
  started at or before that instant. A subagent item shares its `id` with the
  matching `subagents` row, which stays the authority for subagent lifecycle.
  The snapshot is replaced wholesale on every change.
- `cwd`: current host-local working directory. It starts as the launch
  directory and can change while the session runs when procwatch observes the
  focus process in a new directory or the PTY emits an OSC 7 cwd hint.
- `cwd_source`: optional source of the current `cwd`: `launch`, `procwatch`, or
  `osc7`. `procwatch` is authoritative; `osc7` is an immediate hint that the
  next procwatch tick can overwrite if the focus process disagrees.
  A value a newer daemon defines reads as `unknown` on the Rust client and the
  CLI, as do the other display values below (`state_source`, `activity`, a
  subagent's `lifecycle` and `activity`); a background item's `kind` and
  `status` read as `other`. The daemon never emits `unknown`, rejects it in
  params and in its store, and the hidden variant is not in the TypeScript
  types.
- `pid`: root process id, or the observed external agent process id.
- `runtime`: optional durable runtime object. It is absent for observed external
  sessions and peers predating worker-backed sessions. `runtime_generation` is
  a canonical unsigned decimal JSON string, not a JSON number. `runtime.state` is
  `starting`, `live`, `reconnecting`, `terminal`, `lost`, `conflict`, or
  `incompatible`. A state a newer daemon defines reads as `unknown` on the Rust
  client and the CLI: the session may still own a live PTY, so `service uninstall`
  counts it as live (with `--stop-sessions` it waits until the stop timeout) and
  `session stop` and `session rm` refuse it locally with
  `session_runtime_state_unknown` before sending a request. The daemon never
  emits `unknown`, and its session store stays strict. `worker_id` identifies the
  PTY owner and `worker_instance_id`
  identifies the PTY generation. `started_at`, `last_connected_at`, `loss_reason`
  and `exit` are optional. `exit` (`RuntimeExit`) says how the service manager
  saw the worker end and is present only on a `lost` runtime whose failed
  worker job the daemon read before retiring it: `cause` is an open string
  (`oom_kill`, `signal`, `exit_code`, `core_dump`, `timeout`, `watchdog`,
  `resources`, `other`; a client treats any other value as unknown), `signal`
  and `code` are the optional signal number or exit code of the worker process
  (for `oom_kill` they describe how the worker process died, usually the stop
  signal, and the cause comes from the manager's verdict alone). For an
  `oom_kill`, `oom_killer` names the memory killer when the manager's kill
  counters evidence exactly one (`kernel` or `systemd_oomd`; `jetsam` is
  reserved for macOS; an open string, absent otherwise, because a
  `systemd-oomd` kill also ends the unit with the `oom_kill` result).
  `memory_peak_bytes` is the highest memory use of the worker's unit in bytes
  and `ended_at` is when its main process ended (RFC 3339); both are absent when
  the manager does not report them (systemd before 255 reports no peak, before
  259 no kill counters). `exit` is absent
  after a host restart, for a macOS worker that ended while the daemon was not
  watching it (the daemon records launchd workers through a kernel exit watch
  armed when the runtime becomes live), for a worker started directly by the
  daemon, when the manager held no failed
  job, and when the read failed; it is kept while the runtime stays `lost` and
  cleared when the runtime becomes anything else (a stop the user requested
  ends the runtime `terminal`, without an exit). It is diagnostic: it does not
  change `state` or the proof of the loss, and an unproven loss records it too.
  A 0.35 client ignores it.
  `loss_cause` (optional, an open string) says why a `lost` runtime has no
  manager verdict: `user_manager_lost` (the journal named the user service
  manager that held the worker, and that process is gone within the same
  boot; the manager took its cgroup tree with it, so this loss ends the session
  `failed` even when the marker sweep was blocked only by processes with unreadable
  markers) or
  `host_restarted` (the host booted again after the worker started).
  It is set only while `exit` is absent, kept while the runtime stays `lost`,
  cleared with `exit`, and absent when the journal proves neither (a worker
  that was not a unit of a user manager, an older worker, or an unreadable
  manager identity). Daemon
  reconnection preserves both identities;
  explicit native recovery changes them. A `lost` runtime whose end the daemon
  observed (the worker's job ended and was retired, a host restart, or an
  answering worker whose child process is gone) belongs to a `failed` session with no `activity`
  and no `exit_code`; a `lost` runtime without that proof leaves the session's
  `state` as it was and has no `activity` (always the case for
  `runtime_lost_cleanup_unconfirmed`, whose processes may survive). A
  `conflict` runtime also reports `generation_recorded`: `true` when its
  record names the worker generation (the supervised job) that `session.stop`
  and `session.remove` prove, `false` when the record names no generation
  (partial, malformed, or foreign records), absent on a peer that predates the
  field (treated as recorded). It leaks no service identity, only whether the
  generation is there to prove against. Operations that need a running
  session (`session.input`, `session.resize`, attach) answer a lost runtime
  with `session_runtime_lost` and its recovery hint, whatever the session
  `state`. N-1 (0.35) clients read `failed` with `lost` as an ended session
  that cannot be stopped; `session.resume` keys on the runtime and still
  recovers it.
  `loss_detected_at` (optional, RFC 3339 UTC) is when the daemon committed the
  loss, and `loss_group` (optional, an opaque `lg-` ULID id) names the incident
  it belongs to. Both are set only while `state` is `lost`, and are cleared when
  the runtime leaves `lost` (a reconnection or an explicit resume). The first
  classification of a loss owns its stamp, so a runtime that stays lost keeps
  both. The losses of one daemon-start reconcile pass share one group. A live
  loss joins the open group while it is detected within
  `[recovery] loss_group_window_ms` (default 120000 ms) of that group's latest
  member, and otherwise opens a new group. A loss recorded before
  these fields existed has neither and is listed as `ungrouped`. Both fields
  are additive (no protocol bump), carried by `session.list`,
  `session.inspect` and `session_runtime_lost`.
- `cols`, `rows`: current PTY size. External sessions have no PTY and report
  `0x0`.
- `state`: `starting`, `running`, `stopped`, `done`, or `failed`. `failed`
  also presents a runtime that was lost with an observed end (see `runtime`).
- `state_source`: `osc_title`, `osc_progress`, `screen`, `process`, or
  `report`. `osc_progress` is an OSC status report of the program: an OSC 9;4
  progress report or an OSC 7501 program-status record. A plain OSC 9
  notification text is not progress.
- `activity`: optional `working`, `blocked`, or `idle`. `idle` means the agent shows its
  prompt and is ready for input; a startup or confirmation dialog (folder trust,
  login, permission) reads `blocked`. A turn that ended on a provider error keeps
  the closest existing activity: the program is at its prompt, so `idle`, and the
  failure is the `agent_error` condition below. Readiness for a first input is a separate
  per-runtime signal, the `[input] ready` gate of the runtime package, which
  `session.new` with `input` waits for when the input is written to the terminal
  (not passed as a prompt argument); `state = running` alone says neither.
- `blocked_kind`: optional `permission`, `question`, `auth` or `unspecified`
  (additive). Present only while `activity` is `blocked` and the program's
  OSC 7501 status record reported the wait: it is the kind of the latest
  `agent_state` event, so a client that reads a snapshot (`session.list`,
  `session.inspect`, a session event, a reconnect reseed) sees what a blocked
  agent waits for without replaying events. `unspecified` is a `blocked`
  record that names no kind. A dialog only the screen or the title saw and a
  hook report carry no kind. The daemon derives it from the live detector and
  never stores it: a session record on disk has no `blocked_kind`, and after a
  daemon restart the field is empty until the detector restates the record. A
  client that predates the field ignores it; a kind a newer daemon defines
  reads as `unknown` on the Rust client.
- `agent_error`: optional `{class, at_ms}` (additive), present from the moment a
  provider error ended the session's last turn until the next turn: the closed
  reason class of the failure and the millisecond Unix timestamp at which the
  program reported it. A status record the program restates with the same class
  keeps that first time (so the age of the condition does not reset), and a
  record whose class comes back after another recorded state cleared the
  condition reports its own. A dialog only the screen sees (one the program does
  not report as `blocked`) hides the condition while it is visible and the
  retained record returns with its original time when it closes, because no new
  record arrived in between. The failure is reported by the program itself (Pi
  reports `state=error` on OSC 7501 with the error's first line) or by an
  admitted provider hook (Claude Code's `StopFailure` carries a typed `error`,
  which the hook maps to the same classes: `rate_limit` to `rate_limit`,
  `overloaded` to `overloaded`, `authentication_failed` and `billing_error` to
  `credential`, and every other value to `other`; a payload with no `error`
  field names no class and leaves only the turn signal). A hook report applies
  only to a turn the daemon still holds: a report that names no live turn sets
  no condition and leaves its turn signal alone. `activity` stays the
  closest existing state, `idle`, because the program is at its prompt. `class` is one of
  `credential` (a rejected, expired or missing credential: HTTP 401/403 and the
  provider's auth error names), `rate_limit` (HTTP 429, a quota or usage limit),
  `overloaded` (HTTP 502/503/504/529, an unavailable or overloaded upstream) or
  `other`; it is a closed set, never the provider's message, a status line or key
  material. The condition clears on the next turn: a `working` edge drops it and
  a completed turn after it never keeps a stale error; a restated `working` of
  the same turn is not an edge and does not clear it. The daemon keeps it in
  memory only and never stores it, so a session record on disk has no
  `agent_error` and after a daemon restart the field is empty until the program
  or hook reports it again. A client that predates the field
  ignores it; a class a newer daemon defines reads as `unknown` on the Rust
  client. `SessionInfo::condition()` reports a live session carrying it as
  `error` instead of `running`, so a list, a board or a tray sees the failed turn
  without reading the screen. Pi and Claude Code are the adapters that report it
  in this release; Codex reports only `Stop`, so a failed turn of it is still
  read from its activity or its screen.
- `activity_epoch` / `activity_revision`: optional activity cursor, set only on
  `session.list` and `session.inspect` responses and only once activity was
  recorded: the daemon epoch scoping the revision, plus the newest recorded
  activity revision taken with the returned snapshot. A buffered `agent_state`
  event naming the snapshot's runtime (`worker_instance_id` and
  `runtime_generation`) and the same epoch whose `revision` is not greater is
  older than the snapshot; an event of another epoch or runtime cannot be
  ordered against it. The Rust
  `SessionInfo::activity_cursor()` returns the pair and
  `SessionInfo::agent_state_is_stale()` orders one buffered event against the
  snapshot. Events and stored records never carry the cursor, and a peer that
  predates the fields decodes without them.
- `native_session_id` / `native_session_path`: optional agent resume binding.
  These belong to the verified launch agent and follow its accepted conversation
  switches; nested active-agent reports cannot replace them.
  Hermes resumes only when this valid reference exists, as
  `hermes chat --resume <reference>`; it never infers an ambient Hermes
  session.
- `native_last_activity_at`: optional RFC3339 timestamp of the selected
  conversation's verified regular transcript file modification (the check the
  session's runtime descriptor declares, currently the official Claude Code
  package).
  `session.inspect`
  and `session.list` derive it on read without following symlinks. It is absent
  when no native file is verified and never falls back to `updated_at`.
  Human `session.inspect` labels target presence `native_binding`; the
  authoritative recovery decision is made by `session.resume`.
  Human `session.list` shows the target and timestamp in a `recovery` detail
  line for every session with a native binding, using `<unknown>` when no file
  activity is verified.
- `project_id`, `project_label`, `repo`, `branch`, `worktree_path`: optional git
  and project context for the current `cwd`. A cwd change re-resolves this
  context. When a session leaves every known active worktree, `worktree_path` is
  cleared; `repo` and `branch` remain populated when git detection still finds a
  repository at the new cwd.
- `warnings`: non-fatal warnings, each `{kind, message, detail?}`. The Rust
  client of this build drops a warning whose `kind` it does not know, so a
  newer daemon can add kinds without breaking its decode; earlier Rust clients
  reject an unknown kind. A daemon of this build that loads a store record
  written by a newer daemon drops such a warning too and keeps the session;
  when it later rewrites that session's record, the dropped warning is not
  kept, so a later upgrade does not show it again. `kind` is
  `fetch`, `base_branch_fallback`, `setup_script` or `hook` for worktree setup,
  and `branch_ahead_of_remote` for a `branch_source: "remote"` session whose
  local branch is ahead of `origin` (`detail` is `local=<commit> remote=<commit>`),
  and `runtime_version_untested` for a launch on a forward-compatible release
  newer than the declared range (#2917; `message` names the probed release and
  the declared `[min, below)` range).
  `sandbox_starts_at_root` marks a session that had to be sandboxed and started at
  the root of its checkout instead of the directory the request named.
  `sandbox_tool_left_out` names a tool folder of the host, or a part of one, that is not inside a sandboxed session; `uncommitted_outside` marks a sandboxed session of a repository with
  uncommitted, untracked or ignored files: its checkout starts from the base
  commit, so those files stay outside the sandbox. Its message names the top
  level of the ignored ones.
  `session.list` (not the stored record) adds a `hook`-kind warning to a
  session launched from a package digest that a recorded catalog revoked; its
  `detail` is `package_revoked digest=<digest>`. The session keeps running and stays controllable, but cannot be
  resumed or relaunched from the digest.
  `base_branch_fallback` marks a requested base branch that was not used
  because the session's `branch` already existed locally at another commit and
  was checked out as it is, with `detail` naming both commits. A requested base
  is never replaced by the repository's default branch: a base that is not local
  and cannot be fetched fails the create with `invalid_base_branch` (it does not
  exist) or `base_branch_fetch_failed` (the fetch from `origin` failed; the
  message names git's failure). Worktree operations in one repository wait for
  each other for up to the git command timeout; finding the lock (a
  `git rev-parse --git-common-dir`) and the git command that follows each have
  their own timeout, so one operation can take up to about three times that
  bound (a fetch also runs a few unlocked git steps, each with its own
  timeout); a wait that runs out is reported the same way, with the text
  "waiting for another worktree operation on the same repository" in the `fetch`
  warning's `detail` or in the `base_branch_fetch_failed` message; the ordering
  covers one daemon only. `kind` is `native_recovery` for a session whose stored
  native recovery record could not be completed after an upgrade: it cannot
  resume, `message` says to start a new session and resume the native
  conversation, and `detail` carries the stored native reference. `hook` also
  marks a launch (new or resume) whose agent's installed Claude or Codex
  hook assets differ from the ones the
  daemon embeds (an older version marker or changed content): `message` names the
  `pohunek integration install --agent <agent>` command (with `--profile` for a
  host profile's home) and `detail` carries the status warnings; the session
  still starts, and an agent whose hooks are not installed carries no such
  warning. For a failing `pre-create` or `post-create` lifecycle hook, the
  `session.new` result's `detail` ends with `; stderr tail:` and the last
  `hooks.stderr_tail_bytes` bytes (`service.toml`, default 4096, `0` disables)
  of the hook's stderr: lossy UTF-8 with terminal escape sequences and control
  characters other than line feed and tab removed, prefixed by
  `[N earlier bytes omitted]` when cut. Only that result carries the tail;
  `session.list`, `session.inspect` and the logs keep the detail without it. Hook
  authors must not print secrets to stderr.
- `output_force_closed`: optional boolean, omitted unless `true`. A terminal
  session (`stopped`, `done` or `failed`) whose PTY output was force-closed
  carries `true`: a process outside the session's process group kept the
  terminal open past the stop deadline, or past the drain window after the
  root exited on its own, so output written after the close is not retained,
  while the exit is exact. The runtime ends this way only after the worker
  swept the runtime's marked processes, as described for `session.stop`. 
- `custody`: optional object, absent for a session this host has owned since
  it was created: `state` (`owner`, `fenced`, `releasing`, `away`,
  `superseded`, `conflict`), `epoch` (ownership epoch; of two hosts that report
  one session id the higher wins), and the optional `peer` (`host_id`,
  `overlay`, `peer_id`, `label`), `move_step`, `since`, `reason`,
  `newer_work_on_peer` (the other host holds work newer than what this copy
  was started from) and `situation`. `situation` is one value for what there is
  to tell a person, absent when the session is simply here:
  `awaiting_approval` (the session asked to move and the owner has not
  approved it), `moves_after_turn`, `moving`, `awaiting_target`, `moved_away`,
  `newer_work_here`, `newer_work_on_peer`, `two_hosts`; a client reads a value
  it does not know as `unknown`. Only `owner` may
  be resumed or given input. Under `fenced` and `releasing` the daemon answers
  `session_moving`, under `away`, `superseded` and `conflict` `session_moved`,
  to resume, input, attach, `session.adopt` and `session.remove_tree`; input
  of an attached terminal is dropped. `session.remove` is refused under
  `fenced` and `releasing` and otherwise deletes this host's files only; newer
  work only this copy holds needs `lose_newer_work` (see `session.remove`).
  Retention does not prune a session whose state is neither `owner` nor
  `away`. Changes are published as `session.updated`.
- `preparation`: optional object, present while the answering host has sent
  captures of the session ahead of a move: `peer` (the host, as in `custody`),
  the optional `prepared_at` (when the state that host holds was captured) and
  the optional `paused` (`limit`: a limit of one of the hosts is reached; else
  the code of what keeps the content from moving, such as `detached_head`, or `filter_not_configured` when the other host lacks a git filter of the\n  worktree; the
  next turn tries again) and `credential_files` (untracked files of the held
  state whose name is that of a credential). Changes are published as
  `session.updated`.
- `metadata`: owner-controlled strings; must not contain secrets. The daemon
  treats every key opaquely; clients own the convention. One such
  client-defined convention is the `link.*` key family (`link.provider`,
  `link.kind`, `link.id`, `link.url`, `link.branch`) written by external clients
  (such as the native GUI) and the launch scripts to tie a session to a work item — no protocol surface
  is dedicated to it. A second reserved convention is `pohunek.attention.children` with the single value `isolate`:
  set on a parent session (at `session.new`, or later with `session.set_metadata`),
  it withholds the attention of every descendant below that parent (nearest flagged ancestor wins; default is roll-up).
  Only `isolate` is accepted (`bad_request` otherwise); clearing the key restores roll-up. See `attention_isolated_by` above.
- `spawned_by`: optional `{session_id, daemon_id}`, omitted when absent. When a
  `session.new` request carries the request origin pair
  (`POHUNEK_SESSION_ID` and `POHUNEK_DAEMON_ID`), the daemon records that pair
  on the new session. The CLI and the Rust client send the inherited pair
  unless the Rust client selects `OriginSource::Omitted`; the TypeScript SDK
  sends it only when `ConnectOptions.origin` is set and never reads the
  variables itself. It is not a request parameter: the daemon copies it from the request
  envelope, and a `spawned_by` key in the params is ignored like any unknown
  param key. The record is
  immutable, survives a daemon restart, a resume and a native recovery. A request without an origin
  records nothing. `daemon_id` names the daemon instance that launched the
  spawner's runtime: a worker keeps its launch daemon id across daemon restarts,
  so it can be an earlier instance on this host or another host. It is stored
  and reported as received; the pair is a reference and is never resolved
  against the sessions of this daemon. The link is host-recorded attribution, not a security
  boundary: a process of the same user can omit the origin variables, and then no
  spawner is recorded.
- `attention_isolated_by`: optional session id, list-only. A `session.list` row carries it when the nearest ancestor that flags `pohunek.attention.children` with `isolate` sits above the session (the flag is set on the parent, never on the session itself; a missing or broken parent chain and a session with no flagged ancestor report no value). While isolated, the session gets no inbox record from the coordinator for its own blocked or approval attention, so no parent row, `Needs you` indicator, tray count or owner notification names the descendant; its turn signals are still recorded and `wait_turn` keeps working. The withhold applies to debounced attention only: an immediate (non-debounced) `notification.create` naming the session without an attention or turn dedupe key is an explicit message, not attention, and is still recorded; and records committed before the flag was set stay as they are (setting the flag never retroactively resolves them). The default (no flag on any ancestor) rolls everything up. `session inspect` never carries the field.
- `created_at`, `updated_at`: RFC3339 timestamps.
- `ended_at`: optional RFC3339 timestamp of the moment the session entered `stopped`, `done` or `failed`. The daemon sets it once at that transition; record updates, metadata edits and daemon restarts leave it alone, and a session that is running again has none. Retention ages a finished session from it. A record written before store schema 19 carries its last update as `ended_at`.
- `exit_code`: optional process exit code.

`RuntimeRef` wire values (`agent_base`, `active_agent_base`, the subagent
`provider`, the inventory `agent_base`, the integration `agent` and the
notification `agent_kind`) are forward-compatible for presentation. An unknown
string round-trips through Rust and TypeScript clients as a neutral value.
Agent-targeted mutation and resume resolve the value through the daemon's
runtime registry: a value outside the runtime-id grammar is rejected with
`runtime/agent_kind_unsupported`, and a grammar-valid id that no enabled runtime
resolves is rejected with `runtime/runtime_not_installed`. A session's
`active_agent_base` of another runtime than the session's own (an agent a shell
session hosts in its foreground) is only checked against the grammar: mutations
act on the session's own runtime, so a shell session stays interactive while
the hosted agent's package is missing or uninstalled. Unknown values never
silently become a supported launch or resume runtime. A session or
recovery record whose runtime is not installed is kept inert: it stays listed
with its stored recovery binding, refuses resume, input and every other
mutation with `runtime_not_installed` (or `agent_kind_unsupported` for a
historical label), and resumes again once the runtime is installed. The
exception is a session launched from the built-in runtime of an official alias
this daemon does not compile in (the built-in Codex, Claude Code or Hermes of
an earlier release): it is refused with `runtime/runtime_builtin_removed` while
no package serves the alias. The official package then adopts the session and
resume runs through it when the recovery contract is honored; otherwise
they are refused with `runtime/runtime_served_by_package`.
`session.stop` and `session.remove` (also
`session.remove_accepting_unconfirmed`) are the exceptions: they only release
what the session owns and need no runtime definition, so the owner can end the
session's worker and delete the session while its runtime is missing. Removal
keeps its supervision rules (a worker not proven gone refuses), and an external
session stays refused with `session_external_read_only`. The
binding records the runtime identity (`LaunchBinding`) the session was
launched with; a binding written without one may only resume through a
built-in runtime. A session launched from an installed runtime package pins the
package archive digest and resumes only from exactly that digest, verified
again; installed content that is missing, modified or contradicts the pin is
rejected with `runtime/runtime_incompatible` and never replaced by another
package or a built-in.

A launch resolves its agent through a launch source. The owner-local source
accepts a host profile name or an installed runtime id. A relay-selected launch
(connected by the `HostShare` work of #82; no relay caller exists yet) resolves
only a locally approved host profile by name and approved revision. It cannot
name a runtime id, package, program or argv: a bare runtime id is rejected with
`runtime/agent_profile_not_found`, and a profile whose file, detection
manifest, base-runtime launch binding or effective program and arguments
changed after approval is rejected with `runtime/agent_profile_revision_stale`.
A revision is a keyed MAC (host-local secret), 64 lowercase hex digits, so it
reveals nothing about profile `[env]` values. A malformed revision is
`runtime/agent_profile_revision_invalid`; an unreadable host key is
`runtime/agent_profile_revision_unavailable` (no unkeyed fallback).

Frozen profile revision. A session launched from a host profile freezes the
profile's keyed revision (the same MAC a relay approval uses) into its resume
binding when it is created, so the binding names which profile the session ran
under without storing its `[env]`. `session.resume` resolves
the profile once and use that single resolution for the version probe, the
native-reference check, the launch and the relaunched session's snapshot. They
relaunch only while the profile's current revision equals the frozen one:

| Frozen revision | Current resolution | Outcome |
|---|---|---|
| present, equal | profile | relaunch under the resolved profile |
| present, different | profile | `agent_profile_changed` |
| present | no profile, or the bare runtime | `agent_profile_missing` |
| absent (legacy binding) | profile | `agent_profile_changed` |
| absent | profile that does not resolve | `agent_profile_missing` |
| absent | bare runtime | relaunch without profile env |

The owner's decision `accept_profile_change` relaunches under the current
profile's env and detection manifest and freezes its revision, so a following
resume without the decision succeeds. The launch shape frozen at creation
(program, arguments, native resume spec, input rules, runtime pin) is not
re-derived from the edited profile. A missing profile is refused even with the
decision, because there is no current profile to relaunch under. The decision is
accepted on the local control socket only (`agent_profile_change_local_only`
otherwise); the control socket does not distinguish the operator from an agent
running inside a session on the same host. `plugin profile migrate` and
`package.bind_profile` rewrite the profile text. An adopted built-in session keeps
its frozen revision over the migration pin (the `package` and `digest` keys), so
it resumes without the decision; any other rewrite of the text needs the decision
once for the existing sessions of that profile. The optional `profile_revision` field of a
resume binding (store schema 3 and later; the current store schema is 27) is
absent for sessions without a profile and for bindings written by schema 2.

For a profile that declares `[options]`, the revision covers the launch the
session ran rather than the whole file: the text without its labels and its
`[options]` table, followed by the ids, args, env and `min_runtime` of the
choices the session selected (`SessionInfo.agent_options`, recorded on the
resume binding). Resume resolves the profile with exactly those choices. A
relabelled option or choice, a changed default, an added choice and an edit to
a choice the session did not select therefore keep the revision; an edit to a
selected choice changes it (`agent_profile_changed`). Under the decision the
relaunch keeps the frozen arguments and takes the env of the choice as the
profile now declares it. An option added since the session launched changes the
revision too; under the decision the relaunch records its default in
`agent_options` and applies that choice's env, not its arguments (the frozen
arguments stay until a fresh session), so a later change of that default
resumes without a decision. A recorded choice the profile no longer declares is
refused with `agent_option_choice_missing`, also with the decision: no other
choice stands in for it, and the owner starts a new session instead. The
`[options]` text is re-rendered before it is digested, so a layout or comment
edit elsewhere in such a profile can change its revision as well; a profile
without an `options` key is digested exactly as before.

A host profile over a package-served base carries the top-level keys
`package` (package id) and `digest` (`sha256:` plus 64 hex characters), both or
neither; a profile over a built-in base carries neither. The profile resolves
from exactly that digest, so `package.select` and an update of the package do
not change what it launches and do not change its revision, while a migration
that changes the digest does. A package-served base without the keys is
`runtime/invalid_profile` with the migration command
`pohunek plugin profile migrate <name>` in its message. A fresh launch through
a pinned profile still requires its package to be enabled and verified
(`runtime/runtime_not_installed` or `runtime/runtime_incompatible`); a session
already pinned to the digest resumes. A digest pinned by a host profile counts
as referenced for `package.uninstall`, `package.list` and `package.doctor`, and
`host.inspect` reports a pinned profile `available: false` while its package is
disabled, uninstalled or fails verification.

Agent runtime identities use two Rust types over the same string namespace.
The fields listed above (`agent_base`, `active_agent_base`, the subagent
`provider`, the inventory `agent_base`, the integration `agent` and the
notification `agent_kind`) are `RuntimeRef` values, so their TypeScript type is
the `RuntimeRef` string alias and their wire form is a bare string; the daemon
validates them against the registry before a mutation.
`RuntimeId` is always valid: lowercase ASCII alphanumerics plus `.`, `_` and
`-`, 1 to 64 bytes, no leading `.` or `-`, no `..`; deserialization rejects
anything else. `RuntimeRef` is lenient: any string deserializes, a
grammar-valid value is an `Id` and every other value is a historical label,
displayable but rejected with `runtime/agent_kind_unsupported` (a fixed message
that never echoes the label). The wire form is a bare string, so a reference
round-trips to the same kind. `Id` does not mean launchable: installation is
decided by the daemon registry at resolve time, and a valid `RuntimeId` that no
enabled runtime resolves is rejected with `runtime/runtime_not_installed`.
`PackageId`, `PackageVersion`, `PackageDigest` and `DescriptorDigest`
(`sha256:` plus 64 lowercase hex characters) identify where a runtime
definition came from. `PackageIdentity` pairs a package id with its version.
`LaunchBinding` pairs a `RuntimeId` with a `provenance`: `builtin` carries an
optional `package` identity (id and version together or not at all) and a
descriptor digest that covers only structural launch fields and is not a
package digest, `package` carries a `package` identity and a package digest.
All are TypeScript strings except `PackageIdentity`, `LaunchBinding` and
`BindingProvenance`.

### Session Observation

Observation is available only for Pohunek-managed terminals. It does not attach,
take input ownership, or change terminal dimensions. `runtime_generation`, all
output offsets, terminal watermarks, background revisions, process-start
identities, and report sequences are canonical unsigned decimal strings. They remain exact beyond
JavaScript's safe-integer range and reject signs, whitespace, overflow, and
redundant leading zeroes.

`session.screen` accepts:

```json
{"session_id":"s-42"}
```

A successful result has this exact shape (the optional `title`, `progress`,
`screen_model` and `format_version` members may be omitted):

```json
{
  "session_id": "s-42",
  "worker_id": "worker-1",
  "worker_instance_id": "runtime-1",
  "runtime_generation": "3",
  "watermark": "7",
  "dimensions": {"cols": 80, "rows": 24},
  "cursor": {"row": 1, "col": 4, "visible": true},
  "alternate_screen": false,
  "title": "terminal",
  "visible_lines": ["pohunek"]
}
```

Two further optional members name the snapshot's provenance: `screen_model`
(`"vt100"` or `"libghostty"`) is the screen model that rendered the snapshot,
and `format_version` (a number, currently `1`) is the wire format version of
the snapshot payload. A daemon or worker that predates them omits both, and
their absence reads as `"vt100"` / `1`, so an older client simply ignores the
extra keys. The default screen model is `libghostty`; the vt100 product is the
`--no-default-features` fallback build and reports `"vt100"` here.

Visible lines are plain UTF-8 terminal cells with control sequences removed.
They cover the active screen only: scrolled-off history is never included, so a
long scrollback cannot push the result past the row and column bounds below.
The protocol ceiling for the serialized result is
`MAX_SESSION_SCREEN_RESPONSE_BYTES` (1,048,418 bytes), derived from the 1 MiB control-line cap
with response-envelope headroom. The daemon additionally defaults to at most
200 rows and 500 columns. Oversize results return the payload-free
`runtime/session_output_limit_exceeded` error.

The optional `links` array lists the URLs a client may offer, for example a
dev-server address to open or forward. It is omitted when the screen has no
link, and a daemon that does not report links omits it too: check
`session_screen_links_supported` in `host.inspect` to tell the two apart. The
flag describes the daemon: a session still running on a worker that predates
links also returns no `links` until it is restarted.

```json
"links": [
  {"url": "http://localhost:5173/", "source": "text", "row": 2, "col": 14},
  {"url": "https://example.test/docs", "source": "osc8", "row": 5, "col": 0}
]
```

Each entry has the `url`, the `source` and the zero-based `row` and `col` of the
link's first cell, in reading order. The links are data only: neither the daemon
nor the CLI opens or resolves a URL because it was reported, and a URL is never
logged.

- `text` links are `http://` and `https://` URLs matched in the visible text
  (the scheme case-insensitively, not as the tail of a longer word). A URL ends
  at whitespace or one of `<>"` backtick and `\`, and trailing sentence
  punctuation (`.,;:!?'` and unbalanced closing brackets) is not part of it.
  A URL wrapped at the right margin is one link; a hard line break ends it.
  Other schemes are not matched, so a plain-text match can be a false positive
  (for example a URL inside prose) and a URL a program breaks across lines
  itself is not joined.
- `osc8` links are OSC 8 hyperlinks (`ESC ] 8 ; params ; URI ST`, any scheme).
  The `row` and `col` are where the anchor's text starts. The anchor is kept
  while its text is still in the cells where it was printed and is dropped after a
  scroll, clear, overwrite, resize or screen-buffer switch in either direction
  (nothing is restored when the buffer is switched back), because the terminal
  model keeps no per-cell hyperlink state; a link a client needs after such a
  change is not reported until the program prints it again. A sequence without
  the second `;`, with a URI that is not UTF-8 or that contains a control or
  Unicode format character (bidi overrides, zero-width characters), or that
  opens no visible text, is ignored. A format character also ends a `text` URL.
  An OSC 8 link and a text match at the same cell are reported once, as `osc8`.
- A URL longer than the cap is omitted whole, never truncated. The daemon
  reports at most 64 links of at most 2,048 URL bytes each by default
  (the `observation_screen_links` and `observation_screen_link_bytes` defaults
  of `SessionRegistryConfig`; they have no `service.toml` key; the hard bounds
  are 256 links and 4,096 bytes). The first links in reading order win, and
  links that would not fit `observation_screen_bytes` are dropped before the
  screen would fail. A screen is scanned for at most 1,024 `http://` or
  `https://` occurrences, including bare ones that yield no link, so a screen
  full of fragments does not report the links after them.
- Only `session.screen` asks for links; `session.read` and `session.wait` do
  not compute them.
- When the terminal model cannot read the screen for the links, or a read
  failed while an OSC 8 hyperlink was recorded, `session.screen` fails instead
  of returning a list that lacks links (the daemon answers
  `session_terminal_unavailable`, the same code as for a stopped session). A
  failed hyperlink record keeps failing until the next resize or screen-buffer
  switch rebuilds it. The libghostty model is the only one whose reads can
  fail.

A reported URL is untrusted program output and `osc8` accepts any scheme (for
example `file:` or `javascript:`). A client must allowlist the schemes it is
willing to open before opening a link.

`session.detection` accepts the same single-session parameter shape:

```json
{"session_id":"s-42"}
```

It asks the live detector task to render its active manifest regions on demand;
previews are not copied for every PTY output chunk. The result lists every
region kind supported by this engine, then only the regions required by the
active manifest in manifest order:

```json
{
  "session_id": "s-42",
  "supported_regions": [
    "osc_title",
    "osc_progress",
    "whole_recent",
    "bottom_lines",
    "bottom_non_empty_lines",
    "top_non_empty_lines",
    "last_non_empty_above_prompt_box",
    "after_last_prompt_marker",
    "prompt_box_body",
    "after_last_horizontal_rule"
  ],
  "previews": [
    {
      "kind": "top_non_empty_lines",
      "region": "top_non_empty_lines(8)",
      "text": "Do you trust the contents of this directory?"
    }
  ]
}
```

The result also carries an optional `explain` section (since 0.47.0, additive
on protocol 5; a daemon that predates it sends none, and the request has no new
parameter) that says why the detector holds its activity:

```json
"explain": {
  "activity": "idle",
  "manifest": {"origin": "package", "digest": "sha256:<64 hex digits>", "rule_count": 6},
  "outcome": "rule_suppressed",
  "winner": {"rule_id": "viewer", "priority": 990, "region": "bottom_lines(11)",
             "state": "working",
             "flags": {"visible_blocker": false, "overrides_program_status": false,
                       "below_authority": false, "skip_state_update": true}},
  "suppression": {"reason": "skip_state_update", "rule_id": "viewer"},
  "pending": {"activity": "blocked", "source": "screen", "confirmations": 1,
              "required_confirmations": 3, "first_seen_age_ms": 120,
              "startup_grace_remaining_ms": 0},
  "rules": [{"rule_id": "viewer", "priority": 990, "region": "bottom_lines(11)", "outcome": "won"}]
}
```

`manifest` names the active manifest: `origin` is `package`, `profile_override`
or `builtin`, `digest` is the SHA-256 of the manifest source and `rule_count`
the rules it declares; it is absent without a manifest. `outcome` is
`rule_matched` (the winner's state is the screen reading), `rule_suppressed`
(a rule won but did not decide the state; `suppression.reason` is
`skip_state_update` for a viewer overlay or `program_status_record` when a held
OSC 7501 record decided instead), `no_rule_matched` (the byte fallback decides;
`status.state_source` names the evidence in use), `no_manifest` or
`detection_disabled` (a manifest with no rules and no process matchers).
`winner` carries the rule's priority, canonical region, state and its
`flags` (booleans `visible_blocker`, `overrides_program_status`,
`below_authority`, `skip_state_update`). `pending` is the debounced candidate that has not
published yet. `rules` lists every rule in manifest order with its outcome:
`won`, `outranked`, `no_match`, `region_absent`, `composer_fact_unknown`,
`needs_held_record` (an `overrides_program_status` rule while no record is held)
or `authority_open` (a `below_authority` rule while the gate is open). The
section holds rule ids, regions, numbers and enums only; terminal text stays in
`previews`. A rule id is cut at 256 bytes, so a manifest of very long ids cannot
push the result past the control-line cap. A client treats an enum value it does
not know as unknown (the tolerant decode).

A manifest that fails to parse never reaches a detector: a package whose
`detect_manifest` is invalid is refused at install and load with the kind of
failure (and the line and column, for a TOML error), the doctor reports the same text for
an invalid override or embedded manifest, and neither quotes manifest text.

A manifest that declares `[program_status]` (see "Declaring program status" in
the runtime-packages guide) takes part in activity detection, but `session.detection` neither lists
`program_status` in `supported_regions` nor returns a preview for it:
`DetectionRegionKind` is a strict enum on the wire, so a client that predates
the kind would fail to decode the result. Message, title and progress texts of
a record are never stored or exposed.

Parameterized manifest syntax is `bottom_lines(N)`,
`bottom_non_empty_lines(N)`, or `top_non_empty_lines(N)`; the preview's
`region` preserves the canonical count while `kind` stays count-independent.
`top_non_empty_lines(N)` returns the first `N` non-empty visible rows.
`last_non_empty_above_prompt_box` returns the nearest non-empty row above the
second horizontal rule counted from the bottom, or an empty preview when a
complete prompt box or preceding content is absent. All screen regions use the
same visible-grid, wide-glyph, and soft-wrap semantics as activity matching.
A rule may also require that no prompt box is on screen with
`composer_absent = true` (runtime feature `detect-composer-absent-v1`, see
"Dialog rules that fail closed" in the runtime packages guide); the screen-wide
fact is not a region, so `session.detection` lists no preview for it.
A rule may also mark a viewer overlay with `skip_state_update = true` (runtime
feature `detect-skip-state-v1`, since 0.47.0, see the runtime packages guide):
it wins by priority but the detector keeps the previous state while it wins;
it cannot be combined with `visible_blocker` or `overrides_program_status`.
Unknown region names remain a typed manifest parse failure, so older engines
reject manifests that use regions they do not implement instead of silently
over-matching another surface. A preview observes every accepted detector
configuration update before it renders, so it cannot return regions from the
previous active manifest after an agent report or release succeeds. A stopped
or unavailable detector returns `session_terminal_unavailable`. If the complete
success envelope would exceed the 1 MiB control-line cap, the daemon returns the
payload-free `runtime/session_detection_response_too_large` error instead.

`session.read` accepts an optional source (`visible`, `recent`,
`recent_unwrapped`, or `detection`; default `visible`) and optional `lines`
(`1..=1000`, default `1000`). Current workers expose only the current rendered
screen and do not expose scrollback, soft-wrap metadata, or one canonical
detection text. Requests for `recent`, `recent_unwrapped`, or `detection`
therefore safely fall back to visible rows and report `source_used: "visible"`.
`alternate_screen` always reports the captured terminal's real buffer state, so
callers can recognize alternate-screen fallback without a false history claim.
Line and byte truncation both retain the newest tail.
The result carries exact runtime identity after post-snapshot verification,
canonical decimal-string `revision`, effective `lines_requested`, and
`truncated`. The daemon caps the complete JSON-serialized result at
`MAX_SESSION_READ_RESPONSE_BYTES` (1,048,418 bytes). `format: "ansi"` is
reserved for future raw capture support and currently returns
`runtime/session_read_ansi_unavailable`.

`session.output` uses an optional nested runtime identity and an exclusive
cursor. Omitting `after_offset` requests the newest retained tail. A cursor
requires its exact runtime identity, and `wait_ms` requires a cursor:

```json
{"session_id":"s-42","max_bytes":65536}
```

The initial-tail request deliberately has no runtime or offset. Persist the
returned `worker_instance_id`, `runtime_generation`, and `next_offset` before issuing a
cursor-based read:

```json
{
  "session_id": "s-42",
  "runtime": {"worker_instance_id": "runtime-1", "runtime_generation": "3"},
  "after_offset": "2",
  "max_bytes": 65536,
  "wait_ms": 5000
}
```

The result returns standard base64 and every cursor needed to continue:

```json
{
  "session_id": "s-42",
  "worker_instance_id": "runtime-1",
  "runtime_generation": "3",
  "history_start_offset": "4",
  "start_offset": "4",
  "next_offset": "6",
  "runtime_end_offset": "6",
  "data_base64": "AJ8=",
  "gap": {"start_offset": "2", "end_offset": "4"},
  "has_more": false,
  "timed_out": false
}
```

`gap` is omitted unless the requested retained history was evicted. Continue
immediately while `has_more` is true. The shared raw-data ceiling is
`MAX_SESSION_OUTPUT_BYTES` (derived from the 1 MiB line limit after base64 and
metadata headroom) is 783,240 raw bytes; the daemon may configure a lower
positive value. `max_bytes`
must be `1..=MAX_SESSION_OUTPUT_BYTES`. `wait_ms` must be `1..=8000` and is used
only when the explicit cursor is at the current end. A waiting output read uses
a dedicated SDK connection. In the shown gap result, offsets `2..4` are no
longer retained: callers must discard the old cursor and restart from a fresh
screen or newest tail, never synthesize the missing bytes.

`session.wait` requires a non-zero `timeout_ms` no greater than 8000 and at
least one predicate. Runtime-scoped terminal/output cursors require `runtime`;
`after_updated_at` is RFC 3339 and is compared as an instant with the session's
`updated_at`, so the offset and the length of the fractional seconds do not
matter. Echo `SessionInfo.updated_at` verbatim: a cursor re-rendered at a lower
precision (for example milliseconds) is earlier than the stored stamp, and the
wait returns `session_updated` at once. Present `states` and `activities`
arrays cannot be empty:

```json
{
  "session_id": "s-42",
  "runtime": {"worker_instance_id": "runtime-1", "runtime_generation": "3"},
  "after_updated_at": "2026-08-04T10:00:00Z",
  "after_terminal_watermark": "7",
  "after_output_offset": "8",
  "states": ["stopped"],
  "activities": ["blocked"],
  "timeout_ms": 8000
}
```

It returns `reason`, the current redacted `SessionInfo`, and optional current
`terminal_watermark` / `output_offset`. Reasons are `state_matched`,
`activity_matched`, `session_updated`, `terminal_changed`, `output_advanced`,
`runtime_changed`, or `timeout`. Registration follows snapshot-register-recheck
and holds no registry write lock while sleeping. Each wait uses a dedicated
connection and consumes one waiter slot; defaults are 128 concurrent waiters
globally and 8 per session. When the client closes the connection (EOF on the
read side) while a `session.wait`, a `session.output` with `wait_ms`, or a
`session.wait_turn` is in flight, the daemon cancels that read-only wait,
releases its slots, and closes the connection without a reply; closing only the write side counts as closing.
Other methods, including `session.input` with `wait`, run to completion. Every
accepted overlay (TCP) connection has TCP keepalive set from the `service.toml`
`[waits]` keys `keepalive_idle_ms`, `keepalive_interval_ms` and
`keepalive_count` (30 s, 10 s and 3 by default, Linux and macOS): a peer that
vanishes without closing the connection fails its read and releases the slot
of an in-flight wait within `idle + interval x count` (60 s by default)
instead of at the wait's deadline. Each accepted overlay connection also has
`TCP_NODELAY` set, so small daemon replies are not coalesced into
RTT-spaced bursts. The Unix socket is unchanged. The timeout
stays the release bound for a client that pipelines another request line
behind the wait: that line is answered in order after the wait's reply, and
the read side is not watched again until then.

A wake and a timeout use the same result shape; callers branch only on the
typed reason:

```json
{
  "reason": "output_advanced",
  "session": {
    "id": "s-42",
    "external": false,
    "capabilities": {"resume": false, "fork": false},
    "agent": "shell",
    "agent_base": "shell",
    "cwd": "/workspace/project",
    "cwd_source": "launch",
    "pid": 4242,
    "cols": 120,
    "rows": 40,
    "state": "running",
    "state_source": "process",
    "warnings": [],
    "metadata": {},
    "created_at": "2026-06-17T10:00:00Z",
    "updated_at": "2026-06-17T10:01:00Z"
  },
  "terminal_watermark": "8",
  "output_offset": "9"
}
```

```json
{
  "reason": "timeout",
  "session": {
    "id": "s-42",
    "external": false,
    "capabilities": {"resume": false, "fork": false},
    "agent": "shell",
    "agent_base": "shell",
    "cwd": "/workspace/project",
    "cwd_source": "launch",
    "pid": 4242,
    "cols": 120,
    "rows": 40,
    "state": "running",
    "state_source": "process",
    "warnings": [],
    "metadata": {},
    "created_at": "2026-06-17T10:00:00Z",
    "updated_at": "2026-06-17T10:01:00Z"
  },
  "terminal_watermark": "7",
  "output_offset": "8"
}
```

The timeout means that no selected predicate changed before the requested
deadline. It does not imply a healthy, idle, or terminal session.

| Result field | Type | Notes |
|---|---|---|
| `reason` | `SessionWaitReason` string | The first satisfied reason, or `timeout`. |
| `session` | `SessionInfo` | Current redacted public snapshot, including `capabilities`. |
| `terminal_watermark` | decimal string, optional | Current rendered-terminal revision when a managed terminal is available. |
| `output_offset` | decimal string, optional | Current exclusive output end when a managed terminal is available. |

Observation errors are stable and payload-free: `session_terminal_unavailable`,
`session_has_no_managed_terminal`, `session_runtime_changed`,
`session_read_ansi_unavailable`, `session_output_limit_exceeded`,
`session_wait_limit_exceeded`,
`session_waiter_limit_reached`, `worker_feature_unavailable`, and, for a bounded
wait that daemon shutdown ends, the daemon-class `daemon_shutting_down`. Restart
from a fresh screen/tail after runtime change. A worker on the immediately preceding
private protocol remains usable for existing lifecycle and attach operations,
but observation returns `worker_feature_unavailable`.

### Turn Waits

`session.wait_turn` blocks until one of the targeted sessions records a turn
event newer than a cursor, or until the timeout elapses. It is the primitive for
a manager agent that starts sessions and follows them: chain waits with the
returned cursor and branch on the reason. The CLI form is `pohunek session wait
<target>... [--until <kinds>] [--after <cursor>] [--timeout <duration>] --json`
(see `docs/cli.md`).

```json
{
  "session_ids": ["s-41", "s-42"],
  "until": ["turn_completed", "turn_error", "agent_blocked", "approval_required", "exited"],
  "after": "t1.17.1791800000000000000.d-4242-1791799000000000000-0",
  "timeout_ms": 300000
}
```

| Param | Type | Notes |
|---|---|---|
| `session_ids` | `SessionId[]` | Required, 1 to `MAX_SESSION_WAIT_TURN_TARGETS` (32), no repeats. Every target must exist when the call starts, or it fails with `session_not_found` before taking a waiter slot. |
| `until` | `SessionTurnEventKind[]` | Required, non-empty, no repeats: `turn_completed`, `turn_error`, `agent_blocked`, `approval_required`, `exited`. |
| `after` | opaque string, optional | The `cursor` of an earlier result; 1 to `MAX_SESSION_TURN_CURSOR_BYTES` (256) printable ASCII bytes. |
| `timeout_ms` | `u32`, optional | Non-zero. Omitted means the daemon default (5 minutes unless `service.toml` `[waits]` `turn_default_ms` sets another). Above the daemon ceiling (`turn_max_ms`, 30 minutes by default) the call fails with `session_wait_limit_exceeded`; it is never clamped. |

The wait is edge-triggered: it completes only with an event recorded after
`after`, or after the call started when `after` is omitted, never with the
current state. A turn event is recorded when its debounce window ends (see
"Event sources"), so a turn whose event was recorded before the call is not
returned, while a stop reported shortly before the call whose window ends
during the call is. An event recorded between two chained waits is returned by
the second one.
With several targets the oldest matching event wins and names its session. The
call sends no heartbeat frames; the result is the only response line.

```json
{
  "reason": "event",
  "event": {
    "session_id": "s-42",
    "kind": "turn_completed",
    "at": "2026-10-12T10:05:00.123456789Z"
  },
  "cursor": "t1.18.1791800700000000000.d-4242-1791799000000000000-0",
  "progress": [
    {
      "session_id": "s-41",
      "state": "running",
      "activity": "working",
      "last_output_at": "2026-10-12T10:04:59.5Z",
      "output_advanced": true,
      "turn_started_at": "2026-10-12T10:01:12Z"
    },
    {
      "session_id": "s-42",
      "state": "running",
      "activity": "idle",
      "last_output_at": "2026-10-12T10:04:58Z",
      "output_advanced": true,
      "turn_started_at": "2026-10-12T10:03:40Z"
    }
  ]
}
```

| Result field | Type | Notes |
|---|---|---|
| `reason` | `SessionWaitTurnReason` | `event`, `timeout`, `cursor_reset`, or `targets_ended`. |
| `event` | `SessionTurnEvent`, optional | Present exactly when `reason` is `event`: `session_id`, `kind`, `at` (RFC 3339 time the daemon recorded the event, after any debounce), and `notification_id` for an `agent_blocked` or `approval_required` event whose attention record the inbox holds. `turn_completed` and `turn_error` never name a record. |
| `cursor` | opaque string | Pass it as `after` to the next wait. |
| `progress` | `SessionTurnProgress[]` | One entry per target, in request order, in every result. |

Each progress entry carries `state`, `activity` (omitted when unknown),
`agent_error` (the same `{class, at_ms}` condition as `SessionInfo.agent_error`,
present from a failed turn until the next one and omitted otherwise),
`last_output_at` (the last terminal output this daemon observed, omitted when
none), `output_advanced` (output arrived after the cursor was issued, or after
the call started without a cursor), and `turn_started_at` (the last transition
into `working` this daemon observed, omitted when none; after a resumed turn it
can be later than the start of the turn). A timeout with
`output_advanced: true` and `activity: "working"` reads as "still working, wait
again"; `agent_error` present reads as "the turn failed, action needed"; a
long-quiet `last_output_at` reads as "stuck or waiting on an
empty
prompt, investigate".

Reasons:

- `event`: a selected event newer than the cursor was recorded.
- `timeout`: the duration elapsed without one. The cursor covers every event
  recorded so far, so the next wait does not see unselected events again.
- `cursor_reset`: the cursor is not one this daemon instance can place: it was
  issued by another daemon instance (for example before a restart), is older
  than the retained journal window, or is not a cursor this daemon issued. The
  call then returns at once with a fresh cursor at the current end and
  progress. A wait already in progress also resets when events after its
  position are evicted from the journal while it waits.
  Events between the old cursor and the reset are not reported; never treat a
  reset as "no event happened".
- `targets_ended`: every target is in a terminal state (`stopped`, `done`,
  `failed`) and no selected event is newer than the cursor. It returns at once,
  because no event can follow without an external resume.

The cursor is opaque. Store it, pass it back, and never parse or construct
one; only the issuing daemon instance can place it. Turn events live in a
bounded in-memory journal (1,024 events by default) and do not survive a
daemon restart.

Event sources:

- `turn_completed`, `turn_error`, `agent_blocked`, and `approval_required` come
  from two trusted producers only: provider hook reports through
  `notification.create` from a provider with a hook schema (Claude, Codex,
  Hermes, Muse) or a held session's own runtime whose report the session's
  runtime admits, for a session this daemon holds (the worker relays its hook
  socket reports the same way); and the daemon projector's `agent_blocked` for
  a detected blocked activity, its `turn_completed` for a session whose
  activity goes from `working` to `idle`, and its `turn_error` for such a turn
  that ended on a provider error (the activity still settles as `idle`, and
  the session carries `agent_error`). A hook report of kind `turn_completed`
  becomes a `turn_completed` event, one of kind `error` (Claude `StopFailure`,
  Hermes) a `turn_error` event, and an `agent_blocked` or `approval_required`
  report an event of that kind. A create from any other producer, or from a
  hook provider for a session whose launch is still in flight, records no turn
  event; a hook-provider create for any other session the daemon does not hold
  is refused with `hook_not_admitted` (see hook admission above). No turn
  report is stored: `notification.create` answers `created: false` and
  `notification.list` never shows one.
- They follow the attention debounce: an event is recorded when
  `attention_debounce_secs` (5 seconds by default) has passed since the last
  signal for the same session and kind, so it arrives no earlier than that
  window after the agent stops, and later when signals repeat. An
  `agent_blocked` or `approval_required` is dropped when the session resumes
  work or ends inside the window. A `turn_completed` report that names no turn
  is dropped when the session is `working` when its window ends: that is the
  stale stop of an earlier turn, and the running turn reports its own stop. A
  report of a turn the daemon runs is held until that turn is over. A turn that
  starts and stops within the window (a short turn) is recorded once, after its
  stop.
- A turn ends, for the projector, when activity goes `working` to `idle`; a
  turn that ends `blocked`, an idle that no `working` preceded (start-up, an
  empty prompt) and a session whose runtime was replaced mid-turn report no
  `turn_completed`. A `working` the daemon infers from terminal output opens a
  turn only while the session's current runtime holds input evidence:
  `session.input`, a line submitted by an attached client, or an initial
  prompt (including one in the launch arguments) arms it, and an agent report
  does not. The turn that opens takes the evidence; if that turn is abandoned
  (its agent or process changed, it ended `blocked`) the evidence goes back
  and the next turn takes it, with the abandoned turn's start. The start-up
  banner, or the repaint of a resumed or re-adopted session, is no turn: a
  resume, replacement or re-adoption starts without any evidence. A report
  of `working` opens its turn with or without evidence. Output without
  evidence still continues a turn that is settling or waiting for approval. The
  report is held for the debounce window, so an idle that lasts less than
  `attention_debounce_secs` before the session works again reports nothing. A
  hook `Stop` and the projector's idle edge of one turn may each record a
  `turn_completed` event, so a waiting `session.wait_turn` may see one more turn
  event. A daemon restart during a turn, or during the window, can lose that
  turn's report. A runtime without managed hooks (a shell, Hermes without its
  plugin) completes `until: ["turn_completed"]` waits too.
- `exited` is recorded when a session the daemon holds moves from a running
  state into a terminal lifecycle state, at the moment the terminal state
  becomes visible; a wait that sees every target terminal therefore already
  finds their exits. A session that ended before the daemon started does not
  record one; a wait on it returns `targets_ended`.

Errors: `bad_request` (invalid params), `session_not_found` (an unknown target
at the start, or a target removed during the wait),
`session_wait_limit_exceeded` (`timeout_ms` above the ceiling),
`session_waiter_limit_reached` (the turn waiter pool is full), and
`daemon_shutting_down` (daemon shutdown started during the wait). The turn
waiter pool is separate from the `session.wait` pool: a call takes one global
slot and one slot on every target, all or none, and releases them when the
call returns or when the client closes the connection during the wait (no
reply is sent then). A client that vanishes without closing an overlay
connection frees its slot within the connection's keepalive bound, `idle +
interval x count` of the `service.toml` `[waits]` `keepalive_*` keys (60 s by
default); the timeout stays the release bound for a client that pipelines
another request line behind the wait. `session.wait` is a
separate method with its own 8,000 ms limit.

A daemon of an earlier release answers `daemon/method_not_found`.

### Active-Agent Hook Payloads

Managed PTY children inherit these reserved environment values. The worker
injects them itself, after any base, profile, or daemon-supplied variable, so
nothing else can shadow them:

- `POHUNEK_ENV=1`
- `POHUNEK_SESSION_ID`
- `POHUNEK_WORKER_ID`
- `POHUNEK_WORKER_INSTANCE_ID` (identifies one worker instance, the PTY
  generation that the public session runtime reports as `worker_instance_id`)
- `POHUNEK_WORKER_SOCKET_PATH` (the session's hook socket, which accepts hook
  reports and no control request)
- `POHUNEK_WORKER_HOOK_PROTOCOL_VERSION` (private worker-hook protocol version)
- `POHUNEK_SOCKET_PATH` for daemon-targeted notification delivery
- `POHUNEK_PROTOCOL_VERSION` (public daemon RPC protocol version required by
  the provider hooks)
- `POHUNEK_NATIVE_REFERENCE_KIND` when, and only when, the launch carries a
  native reference kind
- `POHUNEK_HOOK_TRACE_PATH` (absolute path of the hook failure trace,
  `pohunek-hooks.jsonl` in the pohunek log directory; see "Hook failure trace"
  under Provider Notification Hooks)
- `POHUNEK_HOOK_TRACE_MAX_BYTES` (size in bytes at which the state hooks rotate
  that trace)
- `POHUNEK_HOOK_ADMISSION_RETRY` (`1` when the daemon answers a hook report that
  sends `retryable_admission` with `hook_schema_unavailable`; reporters send the
  field only when it is set), with `POHUNEK_HOOK_RETRY_DEADLINE_MS` (how long a
  reporter keeps retrying, counted from the start of the invocation: the hook
  timeout minus a margin), `POHUNEK_HOOK_RETRY_BACKOFF_MS` (first pause) and
  `POHUNEK_HOOK_RETRY_BACKOFF_MAX_MS` (longest pause; the pause doubles). A
  reporter without all four values sends and retries nothing.
- `POHUNEK_BACKGROUND_LABEL_MAX_BYTES` (byte limit of a background task label
  the Claude `Stop` hook forwards; a missing or invalid value forwards no label)
- `POHUNEK_BACKGROUND_PROGRAM_MAX_BYTES` (byte limit of a background shell's
  program name; a missing or invalid value forwards no program)

A managed child does not inherit the daemon's or the worker's process
environment. Its environment is built from an empty base: the allowlisted
variables the daemon passes from its own environment (the `[environment]
allowlist` of `service.toml`, by default `PATH`, `HOME`, `USER`, `LOGNAME`,
`SHELL`, `LANG`, `LC_*`, `TMPDIR`, `SSH_AUTH_SOCK`, `DISPLAY`,
`WAYLAND_DISPLAY`, `DBUS_SESSION_BUS_ADDRESS`, and `XDG_*`), `TERM`, the agent
profile's environment, and the reserved values above. `TMPDIR` names the
session's private temporary directory,
`<session_tmp_root>/<store key>/<session id>`, where `session_tmp_root` is
`namespace.session_tmp_root` of `service.toml` (`<cache_dir>/session-tmp` below the
daemon's cache directory, `$XDG_CACHE_HOME/pohunek` or the platform cache path,
unless the operator set another absolute path), on Linux and macOS alike. The
store key is the first 16 hex digits of the SHA-256 of the metadata store's
canonical path (its directory resolved through `realpath`, then
`metadata.jsonl`), so daemons with different stores that share a
`session_tmp_root` never share a root. It replaces a `TMPDIR` the allowlist
forwards, so concurrent sessions never share temporary names; a profile that
sets `TMPDIR` in its `[env]` keeps its own value and gets no private directory.
A profile over an agent whose manifest declares `[program_status]` can switch the
agent's program status off with the agent's own variable (`PI_PROGRAM_STATUS=0`
for Pi, `CLAUDE_CODE_DISABLE_TERMINAL_TITLE=1` for Claude); detection is then
screen-only.
The configured `session_tmp_root` must already exist: the daemon never creates
it, because a root on a filesystem that is not mounted would otherwise be
created in the empty mount point. It, the store key directory and the session
directory have mode 0700 and must be directories of the daemon's user reached
without a symlink; the store key and session directories are created when
missing. A launch whose existing directory fails that check fails with
runtime-class `session_tmpdir_unsafe`, one whose configured root is missing, whose
directory cannot be created, or whose path is not valid UTF-8 and so cannot be
exported, with `session_tmpdir_failed`, before any worker starts. The message
names the configured root, the session is not created, and the daemon keeps
serving every other request. A daemon started from `service.toml` logs one
warning `session.tmp_root_unusable` naming the root at start when it is missing
or unsafe. A daemon without `service.toml` (`--dev-subprocess`) uses
`<cache_dir>/session-tmp` and creates it at start. A stop keeps the directory and a resume of the same session
reuses it (recreating it when it is gone). Every removal
(`session.remove`, retention, a rolled-back create) deletes it with everything
an agent left in it; a delete that fails is logged with its path and leaves
the removal itself successful. Daemon startup deletes every entry of its own
store's root that no startup evidence names: a session record, a resume
binding, a store line the daemon rejected that names a session, a worker
runtime slot or a worker's claimed session (also of an orphaned worker that
keeps running), a service-manager job of the session, or a worker journal.
That is what a crash, a failed delete, or a reset store leaves behind. It
deletes nothing, and logs why, when worker discovery, the service manager's
job listing (which must list every job it holds), or the journal scan fails
(WARN), or when a rejected store line names no session (INFO). An entry it cannot delete, such as a symlink, is logged and
kept, and startup continues. Other stores' roots are never entered. Ambient
`POHUNEK_*`
markers coming from the daemon or the profile are stripped first, so only the
worker's authoritative reserved values reach the child. Service-manager
variables (`NOTIFY_SOCKET`, `WATCHDOG_*`, `INVOCATION_ID`, `JOURNAL_STREAM`,
`MANAGERPID`, `SYSTEMD_EXEC_PID`, `XPC_SERVICE_NAME`, `XPC_FLAGS`,
`__CFBundleIdentifier`, `LaunchInstanceID`) and the worker-authentication
tokens `POHUNEK_CONTROLLER_TOKEN` and `POHUNEK_BOOTSTRAP_TOKEN` are always
removed, even when a profile or an allowlist would supply them; the token
values never reach agent code. The `[environment]` table of `service.toml` also
requires a `search_path` list: the absolute, normalized, non-repeating
directories the installer resolved and hands to the daemon job as its `PATH`
(an empty list keeps the service manager's own `PATH`; the joined value is
bounded). Each directory is recorded as its canonical path and was trusted when
resolved (owned by the user or root, not writable by group or others). The path is
recorded at install and reaches the daemon job only when the installer writes
the job definition (install, an upgrade to a different version, or
`pohunek service refresh-path`); upgrades reuse the recorded list, so a manual
edit takes effect only at the next version-changing upgrade;
`pohunek service refresh-path` re-records the path and replaces the daemon job
with it (below). This key
raised the `service.toml` `schema_version` to 2, the `[input]` table added
for #496 raised it to 3, and the `[waits]` table added for #858 (`turn_default_ms`
and `turn_max_ms`, the default timeout and the ceiling of `session.wait_turn`,
each in `5000..=3600000` with the default at most the ceiling; fresh installs
and migrations write 300000 and 1800000) raised it to 4: the current release
refuses to serve a schema-2 to schema-7 file to the daemon, reads it
only at the `pohunek service upgrade` boundary, and upgrades it as a migration
that assigns the defaults of the missing keys and tables and keeps every
recorded value. The input write stall bound (`[input] write_stall_timeout_ms`, 3000 ms on fresh
installs and migrations, `1..=600000`) raised it to 5; a schema-4 file is
migrated the same way, with only the stall bound assigned. The `[hooks]` table
(`stderr_tail_bytes`, the bytes of a failing worktree-create hook's stderr kept
for the `session.new` warning, `0..=32768` with 0 disabling the capture, 4096
on fresh installs and migrations) raised it to 6; a schema-5 file is migrated
the same way, with only the hooks default assigned. The `[events]` table
(`max_file_bytes`, `max_files` and `max_age_days`, the size, count and age
bounds of the event journal; 33554432, 8 and 14 on fresh installs and
migrations) raised it to 7: the table is required, so under the rule below it
is a breaking change and not an optional additive key; a schema-6 file is
migrated the same way, with only the events defaults assigned. The required
`namespace.session_tmp_root` key (an absolute normalized path, `<cache_dir>/session-tmp`
on fresh installs and migrations) raised it to 8: it moves the root of every
session's private `TMPDIR`, so an older binary must never skip it, and under the
rule below that makes it a breaking change and not an optional key. A schema-7 file
is migrated with only that key assigned, explicitly, as the cache-based default,
so the upgrade moves nothing until the operator edits the key. Editing it moves only
the directories of sessions launched afterwards: a session launched under the old
root keeps its directory there, which neither a resume, a removal nor the startup
cleanup of the new root moves or deletes, so delete the old tree by hand once no
session uses it; its unknown keys are kept through the upgrade, as the schema-7 releases
kept them. The key is not part of the job namespace. `pohunek service install` and
`upgrade` create the root (mode 0700) only when its value is that cache-based
default; a root the operator pointed elsewhere, for example onto another disk, must
exist before the daemon needs it. The optional
`[waits]` keys `keepalive_idle_ms` and `keepalive_interval_ms` (whole seconds
written in milliseconds, `1000..=600000`, 30000 and 10000 by default) and
`keepalive_count` (`1..=10`, 3 by default) set the TCP keepalive of every
overlay connection the daemon accepts (#862); they are additive optional keys,
so they leave `schema_version` at 8 and the writer omits each while it equals
its default. The optional `[deadlines]` key `registry_shutdown_ms` (`1..=600000`,
5000 by default) bounds how long the daemon's session registry waits for its
background tasks and in-flight store writes at shutdown; it is additive, so it
leaves `schema_version` at 8 and the writer omits it while it equals its
default. The optional `[deadlines]` keys `create_drain_ms` (10000),
`driver_shutdown_ms` (5000) and `event_log_flush_ms` (5000), all `1..=600000`,
bound the other daemon shutdown phases the same way (see the shutdown tree in
the architecture). The optional `[deadlines]` keys `worker_send_ms` (15000) and
`worker_answer_ms` (60000), `1..=600000` and `35000..=600000`, bound writing one request to a
worker's control connection and waiting for the answer to a request that is not
an input write or a stop; the daemon closes the connection when one elapses
(additive: they leave `schema_version` at 8 and the writer omits each while it
equals its default). The four phase bounds plus a 2000 ms margin should not exceed
`daemon_exit_timeout_ms`. A file that exceeds it stays valid: `pohunekd` logs a
warning at start and shortens the phase bounds in proportion so the service
manager does not kill it before its event log flushed, and the
`service_config_shutdown_budget` check of `pohunek doctor` is `warn` with the
configured exit timeout and the least one that fits. The defaults fit the
default exit timeout of 30000 ms. Of the margin, 500 ms is the bound on dropping the async runtime
after the last phase (a blocking write that never returns is left behind there, not waited for). The optional `[inventory]` table sets the version-probe cache behind
`host.inspect`: `probe_cache_ttl_ms` and `probe_failure_ttl_ms` (`1..=600000`,
120000 and 10000 by default), `probe_cache_max_entries` (`1..=4096`, 256) and
`probe_parallelism` (`1..=256`, 32, the most probes one inventory runs at
once); it is additive, so it leaves `schema_version` at 8 and the writer omits
the table while every key equals its default. The `[hooks]` table also takes the optional `required` key, a list
of the hook events whose failure ends `session.new` (only `"post-create"`, #670);
it is additive, so it leaves `schema_version` at 8, the writer omits it while it
is empty, and a previous release ignores the key and does not enforce it. The optional
`[checkout_trust]` table takes `trusted_repositories`, a list of up to 256 GitHub
`owner/repo` names (owner of 1 to 39 letters, digits or hyphens; repo of 1 to 100
letters, digits, `.`, `_` or `-`, not ending in `.git`; compared in lower case, so a repeat that differs only
in case is refused); an absent table or an empty list trusts no repository. It is
additive too: the writer omits the table while the list is empty, and a previous
release reports it as an unknown table. See "Trusted checkout arguments".
`service.toml` tolerates keys this version does not know (#1401). The
`schema_version` changes only for a breaking change: a removed or renamed key, a
changed meaning or unit, or validation that rejects a file that was valid
before. An additive optional key with a documented default does not change it,
and the writer omits such a key while it equals the default, so the previous
release still reads a file this release rewrote. A schema-8 file with an
unknown key or table loads; the key is ignored, and the daemon logs one
`service_config.unknown_key` warning per key at start (key path, line and file,
never the value; a worker generation logs it at debug only). `pohunek service
status`, the `warnings` of `service check` and of the success report of
`service upgrade`, and the `service_config_unknown_keys` check of `pohunek
doctor` (`warn` listing the key paths and lines with a "did you mean" hint, `ok`
when there are none) report them. The unknown keys of the tolerant tables and
sections are kept in place when the installer rewrites the file (an upgrade, a
reinstall or a rollback), and the upgrade says so in the same warning. An
unknown key in `[namespace]` or `[environment]` stays a hard error naming the
key, because an older binary must not skip a setting that moves a root or
narrows the environment; a new setting there or among the top-level identity
keys bumps the schema. A missing required key stays an error, with a "did you
mean" hint when an unknown key of the same table resembles it, and an invalid
value of a known key fails whatever unknown keys surround it. The schema 2 to 6
upgrade sources are read in their exact shapes and still refuse an unknown key.
The status report carries the same additive `warnings` list.
`service check` and the success reports of `pohunek service upgrade` name that
migration in an additive `config_schema_migration` field (the source schema,
`2`, `3`, `4`, `5` or `6`, or `null` when no migration runs); the check runs it read-only. The migration stops the daemon before it rewrites
`service.toml`, carries the exact pre-upgrade bytes in an owner-private backup
digest-verified against its transaction record, and restores those bytes on
rollback; a resume or rollback that cannot prove the exact pre-upgrade bytes
fails with `service_config_backup_invalid` and changes nothing (see
[update after release](knowledge/runbooks/update-after-release.md)). A version
1 file still has no migration: it is refused with a message to uninstall with
the pohunek that wrote it and install again. `pohunek service install --json`
reports the
outcome in an additive `search_path` object: `source` (`login_shell`,
`fallback`, `recorded`, `unmanaged`), `entries`, `shell_used`,
`shell_defaulted`, `login_shell_failure` (the rendered typed reason when the
fallback list was used), and `dropped` (`[{path, reason}]`, directories refused
as untrusted); the human output prints a `warning:` line for a failed login
shell and for each dropped directory. `pohunek service refresh-path --json`
runs the same discovery against an existing installation and reports `dry_run`,
`changed`, `applied` (the refresh took effect: `service.toml` records the path
and the daemon job runs with it), `recorded` and `discovered` (the directories
in search order; for a resumed refresh, the ones the interrupted run
journaled), `added`, `removed`, `shell_used`, `shell_defaulted`, `dropped` (as
above), `daemon_restart` (`restarted`, `would_restart` for a dry run of a
change, or `none`), `daemon_started` (the job was registered but not running),
`workers_kept` (worker jobs left running, `null` when they could not be
listed), `resumed` (an interrupted refresh was resumed), `rolled_back` (an
interrupted refresh that was rolled back instead; the run then stops), `preflight`
(the new daemon's adoption verdict, as `service upgrade --json` reports it),
`accepted_runtime_loss` and `warnings`. It rewrites `environment.search_path`
of `service.toml` (atomically, under the transaction lock, unknown keys kept)
and replaces the daemon job in one journaled transaction (record operation
`refresh_path`, record schema 6, which a release that writes schema 5 refuses):
the adoption verdict is taken before any effect and again before the
replacement, readiness requires a new daemon process, and a failure restores
the previous path and job. Worker jobs are never touched and the accepted-risk
ledger is never written. `status`, `check` and the reports of the other service
commands show a pending refresh as `pending_transaction` with `operation`
`refresh_path`, and `rolling_back: true` (omitted otherwise) once its rollback
has begun. A pending upgrade also carries `previous_version`, the version it
started from (omitted for the other operations); the text of `status` shows it as
`pending upgrade <to> from <previous>`, and rolling the upgrade back means
`pohunek service upgrade --from <prefix>/libexec/pohunek/<previous version>`. It fails with `service_upgrade_sessions_at_risk` or
`service_upgrade_store_unusable` as an upgrade does, with
`service_daemon_job_missing` when a run before `registering` rolls back for lack
of a registered daemon job, or the first run before any record exists finds none
(the latter changes nothing), with `service_refresh_config_changed` when `service.toml` was edited
during a pending refresh that has to act on it (a refresh at `ready` only
clears its record after reading and verifying the file, without comparing it with
the refresh, and `uninstall` removes the installation without needing the file to
match the refresh), and `service_refresh_pending` is what `install` and
`upgrade` return while a refresh that reached the job replacement is pending
(`pohunek service refresh-path` without `--dry-run` resolves it), and what a
dry run returns over any pending refresh, because a dry run never resolves one.
While a refresh is stopped at `registering` or rolling back from `registering` on, and its active version directory is refused or missing, `refresh-path` fails with `service_version_untrusted` (wrapped in `service_rollback_failed` when the first run was a rollback), and `upgrade --repair --from <release of that version>` publishes the directory before it returns `service_refresh_pending`, whose message states that the directory was restored; the record and `service.toml` are untouched and `refresh-path` then finishes the refresh or its rollback.
A daemon job that vanished after the record exists makes the run roll back:
before `registering` the file is restored and the record cleared and the run
returns `service_daemon_job_missing`; from `registering` on the rollback
registers the job again from the previous definition, after the same adoption
gate, and the run still returns `service_daemon_job_missing` with the record
cleared. A rolling-back record that a rerun finds without a job is finished the
same way. Each such message states the effects the run had, read from the files
after it ended: `service.toml` unchanged, put back on the previous search path,
or recording the new search path; the record absent, cleared, `rolling_back` or
kept; and whether the rollback registered the job again. It states none when a
file cannot be read. The hint names `pohunek service upgrade --from
<prefix>/libexec/pohunek/<active version>`, which registers a missing job again
from `service.toml` and keeps the settings and the live sessions, with
`pohunek service uninstall` as the alternative; after a rollback that registered
the job again it says to rerun `refresh-path`. The store and preflight refusals
carry the codes of the upgrade errors (`service_upgrade_store_unusable`,
`service_upgrade_preflight_failed`) with texts that name the installed release. It fails with `service_search_path_refresh_failed` when the
login shell fails, hangs or prints junk or yields no usable directory (the
fallback list never replaces a recorded path), `service_search_path_unmanaged`
where the host records no path, `service_refresh_blocked_by_transaction` while an
install or upgrade record is pending, `service_refresh_config_changed` when `service.toml` was edited while a `refresh-path` was pending (`service check` and `service upgrade` give it for a
pending `refresh-path` record over such a file, because the check previews the rollback's
classification of the file against the journal; restore the file as the refresh wrote it or as
it was before, or run `pohunek service uninstall`, which is session-checked and does not need
the file to match the refresh), `service_refresh_config_schema` for a `service.toml` of another
schema than this release writes (`service check` and `service upgrade` give it for a
pending `refresh-path` record over such a file; nothing is rewritten; run the installed release's own
`refresh-path` when it has the command, otherwise stop the live sessions, save a copy of `service.toml`, uninstall, install the
installed version from its archive with the same `--prefix`, reapply the non-default settings
except the recorded `search_path`, and rerun the upgrade), and `service_not_installed`. A set but relative `$SHELL`, or a
non-UTF-8 `HOME`, `USER`, or `LOGNAME`, fails the install
(`service_environment_invalid`, `service_environment_not_utf8`). When the
installer cannot resolve the search path, `pohunek service` fails with the CLI
error code `service_search_path_unavailable`; an invalid list in an existing
file is `service_config_invalid`; resuming an interrupted install whose
`service.toml` names another prefix or version fails with
`service_resume_config_mismatch`. See
[environment resolution](knowledge/guides/environment-resolution.md). A worker kept
running across an upgrade from the previous private protocol version keeps
starting its session's children from its own sanitized environment until that
session gets a new worker generation.

After a committed `pohunek service upgrade`, the report's `assistant` object
describes the assistant context package `pohunek.context.assistant` of the
upgraded daemon: `package_id`, `status` (`current`, `outdated`, `absent`,
`unselected` or `unchecked`, read after the step), `version` (the selected one,
`null` when none), `core_version`, `detail` and `command`. An upgrade to a newer
version that is not `--repair` and not `--no-assistant-package` also installs the
package: it asks the signed plugin index for the highest version listed for the
new core and installs it through the daemon, which verifies the signature,
revocations, freshness and archive digest as for `pohunek setup`. The step reads
the index when the selected version may be older than the listing or the
package is absent; a held selection (disabled, or installed with none selected)
asks no index unless the daemon lists a revoked or faulted digest of the
package, which the index then judges under the hold; `--no-assistant-package`
also asks no index. `assistant.install` is
present when the step did something and carries `result`, `version` and `digest`
(for `installed`), `replaced_version` and `replaced_digest` (the previously
selected one, so `pohunek plugin select pohunek.context.assistant --digest
<replaced_digest>` selects it again), `detail` and `command`; the fields that do
not apply are `null`. `result` is one of:

- `installed`: the listed version is installed and selected in one registry commit;
  the old version stays installed. The daemon verifies the signed index and the
  archive digest for it, as for `pohunek setup`. It is also the result for a
  selected version that does not serve (a damaged root, or a revoked digest other
  than the listed one) and is not older than the listing: setup and the upgrade
  replace it with the listed version. A revoked listed digest is `failed`;
- `current`: the installed version is at least the version the index lists
  for this core (a later core minor with a forward-compatible package lands
  here, never in `not_published`), or no listing could be read to compare
  against — a serving selection stays `current` with `detail` "not compared:
  <cause>" naming the cause instead of becoming `failed` over an unreachable
  index; `command` is `pohunek setup`;
- `not_published`: the index lists no version for the new core and this
  host's platform (the package is published after the core release, and the
  official index lists it only once it is admitted), so the old package is
  kept; `command` is `pohunek setup`;
- `held`: the selected version is disabled, or a version is installed and none
  is selected (no index request is made unless the daemon lists a revoked or
  faulted digest, which the index then judges under the hold), or the listed version is installed
  and not selected or disabled (found after the index is read; a daemon
  install of an installed digest keeps its recorded state, so only
  `plugin select` changes the selection, and the step changes none); `command` names
  `plugin select`, preceded by `plugin enable` when the digest is disabled;
- `failed`: the index or the archive could not be fetched (a serving
  selection is `current` instead, above), or the index or the digest was
  refused, the listed digest is revoked, a faulted listed digest was
  installed again and is not the selected package, or the daemon could not
  list its packages (`detail` carries the reason); the daemon installs
  nothing it did not verify, `status` and `version` are read after the
  attempt and `command` is `pohunek setup`;
- `skipped`: the assistant-package step was skipped by flag; no index request
  was made.

An absent package is installed; an explicit `plugin select` of an older version
that still serves is replaced, as `pohunek setup` replaces it, unless the listed
version is already installed (`held`, above). No result fails the
upgrade or rolls the core back, the exit code stays 0, and a failed or rolled-back
upgrade carries no `assistant` object. A run that is not a forward move to this
build's version (a rollback with `--from <previous>`, an unchanged version, a
`--repair`) reports the state only (`--no-assistant-package` still reports
`skipped`), and a newer selected package keeps serving
after a rollback. A fresh `pohunek service install` does not install the package;
`pohunek setup` does.

`pohunek service install --repair` and `pohunek service upgrade --repair` are the
supported recovery for a refused (`service_version_untrusted`) or missing version
directory. The flag acts only on the directory of the version the run installs: a
refused entry is renamed to `.pohunek_refused-<version>-<random>` in the versions
directory (a rename that never follows a link and moves any entry type), the
staged and probed release copy is published with the no-replace move, and
`service.toml` is never rewritten. The renamed-aside entry is kept: it is not a
version, is never swept or collected and is never a `--from` source; the upgrade
and uninstall reports list the entries as `refused_entries` (omitted when none
exists). A missing directory is published without the flag; a refused one
without it fails with the same code and changes nothing. A directory that passes
the installed-directory check is never replaced, and one that differs from the
release still fails with `service_version_conflict`, except that a directory
which lacks only the `plugin-index-channel.json` the release ships (an older
CLI published it) fails with `service_version_lacks_index_channel`. A staged
`plugin-index-channel.json` that does not parse is refused with
`service_staged_index_channel_invalid` before any binary is copied. An upgrade whose `--from`
probes as the active version then makes the daemon job run from the restored
directory (a missing job is registered again, a stopped one started, a running
one restarted as a new process when the directory was restored or `--repair` was
given, after the adoption preflight judged the release; `service_upgrade_sessions_at_risk`
and `--accept-runtime-loss` apply and a refusal changes nothing), and never
stops or retires worker jobs. The success reports of `install` and `upgrade` carry an additive `repair`
object (`version`, `restored`, `set_aside`, `daemon` as `none`, `installed`,
`started`, `restarted` or `kept`, a resumed transaction that had already replaced the
daemon, which still runs from the moved entry until `upgrade --repair --from` is
rerun; `null` without the flag and when nothing was repaired).
`UpgradeReport.unchanged` states that the active version did not change; a
repair of it can still restart the daemon. The trust claim is that of `service install --from`
(the operator chose the release, each binary answers `--version`, a sealed
release's `runtime/` files are present) and no digest of the binaries is
verified; running processes are not attested. When an `uninstall` finds live
worker jobs and an untrusted or missing active version directory it fails with
`service_version_untrusted`, a message naming the active version and a hint with
the `service upgrade --repair` command; no new error code exists. The
[debug daemon runbook](knowledge/runbooks/debug-daemon.md#active-version-directory-refused)
is the procedure.

`pohunekd ensure-official-runtimes` is the offline runtime step of the release;
`--dry-run` computes its plan without changing anything. `--dry-run --detect` also
plans every runtime of the release catalog for this platform whose program is on
the daemon's search path, each with the reason `detected` (a runtime the host uses
keeps its other reasons). `--detect` without `--dry-run` is a usage error. A host
without an installed `service.toml` is planned with the launch environment `service
install` gives its daemon: the default allowlist over the process environment. An
existing service file that is unreadable or malformed still refuses, and a plain
dry run still refuses a missing file. Its
`gaps` list, one per runtime with `runtime`, `code`, a `detail` that names the
one next step, and, for a gap about a host profile, that profile's name in
`profile` (absent for a gap about the runtime or its default home). Two kinds of
gap name a profile: the config-home gaps of the profile, and the gap that the
profile cannot be served by the package it names, whose `code` is then the
profile resolver's own error code. `pohunek setup --hooks` uses `profile` to
list only the gaps of selected homes: `agent_not_on_search_path` (the program is not on the search path;
the runtime is planned only when the host uses it), `config_home_missing` (the
declared config home does not exist; the package is still planned and the step
never creates the home), `config_home_is_symlink` (the config home is a symlink; hooks
are installed only into a real directory, so no integration is planned into it and
the step follows no symlink), `integration_path_untrusted` (the installer refuses the
path: it is not a normalized absolute path to a real directory), a profile's own
resolution error such as `runtime_not_installed` (a profile pinned to a package the host
cannot serve, which `integration.install` would reject), `runtime_served_by_other_package` (another package serves
the runtime id; it is left untouched), `official_package_unavailable_for_platform`
(the release catalog lists no package for this platform; a refusal without
`--detect`, except for an installed official package of a runtime that is not
reserved, such as Pi, where it is a gap in every mode, and a gap `--accept-gap` names), and
`official_package_not_serving` (an official package of such a runtime is
installed but not selected, so the step leaves it, or the selected package is disabled
(whatever its version order against the release's, the release's own package
included), or the selected version cannot be ordered
against the release's and does not load, so the step leaves that too; the detail names the
command by cause: `pohunek plugin update` for a package that is not selected,
`pohunek plugin enable <package> --digest <digest>` for a disabled package (any runtime,
Pi included; `plugin update` would refuse a newer selection as a downgrade), and
`pohunek plugin install` or `plugin select` for an unordered selection that does not
load; when an enabled version still serves the runtime beside a disabled release
package it keeps serving and the gap names the release package; the
[case table](#disabled-release-package-case-table) gives the outcome for every state of
the selection and of the release package's root, the refusal of an altered root and the
kept newer Pi version included, and the unordered selection reports
`plugin_update_version_unordered`; under `--detect`
the gap is dropped with a runtime the detecting plan drops, that is one nothing uses,
no profile has as its base, and whose program is off the search path), and
`plugin_update_version_unordered` (the selected version of an official package, of
a reserved runtime or not, cannot be ordered against the release's and is enabled and loadable, so it is kept,
as `plugin update` refuses to replace it), and
`plugin_update_same_version_other_digest` (the registry already records the release
package's id and version under another digest, whatever its flags, source or selection,
so the release's archive cannot be installed beside it; the enabled, loadable selection
that serves the runtime is kept, status `kept` with `release_version` the shared
version, nothing is written; a newer Pi selection is kept silently. The detail names
`pohunek plugin uninstall <package> --digest <digest> --yes` of the recorded package only
when that package is the verified, selected one of a reserved runtime that a profile,
session or installed hook makes the plain upgrade plan, and no session or host profile pins
it and no unpinned profile is bound to it by the upgrade (no command releases a pin); in
every other state it names no command: the selected package keeps serving, and the fix is a
release that gives the package a new version. For Pi the detail adds that the upgrade does
not install a Pi package again once none is installed.) The first two of these four name the command
that updates or repairs the package by hand. A gap never blocks an apply, and `gaps` is empty
without `--detect` except for those four and the gaps `--accept-gap` names. The step also keeps an installed official package of a runtime that is
not reserved (Pi) current: when one is installed from the official catalog,
selected and enabled, and the release lists a package of the same id, the plan
installs and selects the release's version (reason `installed`) and the profiles
pinned to the older official version are repinned; unpinned profiles stay unpinned,
an absent package is never installed, nothing the operator turned off is changed,
and a selected version newer than the release's is kept (status `kept`, with
`release_version` naming the release's older one) and never downgraded. For every
runtime, reserved or not, a selected version that cannot be ordered against the
release's and is enabled and loadable is kept the same way (status `kept`, with
`release_version` naming the release's version). A host profile pinned to another
digest than a kept selection stays as it is and is reported `kept` with the precise
reason (`pinned_version_unknown`, `pinned_to_non_official_package` or
`pinned_to_other_package`) when the pin has one, and `pinned_differs_from_kept_selection`
for an official version of the same package. `integrations` lists the config homes the installer reinstalls hooks
into: without `--detect`, the homes that already hold hooks; with `--detect`, each
existing home of a planned runtime whose hooks the setup installs, whether or not
hooks are present yet (Pi declares none). Each distinct home appears once. `reason`
values are `profile`, `session`, `integration`, `detected`, `installed` and `requested`. Two codes name a
runtime the catalog lists more than once for this platform: `official_package_listed_more_than_once`
(a profile, a session or an integration uses the runtime, so the
plan without `--detect` refuses it with this code and `--detect` lists it as a gap) and
`catalog_lists_runtime_more_than_once` (only the detection found the runtime, so
no apply plans anything for it and nothing is refused). `--accept-gap <runtime>:<code>`,
repeatable after an optional `--dry-run` and a usage error with `--detect`, where `<code>` is the
refusal's code (the `code` of an entry of `refusals`, not of a gap), reports exactly that
refusal as the gap the detection reports for that condition instead, and every other refusal still fails the step; `pohunek setup`
passes the `official_package_unavailable_for_platform` gaps its preview showed this way when it
installs the service, so the service installs and the runtime stays a gap, while a used
runtime the catalog lists more than once still stops setup before any change. The report layout
stays at `report_version` 1.

`--runtime <id>` (repeatable, after an optional `--dry-run`, a usage error with `--detect`) names a
runtime the step installs from the release whether or not the host uses it, with the reason
`requested`. It is how a host without a service installs a package: without an installed
`service.toml` an apply uses the launch environment `service install` gives its daemon, as
`--dry-run --detect` does, and an existing `service.toml` that is unreadable still refuses. A runtime
the release catalog does not list for this platform is the refusal
`official_package_unavailable_for_platform`. A requested runtime whose program is not on the search
path is installed and reported as the gap `agent_not_on_search_path`. The locks, the catalog checks
and the install order are those of every other run, so a running daemon still refuses the apply with
`daemon_running`.

<a id="disabled-release-package-case-table"></a>
**Disabled release package: case table**

The step never installs, selects or enables a package you disabled, and never
re-enables the release's own package when it is recorded and disabled
(`plugin install --no-enable`, `plugin disable`). The plan and the apply give the
same outcome for a row. "S" is the selected version of the release package's id; "R"
is the release's own package, recorded, official and disabled, with the state of its
root in the third column. A reserved runtime is `claude`, `codex` or `hermes`, used by
a profile; Pi is planned only while an enabled S exists, or under `--detect`.

| Outcome | Meaning |
| --- | --- |
| refused R, refused S | Refusal `package_root_invalid`; its detail names `pohunek plugin uninstall <package> --digest <R or S digest> --remove-modified --yes`. |
| kept | Package entry `kept` with S; nothing is installed, selected or enabled, and no gap is reported. The apply pins an unpinned profile of a reserved runtime to S, as for any kept selection. |
| kept, gap enable R | `kept`, and the gap `official_package_not_serving` naming `pohunek plugin enable <package> --digest <R digest>`. |
| kept, gap restore, then enable R | As kept, gap enable R, with `plugin install` of R's archive before the enable. |
| kept, gap unordered | `kept`, and the gap `plugin_update_version_unordered`. |
| gap enable R, gap enable S | No package entry; the gap `official_package_not_serving` naming `plugin enable` for that digest. |
| gap restore, then enable R | As gap enable R, with `plugin install` of R's archive before the enable. |
| gap repair S | The gap `official_package_not_serving` for an enabled, unordered S that cannot load: `plugin install` of that version's archive, or `plugin select` of another installed version. |
| refused, no server | Refusal `release_runtime_catalog_unavailable`: S is kept and no installed package serves the runtime. |
| gap doctor | The gap `official_package_not_serving`, pointing to `pohunek plugin doctor`. |
| gap not selected | The gap `official_package_not_serving` saying the package is installed but not selected, with `pohunek plugin update`. |

| # | Selected version S | Root of R | claude, codex, hermes | Pi | Pi with `--detect` |
| --- | --- | --- | --- | --- | --- |
| 1 | enabled, loads, older than R | altered | refused R | refused R | as Pi |
| 2 | enabled, loads, newer than R | altered | refused R | kept | as Pi |
| 3 | enabled, loads, older than R | intact | kept, gap enable R | kept, gap enable R | as Pi |
| 4 | enabled, loads, newer than R | intact | kept, gap enable R | kept | as Pi |
| 5 | enabled, loads, older than R | missing | kept, gap restore, then enable R | kept, gap restore, then enable R | as Pi |
| 6 | enabled, loads, newer than R | missing | kept, gap restore, then enable R | kept | as Pi |
| 7 | enabled, loads, version unordered against R's | not examined | kept, gap unordered | kept, gap unordered | as Pi |
| 8 | enabled, root missing, unordered | not examined | gap repair S | gap repair S | as Pi |
| 9 | enabled, root altered, unordered | not examined | refused S | refused S | as Pi |
| 10 | enabled, root missing, older than R | altered | refused R | refused R | as Pi |
| 11 | enabled, root altered, older than R | altered | refused R | refused R | as Pi |
| 12 | enabled, root missing, newer than R | altered | refused R | refused, no server | as Pi |
| 13 | enabled, root altered, newer than R | altered | refused R | refused, no server | as Pi |
| 14 | enabled, root missing, older than R | intact | gap enable R | gap enable R | as Pi |
| 15 | enabled, root missing, older than R | missing | gap restore, then enable R | gap restore, then enable R | as Pi |
| 16 | enabled, root missing, newer than R | intact | gap enable R | refused, no server | as Pi |
| 17 | enabled, root missing, newer than R | missing | gap restore, then enable R | refused, no server | as Pi |
| 18 | disabled, older than R | not examined | gap enable S | gap enable S | as Pi |
| 19 | disabled, newer than R | not examined | gap enable S | gap enable S | as Pi |
| 20 | disabled, older than R, root altered | not examined | refused S | gap doctor | refused S |
| 21 | none selected | altered | refused R | gap not selected | refused R |
| 22 | none selected | missing | gap restore, then enable R | gap not selected | gap restore, then enable R |
| 23 | none selected | intact | gap enable R | gap not selected | gap enable R |

How to read it:

- A disabled S (rows 18-20) is judged alone, whatever its version and even when it is
  R itself; R is not examined. An enabled S whose version cannot be ordered against
  R's (rows 7-9) is judged alone too. For these rows the table shows the outcome with
  R's root altered, the state that would be refused if R were examined.
- Otherwise R is examined. While S loads it keeps serving beside R, and the plan
  reports R's state: an altered root is refused, an intact or missing root is the gap
  that names `plugin enable` (rows 1-6). Pi keeps a newer S that loads silently and
  does not examine R beside it (rows 2, 4 and 6). When S cannot load, or there is none,
  R decides alone (rows 10-17 for a reserved runtime, rows 10, 11, 14 and 15 for Pi,
  and rows 21-23 for a reserved runtime and for Pi under `--detect`); Pi keeps a newer S that cannot load and then refuses it because no
  package serves the runtime id (rows 12, 13, 16 and 17).
- A disabled package the plan examines (R, or a disabled S) is refused when its root
  is altered, gets the restore-then-enable hint when its root is missing, and the
  enable hint when it can be enabled. When a third-party Pi package serves the
  runtime id (a third party cannot claim a reserved id) the plan cannot enable it: a
  disabled R beside an older enabled Pi S that cannot load is refused with
  `package_runtime_conflict` and the detail "the disabled package cannot be enabled
  while another package serves this runtime id", which `--detect` reports as the gap
  `runtime_served_by_other_package`; a disabled Pi S is examined only under `--detect`
  (see the next item), where the same claim is that gap.
- Pi without an enabled S (rows 18-23) is not planned without `--detect`: its package
  gets only the gap of the managed-runtime check (`plugin enable`, `plugin doctor`
  when the package cannot be enabled, or `plugin update` when it is not selected).
  `--detect` lists Pi, so it is judged as a reserved runtime is, which changes rows 20-23.
- `--detect` changes no cell of a reserved runtime. A runtime nothing uses whose
  program is off the search path is dropped by the detecting plan with its refusals
  and gaps, leaving only `agent_not_on_search_path` (every reserved row; the Pi rows
  without an enabled S, 18-23).
- S cannot have the release's version under another digest while R is recorded: the
  registry holds one digest per package version, so a second digest is refused with
  `package_identity_installed`. When the registry records the release's id and version
  under another digest and an enabled, loadable S serves the runtime (R is not
  recorded), the plan and the apply keep S (status `kept`) with the gap
  `plugin_update_same_version_other_digest` and write nothing, for a reserved runtime and
  for Pi, except that a newer Pi S is kept silently, with no gap, as beside any release
  package it would replace; a disabled S is row 18-20's outcome. When no enabled official S
  serves beside that recorded package (the holder H), the release's archive still cannot be
  installed, so the plan and the apply agree and write nothing (the holder table below).

The holder table lists what the plan, the apply and `--detect` say for a runtime whose
release package's id and version the registry records as H under another digest and
that no enabled, loadable official S serves. A runtime nothing uses whose program is off the
search path is dropped before it is judged, as in the table above. Plan and apply are one
computation (a left or refused runtime has no planned entry), so the table has two columns:
plan and apply (P/A), and `--detect` (D); every cell below holds in plan, apply and
`--detect` unless a row says otherwise, and the registry and the host profiles are
byte-identical afterwards.

One function renders every hint of the table, for the planned-runtime check and for the
managed-runtime check of Pi alike. The obstacle O is the selected digest, or H when nothing is
selected. The hint names, in this order: the release of every pin on O (below), the removal of
O (`pohunek plugin uninstall <package> --digest <O> --yes`, with `--remove-modified` exactly
when O's root is altered), and the follow-up after the removal. The follow-up is "run the
upgrade again" when the plain upgrade plans the runtime again (a reserved runtime that a
profile, hook or a session that does not pin O uses, or a Pi that keeps another enabled
official selection); for a Pi that keeps none it is the install of the release's package,
`pohunek plugin install runtime/packages/pi.tar.zst --catalog runtime/runtime-catalog.json --yes`
(`plugin update` with the same arguments when another Pi version is recorded, because
`install` selects only the first), whatever uses Pi, because the command installs and
selects by itself.

| State beside H | Outcome | Hint |
|---|---|---|
| Nothing selected, or H selected and its root missing or not loading; H enabled or disabled | gap `official_package_not_serving`, no package entry, profile left unbound | remove H, then the follow-up; Pi: install or update step |
| H unselected or selected, root altered | refusal with the root-invalid code | `--remove-modified` removal of H, then the follow-up |
| H selected and not official (hand-edited registry) | gap; refusal when its root is altered | remove H (`--remove-modified` when altered), then the follow-up (H is the obstacle whatever its source) |
| Another version X selected, enabled, root missing or not loading | gap | restore X with `plugin install`, or `plugin select <package> --digest <H>`; or, while H is not pinned, remove H with the follow-up |
| X selected, root altered | refusal for X | removal of X with `--remove-modified`, then the upgrade again, which names the removal of H |
| A non-official S selected | gap | `plugin select <package> --digest <digest>`; or, while H is not pinned, remove H with the follow-up |
| Pi without an enabled official selection (not planned without `--detect`), nothing selected or a non-official S | gap (plan, apply and `--detect`); an altered H is a gap in plan and apply and a refusal under `--detect` | the same renderer, so the Pi row above applies and no command fails beside H |
| Newer Pi X selected, root missing or altered | the existing refusal for X | unchanged |

A pinned O (a host profile holds its `digest`, usually beside its `package`, or a session record holds it) cannot
be removed: the registry refuses the removal while the pin stands. The hint then names the
pin first: "the host profile `<name>.toml` pins it" or "a session record pins it", "so the registry refuses
its removal until the pin is released", with the exit "remove the `package` and `digest`
lines from `<name>.toml` in the host profile directory" (the `digest` line is what pins) or "remove the sessions launched from
it" (no command releases a pin), and then the removal and the follow-up. A reserved runtime
that only the pinning session used gets no "run the upgrade again", because the plain upgrade
no longer plans it once the sessions are gone. A hint that offers
the removal of H beside another obstacle X does so only while nothing pins H. A reserved runtime that
is used only by `--detect` gets no command in a gap and the removal in a refusal; a reserved
runtime nothing uses gets "the fix is a release that gives the package a new version". A Pi
always gets the commands, because its install and select run by hand whatever uses it.
A profile that pins another installed version P keeps the command: the uninstall is accepted
with P retained, and the next apply installs the release's archive and repins the profile
from P.

The scenarios are the twelve
`<runtime>_judges_the_disabled_release_package_by_the_selection_state_part_<0-2>` tests
(claude, codex, hermes and pi; rows 1-23 are split over the three parts; plan,
`--detect` plan and apply, registry unchanged, profile pinned only in the kept rows),
`a_disabled_release_package_that_another_package_serves_is_refused_beside_an_unloadable_selection`
(the claim), `a_disabled_pi_selection_beside_a_third_party_server_is_a_gap_without_detect`
and `a_disabled_pi_selection_beside_a_third_party_server_is_reported_as_claimed` (a claimed
S), all in `crates/daemon/tests/ensure_runtimes.rs`, and
`install_refuses_an_identity_installed_from_another_archive` in
`crates/package/tests/registry.rs`. The holder cells are rows of one table in the same file,
run by the eight `the_holder_contract_table_holds_for_<runtime>_<first|second>_half`
tests (claude, codex, hermes and pi, one half of the rows each): each row runs plan, apply and `--detect`, counts
that the hint names exactly the commands the row lists, in order, runs every one of them as
the CLI sends it (the registry refuses the removal while the pin stands and accepts it after
the pin is released), and ends with the release installed and the profile bound (reserved),
the release's package present (Pi) or the chain of the next hint. Beside the table:
`an_unselected_altered_pi_holder_is_a_gap_without_detect_and_a_refusal_with_it`,
`a_runtime_planned_only_by_detection_with_an_altered_holder_is_refused_with_its_removal`,
`a_runtime_planned_only_by_detection_beside_a_holder_gets_no_uninstall_command`,
`a_newer_pi_selection_without_its_root_beside_a_holder_keeps_its_refusal`,
`a_detecting_plan_drops_an_unused_runtime_before_judging_its_holder`, the newer-Pi keep
`a_newer_pi_selection_beside_a_holder_of_the_release_version_is_kept_silently`, and the pinned
older version `a_profile_pinned_to_an_older_version_beside_the_holder_gets_the_whole_remedy`.

`pohunek service upgrade` and `pohunek service check` of an existing service run
a read-only preflight before any effect by invoking `pohunekd upgrade-preflight`
of the staged archive. That mode takes no other argument, is an internal contract
between the two binaries of one archive rather than a public client interface,
and prints one JSON document (`PreflightReport` in `crates/service-config`,
`report_version` 1): `store` (`state` `missing`, `up_to_date`, `would_migrate` or
`refused`, with `schema_from`, `schema_to`, `records`, `error_code`, `error`) and
`sessions` (per live session `session_id`, `verdict` `adoptable`,
`would_lose_recovery` or `would_not_be_adopted`, a stable `code`, and a human
`detail`, plus the owner-set `name` when there is one, and, for an at-risk
verdict of a loaded record whose code the daemon proves stable across its
startup, `acceptance_scope`: `v1:` and a SHA-256 digest of the facts a durable
acceptance stays bound to; it is absent for every other verdict and a reader
treats an absent or unknown scope as not accepted), `stopped_sessions` (the
same verdicts, plus `already_not_resumable`, for sessions whose runtime has ended
but that keep native resume; at risk under the same flag; a session, live or stopped, whose launch package digest a recorded catalog revoked gets `already_not_resumable` with code `package_revoked`, because resume refuses it on the running release too), `runtimes` (absent when the release carries no
`runtime/` tree; otherwise the `EnsureReport` of the release's official runtime
plan with `packages`, `profiles`, `integrations` and `refusals`), and
`unmanaged_workers` (ids of live worker journals the store has no record of; the
running daemon does not manage them either, so they never refuse the upgrade),
and `profile_warnings` (host profiles that load with a reduced guarantee, ordered
by `profile`, each with a `code` and a `detail` naming the profile and its
manifest; the code `profile_without_screen_readiness` marks an override manifest
without the idle rule on a screen region that its `screen_idle` base needs). The
field is omitted when empty and never refuses the upgrade or changes a verdict. A session that is neither `adoptable` nor `already_not_resumable` fails the command with the CLI error
code `service_upgrade_sessions_at_risk` unless `--accept-runtime-loss` is given;
a `refused` store fails it with `service_upgrade_store_unusable` and a preflight
that cannot run or be parsed with `service_upgrade_preflight_failed`, neither of
which the flag overrides. The official runtime step adds five codes, none overridden by `--accept-runtime-loss`: `service_upgrade_runtimes_refused` (the release's plan cannot be applied; nothing was stopped), `service_upgrade_runtimes_failed` (the release's runtime step did not produce a finished report), `service_runtime_backup_invalid` (a registry, catalog state or host profile cannot be backed up exactly), `service_staged_runtime_invalid` (the release's `runtime/` tree is not the layout the release assembles, or a sealed release lists a `runtime/` file it does not carry), and `service_upgrade_runtimes_unconfirmed` (the step's daemon run could not be ended and its exit confirmed, so the upgrade is kept and not rolled back). The `--json` success reports of both commands carry
`preflight` (the report, or `null` when no preflight ran) and
`accepted_runtime_loss` (boolean, true only when sessions were at risk and the
flag accepted them), and the omitted-when-empty groups `previously_accepted`
(at-risk verdicts an earlier upgrade accepted with the identical scope, which do
not block) with `previously_accepted_at` (that upgrade's version),
`durable_acceptance` (accepted now and recorded for the next upgrade) and
`one_time_acceptance` (accepted now, with no scope to bind them). The completed
upgrade replaces `<state>/pohunek/service-accepted-risks.json` with the scoped
verdicts of its final gate; `service check`, a refusal, a failure and a rollback
never write it, and an unreadable or unsafe file fails with
`service_accepted_risks_invalid`. The preflight reads the store, the worker
journals and the process table only; it never connects to a worker socket. A
live session whose worker journal names a release before 0.33.1, or no release,
is `would_not_be_adopted` with code `worker_marker_legacy`. A live session that
can resume natively and whose launch pin names a runtime source the new
binary does not serve (resolved as resume resolves it, against that binary's
built-in runtimes and the installed packages: a built-in it does not ship, or a
package digest that is not installed) is `would_lose_recovery` with code
`runtime_source_not_served`; its `detail` names the resume error and the
migration to a new session. A built-in pin that the official package serving its
alias adopts is `adoptable` instead. Every
live session, whether or not it can resume, is also judged with the mutation
guard: one whose runtime resolves nowhere on the new binary (a built-in it does
not compile in while no package serves the alias, `runtime_builtin_removed`, or
a runtime that is not installed) is `would_lose_recovery` with the same code,
and its `detail` says every interaction (input, attach, resize, rename,
metadata) is refused until the runtime is installed, naming the official
package install for a removed built-in. A live or stopped session whose host
profile resume would refuse (the profile is missing, or its frozen revision
changed by more than the migration pin) is `would_lose_recovery` with resume's
code (`agent_profile_missing`, `agent_profile_changed` or
`agent_profile_revision_unavailable`), and a stopped session record the new
binary cannot load is `would_lose_recovery` with `record_unreadable`. A recovery
binding that waits for the runtime registry to complete its launch spec is
repaired first, as startup repairs it, over the profiles and runtimes the new
daemon will have (read-only: nothing is written), and is then judged like any
other binding. A binding the repair cannot complete (the agent no longer
resolves, runs on another runtime, declares no native resume or another
reference kind, or its launch pin names a source the new daemon does not serve)
is `would_lose_recovery` with `native_recovery_unrepairable`; it has no
acceptance scope, so accepting it is one-time. `native_recovery_unverified`
reports the same binding only from a daemon older than this repair, which judges
a rollback. A session
whose frozen program resume would not find is `would_lose_recovery` with
`agent_binary_missing`. A stopped session whose conversation is absent from its declared store
(`agent_native_reference_missing`), or whose stored reference is malformed, is
`already_not_resumable` with resume's code when the upgrade does not change the
check, which then needs no flag. A relocated store (`agent_native_store_relocated`)
or a store-condition refusal (`agent_native_reference_missing` from an unresolvable
root, a scan limit or a changed store) is `would_lose_recovery` with resume's code,
because the running release may detect it differently. A reported reference (one the runtime reports rather than the launch
assigns) keeps its check across the upgrade only when the preflight can show it identical: a package pinned to the session's digest, which
content addressing fixes, or a built-in that the upgrade adopts from a 0.34.0 to 0.34.2 store (store schema 5) whose adopted package declares
the existence check of the v0.34.2 golden. Any other reported reference is `would_lose_recovery` with resume's code and a detail that names the
reason: a built-in the upgrade does not adopt, an adopted package from a store that is not schema 5, or a package whose check differs from the
golden. A reported id of an `assigned` runtime whose conversation file is missing is `already_not_resumable` with resume's code and needs no flag: the running release only starts an empty conversation under it, so the upgrade loses nothing and every later preflight reports the same verdict. Hermes has no golden here, so its reported references are fail-closed too. A stopped session whose reference the preflight budget
reached before its check is `would_lose_recovery` with `reference_unverified_within_budget`: the reference is not known to be present, so it is
never adoptable, and the detail gives the number of such sessions in the report. The budget is 20 seconds by default, bounds the version probes and
the reference checks together, and is raised with `service upgrade|check --preflight-budget <SECONDS>` (1 to 300; the CLI's preflight deadline
grows with it). The flag reaches only this release's upgrade preflight: a rollback's preflight runs the previous release's daemon with the default
budget. The flag is sent to the daemon as `--probe-budget-secs` only when it differs from the default. An installer user (`packaging/install-daemon.sh`) cannot pass a budget, so it runs the archive's own commands: `<archive dir>/pohunek service check --preflight-budget <SECONDS>`, then `<archive dir>/pohunek service upgrade --from <archive dir> --preflight-budget <SECONDS>`. The wrapper runs both under `pohunek service lock` and passes `--accept-runtime-loss` to both when given (`--no-assistant-package` goes to `service upgrade` only); after a successful run it prints the hook asset step (`pohunek integration doctor` and `pohunek integration install --agent <agent>`), which a direct `service upgrade` does not print.  For a runtime that declares a version probe, the
preflight runs the same isolated, bounded probe resume runs (the frozen program
with the probe's arguments, a private `HOME` and working directory), so
`service check` executes those programs. It writes no pohunek state. Identical
probes (same program, `PATH` and package) run once, and all probes of one run
share a budget below the installer's preflight deadline; a session whose probe
the spent budget cuts off is `would_lose_recovery` with `probe_budget_exhausted`.
The release plan is judged only when the installer passes `--release-plan` (the
upgrade's own gates and `service check` of an upgrade); without it, as for a
rollback, which never applies the plan, the preflight judges the installed
packages only. The preflight runs with the `PATH` the daemon job runs with, byte
for byte: the one `service.toml` records; else, on Linux, the systemd user
manager's `Environment` `PATH`. On Linux a drop-in of the daemon unit replaces either one (an `Environment=PATH=` entry, or for the manager's `PATH` an
`ExecSearchPath=`; the install replaces the unit file itself and keeps its drop-ins); a drop-in that replaces a recorded `PATH` is named in a
`warning:` line. A drop-in's `Environment=` also replaces the manager's value of an allowlisted store variable the daemon reads (such as `CLAUDE_CONFIG_DIR`),
and `UnsetEnvironment=` removes it. The command is refused with `service_manager_environment_unavailable`, naming the file or directive, and
before any effect, when: a drop-in sets, resets or removes a bootstrap key (`HOME`, `XDG_*`) or resets `Environment=`; an `EnvironmentFile=` sets `PATH`, a bootstrap key or an
allowlisted variable (move it to a drop-in `Environment=` line), is a wildcard, or is an unreadable or non-regular required file; `PassEnvironment=` names `PATH` of an unrecorded
job or an allowlisted variable no drop-in assigns; `UnsetEnvironment=` names `PATH` or a bootstrap key; the unit is masked or broken; a setting is in a form the CLI does not
read (an escape sequence, a specifier, a quote never closed); the bus is unreachable or the unit's properties cannot be read, whether or not the job records its `PATH`
(`--accept-runtime-loss` does not override it); or a drop-in of a loaded unit could not be resolved the same way once the unit is removed, which the loaded gate refuses upfront because a
rollback or config migration removes the unit and resolves again from its drop-ins alone (a unit with drop-ins but no unit file yet is read from them; see
[the runbook](knowledge/runbooks/update-after-release.md#the-journal-of-an-interrupted-upgrade) for the full list of refusals and the reading rules, including the odd/even rule for a trailing
backslash run). On macOS the job's `PATH` is launchd's active one:
the domain's `environment` `PATH` (`launchctl print gui/<uid>`, set by `launchctl
setenv`), else the `default environment` of the loaded job (`launchctl print
gui/<uid>/<label>`), else, for a job that is not loaded, the launchd default an
upgrade journaled while the job was loaded and the host has not rebooted since (the
journal records the boot session UUID; after a reboot the persisted configuration decides only
when `user.plist` was last modified before the current boot; a forward gate refuses one modified later, or without a
readable time, and a rollback goes on with it as a stand-in and a `warning:` line, or with launchd's standard `PATH`
when its content cannot be read; without a marker the persisted value must also equal the journaled one),
else, with no journaled default, the persisted launchd configuration when it is older than the boot (by the
configured margin; no `user.plist` means launchd's standard `PATH`), and otherwise (newer than the boot, or a time that cannot be read) a
forward gate is refused and a rollback goes on with the persisted value and a `warning:` line. A rollback judges with the same order,
so the `PATH` it uses is the one the restored job gets where launchd can still
report it; the `warning:` line says that the `PATH` is a stand-in, because no launchd default `PATH`
that is known to apply was available. An
unrecognized `launchctl print` output refuses the upgrade with `service_manager_environment_unavailable`.
On macOS a job whose launchd variables cannot be read takes none: any job when launchd has
no `gui/<uid>` domain, as without a GUI session (a job without a recorded `PATH` then takes the
persisted launchd configuration's `PATH`). `service check` is not refused: it prints a `warning` that
native references are judged at the default store locations, so a verdict may read
`already_not_resumable` or `would_lose_recovery` for a conversation stored under a variable-set
location, or `adoptable` for one present only at the default location. When such a judgement
covers a stopped session, whose native reference check reads a store location, `service upgrade`
and a rollback refuse it with `service_manager_variables_unread` (macOS only) before any effect, unless
`--accept-runtime-loss` is given; a judgement without stopped sessions does not depend on those
variables and proceeds with the warning. The
preflight resolves programs with the daemon's own resolver, which skips an
untrusted candidate the same way at launch. See
[update after release](knowledge/runbooks/update-after-release.md).

Identity hooks prefer the owner-private worker endpoint so an accepted launch
or active identity is retained while the daemon is unavailable. Notification
hooks continue to use the public daemon socket; notifications produced during a
daemon outage are not durable. `POHUNEK_DAEMON_ID` remains additive compatibility
data but is not the stable runtime identity and must not be used for
self-feedback decisions by new clients.

When the worker-private native-identity claim cannot be delivered, shipped
Codex and Claude hooks fall back to the public `session.report_native_id`
method, which the daemon attests against the session's PTY root (see the
native-id report attestation rules above). A hook is a child of the agent, so
that fallback is refused with `native_report_unattested`; the native reference
is recorded only through the worker hook socket. The origin-session guard deliberately allows
this lifecycle report to target its own session. Its
strict params are `session_id`, `worker_instance_id`, `agent`, non-zero `pid`, decimal
string `pid_start_identity`, decimal string monotonic `sequence`, RFC 3339
`expires_at`, `native_session_id`, and optional `transcript_path`. The daemon
records only an unexpired claim for the current logical session/runtime whose
agent matches the frozen launch profile or base kind, whose PID and kernel
start identity match the launch process, and whose sequence is newer than the
last accepted claim. Stale runtime, PID reuse, expired, duplicate/out-of-order,
wrong-provider, and wrong-session reports are ignored. Native identifiers and
transcript paths are redacted from `Debug` and must not enter logs or errors.
The claim lifetime is capped at 60 seconds from receipt.

```json
{
  "session_id": "s-42",
  "worker_instance_id": "runtime-42",
  "agent": "codex",
  "pid": 4242,
  "pid_start_identity": "7",
  "sequence": "1",
  "expires_at": "2026-08-04T10:00:00Z",
  "native_session_id": "provider-native-id"
}
```

The result is exactly `{"recorded":true}` or `{"recorded":false}`.

`session.report_agent` accepts the nested agent `source`, `agent`, optional
`activity`, optional `seq`, optional `pid`, and optional active native metadata.
`seq` is a decimal string. A session keeps the protocol version of its launch
(`POHUNEK_PROTOCOL_VERSION`), so a session launched under protocol 4 stops
reporting after a daemon upgrade to protocol 5 (its hooks announce `4..=4` and
are refused) until it is relaunched. `pid` is the OS process id for the active nested agent. When present, the daemon
binds the active claim to that process and clears the claim when procwatch sees
the process exit. The shipped integration state hooks use the current
`EXPECTED_INTEGRATION_VERSION` (`crates/protocol/src/integration.rs`) as
`POHUNEK_INTEGRATION_VERSION`, run their interpreter in isolated mode (`-I`,
so the session working directory never shadows the standard library), read the
worker instance from `POHUNEK_WORKER_INSTANCE_ID`, read
provider JSON through a bounded direct pipe without staging it on disk, and send the hook process's parent PID on
`SessionStart`. An installed hook whose content differs from the shipped asset,
for example one of an earlier release that reads another environment name,
is reported by `integration.status` as
`outdated` with `reinstall` recovery, and by `integration.doctor` as an asset
finding, until it is reinstalled. `POHUNEK_WORKER_INSTANCE_ID` is the only
worker-instance marker: a worker sets it on every child and strips every
inherited `POHUNEK_*` variable from them, and the hooks, the process inspectors
and the process sweep read no other name. Workers of releases before 0.33.1
mark their children with another name, so the daemon does not adopt such a
live worker (`incompatible`, `worker_marker_legacy`), and a sweep of a
session's runtime never signals a process that carries that session's
`POHUNEK_SESSION_ID` and `POHUNEK_WORKER_ID` (set only by a worker) but no
worker-instance marker: it leaves the process running and the cleanup
unconfirmed. A lifecycle hook the daemon runs for the session carries no
`POHUNEK_WORKER_ID` and is ignored by the sweep. An operation refused on such a
session (`session.stop`, `session.resize`, input, attach) keeps the state's code
`worker_protocol_incompatible`, names `worker_marker_legacy` in `msg`, and its
`recover` says to remove the session with `pohunek session rm` and accept
losing its runtime: the release that started such a worker is outside the
supported upgrade window, and the daemon does not notice when it ends.

`session.report_agent` also accepts two optional fields that bind a report to
the agent process. `pid_start_identity` is the kernel process-start identity of
`pid`, spelled as a decimal string like in `session.report_native_id`; the
daemon reads the identity of the process behind `pid` and answers
`recorded: false`, changing nothing, when the report names an identity without a
`pid`, when no process runs under the `pid`, or when the process started
differently. A confirmed identity binds the active claim to that exact process
without waiting for procwatch to observe it. `monotonic_sequence` is a decimal
string on the session host's `CLOCK_MONOTONIC` clock, the clock the worker hook
path orders reports with. It is a separate field from `seq`, which stays the
wall-clock value that orders the memory-only path, and the daemon does not
compare the two. The shipped Claude, Codex and Hermes reporters send both
fields on their daemon-socket fallback. A report that names a `pid` without a
`pid_start_identity` while the session's active claim is journaled by the worker
is bound by the identity the host reports for the `pid` now, so it replaces that
claim only from the same process with a newer `seq`; a `pid` the host cannot
read binds nothing. A report that carries `pid` and
`monotonic_sequence` for a live session whose worker speaks protocol 8 or newer is
forwarded into the worker, which validates and journals it before the daemon
answers: `recorded: true` then means the identity is durable, and
`recorded: false` also covers a report the worker refused (a process outside the
session, a reused pid, an older sequence than an earlier claim of the process).
Any other report, and any report whose forward failed, is held in memory only
and answers as before.

`session.release_agent` accepts the same `source`/`agent` identity plus an
optional `seq`, and the same optional `pid`, `pid_start_identity` and
`monotonic_sequence`. A release that names an identity the host contradicts is
ignored (`released: false`); a release whose process has already exited is not
checked and still applies, except that a release the daemon cannot forward never
ends a claim the worker journaled (`released: false`). A release clears only the current matching active-agent claim;
stale releases do not clear newer reports. Claude installs a `SessionEnd` state
hook that sends `session.release_agent` with a fresh timestamp sequence, so
clean exits normally clear active state promptly. Codex has no installed
session-end release path because its `Stop` hook is turn completion, not process
exit; procwatch remains the Codex release backstop.

### Project candidates

`project.candidates` proposes repositories so a client can offer them to
`project.add`. It never registers a project and never writes.

- **Sources.** `pohunek` reads the working directory of each session pohunek
  owns on the host (stopped sessions included, observed external processes
  excluded). `history` reads the agent CLI history that the installed runtime
  packages declare in their `[transcripts]` table (`dir` below the runtime's
  config home, parser `jsonl-head-v1`); no other location is opened. Without
  `history` in `sources` no history file is opened. The `history` source is
  served on the local control socket only; a remote connection that names it
  gets `local_only_method` before anything is read. The `history` source also
  needs an absolute `HOME` other than `/` in the daemon's launch environment to
  bound the scan; without one the call fails with `candidates_home_unavailable`
  (class `daemon`), and setting `HOME` for the daemon is the recovery.
- **What is read.** From each history file only the head is read, within the
  daemon's byte and record bounds: the working directory of the first record
  that carries one (a top-level `cwd` key, or for the first record the runtime's
  declared `cwd_path`) and the file's modification time. No other field of a
  record is kept, returned or logged, and no message body is interpreted. A
  value that is not an absolute path of plain components is skipped.
- **No symlink is followed** below a history root: a linked directory is not
  entered and a linked file is not opened. Files are opened relative to
  directory fds with `O_NOFOLLOW` on every component below the history root;
  the root itself is opened by its canonical path. An intermediate directory
  below the root replaced by a symlink between the walk and the read is
  refused.
- **Bounded listings.** One directory listing keeps at most the remaining
  entry budget, the newest names first, and the deadline is checked while
  listing; a cut listing ends the walk with the entries kept and is named in
  `limits_reached` (`entries` or `time`), never a silent partial result.
  The entries kept are the newest names among those collected up to the
  budget: a full collect-and-sort of an oversized directory would defeat
  the bound, so the walk keeps a bounded top set and reports the cut.
- **Resolution.** Each working directory resolves to its repository once; the
  main checkout and every linked worktree collapse to one candidate keyed by the
  git common dir. `origin` is the `origin` remote URL with any userinfo
  removed (`https://user:token@host/o/r` is returned as `https://host/o/r`); the
  user name of an scp-style `git@host:path` remote is not a URL userinfo and
  stays.
- **What is dropped.** A history path outside the user's home, a path that no
  longer exists, a path in a temporary directory (`/tmp`, `/var/tmp`,
  `/private/tmp`, `/private/var/folders`, `/dev/shm`, the daemon's temporary directory) and a path
  outside a git repository are counted in `dropped` and never named. The home
  restriction applies to history paths only; a pohunek session is a directory
  the user started on purpose. A pohunek session whose directory is gone, or
  that git can no longer resolve to a repository, is dropped too, so a listed
  candidate's `exists` reports whether `repo_root` is still there at the time of
  the scan.
- **Bounds.** The scan is bounded in files, directory entries, head bytes,
  records per file and time; a file whose head holds no working directory within
  the record bound contributes nothing. The daemon sets the bounds; a client cannot raise
  them. A bound that is reached ends the scan early with the candidates found
  so far and is named in `limits_reached` (`files`, `entries`, `line_length`,
  `time`), never as an error. A newer daemon may name a bound this client does
  not know; it reads as `unknown`.
- **Counting.** `history` counts session files. A directory named like a
  sibling session file (a Claude conversation's `subagents/` logs) is not
  entered, so auxiliary logs do not count as sessions.
- **Ordering.** Candidates are newest activity first.

### Host-wide loss recovery

`session.loss_groups` is the read side of recovering the sessions a host lost
together, for example after the host ran out of memory. It changes nothing:
recovery is the existing `session.resume`, called by the client once per
member. The Rust client's `Client::session_loss_groups` and
`Client::recover_sessions` implement the loop; the TypeScript SDK exposes the
same pair as `sessionLossGroups` and `recoverSessions`.

- `recover_sessions` resumes the ids in the order given, one `session.resume`
  at a time, with `accept_profile_change` as the owner's decision. It never
  stops early. Each member ends as `recovered`, `refused` (the daemon refused,
  or the call failed before an answer), `skipped` (`session_runtime_not_recoverable`:
  the session was no longer lost when its turn came, for example after a
  concurrent resume), or `outcome_unknown` (`session_resume_outcome_unknown`:
  the daemon did not answer in time and the resume may still complete; inspect
  the session before retrying).
- The sequencing is deliberate: a host that just ran out of memory is not asked
  to relaunch many agents at once. Memory budgeting is not part of this flow.
- A `preflight` member's outcome is what `session.resume` would decide when the
  preflight ran. The state can change before the resume, and the resume runs
  its checks again, so the outcome is not a reservation.
- The `loss_detected_at` and `loss_group` fields of the runtime drive the
  selectors. A loss recorded before those fields existed has neither: it is
  listed in `ungrouped`, matched by no `since` or `group` selector, and
  recovered only when its id is named.

#### The crash-recovery note

A resume of a **lost** runtime writes one note into the relaunched agent's
terminal, so the agent learns that the runtime it ran in was lost and that the
background shells, subagents and monitors of that runtime ended with it. The
agent never saw the loss itself: a native recovery relaunches it into the
conversation it already had. A session resumed after a clean exit is not
recovering a crash and gets no note.

- Which note a relaunch gets is layered: `recovery_note: false` in the request
  turns it off whatever the configuration says, then the session profile's
  `[recovery_note]`, then the host `[recovery_note]` of `service.toml`, then the
  core default, which submits one line. `mode` is `off`, `prefill` (typed at the
  prompt, not submitted) or `submit`.
- The note is rendered from the record of the runtime that was lost, never from
  the session that replaced it. The variable set is closed: `session_id`,
  `session_name` (the name, else the id), `loss_detected_at`, `lost_at` (the
  recorded end of the worker, else `loss_detected_at`), `cause`, `cause_code`,
  `last_activity_at` (the verified transcript activity of the lost
  conversation) and `recovered_at`. A detail the record does not carry reads
  `unknown`, and no transcript content and no environment value ever enters a
  note. A template naming another variable writes nothing and reports
  `template_invalid`; the resume itself still succeeds, the answer already says
  so, and `pohunek doctor` reports the same list of unknown variables for the
  host template and for every installed profile template. A delivery belongs to
  the runtime generation it started for, so a runtime lost again and replaced
  neither receives the older note nor loses its own state to it.
- The daemon waits for the resumed agent to show an editable prompt, at most
  `ready_grace_ms` (default 5000 ms). No prompt by then drops the note
  (`not_ready`), and an agent waiting at an approval dialog reports `blocked`, so
  nothing is ever typed into a dialog. A note that could end its own terminal
  framing — any ESC or other C0 control byte except LF and TAB, or a multi-line
  prefill on a runtime without bracketed paste, where the first line break would
  submit it — is refused (`refused`) without writing anything.
- `session.resume` never waits for the note: it answers with
  `SessionInfo.recovery_note: "pending"` (or `disabled` for an off note) and a
  daemon task settles the state afterwards, reporting it through `session.list`,
  `session.inspect` and a session event. The state is live-only and is never part
  of a stored record.
- The Rust `Client::recover_sessions` and the CLI's `session recover` wait until
  each member's note leaves `pending` (at most 60 s, in `session.list` reads four
  times a second) before resuming the next one, so a recovery loop types one note
  at a time instead of stacking prompts. The wait never fails the member.
  `--no-recovery-note` on `session recover` and `session resume` sends the
  per-call opt-out.

#### The note of a move

The first start of a moved session writes one note into its agent: the host it
came from, the new directory and branch, the old worktree path, what did not
travel (ignored files, submodules, unchanged LFS files, stashes, other branches
and submodule commits no remote has), the background work the move
ended, and whether `post-create` ran. It ends with "continue if work remains"
when the session asked for the move itself, and with "wait for their
instruction" when the owner started it. A move that stopped the agent and then
did not happen tells the restarted agent the same way, with the work that ended.

The note follows the mode, the opt-out, the readiness wait and the states of the
crash-recovery note, which it replaces on a start where both apply. Its text is
fixed, one line. It stays owed until it is typed or switched off: a start that
fails, or one whose agent shows no editable prompt in time, leaves it to the
next start, and staged move data older than the `[move]` age limit drops it.

### Session and Project Filters

`session.list` and `project.list` filters are exact-match predicates combined
with AND semantics. Session `agent` filters match the immutable launch profile
or base kind, and also match the current `active_agent` profile or base kind
when a nested agent has reported itself. They are tagged objects, for example:

```json
{
  "filters": [
    {"key":"state","value":"running"},
    {"key":"agent","value":"codex"}
  ]
}
```

With the example above, a shell session that currently has
`active_agent: "codex"` also matches `{"key":"agent","value":"codex"}` even
though its launch `agent` remains `shell`.

Session metadata filters use the same opaque string keys and values as
`session.set_metadata`. `metadata_eq` matches one key to one exact value;
`metadata_has` matches when the key is present, including when its value is an
empty string. Their tagged shapes are:

```json
{"key":"metadata_eq","value":{"key":"ticket","value":"ABC-1"}}
{"key":"metadata_has","value":{"key":"ticket"}}
```

The `spawned_by` predicate carries a session id and matches the sessions whose
recorded `spawned_by.session_id` equals it:

```json
{"key":"spawned_by","value":"s-parent"}
```

The recorded `daemon_id` is not compared, because a session id is unique on its
own and the daemon id of a spawner can be an earlier instance. A daemon that predates the predicate
refuses the unknown tag with a typed `bad_request`, never an unfiltered list, so
a caller that stops the children of a session cannot act on every session of an
older host.

Metadata predicates combine with each other and all other session predicates
using AND semantics. The daemon applies the same key and value validation used
by `session.set_metadata`; it does not interpret or normalize either string.
They filter the sessions returned by the existing list operation without
changing its visibility or response constraints. 

### `NotificationRecord`

Important fields:

- `id`: stable host-local notification id.
- `source`: sanitized producer identity with `provider`, `provider_event`, and
  `host_local_source_id`. Provider hooks use `codex` or `claude`; daemon
  projectors use `pohunek`, and the memory-pressure records use `pohunekd`.
- `kind`: `agent_blocked` or `approval_required` for session attention, and
  `system` for the daemon's memory-pressure records (see
  [Memory-pressure records](#memory-pressure-records)). The wire enum also decodes
  `turn_completed`, `session_finished` and `error`, which earlier releases
  stored; the daemon never creates or lists them.
- `severity`: `info`, `success`, `warning`, `error`, or `action_required`.
- `status`: `unread` or `acknowledged`. The enum also decodes `read`,
  `archived` and `deleted` from earlier releases; the daemon never emits them.
  A `severity` or `status` a newer daemon defines reads as `unknown` on the Rust
  client and the CLI, so `notifications watch` keeps streaming past such a
  record; an `unknown` status matches neither `--unread` nor `--status`. The daemon never
  emits `unknown`, rejects it in params and in its notification store, and the
  hidden variant is not in the TypeScript types.
- `title` / `body`: bounded, sanitized user-facing text. Notification payloads
  must not contain raw terminal output, prompts, secrets, environment dumps, or
  full tool results.
- `metadata`: safe producer tags. The daemon accepts at most eight entries, with
  values at most 512 characters, and only allowlisted keys: `action_url`,
  `detail_url`, `provider`, `provider_event`, `reason`, `summary`,
  `hook_event_id`, `matcher`, `tool_name`, and the loss-cause tags `cause`,
  `oom_killer`, `memory_peak_bytes`, and `loss_cause`. Secret-shaped keys such as
  `token`, `secret`, `password`, `api_key`, `authorization`, and `cookie` are
  rejected.
- `session_id`: optional linked session id. It is shape-validated when supplied
  by `notification.create` and may point to a session that no longer exists.
- `agent_kind`, `project_id`: optional display and filtering context;
  `agent_kind` is a `RuntimeRef`.
- `source_id`: optional producer-specific id used for idempotence within one
  source namespace. The managed Claude and Codex hooks send
  `hook:<agent>:<session id>:<provider event>:<event id>` (without the session
  id when the hook has none, and `hook:<agent>:sha256:<digest>` when the key
  would exceed 256 characters). The event id is the payload's `hook_event_id`,
  `event_id` or `id`, else a random per-invocation value that the worker route,
  the daemon fallback and every retry of that invocation share, so two sessions
  never merge and one invocation never creates a second record. The store's
  merge is unchanged; hooks installed before this key existed keep their old
  key until `pohunek service upgrade` reinstalls the integrations the new
  release lists (a manual `pohunek integration install` is needed only for
  homes the upgrade plan does not list).
- `dedupe_key`: optional source-independent id for one logical event. Session
  attention notifications use `attention:<session_id>`. `turn:<session_id>` is
  reserved for the turn reports of installed hooks, which are not stored. The
  `memory_pressure` prefix is reserved for the daemon's memory-pressure records
  (`memory_pressure:warning` and `memory_pressure:critical`); `notification.create`
  refuses it with `invalid_notification_dedupe_key`.
- `acked_at`: set when the record resolves. `read_at`, `archived_at` and
  `deleted_at` only appear on records an earlier release wrote.
- `hook_admitted`: optional boolean, omitted when false. `true` when the daemon
  admitted the create as a hook claim of its session's runtime (see the source
  ranking below). Older clients ignore it. The notification store records this
  with format 2; a daemon reads format 1 stores unchanged, ranks their
  records without the key by provider name, and rewrites the marker to 2.
- `turn_started_at`, `turn_duration_ms`, `session_metadata`: optional, only on
  a `turn_completed` record an earlier release wrote. They are not produced
  any more and a producer cannot send them.
- `superseded_by`: optional replacement link on records an earlier release
  wrote.

A notification store this build cannot use safely (`notifications/format.json`
names a newer format or cannot be read, or an action line cannot be decoded)
does not stop the daemon. Every notification RPC then
answers the `daemon` error `notifications_unavailable` with a recovery hint (a
create with an invalid session id or reserved dedupe key reports that validation
error first), the
notification files are left byte for byte as they were, and producers neither
write nor compact until a build that reads the store runs or the `notifications`
directory is moved aside. A hook or projector turn report is refused the same way, but its turn
signal still reaches `session.wait_turn`.

`notification.list` sorts by `created_at` descending, then `id`, and returns
attention records only. `NotificationListParams` can filter by status, kind,
severity, provider, session id, and creation time range, plus `limit` and
`cursor`.
A result whose records do not fit one control line answers
`runtime/notification_list_too_large` instead, with a recovery hint to request
fewer records with `limit` and follow `next_cursor`; `next_cursor` is set only
when `limit` cut the result. A caller that omits `limit` gets the whole
matching set only while it fits one response, so a client that must list a
growing history pages. `pohunek notifications list` without `--limit` does so:
it follows `next_cursor` with pages of 200 records and halves the page size
when the daemon answers `notification_list_too_large`. A daemon of an earlier
release sends a line longer than the control-line limit instead, which ends
the connection; the listing then starts again from the first page at half the
size on a new connection, so no cursor crosses connections.

### Memory-pressure records

On Linux the daemon's memory watcher creates one `system` record when it enters
a level: `memory_pressure:warning` at severity `warning`, or
`memory_pressure:critical` at severity `error`. The record has no `session_id`,
source provider `pohunekd`, and a body that names the signals crossed, the Shmem
held by tmpfs (killing processes does not free it), and the top sessions by id
and agent kind with their current and swap bytes; it carries no prompt or
terminal output. Escalation to critical acknowledges the warning record. A fall
from critical back to warning acknowledges the critical record and raises a
fresh warning record, so one record stays open while the host is squeezed.
Recovery acknowledges the open `memory_pressure` records, and each change is a
`notification_updated`. A restarted daemon first acknowledges the records the
previous run left open and raises its own when the pressure persists. These records are not session attention. Only the
daemon creates them, and `notification.create` refuses the reserved
`memory_pressure` dedupe prefix. macOS does not sample memory pressure.

### Notification lifecycle

The inbox holds session attention and the memory-pressure records above. A turn
end (`turn_completed`) and a turn error (`error`) are turn signals for
`session.wait_turn`, never records. The daemon does not derive
`session_finished` or `error` records from session state either; `session list`
shows the state.

The notification timings are the optional `[notifications]` table of
`service.toml`, read at start:

- `attention_dedupe_window_secs` (default 120): window within which a provider
  hook and the daemon projector reporting the same attention moment collapse
  into one record.
- `attention_debounce_secs` (default 5): how long a session attention or turn
  signal is held before it may surface.
- `record_ttl_secs` (default 1209600, 14 days): a resolved (`acknowledged`)
  record is removed this long after it resolved. Open records never expire.
- `record_sweep_interval_secs` (default 3600): the interval of the retention
  sweep, which also runs once at start.

The `subscribe` stream settings are the optional `[subscriptions]` table of
`service.toml`, read at start; a key equal to its default is not written:

- `session_event_capacity` and `notification_event_capacity` (default 128, 16 to
  65536): events each broadcast channel holds before a slow reader loses the
  oldest. A subscriber then gets `subscription_lagged`; the same channels also
  feed the event journal and the notification projector, which record a gap when
  they lag.
- `heartbeat_min_ms` and `heartbeat_max_ms` (default 1000 and 60000, each 10 to
  3600000, minimum not above maximum): the `heartbeat_ms` range `subscribe`
  accepts, advertised as `subscribe_heartbeat` in `host.inspect`.

The sweep rewrites `notifications.jsonl` through a temporary file and an
atomic rename, so a crash leaves the old or the new file whole. It removes
every record of a kind the inbox no longer holds and every deleted record
besides the expired resolved ones, and copies the old log once to
`notifications.jsonl.pre-format-3` first. Format 3 no longer has a
`policy.json`; the file of an earlier release is ignored. Each removed
attention record emits `notification_deleted`.

`notification.create` accepts every kind. An attention kind follows the rules
below. `turn_completed` and `error` from an admitted hook claim of a held
session become turn signals; the answer carries the minted record with
`created: false` and nothing is stored. Any other kind is accepted and dropped
the same way, so a hook of an earlier release never sees an error for a report
the daemon no longer keeps.

A record ranks as a provider hook when the daemon admitted its create as a hook
claim (the record's `hook_admitted`, below), or when its `provider` is an
identity provider of a registered hook schema (today `shell`, `codex`, `claude`,
`hermes`, `muse`, and `cline`, matched case-sensitively), which is the rank of a
session-less create from those providers and of a record stored before the
marker existed. `pohunek` and `daemon` rank as daemon projectors. Every other
producer ranks as a user/external source.

`hook_admitted` is set by the daemon alone, never by a producer: a key a create
carries for it is ignored. A session-scoped create from a listed hook provider
is checked against the session's hook schema and refused when it is not
admitted. A session-scoped create whose `provider` is the id of the held
session's own runtime, spelled verbatim, and which that runtime's hook schema
admits, is a hook claim too: it is stored with `hook_admitted: true`, ranks as a
provider hook, upgrades the projector's attention record in place, and is a turn
signal like a listed provider's. Such a create that is not admitted (the runtime
names no schema or the schema does not admit the action, the name only
normalizes to the runtime id, the session is unknown, or the runtime is another
session's) is no hook claim and is not refused: it is stored unmarked and ranks
as a user/external source. With `retryable_admission: true`, a runtime whose
worker could not report its schema in time answers `hook_schema_unavailable`
like a listed provider does.

Provider hooks have higher source priority than daemon projectors for the same
`attention:<session_id>` key inside `attention_dedupe_window_secs`. Every
`notification.create` on an `attention:<session_id>` key is deferred, so it
answers `created: true` with a minted id; the dedupe happens when the debounce
flush commits the record. A provider hook record then upgrades an existing
projector attention record in place and emits `notification_updated`. A
projector record for a key that already has a provider-backed record is
dropped. Provider hooks of equal rank dedupe against each other. A dropped
record never persists and emits no event, so its minted id is never listed.
User/external sources do not automatically supersede provider records. While
records for one session key are held pending in the debounce window, the
higher-ranked record is kept and an equal-ranked later record replaces the
earlier one, so a provider hook report pending beside a user report is the one
committed.

Removing a session resolves its attention records like a terminal state does
(below). Once after
startup reconciliation, the daemon acknowledges every open attention record
(`unread` or `read`) whose session is absent from the registry, is `stopped`,
`done` or `failed`, or runs on a `lost` runtime, so a record the previous
daemon left open across an upgrade or a host restart is never listed as unread
for a session that no longer waits. A session that is still live keeps its
record whatever its activity: only a `working` transition the running daemon
observes resolves it. Each acknowledged record emits
`notification_updated`, the signal for a client to dismiss a shown
notification.

When a session enters `working`, or reaches a terminal lifecycle state, the
daemon resolves `attention:<session_id>` and `turn:<session_id>`. Pending
records and signals with those keys are dropped before they ever persist, and
already-visible unread matching records are acknowledged with
`notification_updated`. An `idle` observation from the screen or the title does
not resolve attention, because a live approval prompt can be technically idle
while still requiring owner input. An `idle` observation from the program's
status channel (`state_source` `osc_progress`, which an OSC 7501 record
reports) that follows a `blocked` one does: the dialog closed (Esc, a denial,
an automatic denial). A `blocked` reading that names a different kind than the
one already derived replaces the attention record. A `blocked` record that names no kind is reported with the kind
`unspecified`, also under a dialog the screen rules read, so an `idle` record
after it resolves the attention record; a dialog only the screen saw carries no
kind and stays open. After a `blocked` record or a `blocked` reading with a
kind, the program reports its own turns: `working` with `state_source`
`process` (output no detection rule names, such as the program redrawing its
screen after its status record was dropped) does not resolve that attention
record, however the terminal split the output; the next `working` from the
program's status channel or from a screen rule does.

#### Session notification debounce

`agent_blocked` and `approval_required` are held pending rather than persisted
immediately when they carry `attention:<session_id>`. The daemon mints the
notification id and returns `notification.create` result `created: true` with
the full record, but the record is not written to the store and does not appear
in `notification.list` until it flushes. No `notification_created` event is
emitted for a pending record. A turn signal is held the same way.

The daemon holds the pending record for `attention_debounce_secs`. If the
session enters `working` or reaches a terminal lifecycle state within that
window, the pending record is dropped entirely: nothing is ever persisted, and
no event fires. Only if the window elapses with the signal still outstanding
does the daemon commit the record through the store and emit
`notification_created`, exactly as an immediate create would. Before the
commit, the daemon re-checks per-session attention isolation: when the session
sits below a parent flagging `pohunek.attention.children` with `isolate`
(nearest flagged ancestor wins), the record is not committed and no inbox
record, parent row or owner notification results, though the turn signal is
still recorded (`attention_isolated_by` on `session.list`). A flag set after
the attention was deferred but inside the window still withholds the record.

#### Terminal approval notices

A terminal notice that starts with `Approval requested` (`OSC 9`, `OSC 777
notify`, or a complete `OSC 99` title or body) is a fallback attention source.
The daemon creates one `approval_required` record with the shared
`attention:<session_id>` key and the `terminal_notice` reason, held in the
debounce window, unless an authoritative OSC 7501 program-status record is held
or a provider hook already spoke for the session in its current runtime
generation. A notice never changes the session's activity, and no other notice
text produces a record.

### Provider Notification Hooks

`integration.install` runs the Codex and Claude integration handlers, which
install durable state and notification hooks for current Codex and Claude
builds only. There is no fallback for older provider hook APIs.

Both integration handlers also register the state hook for `SubagentStart` and
`SubagentStop`. These callbacks target only the owner-private worker endpoint; when
it is unavailable or refuses the claim they exit 0 with no output and record
the failure in the hook failure trace (see "Hook failure trace" below). They copy only
lifecycle identifiers and agent type. A Claude `SubagentStop` with no recorded
start is not a subagent and adds no row, while a Codex one records a completed
child; see `subagents` under `SessionInfo`. The Claude integration handler also
registers the state hook on the main-agent `Stop` (action `stop`): when the input names a
`session_id` it first repeats the `identity_report` claim of `SessionStart` (the same
`session_id` and `transcript_path` fields; the claim is safe to repeat and ordered by `sequence`),
which recovers a native reference whose `SessionStart` hook the agent killed before it
reported, and the report does not depend on the task list (a Stop input over the hook input limit carries no usable session id, so that turn recovers nothing). It then sends the worker one
`subagent_snapshot` claim with, for each entry of `background_tasks`, the
required `id`, `type` and `status`, and the optional fields that sanitize:
`label` from `description` (every type; control and format characters removed,
whitespace collapsed, cut to the byte limit), `program` from `command` (shell
tasks only; the basename of the command word, after skipped `NAME=value`
assignments, `cd <dir> &&` or `;`, and `env` options, accepted only when it
matches `[A-Za-z0-9][A-Za-z0-9._+-]*`; a command longer than 64 KiB gets no
program, because shell tokenizing grows superlinearly with token length, about
32 ms at 64 KiB and 6 s at 1 MiB, and a cut command word could name another
program), and `agent_type` (subagent tasks only; a value with
a control, format, line or paragraph separator or surrogate character is
dropped). A provider-managed subagent start (`SubagentStart`) follows the same
`agent_type` rule: the worker refuses the claim, creating no subagent record,
when the type holds such a character, and the daemon drops a journaled type
that fails the rule while keeping the subagent. An invalid optional field is omitted from its task alone. The command
and its arguments are never forwarded. The label and program byte limits come from the
worker-injected reserved variables `POHUNEK_BACKGROUND_LABEL_MAX_BYTES` and
`POHUNEK_BACKGROUND_PROGRAM_MAX_BYTES`; when one is missing or invalid, the hook
sends no label or program at all. The hook sends nothing for a `Stop` with a
non-empty `agent_id`, a missing or invalid list, a list over 256 entries, or
input over 1 MiB, and a missing or invalid required field voids the list. A
worker that predates the claim refuses it and nothing is applied. Codex `Stop`
carries no task list, so the Codex integration handler registers no state hook
on `Stop`. The hook
validates its action and Pohunek handshake before reading, rejects oversized
JSON, and never stages the payload on disk; provider prompts, results,
messages, and transcript paths are discarded.

The Claude integration handler also registers the state hook for
`UserPromptSubmit` (action `prompt-submit`). Claude runs that hook before every
prompt, injects its standard output into the model context, and blocks the
prompt until it exits, so the action reads the prompt input in fixed-size chunks
and discards it without decoding (a prompt over 64 KiB still reports), writes
nothing to standard output or standard error, exits 0 on every path, and makes
one attempt at the worker socket with no retry and no daemon fallback. The
report is the worker's `prompt_accepted` request: the provider, the process id
and start identity of the agent, the hook's `CLOCK_MONOTONIC` start time as its
sequence, and a short expiry. The worker applies it only from the process its
journal names as the session's launch identity (a nested `claude -p` and a
`launch_identity_pending` session are refused), only inside a Claude session
(Codex, other providers and a shell-hosted Claude are refused), and only with a
sequence above the last applied one. It keeps the sequence in memory and shows
it as `prompt_accepted_sequence` in the inspect snapshot of a connection that
negotiated worker protocol 8 or newer. A worker that predates the request refuses it and
the hook exits 0 with no output. The report is delivery evidence for a waited
`session.input`; it never changes activity, the activity revision, events or
turns.

The report proves only that Claude started its `UserPromptSubmit` hooks for a
prompt. Claude runs the hooks of one event in parallel, so another hook of the
user that blocks the prompt (exit code 2 or `decision: block`) can still
discard it after this hook reported; the wait then succeeds on an acceptance
while the prompt never reaches the model. A turn the agent starts on its own
between the Enter write and the agent reading Enter has the same effect. Both
are known limits of delivery evidence: callers that need to know the agent
worked on the prompt wait for `working` activity.

On `SessionStart` (action `session`) the hook's identity report carries the
hook input `source` as `session_source` only when it is `startup`, `resume`,
`clear` or `compact`; any other value, or none, omits the key. The worker clears
the background snapshot only on `startup` and `resume`. On `SessionEnd` (action `release`) the identity release
carries the hook input `reason` as `release_reason` only when it is `clear`,
`resume`, `logout`, `prompt_input_exit` or `other`; any other value omits the
key. The snapshot belongs to the reporting Claude process: any process in the
managed PTY tree may report, the latest turn end wins, the owner's release with
a reason other than `clear` clears it, and a `SessionStart` from another process
clears it. A `/clear` keeps the snapshot, because Claude follows that release
with a `SessionStart` of the same process.

The four integration methods classify an explicit `agent` before acting: a
value outside the runtime-id grammar is `runtime/agent_kind_unsupported`, a
valid id no enabled runtime backs is `runtime/runtime_not_installed`, and an
installed runtime with no daemon-managed hook integration (the shell, Hermes,
or any other registered runtime) is `runtime/agent_not_installable`.

Install, status, doctor, and uninstall dispatch through the integration handler
the runtime definition names (`integration.handler`), never through the runtime
id. The handlers are compiled core code and a closed set (`codex-hook-v1`,
`claude-hook-v1`,
`claude-launch-hook-v1`, `codex-launch-hook-v1`, `pi-launch-hook-v1`, `muse-hook-v1`, `cline-hook-v1`, and `hermes-hook-v1`, whose
lifecycle the CLI runs, so the daemon answers `agent_not_installable` for it).
`cline-hook-v1` (runtime feature `integration-cline-hook-v1`) installs one
reporter under the six Cline hook file names in `<CLINE_DIR>/hooks/`: an install
reports the `hooks/` directory as `hook_path` and the six files as
`config_paths`, refuses with `runtime/integration_hook_path_conflict` when a file
it does not own holds one of the six paths, and an uninstall removes only the
files that carry its ownership marker. As the handler that keeps a Cline session local it contributes `CLINE_SANDBOX=1` and `CLINE_SANDBOX_DATA_DIR` to every
launch and refuses a launch that overrides sandbox mode with
`runtime/cline_launch_arg_refused`, `cline_launch_env_refused`,
`cline_data_root_invalid` or `cline_config_home_missing`. A handler owns one active asset
set, its accepted paths and modes, conflict detection, and rollback; a package
never supplies installer logic. Bare `integration.install`, `status`, and
`doctor` visit each distinct config home of the daemon-run runtimes once (the
same handler on the same canonical directory is one home), in runtime-id order
of the first runtime naming it, and reports carry the runtime the request
addressed.

#### Hook failure trace

The Codex and Claude state hooks never break the provider: every path exits 0
and writes nothing to the provider. Once a state hook has established that it
runs inside a Pohunek session (`POHUNEK_ENV=1` and a non-empty
`POHUNEK_SESSION_ID`) and has started its Python body, every reason it fails to
deliver a report on a route is recorded as one line in a hook failure trace, so
a lost claim, snapshot or identity report leaves evidence. An exit before that
point writes no line; in particular a hook without `python3` on its `PATH`
writes no trace, because a POSIX shell cannot open the trace without following
a symlink.

The worker sets two reserved variables on every managed child (see
Active-Agent Hook Payloads): `POHUNEK_HOOK_TRACE_PATH`, the absolute path of
`pohunek-hooks.jsonl` in the pohunek log directory (by default
`~/.local/state/pohunek/logs/`), one file shared by every session of the host,
and `POHUNEK_HOOK_TRACE_MAX_BYTES`, the size at which the hooks rotate it
(1 MiB). A hook traces only when the path is absolute and the size is a
positive decimal integer of at most 15 digits without a leading zero;
otherwise it writes no trace and still exits 0.

Each line is one JSON object of at most 512 bytes; a line that would be longer
is dropped, never truncated. Fields:

- `ts`: the time of the line, RFC 3339 in UTC with milliseconds;
- `session`: the Pohunek session id from `POHUNEK_SESSION_ID`;
- `provider`: the runtime id the hook asset was rendered for, such as `codex`
  or `claude`;
- `action`: the hook action (`session`, `release`, `subagent-start`,
  `subagent-stop`, or `stop` and `prompt-submit` for Claude);
- `reason`: a stable snake_case code, listed below;
- `detail` (optional): a short fixed code, an errno name such as `ECONNREFUSED`
  or one of the codes listed below, never text taken from the input or an
  error message.

Reason codes, with their `detail` values:

- `input_too_large`: the provider input exceeded the hook's read bound
  (64 KiB, 1 MiB for the Claude `stop` action);
- `input_invalid`: the input could not be used; `detail` is `empty`,
  `not_json`, `not_utf8`, `too_deep`, `not_object`, an errno name when reading
  it failed, `agent_id_missing` (a subagent action without a non-empty
  `agent_id`; the Muse reporter names it `subagent_id_missing`) or `session_id_missing` (a `session` action without a native
  session id);
- `no_snapshot`: the Claude `stop` action sends no snapshot; `detail` is
  `subagent_stop` (a `Stop` with a non-empty `agent_id`), `tasks_missing` (no
  `background_tasks`), `tasks_invalid` (not a list, or an entry without a
  non-empty string `id`, `type` or `status`) or `tasks_over_bound` (more than
  256 entries);
- `action_invalid`: a defensive code for an action the Python body does not
  handle; the managed entry point exits on an unknown action before the session
  handshake, so it never writes this line;
- `reminder_thread`, `thread_not_root`, `source_unknown`, `muse_session_missing`:
  the Muse reporter dropped a report: a `-reminder` session or subagent id, a
  `SessionStart` whose `session_id` is not `MUSE_SESSION_ID`, a `source` that
  is not `startup`, `resume`, `clear`, `compact` or `fork`, or a hook run
  without `MUSE_SESSION_ID`;
- `worker_socket_missing`: `detail` `unset` when `POHUNEK_WORKER_SOCKET_PATH`
  is not set for a report that needs the worker, or `ENOENT` when no socket
  exists at that path;
- `worker_instance_missing`: `POHUNEK_WORKER_INSTANCE_ID` is not set;
- `agent_pid_invalid`: the hook could not determine the agent's process id;
- `agent_identity_unavailable`: the start identity of the agent process could
  not be read;
- `worker_unreachable`: connecting to the worker socket failed (`detail` is
  the errno name);
- `worker_timeout`: the worker did not accept or answer within the report
  budget. Per action, the budget is the remaining announced retry deadline
  when the daemon announced a retry policy (and the 0.5 s socket timeout
  otherwise, with no resend) for the identity report, the Claude release and
  the async Codex `model-request-pre`/`model-request-post` claims, because
  those hooks block nothing while a report whose reporter has exited is
  refused by the worker; the synchronous claims (Codex and Claude
  `subagent-start`/`subagent-stop`, Claude `prompt-submit`, the Claude
  turn-end snapshot and its identity repeat) keep the 0.5 s socket bound
  even with a policy, because they block the provider's next step and a
  multi-second wait under load would add visible latency; the daemon
  fallback keeps 0.5 s;
- `worker_closed`: no usable answer line; `detail` is an errno name, `empty`
  or `malformed`;
- `worker_refused`: the worker answered without `ok: true`;
- `hook_started` and `hook_finished`: written only by the `session` action.
  `hook_started` is written as soon as the interpreter runs the hook, before it
  reads its input; `hook_finished` is the last line of a run that reaches its
  normal exit. A `hook_started` without a later `hook_finished` for the same
  session names a run the agent killed after that point (the hook timeout is
  10 s). A run killed while the interpreter itself is still starting, such as a
  first `python3` start through the Xcode shim, writes no line, because a
  POSIX shell cannot append to the trace without following a symlink; it leaves
  a start marker instead (see "Start markers" below);
- `prompt_report_failed`: the Claude `prompt-submit` action raised an
  unexpected error while building or sending its report; the hook still exits 0
  with no output, so the prompt is never delayed or altered;
- `daemon_socket_missing`, `daemon_unreachable`, `daemon_timeout`,
  `daemon_closed`: the same failures on the daemon-socket fallback that the
  `session` action (and the Claude `release` action) uses;
- `daemon_refused`: the daemon answered with an error other than a retryable one;
- `daemon_retry`: the daemon answered `hook_schema_unavailable` and the hook
  tries the report again; `daemon_retry_exhausted`: the retry deadline ended
  first and the report is dropped;
- `daemon_protocol_invalid`: no worker socket is set and
  `POHUNEK_PROTOCOL_VERSION` is not a usable integer, so the daemon fallback
  cannot run.

A line never carries provider payload content, ids taken from the input
(agent, task or native session ids), task data, paths, or environment values;
the only identifier is the Pohunek session id. One hook run can write more than
one line: a `session` or `release` report that the worker does not accept and
the daemon fallback then delivers keeps the worker's line, and a run whose
first route succeeds writes none, except that every `session` run writes
`hook_started` and `hook_finished`.

The hook queues its lines and writes them when it exits, after every exchange
with the worker or the daemon, so tracing adds no delay to a report; the
`session` action's `hook_started` line is the one written at once. It opens
the trace with `O_APPEND`, `O_CREAT`, `O_NOFOLLOW` and `O_NONBLOCK` and mode
`0600`, so a symlink at the path is never followed and a new file is
owner-private, and takes an exclusive lock on the opened file for each line
without blocking: it tries the lock at most 5 times, 5 ms apart, and when the
lock stays contended it drops the run's remaining lines, so a held lock never
stalls the hook. It writes nothing unless the file is a regular file owned by
the current user, with a single link and no group or other permission bits. Each line is one
`write`, so lines of concurrent hooks never interleave. When a line would take
the file past `POHUNEK_HOOK_TRACE_MAX_BYTES`, the hook renames it to
`pohunek-hooks.jsonl.1` (replacing an earlier rotated file) and writes to a new
`pohunek-hooks.jsonl`, so the trace holds at most twice the bound across the
two files. A failure to write the trace is ignored: tracing never changes the hook's exit code or output.

Start markers: before it starts the interpreter, the shell part of the `session`
action creates `pohunek-hooks.jsonl.start.<suffix>` beside the trace (the same
absolute path plus a random suffix, mode `0600`), holding the pohunek session id
and a newline. The shell creates it with `mktemp`, which creates a new file
exclusively under a name it picks, so a symlink or FIFO planted at another name
is never opened. The interpreter removes its own marker
as soon as it runs the hook, so a marker that stays names a `SessionStart` run
the agent killed before the interpreter ran its script. A marker is created
only for an absolute trace path in a directory the user owns, a session id of
ASCII letters, digits, `.`, `_` and `-`, and only while fewer than 16 markers
exist. The interpreter of a
later `session` run removes markers older than an hour, regular files of the
current user only.

#### Config homes and host profiles

The directory a handler installs into is the config home its runtime declares
(the `[config_home]` descriptor table, see "Config home" under the runtime
package format), resolved the way a launch resolves it: the declared variable
read from the environment the launched agent sees (the daemon's base
environment, which only forwards variables its allowlist names, overridden by
the host profile's own `[env]`), else the declared default below that
environment's `HOME`. A value that is not an absolute path (a literal `~`
included) is `agent_config_dir_invalid`; it is never expanded with the daemon's
`HOME`. A runtime that names a daemon-run handler but declares no
`[config_home]` is `agent_config_home_undeclared`. The official Claude Code and
Codex packages declare `CLAUDE_CONFIG_DIR` / `.claude` and `CODEX_HOME` /
`.codex`.
The daemon's own process environment steers nothing unless the allowlist
forwards the variable, so an install, a status report and a launched agent
always agree on the directory. A daemon that relied on such a variable in its
service environment must add it to the environment allowlist (so launched agents
see it too) or move it into a host profile's `[env]` and select the profile;
hooks installed in the directory the daemon's own variable names are not
reported. A package runtime without `[config_home]` is left out of bare
`install`, `status` and `doctor`.

`profile` (a host profile name) and `all_profiles` (boolean, exclusive with
`profile`) on `integration.install`, `status`, `doctor` and `uninstall` select
which home a request acts on; without either the runtime's own (profile-less)
home is used and the request is unchanged. `profile` must be a host profile of
the selected runtime (`integration_profile_runtime_mismatch` otherwise; a name
that is no profile file, a bare runtime name included, is
`agent_profile_not_found`), and without `agent` the profile's runtime is the
selection. `all_profiles` covers the runtime's own home and the home of each of
its host profiles. A profile over the runtime that does not resolve (unpinned
over a package-served alias, pinned to a version that is not installed, or over
an alias nothing serves) is still covered: `status`, `doctor` and `uninstall`
address the home its own `[env]` names, read with the same containment and
strict parse as a load, and `install` lists it in `failed` with the profile's
resolution error. A file that cannot be parsed names no runtime and is skipped
and logged, as `host.inspect` does. Selectors that resolve to the same canonical
directory share one home and one transaction; the report's `home`
(`{profiles, bare, selector}`) names every selector it stands for and carries
`selector` (`{kind: "default"}` or `{kind: "profile", name}`), the one the
daemon verified reaches the directory the installer uses: an alias can resolve
through a symlink the installer refuses, so recovery commands are built from
`selector`, never from the order of `profiles` or from `bare`. A request without
`agent` that reaches one directory through one handler for several runtimes (a
package that declares `claude-hook-v1` and Claude's `[config_home]`, say)
attributes the directory to none of them: each of those runtimes keeps one home
whose resolution fails with `configuration/integration_home_ambiguous_owner`, so
a bare `install` fails with it before writing any home (under `all_profiles` it
is listed in `failed`). `status` reports the home as unresolved with a warning
that carries the code and its hint; `integration.doctor` reports it as a
`config_root_invalid` finding whose remediation names `--agent <runtime>` or
separate config homes, and `daemon.doctor` reports that home's
`agent_integration_<runtime>` check as `warn`, not as malformed state. The hint
names `--agent <runtime>`; a request that names `agent` addresses only that
runtime and is not refused.
`IntegrationStatusResult` and `IntegrationDoctorResult` carry
`home_selectors: true`; a daemon that predates the selectors omits it (and an
older `integration.install` silently ignores the selector fields), so a client
checks the marker before it sends a mutation that carries a selector. Install under
`all_profiles` skips homes whose directory does not exist and fails with
`agent_config_dir_missing` only when none exists. Each home is its own
transaction under its own installer lock, so a failing home rolls back to its
exact prior tree and leaves the others as they are; `install` and `uninstall`
list a failing home in `failed` and the CLI then exits non-zero, and `status`
and `doctor` report an unresolvable home as a degraded report instead.

`profile` and `all_profiles` are accepted only from the local control socket:
reports, errors and installed paths name directories derived from a profile's
environment, which can hold secrets. A remote overlay connection gets
`daemon/local_only_method` before any parameter is acted on. The team relay is
not a daemon transport yet; a relay-originated path must never arrive as local.

An install over an existing asset set is an update transaction: the handler
stages the new set against the active one without changing it, proves
compatibility, activates atomically, and restores the exact prior tree when any
step fails, so the active set stays in place until activation succeeds.
Compatibility requires the runtime's hook schema to be driven by the handler and
to admit every operation the new set reports, as derived from the staged
registration (the commands that run the managed scripts, restricted to the
arguments each embedded script accepts) and not from a declaration, and every hook schema of the
package versions that live, lost or resumable sessions and host profile pins
still reference for that handler to admit them too (an undeterminable retained
version, whose handler is unknown, refuses an update of every handler's asset set; while a `metadata.jsonl` line that may pin a package cannot be read, every installed version counts as retained, and the refusal is logged with a pointer to the unreadable line); otherwise the update is refused
with `runtime/integration_update_incompatible` before anything is written. An
active set of any version is replaceable, so a rolled-back release reinstalls
its older set.

`integration.status` is the corresponding read-only drift report. Bare status
reports every served runtime whose daemon-run handler has a config home (the
Codex and Claude Code packages once installed); `--agent <runtime>` selects
one. `--agent` takes any runtime id: the CLI sends it unchanged and the daemon
resolves it to the handler the runtime definition names (an id no installed
runtime backs is `runtime_not_installed`, a runtime without a daemon-run handler
is `agent_not_installable`), so a package runtime is addressed by its own id and
the recovery commands in status and doctor output name that id. `hermes` keeps
its local CLI-run lifecycle. Every managed script is checked independently against its embedded asset
and executable mode. Claude must also contain every exact managed registration
in `settings.json`. Codex must contain every exact registration in `hooks.json`,
have the hooks feature enabled, and retain the position-derived trust hash for
each managed hook in `config.toml`. The managed Codex trust-key set must be
exact: a trust record is installer-owned when its trusted hash is that of a
managed command for its event, so a stale managed record at an old position
makes the integration outdated and reinstallation removes it before writing only
the currently expected keys, while trust records of a user's own hooks are never
removed or flagged and follow their hooks: a trust key embeds the group and
handler index, so when an install, reinstall, or uninstall shifts a user hook's
position its record moves to the key of the new position (the trusted hash covers
only the handler and its matcher, so it stays valid). Two claims on one key fail
closed with `configuration/integration_trust_conflict` and nothing is written. A scalar anywhere
in the managed trust namespace requires configuration repair, including when
hook drift temporarily prevents that key from being position-derived.

`not_installed` means no Pohunek-managed asset or registration was detected;
A missing agent config directory is `available: false` with `not_installed`, recovery `none`, and no warning; a path that exists but is not a directory, has a symlink at any component (live or dangling, which install and uninstall refuse), is refused by the same trusted descriptor walk the installer performs (foreign owner, group/world-writable directory or ancestor), cannot be resolved, or cannot be inspected is `outdated` with `repair_configuration`.
`current` means the complete contract above matches; `outdated` covers every
partial, modified, malformed, unreadable, or otherwise unverifiable detected
installation. A supported agent's path-resolution failure becomes an `outdated`
report with a non-secret warning; in aggregate mode it does not suppress the
other agent. Explicit unsupported agents still return a typed error. The response
reports real installed and expected version fields. `installed_version` is
unknown when any readable managed asset lacks a valid marker. The typed recovery
is `reinstall` only when the installer can repair every finding; malformed,
unreadable, oversized, or unresolved provider configuration instead reports
`repair_configuration`. Symlinked, special, foreign-owned, or group/world-writable
managed assets also require manual repair, while an explicit reinstall replaces
installer-owned assets atomically without following an existing symlink. Managed
asset type, effective-UID ownership, mode, and content are inspected through one
non-following descriptor. The relevant parent chain starts at the explicitly
resolved agent config root and ends at the asset's direct parent; every path in
that chain must be a real directory owned by the daemon's effective UID without
group or world write access. System ancestors above the config root are outside
this check, so ordinary safe home/XDG roots are not rejected merely because an
ancestor such as `/tmp` is shared. Each Claude `settings.json`, Codex
`hooks.json`, and Codex `config.toml` is opened without following symlinks and
must be a regular file owned by the daemon effective UID without group/world
write access; metadata and bounded content come from the same descriptor.
Provider inspection is nonblocking so FIFOs cannot stall the daemon worker. A
missing Claude `hooks/` child under an otherwise trusted config root is a
reinstallable absence and can still report `not_installed`; an existing symlink,
wrong type, foreign owner, or group/world-writable child requires
`repair_configuration`. The installer creates a missing Claude `hooks/`
directory with exact mode `0700` regardless of the inherited umask and removes
that newly created directory if mode enforcement or safe opening fails, but
never changes permissions on an existing real user directory. Codex trust
records describe a canonical single-handler managed
group, so adding a sibling handler makes status non-current until reinstall
separates the managed handler while preserving the user sibling. Agent config
roots selected through `CLAUDE_CONFIG_DIR` or `CODEX_HOME` must be absolute and
UTF-8 representable after tilde expansion. Invalid roots fail with
`agent_config_dir_invalid` before registration commands are constructed, so a
daemon working directory cannot change where a provider process resolves them.
Before any mutation, installation opens and validates every existing config and
hook parent as a no-follow, effective-UID-owned real directory without group or
world write access. An unsafe parent fails with
`configuration/integration_path_untrusted`. Provider files are prepared in
memory, then replaced through the already-opened directory descriptor by
displacement: the original is renamed aside into a private quarantine name
bound to its inode, its identity, mode, and complete content are verified on
that inode against what was read, and the new file, written to an exclusive
temporary file and synchronized, is activated with a no-replace rename. A
foreign change at any moment is therefore an
`integration_destination_collision`, and a foreign file created in the gap is
never overwritten; on any mismatch the original is moved back untouched. The
originals are deleted only after every file is in place; if that cleanup cannot
finish, the install still succeeds and `cleanup_incomplete` lists the quarantine
paths that remain, which `integration.doctor` reports as
`displaced_original_left_behind`. Parent or pathname swaps cannot redirect the
write. Existing safe provider-file modes are preserved,
while new registration files use mode `0600` and managed executable assets use
mode `0755`. An oversized file is `outdated` with an actionable warning. The CLI
routes Codex and Claude status to the effective global `--host`; mutating hook
installation and every Hermes lifecycle action remain local. Human recovery
hints and warning commands for a remote report explicitly name the daemon host
where the operator must run the local installer; passing that host back to
`integration install` is not a remote mutation. A JSON registration root that
is not an object, an inline TOML table where the installer requires a regular
table, a scalar value anywhere in the installer-owned trust namespace, and
managed-asset metadata errors other than absence require
`repair_configuration`. A missing `hooks` object remains reinstallable, and a
handler with an exact installer-owned command identity is safely replaced even
when its `type` field drifted. All enum values use snake_case on the wire.

Codex notification support requires modern lifecycle hooks for
`PermissionRequest` and `Stop`. The installer writes managed command hooks to
`hooks.json` and records trust metadata in `config.toml`; the legacy Codex
`notify` key is not used and is not sufficient for approval notifications.

Claude notification support requires hook events for `Stop` and `StopFailure`.
The installer registers no `Notification` hook: Claude Code reports every wait
through its OSC 7501 status record, and the daemon derives the attention record
from the record's `kind` (see [Agent state events](#events)); the installer
strips the `Notification` registrations of earlier releases on reinstall. The
notification hook's `Stop` creates `turn_completed`; `StopFailure` creates
`error` and, when its typed `error` field is present, the same `agent_error`
condition Pi reports on OSC 7501. The hook maps that field to the closed class
and never reads `error_details` or `last_assistant_message`, so no provider text
reaches the daemon, a log or the wire. The daemon stores neither `turn_completed`
nor `error`: a `Stop` becomes a `turn_completed` turn event and a `StopFailure` a
`turn_error` turn event for `session.wait_turn`. The separate state hook entry on `Stop` creates no notification; it
sends only the subagent snapshot to the worker and has no daemon fallback.

When `POHUNEK_SESSION_ID` is valid, the managed hooks add
`attention:<session_id>` to attention events and `turn:<session_id>` to
`Stop`/`turn_completed` events. Invalid session ids are dropped before either
`session_id` or `dedupe_key` reaches the daemon.

The managed hooks read at most 64 KiB from provider stdin (1 MiB for the Claude
state hook's main-agent `Stop`, whose input carries the final assistant message
and the task list), validate action and
environment before reading input, silently drop an invalid `POHUNEK_SESSION_ID`,
and exit successfully without output on local failures so agent sessions are not
disrupted; the state hooks also record each such failure inside a Pohunek
session in the hook failure trace (see "Hook failure trace"). Reinstalling hooks removes only exact command shapes managed by
Pohunek; user hooks that merely reference the managed script path are preserved.

### `SessionDiffResult`

Important fields:

- `diff`: unified diff text of the session's worktree against `base`. Covers
  tracked changes plus untracked files (rendered as added-file diffs); binary
  files appear as git's usual "Binary files differ" stanza.
- `base`: the base ref the diff was actually computed against — the caller's
  explicit `SessionDiffParams.base` when given, otherwise the resolved
  worktree/repository default. Always present even when the request omitted
  `base`, so a client can display which ref it diffed against.
- `truncated`: `true` when `diff` was cut short at a file boundary to stay
  within `MAX_SESSION_DIFF_BYTES` (half of `MAX_CONTROL_LINE_BYTES`, chosen so
  the full response envelope always fits one control line). When `true`, later
  files in the change set are omitted from `diff` entirely; a client should
  surface this rather than treat the diff as complete.

## Error Contract

Every error body has this shape:

```json
{"class":"runtime","code":"session_not_found","msg":"session not found: s-1","recover":"optional hint"}
```

Fields:

| Field | Type | Required | Notes |
|---|---|---:|---|
| `class` | string | yes | Broad category. |
| `code` | string | yes | Stable machine-readable code. Treat the set as open. |
| `msg` | string | yes | Human-readable, non-secret diagnostic. |
| `recover` | string | no | Optional recovery hint. |
| `details` | object | no | Typed facts a caller reads instead of parsing `msg`. `command_failed` carries `process_exit`, `session_request_in_progress` and `session_request_conflict` carry `session_id`, and `fetch_ref_commit_mismatch` carries `expected_commit`, `fetched_commit` and `source_ref`, and `package_runtime_conflict` carries `holder`, the installed package id that serves the runtime id (absent when a built-in runtime serves it; no `details` key then). Decoders ignore members and kinds they do not know. A new `details` member stays decodable for every peer in the protocol window: `details` has ignored unknown members since v0.38.1 and the oldest accepted peer speaks protocol 5 (first shipped in v0.41.0). |

Classes:

| Class | Meaning |
|---|---|
| `configuration` | Missing or invalid required configuration. |
| `daemon` | Daemon-level failures: bad request, unknown method, version mismatch, daemon unavailable. |
| `transport` | Framing, connection, or host reachability failures. |
| `runtime` | Session, PTY, agent, project, worktree, or assistant runtime failures. |
| `discovery` | Overlay CLI/state/host discovery failures. |

Canonical public codes currently emitted include:

| Class | Codes |
|---|---|
| `configuration` | `paths_unavailable`, `overlay_configuration_invalid`, `overlay_registry_invalid`, `invalid_discovery_options`, `agent_config_dir_invalid`, `integration_path_untrusted`, `integration_trust_conflict`, `integration_home_ambiguous_owner`, `session_new_secret_env_relay_refused`, `hook_required_skipped`, `hook_required_not_allowed`, `hook_answer_needed`, `git_hooks_env_conflict`, `host_cap_probe_failed`, `local_socket_unresolvable`, `local_socket_path_invalid`, `local_socket_unsafe` |
| `daemon` | `version_mismatch`, `native_store_check_task_panicked`, `version_adapter_failed`, `daemon_protocol_too_old`, `version_translation_failed`, `method_not_found`, `bad_request`, `daemon_unreachable`, `remote_daemon_unavailable`, `host_governance_unavailable`, `session_input_wait_contract_mismatch`, `projects_not_configured`, `serialize_failed`, `json_error`, `project_task_panicked`, `doctor_task_panicked`, `assistant_method_unsupported`, `attach_self_feedback`, `daemon_shutting_down`, `hook_schema_unavailable`, `candidates_home_unavailable`, `daemon_internal_error`, `session_new_secret_env_unsupported`, `session_new_request_id_unsupported`, `session_new_context_pin_unsupported`, `session_new_fetch_ref_unsupported`, `session_new_agent_options_unsupported`, `session_attention_isolation_unsupported`, `command_unsupported`, `package_install_commands_unsupported`, `notifications_unavailable`, `heartbeat_out_of_range`, `subscribe_heartbeat_unsupported`, `sandbox_login_not_enabled`, `sandbox_login_refused`, `sandbox_login_needs_confirmation`, `sandbox_login_exists` |
| `discovery` | `<overlay>_cli_missing`, `<overlay>_state_unavailable`, `<overlay>_state_restricted`, `<overlay>_listener_address_missing`, `overlay_discovery_failed`, `overlay_peer_collision`, `overlay_host_ambiguous`, `overlay_host_unavailable`, `overlay_error`, `host_unknown`, `host_identity_unpinnable`, `host_identity_mismatch`, `remote_discovery_failed` |
| `runtime` | `agent_binary_missing`, `session_request_in_progress`, `session_request_conflict`, `agent_profile_not_found`, `invalid_profile`, `agent_option_unknown`, `agent_option_choice_unknown`, `agent_options_not_declared`, `agent_options_locked`, `agent_option_choice_unavailable`, `agent_option_choice_missing`, `secret_env_not_declared`, `secret_env_missing`, `secret_env_invalid`, `agent_not_resumable`, `agent_native_reference_missing`, `agent_native_store_relocated`, `native_identity_missing`, `native_identity_unverified`, `native_identity_uncertain`, `native_identity_evidence_unavailable`, `native_report_unattested`, `not_resumable`, `invalid_session_ref`, `no_capable_agent`, `integration_no_managed_runtime`, `bundle_unavailable`,`assistant_package_missing`, `assistant_daemon_outdated`, `materialization_failed`, `agent_cannot_read_bundle`, `session_not_found`, `session_not_running`, `session_not_terminal`, `session_external_read_only`, `session_exit_timeout`, `session_runtime_commit_stale`, `session_runtime_conflict`, `session_runtime_reconnecting`, `runtime_supervision_unavailable`, `runtime_supervision_ambiguous`, `runtime_identity_mismatch`, `attach_not_found`, `attach_expired`, `worker_attach_stream_failed`, `worker_protocol_incompatible`, `worker_controller_busy`, `worker_identity_mismatch`, `worker_invalid_state`, `worker_invalid_request`, `worker_invalid_data_token`, `worker_write_outcome_unknown`, `worker_runtime_fault`, `session_input_stalled`, `session_right_denied`, `session_cwd_missing`, `session_tmpdir_unsafe`, `session_tmpdir_failed`, `client_file_descriptors_exhausted`, `system_file_descriptors_exhausted`, `pty_alloc_failed`, `spawn_failed`, `pty_error`, `io_error`, `project_store_error`, `project_detect_failed`, `not_a_git_repo`, `project_not_found`, `project_ambiguous`, `prompt_not_found`, `template_not_found`, `action_not_found`, `invalid_name`, `invalid_template`, `invalid_action`, `path_escape`, `config_read_failed`, `agent_not_installable`, `agent_config_dir_missing`, `integration_settings_invalid`, `integration_io_failed`, `worktree_store_error`, `worktree_path_conflict`, `invalid_base_branch`, `base_branch_fetch_failed`, `worktree_branch_in_use`, `worktree_add_failed`, `hook_required_failed`, `branch_fetch_failed`, `remote_branch_not_found`, `branch_diverged`, `backup_ref_exists`, `fetch_ref_not_found`, `fetch_ref_commit_mismatch`, `fetch_ref_failed`, `invalid_branch`, `invalid_branch_slug`, `notifications_not_configured`, `notification_task_panicked`, `notification_store_error`, `invalid_notification_metadata`, `invalid_notification_session_id`, `invalid_notification_dedupe_key`, `invalid_notification_timestamp`, `invalid_notification_cursor`, `integration_install_in_progress`, `integration_destination_collision`, `integration_recovery_required`, `integration_update_incompatible`, `launch_input_invalid`, `launch_input_unavailable`, `integration_overlay_unavailable`, `integration_launch_arg_conflict`, `integration_hook_path_conflict`, `cline_launch_arg_refused`, `cline_launch_env_refused`, `cline_data_root_invalid`, `cline_config_home_missing`, `command_package_not_installed`, `command_not_selected`, `command_not_declared`, `command_not_exposed`, `command_package_disabled`, `command_busy`, `command_failed`, `command_timed_out`, `command_output_too_large`, `command_output_not_utf8`, `command_unavailable` |

`sandbox_login_not_enabled` is answered when a session names a stored login the store does not hold (the
remedy names `pohunek sandbox login add <name>`); `sandbox_login_refused` when a `sandbox.login.*` request or a
resume of a login-backed session is refused (an invalid name, origin or secret, a non-public address, a changed
grant, or a store that cannot be read); `sandbox_login_needs_confirmation` when an add must first show its
proposal (the remedy names the digest to pass with `expect`); and `sandbox_login_exists` when an add names an
existing login without `replace`. None of the four ever names a secret, its length or a path.

In the `discovery` row `<overlay>` is `netbird` or `tailscale`: `netbird_cli_missing`,
`netbird_state_unavailable`, `netbird_state_restricted` and `netbird_listener_address_missing` come from the
NetBird provider, and `tailscale_cli_missing`, `tailscale_state_unavailable` and
`tailscale_listener_address_missing` from the Tailscale provider. `netbird_state_restricted` comes only from the NetBird provider, when NetBird 0.83 or later withholds peers and this host's address from an account that does not own the NetBird connection. The `recover` of `netbird_state_restricted` names the `[netbird.static_peers.<name>]` table, the host-id source, and `netbird profile claim`. `overlay_discovery_failed` lists each overlay with its code and carries the remedy of a restricted overlay in `recover`. A malformed
`overlays.toml` is always `overlay_configuration_invalid`; no provider has its own
configuration code.

Protocol v4 emits these runtime codes for provider-neutral agent and
observation behavior: `agent_kind_unsupported`,
`session_terminal_unavailable`,
`session_has_no_managed_terminal`, `session_runtime_changed`,
`session_read_ansi_unavailable`, `session_output_limit_exceeded`,
`session_wait_limit_exceeded`, `session_list_too_large`, `project_list_too_large`,
`project_actions_too_large`, `host_discover_too_large`,
`session_waiter_limit_reached`, `worker_feature_unavailable`, and
`plugin_self_target_denied`, `session_right_denied`, `session_adopt_refused`, `agent_runtime_unsupported`,
`session_moving`, `session_moved` (its details carry `owner_host`), `session_take_back_refused`,
`session_remove_newer_work`, `session_take_over_refused`, `session_take_over_conflict`,
`session_move_unsupported`, `move_blocked`, `move_peer_unreachable`,
`session_input_rejected`, `session_input_blocked`, `session_agent_blocked`,
`session_input_invalid_wait`, `session_input_wait_unsupported`,
`session_input_not_submitted`, `session_input_timeout`, `session_input_stalled`, `session_input_not_ready`, and the CLI-local `session_input_interrupted`. Daemon startup may additionally return
`observation_limits_invalid`. `runtime_not_installed` is emitted when a runtime
id resolves to no enabled runtime: a host profile whose `base` names an
uninstalled runtime, and resume or mutation of a session whose runtime is
not installed or no longer matches its recorded launch binding. A bare
`session.new` agent name that is neither a profile nor an installed runtime
stays `agent_profile_not_found`. For an official alias nothing serves (`codex`,
`claude` or `hermes` without its package), that `agent_profile_not_found` and the
`runtime_not_installed` of an unpinned host profile over the alias carry a
recovery hint naming the catalog install of the official package. While the
installed official package of that alias (`pohunek.runtime.<alias>`) cannot be
loaded (after a registry rebuild left it out), that unpinned profile's launch is `runtime_incompatible` instead, with
the recovery `pohunek plugin doctor` and then `pohunek plugin profile migrate
<name>`; the install is not offered, because the same archive is refused.
`runtime_builtin_removed` is emitted by resume and mutation of a session
launched from the built-in runtime of an official alias this daemon does not
compile in while no package serves the alias. Once the official package serves
it, the package adopts the session, and resume answers
`runtime_served_by_package` only when the recovery contract is not honored.
`runtime_incompatible` is emitted when a
runtime package is installed but its root is missing, modified or contradicts
the session's pin, for fresh launch, resume and integration changes (the
message names only the runtime id). `agent_profile_revision_stale` and `agent_profile_revision_invalid` are emitted only by the relay-selected launch
source (see above), which no wire method reaches yet.
`agent_profile_revision_unavailable` is also emitted by `session.new` for a profile-backed session, and by `session.resume`, when the host's revision key cannot be read.
`agent_profile_changed`, `agent_profile_missing` and the daemon-class `agent_profile_change_local_only` are emitted by `session.resume` (see "Frozen profile revision").
Observation request errors intentionally carry no terminal
payload or current-runtime payload; refresh `session.inspect` or restart
observation from a fresh screen/tail when recovery requires new coordinates.

`session_input_wait_contract_mismatch` means the SDK cannot prove whether a
same-version daemon honored the wait contract. Delivery outcome is unknown: do
not retry blindly. Upgrade daemon and client together, inspect the session, and
only resend when the observed terminal state proves the original input was not
applied.

`session_input_timeout` also treats delivery as potentially unknown. Inspect the
current session before deciding whether to resend, and do not retry blindly. On
delayed-submit framing it also covers the case where Enter was written and no
requested activity followed it.

`session_input_not_submitted` means a waited input's body may sit in the agent's
input box while Enter was not written: the agent turned `blocked` between body
and Enter, or the deadline or a daemon shutdown arrived first. Typed text cannot
be retracted from an arbitrary TUI, so inspect the session and answer or clear
the prompt before sending new input. `session_input_wait_unsupported` is
returned only by a daemon that cannot pace delayed-submit input, before any byte
is written; this daemon never returns it, and clients treat it as a refusal.

`session_input_stalled` means the PTY accepted no input for the configured stall
bound, so the agent is not reading its terminal. Part of the plan may already
have been written and the rest was not. A `session.new` with initial input
removes the session it was creating, so there is nothing to inspect there; a
`session.input` leaves the session running and the caller inspects it before
resending. The submit is never sent after a stall, but for an agent with
bracketed-paste framing the accepted part can leave a paste open in its input,
so a resend would land inside it: clear the agent's input (attach and use the
agent's own clear or cancel key) before sending again. Attached terminal input
is not bounded; it blocks like a real terminal until the agent reads.

`session_input_not_ready` from `session.new` is definite: the initial input was
not written and the session was not kept, so the create can be retried once the
agent can accept input. A deadline message names the grace and the last
observed activity, except when the activity is `blocked`: then it names the
blocked state and says the session was not kept, because the agent waits on a
dialog that needs an operator answer: start the session without `--input`,
answer the agent's dialog in it (`pohunek attach <session-id>`) and then send
the input, instead of suggesting a longer grace, which a merely slow start
keeps.

`session_input_interrupted` means SIGINT or SIGTERM interrupted a waited CLI
input after delivery may have begun. Its JSON error intentionally has no retry
hint because the delivery outcome is unknown; inspect the session before taking
any further action.

`session_runtime_commit_stale` means a lifecycle or runtime transition lost a
concurrent durable commit: another runtime is already authoritative for the
logical session because the candidate generation is older or a different
runtime owns the same generation. The losing candidate is not published to the
in-memory registry or subscribers and emits no success event. Refresh with
`session.inspect`, then retry only if the operation is still valid against the
current authoritative runtime identity, generation, and state; never reuse the
losing candidate's stale runtime coordinates.

A stored record of an ended session (terminal state, runtime `lost` or
`terminal`) whose two copies of the runtime instance (`runtime.runtime_id` and
`info.runtime.worker_instance_id`) disagree is not defended against a rewrite in
its own generation: the rewrite sets both copies to the candidate's instance.
`session.remove` of such a session does not return this
code for the split. A candidate of a lower generation, a record that is not
ended, and a record whose copies agree keep the refusal.

This code does not report post-rename durability uncertainty. If the atomic
rename made a session record authoritative but syncing the parent directory
then failed, the daemon treats the commit as applied and logs a sanitized
durability warning internally. That condition is not returned as
`session_runtime_commit_stale`.

Governance inspection also preserves the structured error taxonomy. A daemon
that cannot safely open, revalidate, or reload its owner-private host state
returns a typed error rather than publishing a guessed snapshot. Error messages
and debug rendering are redacted: they do not export approval signing material,
proposal nonces, signatures, or private record bytes. Clients must treat an
inspection failure as unavailable state and must not synthesize an owner,
revision, or enrollment from an earlier response.

### Delegated Task Errors

The delegated task layer (`docs/design/delegated-task-runs-rfc.md` section
13.1) defines the codes below. They are part of the public contract; the
daemon raises them once the task methods are served (until then task methods
answer `method_not_found`). Every one has a fixed `msg` and, where the table
says `yes`, a fixed `recover` hint; `task_snapshot_retired` and
`task_review_limit_reached` carry no hint. Task errors never echo a prompt,
answer, path, task id or secret. The text is fixed in the daemon's response;
the Rust SDK's remote path (`ClientError::RemoteProtocol`) prepends
`host '<host>':` to `msg` and leaves `class`, `code` and `recover` unchanged.
`ProtocolError` has no data field, so `worktree_in_use` and `task_worktree_busy`
cannot name the users or the blocking task; the method slice decides where that
data is carried. Session methods
raise `worktree_busy`, `task_session_ended`,
`worktree_in_use`, `worktree_users_changed` and `task_snapshot_retired` for
sessions that belong to tasks.

| Code | Class | Raised by | Meaning | `recover` |
|---|---|---|---|---|
| `task_turn_open` | `runtime` | `task.continue`, `task.answer` | The latest turn is still open, queued, or already resumed. | yes |
| `task_attention_open` | `runtime` | `task.continue` | The latest turn settled `attention` and was not answered. | yes |
| `task_agent_busy` | `runtime` | `task.continue` | The agent is still visibly working on an earlier prompt. | yes |
| `task_worktree_busy` | `runtime` | `task.start`, `task.continue`, `task.answer`, `task.extend` | Another task or a live non-task session occupies the worktree. | yes |
| `worktree_busy` | `runtime` | `session.input`, attach with terminal control, `session.resume`, in-place `session.new` | A task occupies the session's worktree; only observation is admitted. | yes |
| `task_worktree_unavailable` | `runtime` | `task.start`, `task.continue` | The shared worktree no longer exists. | yes |
| `task_worktree_mode_conflict` | `runtime` | `task.start` | `worktree_of` combined with `in_place` or `branch`. | yes |
| `task_session_ended` | `runtime` | `session.resume`, session recovery | The session belongs to an `ended` task; continue with `task.start { worktree_of }`. | yes |
| `task_session_unavailable` | `runtime` | `task.continue`, `task.answer` | The task is `ended` or its runtime is not live. | yes |
| `task_turn_queued` | `runtime` | `task.extend` | The turn is queued behind a re-open window and has no deadline yet. | yes |
| `task_worktree_via_investigate` | `runtime` | `task.start` | An executor `worktree_of` start named an investigate-mode task. | yes |
| `task_turn_ceiling_reached` | `runtime` | `task.extend` | The turn's total open time reached `tasks.turn_open_ceiling_ms`. | yes |
| `task_answer_unsupported` | `runtime` | `task.answer` | A degraded attention whose manifest declares no input for the answer. | yes |
| `task_answer_unverifiable` | `runtime` | `task.answer` | A keystroke answer without `allow_unverified_delivery`. | yes |
| `task_payload_mismatch` | `runtime` | retried `task.start`, `task.continue`, `task.answer` | The resubmitted payload does not match the stored fingerprint; nothing is dispatched. | yes |
| `task_stop_precondition_failed` | `runtime` | `task.stop` | `if_latest_turn` or `require_idle` did not hold; nothing changed. | yes |
| `worktree_users_changed` | `runtime` | `session.remove` | `expected_worktree_users` differs from the current set. | yes |
| `task_attention_stale` | `runtime` | `task.answer` | The named attention is not the current pending one at that revision, or the provider already resolved it. | yes |
| `task_result_unknown` | `runtime` | `task.review`, `task.result` | No result with that `result_id`. | yes |
| `task_snapshot_retired` | `runtime` | `session.diff` with `turn` | The turn's snapshots were retired with the session content. | no |
| `task_cursor_expired` | `runtime` | `task.list`, `task.inspect` | The paging cursor is too old or from another daemon epoch. | yes |
| `worktree_in_use` | `runtime` | `session.remove`, `worktree.remove` | `session.remove`: other active tasks use the session's worktree. `worktree.remove`: a live session uses the worktree. The code is shared; the removal is refused either way. | yes |
| `task_result_pending` | `runtime` | `task.result`, `task.continue` | The turn settled but its checks have not finished. | yes |
| `task_check_unconfined` | `configuration` | `task.start`, `task.continue` | No kernel-enforced check containment and `checks.allow_unconfined` is not set. | yes |
| `task_check_not_permitted` | `runtime` | `task.start`, `task.continue` | A requested check is not enabled or not permitted for the caller's origin. | yes |
| `task_store_full` | `runtime` | `task.start`, `task.continue`, `task.review` | A task store cap would be exceeded. | yes |
| `task_review_limit_reached` | `runtime` | `task.review` | `tasks.max_reviews_per_result` distinct reviewers already hold a verdict on the result. | no |
| `task_waiter_limit_reached` | `runtime` | `task.wait` | The task waiter pool is full; session waits are unaffected. | yes |
| `task_fingerprint_key_missing` | `runtime` | retried `task.start`, `task.continue`, `task.answer` | The key version a stored fingerprint names is unavailable; nothing is compared or dispatched. | yes |
| `task_request_conflict` | `runtime` | every idempotent task method | A reused request key with different parameters; nothing is executed. | yes |
| `task_investigate_no_checks` | `runtime` | `task.start`, `task.continue` | `checks` or `checks_baseline` requested for an investigate-mode task. | yes |
| `task_investigate_unsupported` | `runtime` | `task.start` | The profile cannot enforce investigation mode. | yes |
| `check_cleanup_stuck` | `runtime` | `task.start` with `worktree_of` | A daemon-owned check process scope in the worktree cannot be confirmed empty; the worktree stays occupied. | yes |

`task_check_unconfined` is the only `configuration` code: the request is
valid and only the owner's `checks.allow_unconfined` opt-in admits it. The
other codes are state conflicts, limits, or refusals of the caller's request.

A queued turn that settles `cancelled` reports the reason `task_turn_reopened`,
`task_stopped` or `session_ended` in its result through `task.wait` and
`task.result`; those are result reasons, not error codes. `task_settled` and
`task_attention` are notification kinds.

Clients must not parse `msg`. Branch on `class` and `code`, then display `msg`
and `recover` for unknown codes.

## Events

`subscribe` turns the control connection into a one-way event stream after this
ack:

```json
{"v":4,"id":"sub-1","ok":{"subscribed":true}}
```

The daemon then writes these events:

| Event | Payload | Meaning |
|---|---|---|
| `session_created` | `{session: SessionInfo}` | A new logical session was created. Daemon reconnection and native recovery use their dedicated runtime events. |
| `session_updated` | `{session: SessionInfo}` | Session metadata, active-agent report/release, cwd/worktree/project association, state, resize, resume binding, or terminal state changed. |
| `session_stopped` | `{session: SessionInfo}` | A user-requested stop completed. |
| `session_removed` | `{session: SessionInfo}` | A session was evicted from the registry; clients drop it from their view. |
| `session_runtime_reconnected` | `{session: SessionInfo}` | A replacement daemon adopted the same worker and runtime generation. This is not a new session and does not imply provider-native recovery. |
| `session_runtime_lost` | `{session: SessionInfo}` | The worker or host runtime is gone. The logical record remains visible and may support explicit recovery. When the daemon observed the runtime end, `session.state` is `failed` with no `activity`; otherwise the session keeps its state and has no `activity`. `session.runtime.exit` carries the service manager's verdict on the worker job when it held one. The runtime carries `loss_detected_at` and `loss_group` while it is `lost`, see [SessionInfo](#sessioninfo). |
| `session_runtime_conflict` | `{session: SessionInfo}` | Runtime discovery found duplicate, mismatched, or otherwise ambiguous live identity. The daemon quarantines the conflict and does not kill a worker automatically; it re-checks a conflict whose record names a worker generation in the background, and `session.stop` and `session.remove` can end one whose recorded identity the journal proves. A `conflict` runtime on list, inspect and event responses reports `generation_recorded`: `true` when its record names the worker generation (the supervised job) that stop and remove prove, `false` otherwise; a peer that predates the field decodes without it and is treated as recorded. `SessionInfo::can_stop()` and `can_remove()` (the Rust client helpers) are true for a conflict whose runtime names its worker and worker instance and does not report `generation_recorded: false`, and false for one that does not; true means the daemon may accept the call, not that it will: a conflict the proof cannot confirm is refused with the proof's error. A conflict that reports `generation_recorded: false` is refused by `session.stop` and `session.remove` with `session_runtime_conflict`; only the consent of `session.remove_accepting_unconfirmed` removes one that names no generation. |
| `session_runtime_discovered` | `{entry: RuntimeInventoryEntry}` | Startup reconciliation classified a discovered durable worker that is not a plainly managed runtime (orphaned, conflicting, incompatible, or identity-mismatched). Emitted once per non-managed discovery so operators can inspect quarantined runtimes. |
| `session_native_recovered` | `{session: SessionInfo, previous_worker_instance_id?: string, worker_instance_id?: string}` | Explicit provider-native recovery created a new worker and runtime generation for the same logical session. `previous_worker_instance_id` can be absent for a one-time migrated legacy session; production worker recovery includes the new `worker_instance_id`. |
| `agent_state` | `{session_id: SessionId, activity: AgentActivity, source: StateSource, blocked_kind?: BlockedKind, agent_error?: AgentErrorCondition, fallback?: ProgramStatusFallback, runtime?: SessionRuntimeIdentity, activity_epoch?: string, revision?: ActivityRevision}` | Agent activity changed. The daemon emits it only when the activity, its source, its `blocked_kind` or its `agent_error` changes: an idle session produces no further `agent_state` events and its `revision` stays fixed. While a `session.input` request with a `wait` is waiting on a session, the daemon also restates that session's unchanged activity as a new revision about every 800 ms, so the wait sees evidence newer than its boundary. `session.wait` and `session.output` read current state and do not trigger it. `source` may be `report` when a hook report supplied explicit active-agent state. A `session.list` or `session.inspect` snapshot taken later carries the newest emitted revision as its activity cursor, so the holder of that snapshot treats a buffered event that names the snapshot's runtime and the cursor's epoch with a revision at or below it as already included. `agent_error` (`{class, at_ms}`; additive and optional) is present on an `agent_state` event whose OSC 7501 status record or admitted provider hook reported a failed turn: it is the same closed class and timestamp as `SessionInfo.agent_error`, never the program's message, and the next `working` edge clears it; a restated `working` of the same turn is not an edge and does not clear it. `blocked_kind` (`permission`, `question`, `auth` or `unspecified`; additive and optional) is present on a `blocked` event whose OSC 7501 status record was reported, also when a screen dialog is the reported source; it names what the program waits for, and `unspecified` marks a record that names nothing; the notification projector maps `permission` to an `approval_required` record (`reason=permission`), `question` (an AskUserQuestion, an MCP elicitation) to `agent_blocked` with `reason=question`, `auth` to `agent_blocked` with `reason=auth`, and an event without a kind, or with the kind `unspecified`, to `agent_blocked` with `reason=blocked`. `unspecified` marks a `blocked` record that names no kind; the session snapshot carries the same kind as `SessionInfo.blocked_kind`, which is how the projector reads a session it resyncs after a lag. The record body is generic and never carries the program's own text. A client that predates the field ignores it; a kind a newer daemon defines reads as `unknown` on the Rust client. `fallback` (additive and optional) names the frozen stale-record fallback the activity was arbitrated under: `record_state`, `record_age_ms`, `rule_id` and `screen_state`, the same shape as `session.detection`'s `status.fallback`. It is present on every `agent_state` event whose activity comes from a fallback; a fallback to idle right after a record-backed `blocked` resolves the open attention record, the way an idle record proves the dialog closed. A session snapshot carries no marker, so a projector that resyncs from one after a lag does not resolve on it. A client that predates the field ignores it. Current daemons emit `runtime`, `activity_epoch`, and decimal-string `revision`, making `(activity_epoch, runtime, revision)` exact reconnect-safe evidence rather than a hint to re-read only the latest snapshot; the fields remain additive for general v2 subscribers, while input-wait success requires them through `SessionInputResult`. |
| `subagent_state` | `{session_id: SessionId, subagent: SubagentInfo, runtime?: SessionRuntimeIdentity}` | One provider-managed subagent changed. Current daemons emit `runtime`; clients ignore an event without a runtime identity or whose runtime id/generation does not match the session snapshot, then apply only a newer decimal-string `subagent.revision` for the same provider/id. A newer revision may move a terminal subagent back to `running`, so a terminal lifecycle is not final. `session.list` and `session.inspect` remain the reconnect seed through `SessionInfo.subagents`. |
| `background_state` | `{session_id: SessionId, background: SessionBackground \| null, runtime?: SessionRuntimeIdentity}` | The session's background-task snapshot changed. `background: null` clears it: the runtime ended, or the reporting Claude process exited, released its session (except for `/clear`) or started or resumed one, or another agent process started a session. Current daemons emit `runtime`; clients accept the event only when its runtime id and generation match the current session snapshot, the same rule as `subagent_state`. `session.list` and `session.inspect` seed the snapshot through `SessionInfo.background` after reconnect. |
| `attach_opened` | `{session_id: SessionId, stream_id: string}` | A pending attach token was redeemed and a raw stream opened. |
| `attach_closed` | `{session_id: SessionId, stream_id: string}` | A raw attach stream ended or was detached. |
| `attach_ownership` | `{session_id: SessionId, ownership: SessionAttachOwnership}` | The attach roles of a session changed: a claim moved the role, a claim was released, an owner's grace lapsed or was restored, or a client was listed or unlisted. `ownership` is the same shape `session.inspect` reports, so a connected client finds its own entry by `stream_id` and follows its role without reconnecting. A daemon that predates the event never emits it, and a client falls back to the role its `session.inspect` reported. |
| `notification_created` | `{record: NotificationRecord}` | A durable notification record was created. |
| `notification_updated` | `{record: NotificationRecord}` | A notification record changed lifecycle status, was upgraded by higher-priority source dedupe, or was acknowledged by resolve/supersede processing. |
| `notification_deleted` | `{notification_id: NotificationId}` | A notification record was logically deleted. |
| `subscription_lagged` | `{channel: "session" \| "notification", skipped: number}` | This subscriber read too slowly and the daemon dropped `skipped` events of `channel`. It is the first line after the gap of that channel, before any later event of the same channel. A client that gets a `channel` it does not know re-seeds every list it follows. |
| `heartbeat` | `{}` | The stream was quiet for the `heartbeat_ms` the subscriber asked for. Sent only to a subscriber that asked; every forwarded event, a heartbeat included, restarts the quiet interval. |

Subscription connections ignore further client input after the ack. A slow
subscriber loses the oldest events when its channel overflows; the daemon then
sends a `subscription_lagged` event for that channel before any later event of that channel,
and the subscriber re-seeds by calling `session.list` (and `session.inspect`)
for the `session` channel or `notification.list` for the `notification` channel.
The order is per channel: an event of the other channel may arrive before the
notice.
The channel capacities are the `[subscriptions]` keys `session_event_capacity`
and `notification_event_capacity` of `service.toml` (default 128 events each).
Both new events are additive: a client that ignores events it does not know is
unaffected, and nothing about the stream changes for a subscriber that sent
`null` params and keeps up.

## CLI Process API

Commands with `--json` write exactly one pretty-printed document to stdout and
reserve stderr for diagnostics. Success exits zero with:

```json
{
  "cli_version": "0.x.y",
  "protocol": {"minimum": 4, "maximum": 4},
  "ok": {}
}
```

A typed operational or usage failure exits non-zero and replaces `ok` with the
standard `err` object. Usage failures retain exit code 2. No human text is
mixed into stdout. Session output bytes are never logged; non-JSON
`session output` decodes standard base64 and displays UTF-8 lossily, while JSON
preserves the exact `SessionOutputResult`.

`pohunek host governance inspect <host> [--json]` is the CLI surface for the
read-only v4 governance snapshot. Human output labels the stable `HostId`,
approval-key reference, never-enrolled absence, enrollment relay/status/revision,
tagged principal-or-team owner and owner revision, and quarantine. `--json`
emits only the public `HostGovernanceStatus` result through the normal CLI
envelope. The command has no mutation sibling; it does not enroll, transfer an
owner, unenroll, or expose approval or transfer secrets.

`session new` accepts either `--input <text>` or bounded UTF-8 stdin through
`--input-stdin` / `--stdin`, never both. `session input` accepts either
positional text or `--stdin`, never both. Stdin payloads do not appear in argv,
diagnostics, or logs. The CLI validates observation byte/wait bounds and paired
runtime coordinates before dialing. `session wait` and waiting `session output`
use the Rust SDK's dedicated connections and preserve inherited request-origin
markers. `session new --request-timeout-ms <u32>` overrides the response deadline
for that creation request; zero is rejected. Without that flag, every creation
uses the Rust SDK's dedicated creation budget described below, which covers
the daemon's bounded worker startup and create hooks. `session new --request-id
<id>` (1 to 128 bytes of `A-Za-z0-9._:-`, refused with `cli_usage` otherwise)
sends the id as `client_request_id`, so repeating the same command returns the
session the first one created: `--json` then carries a top-level `replayed:
true` and no `prompt_delivered`, and the human output says the session was
already created. A host whose daemon does not advertise
`session_new_request_id_supported` is refused with
`session_new_request_id_unsupported` before the request is sent. `session new
--fetch-ref <ref>` (requires `--branch` and `--fetch-commit <sha>`) fetches
one extra ref from `origin` into the worktree's repository without checking
it out; `--json` then carries a top-level `fetched_ref`, and a replay of the
same `--request-id` answers `replayed: true` with no `fetched_ref`. A host
whose daemon does not advertise `session_new_fetch_ref_supported` is refused
with `session_new_fetch_ref_unsupported` before the request is sent. `session
new --opt OPTION=CHOICE` (repeatable, one choice per option) sends
`agent_options`; a malformed or repeated `--opt` is `cli_usage` (exit 2)
before any connection, and a host whose daemon does not advertise
`session_new_agent_options_supported` is refused with
`session_new_agent_options_unsupported` before the request is sent. `session
new --no-repo-hooks` sends `skip_repo_hooks: true`; `--json` then carries
`skip_repo_hooks: true` on the session, the human output prints `repo hooks:
skipped`, and a host whose daemon does not advertise
`session_new_skip_repo_hooks_supported` is refused with
`session_new_skip_repo_hooks_unsupported` before the request is sent. The one
CLI error after which a session certainly exists is `fetch_ref_outcome_missing`
(a first response without the outcome from an advertised daemon): the session
keeps running and its id is in `details.session_id`. `session new`
sends one `session.new` request and never resends it by itself. Only its own
refusals before that request (`cli_usage`, `confirmation_required`,
`confirmation_declined`, `session_new_request_id_unsupported`,
`session_new_fetch_ref_unsupported`, `session_new_agent_options_unsupported`,
`session_new_skip_repo_hooks_unsupported`) prove that
nothing was created. Any other failure except `fetch_ref_outcome_missing`
leaves the outcome unknown:
`request_timeout`, whose recovery hint says so; a transport error such as
`framing` locally or `remote_daemon_unavailable` for a remote host, which may
be a reply lost after the request was sent; or a typed daemon error returned
after the session was recorded, such as `session_runtime_reconnecting`. A
create in progress is listed only once its target, the `pre-create` and
`post-create` hooks included, and its launch are done. To find the session,
repeat the command with the same `--request-id`, or, without one, pass a
caller key such as `--meta launch=<id>` and look it up as described in
[Creation outcome](#creation-outcome): the lookup, how to read its result, and
why a retry without a request id can create a second session apply to
`session new` as well.

Initial input waits for an editable prompt or bracketed-paste enable signal,
up to the bounded startup grace for a silent agent; the body and submit key
are sent as separate PTY writes under the runtime input rules. A runtime that
declares `ready = "screen_idle"` waits for the editable prompt alone and fails
with `session_input_not_ready` when none shows before the grace ends. A
runtime that declares `ready = "manifest_idle"` (Codex) is as strict, but
accepts the detection manifest's winning idle evidence from the screen or the
terminal title. Recognized visible blockers outrank idle titles: the Codex
package covers the update popup, login/API-key entry, incompatible settings
and folder trust (including captured 20-column wrapping). After a recognized
blocker, cached idle evidence cannot release input until fresh idle evidence
arrives after the blocker disappears. This policy does not require a positive
initialized-composer screen; a title alone can qualify before any recognized
blocker appears.
Current SDK and CLI clients set `extended_input_ready_wait` on a typed
`session.new` with initial input. The daemon then uses the configured host
startup grace, or the runtime's longer `[input] startup_grace_ms` when it
declares one (the Hermes package declares 30000 ms). A request that omits the optional field keeps its silent-reader
wait capped at 500 ms, within the previous release's five-second client
request deadline; a visible readiness signal still ends either wait at once.

For example, keep untrusted prompt text out of argv by writing it on stdin:

```bash
printf '%s' 'Redacted input.' | pohunek session input s-42 --stdin --json
```

The resulting stdout remains exactly one JSON envelope. The input bytes do not
appear in that envelope, diagnostics, or structured logs.

`session list --all-hosts` queries `local` and every discovered peer in one
process, each host under the read deadline. Every host that discovery gives an
address and identity, reachable or not, becomes an entry; one unreachable host
never fails the command. `--json` keeps the normal envelope and puts the entries
in `ok.hosts`, one per host:

```json
{
  "host_id": "netbird:peer~<identity>",
  "transport_target": "netbird:peer~<identity>@18722",
  "ok": false,
  "elapsed_ms": 1002,
  "error_code": "request_timeout",
  "last_error": "timed out after 1s waiting for a daemon response"
}
```

A host that answered carries `sessions` (the same array a single-host `session
list --json` returns) instead of `error_code`/`last_error`; every entry carries
`elapsed_ms`. Human output prints one section per host, or the host's error
line. `--all-hosts` conflicts with `--host`, `--tree` and `--quiet` (exit 2).

### Assistant request and creation outcome

`pohunek assistant` takes its free-form request either as positional words or
through `--request-stdin`, never both. With `--request-stdin` the CLI reads
bounded UTF-8 text from stdin, under the same limits and control-character rules
as `session new --input-stdin`. It trims surrounding whitespace and embeds the
result in the opening prompt exactly where the positional words go, so both forms
create the same session and print the same `--json` result. Empty input, input
that is empty after trimming, and invalid input fail with `cli_usage` before the
CLI starts or dials any daemon. A stdin request cannot also answer the remote
confirmation prompt, so a remote launch with `--request-stdin` needs `--yes`
(`confirmation_required`), as a `--json` launch does.

`--request-timeout-ms <u32>` overrides the response deadline of the creation
request only, with the same parser and meaning as on `session new`. Without it,
the creation uses the Rust SDK's dedicated initial-input budget. `--request-id
<id>` and `--meta key=value` (repeatable) work as on `session new`: the id makes
the launch idempotent, the metadata is written atomically with the session.

#### Creation outcome

A launch against a daemon that advertises `session_new_request_id_supported`
sends its `session.new` with a request id and, when no answer arrives, repeats
the request once; against any other daemon it sends exactly one `session.new`
and never resends it.

The request id is `--request-id <id>` (1 to 128 bytes of `A-Za-z0-9._:-`,
`cli_usage` otherwise), or, without it, a generated `asst-` followed by 32
random hex digits. A daemon that does not advertise the flag is sent no
generated id; `--request-id` against it fails with
`session_new_request_id_unsupported` before the request is sent. The retry
happens only when an attempt got no answer: `request_timeout`, or a connection
that failed or dropped (`remote_daemon_unavailable`, `host_unreachable`,
`daemon_unreachable`, a framing or I/O error) or a reply that cannot be read. A
typed daemon error is never retried. One budget
`D` is measured from the first send: the explicit `--request-timeout-ms`, or
the Rust SDK's dedicated creation budget. The first attempt gets `D` minus a
reserve of five seconds (at most half of `D`), the retry what remains, so the
two never exceed `D`.

The daemon answers the retry at once when the first request reached it:

- **The session exists:** the launch succeeds with that session, and `--json`
  carries a top-level `replayed: true`. No second session, hook or prompt is
  made.
- **The create is still running:** `session_request_in_progress`, naming the
  session. The outcome is then known: a create is running as that session.

If the first request never arrived, the retry creates the session itself within
what remains of the budget. An outcome that stays unknown after the retry fails
with its error code, and every error of a keyed launch names the request id in
its message. On a local host the recovery is to rerun the same command, with the
same request, target and `--meta` flags and the same agent, plus `--request-id
<id>`: the launch then renders
the same opening prompt and the daemon answers with the same session, or with
`session_request_in_progress` while it is still being created. On a remote host
the opening prompt names a snapshot path the remote daemon picks for every
launch, so a new process cannot replay the request: when the first request
created the session the repeat answers `session_request_conflict`, whose
`details.session_id` names that session (otherwise the repeat creates it), or
look the session up with the `--meta` key you passed (below). A caller who passes `--request-id` and sees
an unknown outcome follows the same recovery. A request id names one launch: its
snapshot file is written by the first launch and kept by a repeat, so use an id
again only to repeat the same request.

Only the CLI's own refusals before that request prove that no session was
created: `cli_usage` (including an invalid stdin request or request id),
`confirmation_required`, `no_capable_agent`, `materialization_failed`,
`agent_cannot_read_bundle`, `session_new_request_id_unsupported` and
`session_new_context_pin_unsupported`. A refusal proves that the attempt raising
it sent nothing: in a keyed launch whose first attempt got no answer, the error
of the retry is returned and the first attempt's outcome stays unknown.

Without a request id (a daemon that does not support one), any other failure
leaves the outcome unknown, because the caller cannot tell whether it came
before or after the request:

- `request_timeout`.
- A transport error, such as `remote_daemon_unavailable`, `host_unreachable`
  or a framing or I/O error. The same code reports both a connection that
  never opened and a reply lost after the request was sent.
- A typed daemon error for `session.new`. Most of them mean the create failed
  and was rolled back, as described for `session.new` above. Some are returned
  after the session was recorded, for example `session_runtime_reconnecting`.

Such a request cannot be retried safely: a retry while the first create is
still running creates a second session. A caller-chosen correlation key makes
every attempt visible. Pass one, for example `--meta launch=<unique id>`, and
keep it for every attempt of the same launch. The key name is the caller's
convention: pohunek reserves and interprets none. After an unknown outcome,
look the key up before deciding:

```bash
printf '%s' 'Why does attach fail on my laptop?' \
  | pohunek assistant --request-stdin --meta launch=7f3a9c --json
# After an unknown outcome:
pohunek session list --meta-eq launch=7f3a9c --json
```

A host whose daemon predates the filters refuses them; list without the filter
(`pohunek session list --json`) and match each session's `metadata` instead.

How to read the result:

- **A listed session** is that launch. It may still be starting: the record is
  written after the launch and its pre-create and post-create hooks finish, but
  before the opening prompt is delivered. It can still be rolled back by
  `session_input_not_ready` or `session_input_stalled`.
- **An empty list** is not proof that nothing was created. A create still in
  progress is listed only once its launch and hooks finish, which can take
  many minutes.
- **After a retry**, more than one session under the key means duplicates. The
  caller keeps one and stops the rest.

## Agent Skill CLI

`pohunek agent-skill` prints the complete bundled agent skill for coding
agents. The skill bytes are embedded in the CLI binary at compile time, so one
binary version always prints identical output. The command is a local CLI
lifecycle, not a daemon public method: it never contacts a daemon, reads the
filesystem, or touches the network.

Default output is the embedded skill verbatim on stdout, ending with the
artifact's single trailing newline; stderr stays silent. With `--json` the
command emits exactly one pretty-printed CLI process envelope whose `ok`
payload carries the skill text and its lowercase-hex sha256 content hash:

```json
{
  "cli_version": "0.x.y",
  "protocol": {"minimum": 4, "maximum": 4},
  "ok": {
    "skill": "<complete skill text>",
    "content_sha256": "<64 lowercase hex characters>"
  }
}
```

The global `--host` flag is accepted and deliberately ignored. The skill is
embedded locally, so no host is resolved, probed, or connected to, and local
and remote invocations print the same document.

## Hermes Operator Plugin CLI

The Hermes operator plugin is a local CLI lifecycle, not a daemon public method.
Historically, M3 did not bump the then-current public protocol v2 or add a
Hermes-specific wire shape. Current builds use public protocol 5. The plugin
assets and generated skill come only from the installed, enabled and selected
official `pohunek.runtime.hermes` package; the CLI verifies them against the
package's closed operator sidecar, adds its own core hook reporter, and installs
them only into an explicitly selected Hermes profile or custom absolute home.
Without such a package, `install` and `update` fail with
`configuration/hermes_package_not_installed` and change nothing; `status`,
`doctor`, and `uninstall` keep working on an existing install.

```bash
pohunek integration install --agent hermes --hermes-profile default \
  --access-mode manage --allow-host local \
  --tool-timeout-ms 8000 --max-output-bytes 262144 \
  --max-screen-bytes 65536 --max-concurrency 1 --json
pohunek integration doctor --agent hermes --hermes-profile default --json
```

Hermes status reports `installed`, `enabled`, `modified` (a managed file differs
from the checksums its ownership marker records), `outdated` (the marker's asset
checksums, operator sidecar digest, package id, or package digest differ from
the selected package, so an untouched install from another package version or
from an older CLI's compiled copy is flagged; never set while no usable package
is selected, because no update could apply), `package_source_error` (the code
an install or update would fail with on the current package selection) and the
stale-sibling flags. The doctor's `asset_current`
check fails for an outdated plugin; `integration update` replaces it without
`--confirm-modified` unless `modified` is true.

`--hermes-profile default`, a named `--hermes-profile`, and an absolute
`--hermes-home` are explicit target selections; a profile and home cannot be
combined. `update` is Hermes-only and returns
`configuration/integration_action_unsupported` for another agent; `doctor`
and `uninstall` also serve Codex and Claude (`doctor` follows `--host`,
`uninstall` targets the local daemon and requires `--agent`). Hermes status
uses the same local target contract; daemon-backed Codex/Claude status uses the
new RPC without those local Hermes flags, and their install behavior is unchanged:

```bash
pohunek integration status --json
pohunek integration status --agent codex --json
pohunek integration status --agent claude --json
pohunek integration status --agent hermes --hermes-profile default --json
pohunek integration doctor --agent codex --json
pohunek integration uninstall --agent claude --json
```

The installation policy is Pohunek-owned, owner-private, and external to the
immutable plugin checksum set. It fixes the absolute `pohunek` executable,
protocol range, access mode, and host allowlist. `read_only` exposes only read
tools, `manage` adds bounded management, and `full` alone adds stop/remove.
Remote calls use the existing direct overlay transport. The policy is a
delegated-tool guardrail, not an authorization sandbox for a same-user process.

Install and update accept the non-repeatable bounds `--tool-timeout-ms <u32>`,
`--max-output-bytes <u32>`, `--max-screen-bytes <u32>`, and
`--max-concurrency <u8>`. Values must be positive and cannot exceed the policy
ceilings. Install defaults omitted bounds to their ceilings. Update inherits
each omitted bound and replaces each supplied bound; it also always refreshes
the stored protocol range from the updating Pohunek binary so it repairs
protocol drift. Other installed policy fields remain unchanged unless their
existing update flags replace them. Status, doctor, and uninstall do not accept
the bound flags.

The plugin never offers raw attach bytes, arbitrary protocol methods, raw argv,
or force bypasses. It repeats the daemon-authoritative origin denial before a
subprocess for exactly `session.stop`, `session.resume`, `session.remove`,
`session.resize`, `session.set_metadata`, `session.rename`, and
`session.input`. The plugin exposes no consent removal, so it has no counterpart for the daemon's denial of `session.remove_accepting_unconfirmed`. Exactly three lifecycle reports may target the origin:
`session.report_agent`, `session.release_agent`, and
`session.report_native_id`.

## CLI Notification Surface

The CLI exposes durable notifications through `pohunek notifications`:

- `pohunek notifications list`: list records on one host; `--all-hosts` includes
  local plus reachable daemon hosts from the standalone local overlay discovery
  cache. It does not need a local daemon to expand remote targets.
- `pohunek notifications watch`: stream `notification_created`,
  `notification_updated`, and `notification_deleted`; `--all-hosts` opens one
  subscription per reachable host. `--session`, `--kind`, and `--status` (or
  `--unread`) filter client-side on the record each create or update event
  carries; while any filter is set, `notification_deleted` events are dropped
  because they carry only the notification id.
Commands that support `--all-hosts` render per-host successes and structured
per-host errors. Cross-host notification aggregation is client-side; no central
notification server is introduced.

## Attach Stream

The attach byte stream is part of public protocol 5. It is not an implementation
detail of the CLI.

Sequence:

1. On a normal control connection, send `session.attach` with
   `SessionAttachParams`. Interactive clients should include validated
   `initial_dimensions` when their terminal geometry is known.
2. The daemon returns `SessionAttachResult` with a one-shot `stream_id`.
3. Open a second connection to the same daemon and transport family.
4. Send exactly one newline-delimited attach prelude:

   ```json
   {"attach":"a-<32 hex digits>"}
   ```

5. After the prelude newline, the worker applies `initial_dimensions` when
   present and the connection switches to raw bidirectional PTY bytes. The
   daemon first sends one complete ANSI repaint of the current terminal state,
   followed atomically by live PTY output at the repaint watermark. User input
   flows client-to-daemon.
6. Send `session.resize` and `session.detach` on the control connection, not on
   the raw byte stream.

Attach stream rules:

- The prelude has no `v` field. Its version is governed by the control protocol
  version that minted the `stream_id`.
- The prelude object must contain exactly one field, `attach`, with a non-empty
  string.
- `stream_id` is one-shot and short-lived. The current default TTL is 10 seconds. It is an opaque `a-` prefix followed by 32 lowercase hex digits drawn from
  the operating-system entropy source; it is not a counter and must not be
  parsed or guessed. Entropy failure refuses the mint with typed
  `attach_stream_id_unavailable`. The redeem connection is rights-checked
  against the stream's session like `session.attach`; a denied redeem returns
  `session_right_denied` and does not consume the stream. An expired token is
  not a pending stream: it answers the typed `attach_not_found` or
  `attach_expired` and is never a rights refusal.
- If redemption fails, the daemon replies with a normal error response on the
  second connection and does not switch to raw byte mode.
- After successful redemption, bytes are opaque. Clients must not assume UTF-8.
- The repaint is one synchronized-output bracket: it begins with `CSI ? 2026 h`
  and ends with `CSI ? 2026 l`, unless the program itself holds mode 2026 set,
  in which case the closing reset is omitted so the program's state is kept.
  Terminals that do not implement the mode ignore both sequences. A client that
  parses the stream itself treats them as ordinary private-mode sequences.
- A fresh attach never reconstructs the screen by replaying raw output emitted
  at historical terminal sizes. It starts from the current terminal snapshot,
  then receives live bytes without a gap or overlap.
- `initial_dimensions` is optional for non-terminal clients. Omitting it keeps
  the worker's current geometry while preserving snapshot-first attach.
- Workers negotiated below private worker protocol v3 cannot provide the
  atomic resize-and-snapshot guarantee. The daemon rejects such an attach with
  `runtime/attach_snapshot_unsupported`; restart the session on the upgraded
  worker or start a new session.
- `session.detach` cancels an active stream by `stream_id`; closing the raw
  socket also ends the attach. If the worker ended the raw stream with a typed
  failure, the first detach call after EOF returns that failure in the optional
  `error` field. The result is bounded, short-lived, and consumed once.
- `session.attach` may include `origin_session_id`, `origin_worker_id`, and the
  additive legacy `origin_daemon_id`. New clients read the stable worker id from
  their managed PTY environment. When the session and worker identify the
  target runtime the client is already running inside, the daemon rejects the
  attach with `daemon/attach_self_feedback`; this remains correct after daemon
  replacement.
- On the WebSocket relay transport, the attach prelude is
  sent as the first bytes on the `/daemon/<host>/attach` binary WebSocket. After
  redemption, every binary frame remains opaque PTY data.
- The raw stream carries no acknowledgement of the input a client writes. A
  client that needs to know the program read its input observes the terminal
  output or the session activity instead.
- The end of a client's input is a shutdown of its write half (a FIN) on a
  transport that has one: a Unix or TCP socket. With the Rust SDK, call
  `AsyncWriteExt::shutdown` on the stream inside a `RawStream::Local` or
  `RawStream::Remote`. The daemon then stops reading the client, keeps
  forwarding output and closes the stream once the program's terminal accepted
  the last input frame it sent ("written to the program's terminal", not "read
  by the program"), or earlier when the program exits, the session stops, the
  lease is released, a detach by stream id arrives, the worker reports an
  error or an output write fails. Output still queued behind the
  last acknowledgement when the stream ends may not be shown. A client with no
  input closes at once. A client must keep reading until the daemon closes the
  stream.
- A complete close of the connection is a disconnect. On a Unix socket the
  daemon sees it while a paste waits for the program and during that drain, and
  ends the attach at once; bytes the terminal has not accepted are dropped. The
  TS SDK and WebSocket clients have no end of input: `writable.close()` sends
  no FIN, `RawStream.close()` and a WebSocket close are a complete close of the
  connection (a relay's close reaches a Unix-socket daemon as a complete close
  of its upstream connection). A client that must know its input arrived
  watches the output or the session activity and then detaches
  (`session.detach`) or closes. A `pohunek` CLI older than this release that
  pipes input into a slow program ends its input with a half-close followed by
  its exit, which counts as a disconnect on a Unix socket.
- On a TCP connection (a remote host, or a relay whose upstream is TCP) the
  daemon sees a client's close only when it reads or writes the connection. It
  cannot tell a complete close from a half-close: both end the client's input
  and are drained. A client that disconnects while the program neither reads
  input nor writes output keeps the attach until the program reads, the session
  stops or the lease is released.

### Attach ownership (#2533)

Exactly one attached client owns the session's PTY geometry and input:

- The owner's `initial_dimensions` drive the PTY; a viewer attaches at the
  size the worker already has.
- Only the owner's raw input reaches the PTY. A viewer's input is acknowledged
  by being dropped, so a client's input shutdown and disconnect semantics keep
  working unchanged.
- A `session.resize` attributed to a stream with `attach` is refused with
  `not_attach_owner` when that stream is not the owner; a control-plane resize
  without `attach` always applies.
- The owner and the attached-client list are visible in `session.inspect` as
  `attach_ownership`. A disconnected owner stays listed with
  `connected: false` until its grace period lapses; the grace is a registry
  configuration value, not a hardcoded constant. A client finds its own entry
  by comparing `clients[].stream_id` with the `stream_id` of its latest
  `session.attach`, and reads `owner` there: an owner or a viewer reads its
  role, and a viewer promoted after the grace lapsed reads `owner: true` with
  no resize probe. No matching entry means the client is not connected: it has
  no attach stream, its token is unredeemed (an unredeemed `take` holds the
  role but is not listed, and the `owner` entry never carries a `stream_id`,
  because a token redeems by its id alone), or its stream ended (a reconnect
  mints a new id). A daemon without the field omits it from every entry, and
  the client keeps its fallback. Every ownership change is also published as
  `attach_ownership`, so a client that stays connected follows its role -- a
  claim, a displacement, or a promotion after a lapsed grace -- without waiting
  for a session event or reconnecting. The lapse and any promotion
  happen at the deadline on the daemon's own timer, not on the next ownership
  read, so the worker's owner count changes before a later query is answered.
- A disconnected owner reserves its role only while another client stays
  attached, so their next attach cannot steal it during the grace window. A
  returning owner whose `client_label` matches the disconnected owner's gets
  the role back with `"auto"` inside the grace window (a stable client claim),
  and `ownership: "take"` remains the explicit override. When the grace
  lapses while clients are still connected, the oldest connected client that
  did not attach explicitly as a `viewer` is promoted to owner, so a client
  that asked for the silent role is never given one whose input the daemon
  drops; when only explicit viewers remain, the session stays ownerless until
  one of them reattaches with `"auto"` or `"take"`. When the owner was the
  only attached client, the session is free
  immediately and the next attach — which carries no ownership data, as every
  client of the previous behaviour — re-claims it, so a single-client reconnect
  works exactly as before.
- A `take` that claims at mint but whose token never redeems restores the
  displaced owner, so a still-connected previous owner is never silently
  demoted by a token that failed.
- Clients are recorded as connected when their token is redeemed, not when it
  is minted: a minted-but-unredeemed token does not appear in
  `session.inspect`'s client list, and ownership entries are pruned when their
  last client releases or the session is removed.
- A client becomes owner by requesting `ownership: "take"` (`pohunek attach
  --take`), or implicitly with `"auto"` when the session has no live owner.
  `"viewer"` never claims it. `"auto"` is the default when the field is
  absent, so a single-client attach behaves exactly as it did before this
  field existed.
- A first attach asks for the role the daemon reports in `host.inspect` as
  `attach_default_ownership` (#2911): `"take"` under the `last_wins` policy of
  `[attach] ownership` in `service.toml`, so a terminal opened after another
  device left an attach running takes the session instead of landing a viewer
  whose resize is refused, and `"auto"` under `sticky`, which keeps the 0.46
  behaviour. The policy is a host setting because the daemon cannot tell an
  automatic reconnect from a fresh attach: a reconnect always asks for `auto`,
  so a client that wakes after a network drop never takes the role back from a
  terminal that took it on purpose. `--viewer`, `ownership: "viewer"` and
  `attach_ownership = "viewer"` in `attach.conf` keep the viewer role.
- `session.claim_ownership` moves the role to a stream that is already
  attached, and `o  Take ownership` in the attach menu sends it, so a viewer
  becomes the owner without detaching and re-attaching. A session may claim a
  stream of its own session the way it may detach one: the rights rule refuses
  a stream outside the caller's tree, not the stream the caller already drives.
  Several simultaneous owners are not offered: the worker keeps exactly one
  owner per session, so every terminal query (DA1, DSR 5, CPR) is answered once
  and one terminal drives the PTY geometry.

### Framed attach stream (#2536)

A client that sends `stream_format: "framed"` receives a different output
encoding on the same prelude connection. When the daemon echoes
`stream_format: "framed"` in the attach result, every output frame after the
prelude is one length-prefixed JSON document: a four-byte unsigned big-endian
length, then an `AttachStreamFrame` document whose optional `bytes` member is
the base64 payload. The frames are:

- `runtime` (the first frame): the `worker_instance_id` and decimal-string
  `runtime_generation` the offsets belong to.
- `replay { offset, bytes }`: retained output the client has not applied.
- `output { offset, bytes }`: newly observed PTY output.
- `snapshot { snapshot, fragment, bytes }`: one ANSI fragment of a terminal
  repaint beside its structured state; the `watermark` is where live output
  resumes. The optional `fragment { offset, total_bytes }` (additive within
  the public window; absent means the payload is the whole repaint) positions
  the fragment inside the complete repaint, so a client records the watermark
  as its next resume point only after the last fragment.
- `gap { missing_start, missing_end, watermark }`: an output range no longer
  retained; a `snapshot` follows.
- `exit`: the runtime's output ended.

The stream carries no input acknowledgements; input framing is unchanged.
A client that requests framing without `resume` gets the snapshot-first
sequence as today, but framed. A client that also sends `resume` with the
worker identity, runtime generation and last applied offset it read from these
frames gets the retained ring replayed from that offset when it is safely
replayable (`replay` frames only, no repaint). A resume falls back to the
snapshot seed — never an error, never a replay — when the offset is ahead of
the ring, a resize happened after it, the attach applies its own different
geometry, or the replay range holds a terminal-query or side-effect sequence
(`CSI 6 n`, `CSI c`, `OSC 11;?`, `OSC 52`, `OSC 9`, `OSC 777`), so no stale
reply reaches the program. A resume exactly at the ring end is an empty
replay range: the stream simply continues with live `output` frames. A resume
point naming another worker life is dropped at mint and re-checked at redeem,
and never replays stale bytes; a framed token whose live runtime identity or
resume-capable worker is gone at redeem is refused with
`session_runtime_changed` instead of silently going raw. A daemon that
predates framing ignores both fields and echoes no `stream_format`; the
client must then fall back to the raw stream. A client must tolerate an
unknown `kind` (decode it as `unknown` and ignore the frame whole) so a newer
daemon can add frame kinds within the version.

Rust SDK helpers:

- `attach_raw(host, socket_path, stream_id)`
- `attach_raw_local(socket_path, stream_id)`
- `attach_raw_tcp_addr(host, addr, stream_id)`
- `*_with_options` variants

These helpers open the raw connection and write the prelude before returning a
`RawStream`.

## External clients

The web control center and the native desktop GUI live in
[`zajca/pohunek-work`](https://github.com/zajca/pohunek-work) and are external
clients of this protocol and the SDKs; nothing in them is private. They pin
core by git tag (Rust crates) and by release-tarball URL and integrity (the
TypeScript SDK), and pin the protocol version they were built against: the
TypeScript SDK handshake accepts any version inside `CLIENT_PROTOCOL_VERSIONS`
and translates an older daemon's payloads, and a daemon one release newer serves
the previous version. Core crates beyond
`pohunek-client` that a Rust client links are a pinned, not a stable, API with no
back-compat shims. Four methods
are public obligations whose callers are mostly those external UI clients, so
core keeps server-side contract tests for each of them: `host.discover` and
`worktree.remove` are called only by the UI clients, `host.resolve` by the
TypeScript SDK, and `subscribe` is also called by the CLI (`pohunek subscribe`,
`pohunek attach`, `pohunek notifications`).

- `host.discover`: socket-level coverage in
  `crates/daemon/tests/health_socket.rs`
  (`public_bind_serves_host_discover_with_supplied_registry`,
  `host_discover_lists_this_machine_as_one_local_record`) and the
  version-mismatch contract test in `crates/daemon/tests/remote_tcp.rs`. The
  previous release's record shape decoding a `local` record is covered by
  `crates/protocol/tests/host_record_previous.rs`.
- `host.resolve`: socket-level coverage in `crates/daemon/tests/host_resolve.rs`
  (peer and pinned-route answers, `local` names, the typed errors, and
  `method_not_found` over the overlay listener) and the version-window refusal in
  `crates/daemon/tests/protocol_window.rs`; the TypeScript SDK side is covered by
  `sdk/ts/sdk/test/host-resolution.test.ts` and, against a real daemon,
  `sdk/ts/sdk/test/host-resolution.e2e.test.ts`.
- `subscribe`: socket-level coverage in `crates/daemon/tests/health_socket.rs`
  (`subscribe_streams_session_created_event` and the notification and
  agent-state subscribe tests) and the client subscription tests in
  `crates/client/tests/subscription.rs`.
- `worktree.remove`: socket-level coverage in
  `crates/daemon/tests/health_socket.rs`
  (`worktree_remove_over_the_socket_succeeds_and_fails_closed`): success after
  stop, `worktree_in_use` for a live session, `worktree_not_owned` for the main
  checkout, and `bad_request` for malformed params.

## Rust SDK Surface

The `pohunek-client` crate is the supported Rust client surface. New Rust
clients should use it rather than hand-writing protocol framing.

Public exports:

- `protocol`: re-export of `pohunek-protocol`.
- `local_socket_path()` and `local_socket_path_for(platform, effective_uid, env)`:
  the daemon's local socket path, resolved by the shared `pohunek_platform::paths`
  contract (`XDG_RUNTIME_DIR` on Linux, the per-user temporary root on macOS).
  An existing runtime directory or socket must be private to the caller: not a
  symlink, owned by the effective user, no group or other access, a private ACL,
  and every ancestor passing the trusted-directory policy — the same
  `TrustedDir` validation the daemon applies when it creates the directory
  (`pohunek-platform`, #2563); a missing
  entry passes, so connecting reports an absent daemon. The check is a
  point-in-time inspection of the entries, not a guarantee about the
  peer of a later connect: it does not verify the connected peer's uid. Failures are typed:
  `ClientError::LocalSocketUnresolvable` (`local_socket_unresolvable`: the
  runtime directory variable is missing or malformed), `LocalSocketPathInvalid`
  (`local_socket_path_invalid`: not absolute, a `..` component, a NUL byte or
  too long) and `LocalSocketUnsafe` (`local_socket_unsafe`), each carrying the
  `PathError` (re-exported with `PathEnv`, `Platform` and
  `UnsafeEndpointReason`) and each in the `configuration` class.
- `Client::subscribe_with_options(SubscribeOptions)`: subscribes with typed
  options. `SubscribeOptions::with_heartbeat(interval)` asks for `heartbeat`
  events; the client first reads `host.inspect` and refuses with
  `daemon/subscribe_heartbeat_unsupported`, before anything is subscribed, when
  the daemon does not advertise `subscribe_heartbeat`. `Event::subscription_lagged()`
  decodes a `subscription_lagged` event (`SubscriptionChannel::Unknown` for a
  channel this build does not know); `Subscription::next_event` still returns
  every event as an `Event`.
- `default_overlay_registry`, `overlay_registry_from`, `OverlayConfig`,
  `OVERLAY_CONFIG_FILE`, `DEFAULT_REMOTE_PORT` and `REMOTE_PORT_ENV`: the
  overlay configuration loader and registry builder ("Overlay configuration"
  below). They moved here from `pohunek-netbird`, which is not a pinned crate.
  A configuration failure is `ClientError::OverlayConfiguration`
  (`overlay_configuration_invalid`, `configuration` class).
  `OverlayConfig::from_file()` tells whether the providers were listed in the
  file (`false` for the NetBird default of an absent file), and
  `diagnose_overlays(registry, budget)` returns the `OverlayDiagnostic` of every
  configured overlay, a provider that has not answered within `budget` reported
  as unavailable.
- `ClientError::HostConfiguration { path, reason }`: `hosts.toml` exists but
  cannot be used. The mapping is `host_configuration_invalid`
  (`configuration` class); `reason` names the cause, at most a line number, and
  never a value from the file.
- `ClientError::SshOptionNotAllowed { host, option }`: a configured SSH host sets
  an `-o` key outside `ADMITTED_OPTION_KEYS`, the allowlist of keys an entry may
  set: keys that cannot influence which host key the `ssh` client trusts and that
  the transport does not emit itself (`ConnectTimeout` is derived from the
  caller's budget and is always sent first, so it is refused with the same code).
  No process is started; the mapping is `ssh_option_not_allowed`
  (`configuration` class), `msg` names the option key and `recover` points at the
  documented admitted list. There is no opt-in that admits the key.
- `ClientError::SshUnavailable { host, provider, source }`: the `ssh` client
  could not be started. The mapping is `ssh_unavailable` (`transport` class) and
  `recover` names installing an OpenSSH client on `PATH`.
- `ClientError::HostIdentityMismatch { host, overlay, address, expected, reported }`: a static peer's daemon reported a host id other than the one pinned in `overlays.toml`. The connection is dropped and no other request was served; the mapping is `host_identity_mismatch` (`discovery` class). `OverlayConfig::registry_without_static_peers()` builds the daemon registry without static peers, so `host.resolve` through the daemon never names a static peer, and `discover_peers`/`discover_snapshot`/`host discover`/`host list` never list one.
- `ClientError::HostUnreachable { host, overlay, address, port, source }`: a
  connection to a resolved peer failed. `overlay` is `None` when the caller
  dialled an address it resolved itself (`connect_trusted_tcp_addr*`,
  `connect_raw_tcp_addr*`). Its `transport/host_unreachable` mapping names the
  overlay, the address and the port in `msg` and, when the overlay is known,
  hints in `recover` that the remote host's `overlays.toml` must list that
  overlay. The same code is raised before dialing when the provider reports the
  peer as `Disconnected`, or as `Connecting` for longer than
  `connecting_stale_secs`: the `msg` then names the observed state
  (`OverlayError::PeerNotConnected`), and `host.resolve` can return it too.
- `ClientOptions::read(read_connect_timeout, read_deadline)`: the settings of
  one single-shot read-only call. `read_connect_timeout` bounds connection
  setup and remote resolution and `read_deadline` bounds each daemon request
  (a paged read spends it per page, never as one total for the command).
  `DEFAULT_READ_CONNECT_TIMEOUT` (1500 ms) and `DEFAULT_READ_DEADLINE`
  (3000 ms) are their defaults and derive from the same constants as the
  `overlays.toml` defaults; the CLI takes both from `overlays.toml`. Waiting
  and streaming calls keep the options below.
- `ClientError::overlay_state_budget(registry, budget)`: the typed failure of
  a read whose provider lookup outlasted the read connect budget. Every
  configured provider is named, so one provider reports its own
  `<provider>_state_unavailable` code (`discovery` class) and several aggregate
  as `overlay_discovery_failed`; the detail names the budget, so a wedged
  overlay CLI is never reported as a daemon response timeout.
- `OverlayConfig::registry_sharing(shared)`: the same registry with one provider
  snapshot shared across resolutions (the CLI's one read per invocation). Only
  the CLI uses it; `registry()` and `registry_without_static_peers()` observe
  every provider read, which is what the daemon needs.
- `SharedStatus::with_clock(max_age, clock)` and the `MonotonicClock` type: the
  snapshot's refresh age is judged on a monotonic clock, injectable so the
  expiry is provable without waiting; `from_status_at` stays the seam that feeds
  a provider state a scenario cannot produce.
- `resolve_host_peer_in(host, connect_timeout, registry)`: for a static peer
  the returned `address` is safe to dial only behind the host-id check that
  `Client` runs when it dials the `pinned_route`; a caller that dials
  `address` itself skips that check.
- `Client`: framed request/response and subscription client.
- `ClientOptions`: `request_timeout` and `connect_timeout`, both defaulting to
  5 seconds, and `origin_source`, set with `with_origin_source`. A typed
  `session.new` uses a dedicated connection with a response budget of 60
  minutes plus 1 second of transport headroom. This covers the valid host
  bounds of up to 10 minutes each for worker connection, worker
  initialization, and, with initial input, reader grace, plus the create
  hooks: `pre-create` and `post-create` each run a host layer and a repository
  layer capped at 5 minutes. The rest is room for other creation work.
  `Client::session_resume` and `session_resume_with` (and the generic
  `call::<SessionResume>`) also use a dedicated connection, with a response
  budget of 110 minutes plus 1 second of transport headroom: eleven lifecycle
  steps at the longest valid daemon bound of 10 minutes each. They are the
  retirement of the lost generation's job (the worker exit timeout), the
  cleanup sweep (up to three signalling passes, each waiting out the sweep
  grace after `SIGTERM` and again after `SIGKILL`, plus one settle window), the
  new worker's connection and initialization, and one step for the rest of the
  resume. A resume that outlasts the ordinary 5-second timeout therefore returns its real
  result or refusal. A deadline that still elapses returns
  `ClientError::SessionResumeOutcomeUnknown` (`session_resume_outcome_unknown`,
  transport class) instead of `request_timeout`: the daemon does not cancel the
  resume when the client leaves, so inspect the session before retrying.
  `session_stop`, `session_remove` and
  `session_remove_accepting_unconfirmed` (and their generic `call::<...>`
  forms) use dedicated connections too. A stop gets
  90 minutes (nine: the worker's stop or a conflicted runtime's job
  retirement, the cleanup sweep of up to three signalling passes, the rest),
  and a remove the stop's 90 minutes plus four hook runs at the daemon's
  5-minute hook timeout (the `pre-remove` and `post-remove` events, each with a
  host and a repository layer), 110 minutes. `session_remove_tree` (and its
  generic `call::<...>` form) uses a dedicated connection with a budget of
  64 removes (the cascade cap) at the remove budget each, since one call can
  remove a whole bounded tree. Each adds 1 second of transport
  headroom. An elapsed deadline returns
  `ClientError::SessionStopOutcomeUnknown` (`session_stop_outcome_unknown`; a repeated stop
  is idempotent), `SessionRemoveOutcomeUnknown`
  (`session_remove_outcome_unknown`), or `SessionRemoveTreeOutcomeUnknown`
  (`session_remove_tree_outcome_unknown`; the cascade may still complete, so
  inspect the tree before retrying), all transport class.
  `session_move`, `session_take_back` and `session_take_over` (and their
  generic `call::<...>` forms) use dedicated connections as well: a move and a
  take-over get the 60 minutes of a creation, a take-back the 90 minutes of a
  stop. Their elapsed deadlines are `SessionMoveOutcomeUnknown`
  (`session_move_outcome_unknown`), `SessionTakeBackOutcomeUnknown`
  (`session_take_back_outcome_unknown`) and `SessionTakeOverOutcomeUnknown`
  (`session_take_over_outcome_unknown`). A move plan and a take-over plan
  change nothing, so theirs stays `request_timeout`.
  A stop or remove
  queued behind a resume of the same session waits for that
  operation's lifecycle lock and can exceed any budget; that is an unknown
  outcome too, and the daemon completes the queued call after the client left.
  The daemon bounds its own wait for a worker's stop answer by the stop grace
  (four times, for the stop and the marker sweep), the kill reap deadline and
  the worker's terminal-commit wait plus a margin, after waiting up to 10 minutes for an earlier exchange on the
  worker's control connection (up to 80 minutes behind an input write, which
  the worker delivers on its own stall policy); a worker silent past that ends a removal with
  `worker_operation_failed`, and a stop through the service manager. The Hermes integration passes an explicit
  `request_timeout_ms`, which keeps overriding these budgets.
  `sandbox.take`, and `session.diff` of a sandboxed session, wait for an export
  of up to hundreds of megabytes: their generic `call::<...>` forms use a
  dedicated connection with a response budget of 15 minutes
  (`SANDBOX_TAKE_REQUEST_BUDGET_MS`) plus 1 second of headroom. A diff first
  asks `session.inspect` whether the session is sandboxed; a diff of any other
  session keeps the ordinary timeout, and so does every diff and take when the
  caller chose a `request_timeout`.
  `with_request_timeout` explicitly overrides
  these budgets, including with a shorter deadline; assigning a nondefault value
  to the public `ClientOptions.request_timeout` field has the same effect.
  Dropping the Rust request
  future ends the client's wait; it does not prove the daemon canceled a
  creation already in progress. Raw envelope requests retain the ordinary
  timeout.
  A request that times out, or is answered with another request's reply,
  leaves its connection unusable, because a late reply could be read as the
  answer to a later request. That call fails (`request_timeout`, or a framing
  error for the mismatched reply) and is never sent again by the client. The
  next `request` or `call` on the same `Client` opens a fresh connection to the
  same endpoint, learns the daemon's protocol version again (the daemon may
  have restarted on another version) and sends only its own request; the old
  connection is dropped, so its late reply is never delivered. A reconnect that
  fails returns the connect error and the following call tries again.
- `ConnectionOptions.request_timeout` in the assistant host API is `None` by
  default, preserving these SDK budgets. `Some(duration)` is an explicit
  override even when `duration` equals the ordinary 5-second default. An
  omitted serialized field also means `None`.
- `OriginSource`: where a connection takes its request origin from.
  `Environment` (the default) reads `POHUNEK_SESSION_ID` and
  `POHUNEK_DAEMON_ID` from the calling process and rejects a partial or invalid
  pair; `Omitted` attaches no origin of the connection's own and never reads
  the environment (a request built with an explicit origin keeps it).
  `DiscoveryOptions::with_origin_source` selects it for discovery probes.
- `Subscription`: raw event-line stream after a successful `subscribe`.
- `RawStream`: local Unix, remote TCP or remote SSH raw byte stream for attach.
  The SSH variant carries the stdin/stdout of the spawned `ssh` process.
- `HostConfig`, `HostEntry`, `HostTransport` and `SshHost`: the explicit owner
  host configuration. `HostConfig::load()`/`load_from(dir)` read `hosts.toml`
  (see "Host configuration" below); `HostConfig::ssh(name)` returns the SSH
  route of a configured host and `has_ssh_hosts()` tells a caller whether it has
  to read the file at all. `SshHost::new(name, destination)`,
  `with_user`, `with_port` and `with_options` build a route and validate every
  value that reaches the command line; `args(timeout)` is the complete `ssh`
  argument line, always starting with the fixed
  `-T -o BatchMode=yes -o StrictHostKeyChecking=yes -o ConnectTimeout=<s>`
  prefix. `ADMITTED_OPTION_KEYS` is the allowlist `with_options` enforces, one
  `(key, why it cannot influence host key trust)` pair each; a key the transport
  emits itself never appears in it.
- `Client::connect_ssh(&SshHost, options)`, `connect_raw_ssh`,
  `connect_raw_ssh_with_options`, `attach_raw_ssh` and
  `attach_raw_ssh_with_options`: connect a client or a raw stream through a
  spawned `ssh <destination> pohunek bridge`. The child is killed when the
  stream is dropped, so a dropped link never leaves a process behind.
- `ClientError`: SDK error enum with `to_protocol_error()` for structured
  rendering. An elapsed response deadline maps to `request_timeout`, distinct
  from connection and daemon-discovery failures; the timed-out mutation may
  still have completed remotely. A `session_resume`,
  `session_stop` or `session_remove` whose deadline elapses is
  `SessionResumeOutcomeUnknown`,
  `SessionStopOutcomeUnknown` or `SessionRemoveOutcomeUnknown` instead, and a
  move, take-back or take-over that changes something its own; see
  `ClientOptions` above. The SSH transport reports `HostConfiguration`
  (`host_configuration_invalid`), `SshOptionNotAllowed`
  (`ssh_option_not_allowed`) and `SshUnavailable` (`ssh_unavailable`).
- `next_request_id(method)`: shared correlation-id generator used by SDK-backed
  clients.
- `remote_host_with_port(host, port)`: formats a provider-resolved selector
  with an explicit non-zero daemon port.
- `ConfiguredTransport` and `OverlayRegistry`: validated provider registry with
  stable overlay IDs and one non-zero daemon port per provider.
- `OverlayTransport`: provider contract whose required typed identity resolver
  must match only the requested peer-ID or FQDN field; implementations cannot
  inherit an untyped selector fallback. A provider fills `remedy` of
  `OverlayError::StateRestricted` with a bounded, non-secret operator action.
  `discover_snapshot` reads the visible peers and this machine's own identity in
  one pass; a provider that derives both from one state read overrides it, so
  discovery runs the provider once and the `local` record and the peers cannot
  disagree (the default reports the peers only, so a provider without the override adds no local record).
- `discover_hosts(registry)`: aggregated configured-overlay discovery with
  default bounded probes.
- `discover_hosts_with_options(registry, options)`: the same discovery with an
  explicit per-probe timeout, overall deadline, and concurrency bound. Provider
  failures are isolated unless every configured overlay fails. Providers return
  remote peers; the machine itself is added as a `local: true` record for each
  overlay that reports its identity, and clients that fan out add their
  Unix-socket target explicitly and skip that record.
- `discover_hosts_report(registry, options)`: the same discovery as
  `discover_hosts_with_options`, returned as a `DiscoveryReport { records,
  failures }`. `failures` holds one `DiscoveryFailure { overlay, message }` per
  configured overlay that failed or missed the deadline, in registry order.
  A caller must not store a report with failures as a complete snapshot: the
  CLI cache and the daemon cache skip it, so a recovered overlay's peers show up
  on the next call.
- `collect_resolution_notes(future)`: runs `future` and returns its output with
  the notes the connection functions recorded on the same task when an
  unqualified host name resolved on the healthy overlays while another
  configured overlay failed. Outside such a scope nothing is recorded, and the
  library never prints the notes.
- Raw and attach helpers: `connect_raw*` and `attach_raw*`.

Host configuration: `hosts.toml` in the same owner-private config directory
(`<config>/pohunek/hosts.toml`) names the transport of a host the owner
configured explicitly:

```toml
[[host]]
name = "box"                 # typed after --host; never "local"
transport = "ssh"            # "ssh" or "overlay"
ssh_host = "box.example.net"
ssh_user = "owner"           # optional
ssh_port = 2222              # optional
options = ["IdentitiesOnly=yes"]  # optional; must be an admitted key
```

A `transport = "overlay"` entry takes no `ssh_*` key and behaves exactly like
an unconfigured name: it is resolved through the configured overlay and may
still be this machine. An SSH entry is explicit configuration, not a peer: it
never appears in `host discover`, `host list` or `host.resolve`, it opens no
listener, and a name configured as SSH is never checked against the overlay for
this machine's own identity. The file follows the `overlays.toml` rules: absent
means no configured host and nothing is inspected; when anything exists there,
the directory path holds no symlink and is owned by the user and not writable by
other accounts, and the file is a regular file owned by the user with mode
`0600`, UTF-8, at most 64 KiB, no unknown key, at most 64 entries. A refusal is
`host_configuration_invalid` and names the file and at most a line number, never
a value.

The SSH command line is fixed and its two decisive keys cannot be switched off:
`BatchMode=yes` and `StrictHostKeyChecking=yes` are always sent first, OpenSSH
keeps the first value it is given, and a command-line value wins over
`~/.ssh/config`, so neither key can be relaxed from `hosts.toml` or from the
user's config. The pinning reaches exactly those two keys. The `ssh` client still
reads the user's `~/.ssh/config` for the destination, and a trust key set there
(`KnownHostsCommand`, `UserKnownHostsFile`, `GlobalKnownHostsFile`,
`HostKeyAlias`, `RevokedHostKeys`, `HostKeyAlgorithms`, `ProxyCommand`,
`ProxyJump`) is honoured and can change which key
`StrictHostKeyChecking=yes` accepts or where it is looked up. This client neither
reads nor polices that file.

The `options` list is an allowlist of keys that cannot influence which host key
the `ssh` client trusts: `ConnectionAttempts`, `ServerAliveInterval`,
`ServerAliveCountMax`, `TCPKeepAlive`, `IdentityFile`, `IdentitiesOnly` and
`CertificateFile`, exported as `ADMITTED_OPTION_KEYS` with the reason each one is
safe. Every other key is refused at load time with `ssh_option_not_allowed`,
which names the key and never a value from the file; that includes
`StrictHostKeyChecking`, `BatchMode`, `UserKnownHostsFile`,
`GlobalKnownHostsFile`, `KnownHostsCommand`, `HostKeyAlias`, `RevokedHostKeys`,
`VerifyHostKeyDNS`, `CheckHostIP`, `UpdateHostKeys`, `HostKeyAlgorithms`,
`ProxyCommand` and `ProxyJump`. The list is an allowlist because a denylist of
trust keys is stale by construction: every OpenSSH release may add a key that
changes trust. A key the transport derives itself is refused the same way:
`ConnectTimeout` comes from the caller's connect budget and is always sent first,
so an entry value would be shadowed without a word. There is no opt-in that
admits a refused key. `HostConfig::load_from` is the only constructor, so a
refused key never reaches a spawned `ssh`. A host this account does not know yet
is added to the file `ssh` reads for it, by default `~/.ssh/known_hosts`, after
the fingerprint is verified out of band, because this client never trusts a key
on the owner's behalf. The remote command is always `pohunek bridge`; no
configured value can name another program on the far side.

Overlay configuration: `default_overlay_registry()` builds the registry that
the CLI, the daemon and external Rust clients share. It reads
`<config>/pohunek/overlays.toml` (`XDG_CONFIG_HOME`, else `~/.config`):

```toml
providers = ["netbird"]   # "netbird", "tailscale" or both, each once; the order is the registry order
port = 18722              # optional; TCP port of the remote control listener
status_timeout_secs = 10  # optional; longest a provider status probe may run, 1..=120
read_connect_timeout_ms = 1500  # optional; read-only connection setup and resolution, 100..=10000
read_deadline_ms = 3000         # optional; per-request deadline of one read-only call, 100..=60000
connecting_stale_secs = 10      # optional; how long a Connecting peer stays dialable, 1..=120
```

The file is optional. When it or its directory is absent the host works over
`netbird` on port 18722. When nothing exists at the file path (no file, no symlink) the defaults apply
and the directory is not inspected: there is no configuration to trust, and a
writer in an unsafe directory can only make a file appear, which is then
refused, or delete it, which falls back to the NetBird default. When anything
exists there, every component of the directory path must be a real directory
(no symlink) owned by the user or root and not writable by other accounts, and
the file must be
a regular file owned by the user with mode `0600` and at most 64 KiB, in
UTF-8. Parsing is strict: unknown keys and wrong types fail. `status_timeout_secs`
is one deadline for the provider status command of either provider (`netbird
status --json`, `tailscale status --json`); it defaults to 10 and a value
outside `1..=120` fails. A command still running at the deadline is killed and
reaped together with any process it started, and the probe fails as `<overlay>_state_unavailable` with the message
"did not answer within"; host listing, discovery, `--host` resolution and the
daemon's remote-listener retry all end at that deadline (a `--host` command probes once to learn whether the name is this machine and once to resolve the peer, so a wedged provider costs it up to two deadlines): the connect timeout that bounds host resolution and the discovery deadline are raised to the status deadline plus two seconds when they would be shorter. The command is also killed, with its helpers, when the caller's operation is cancelled or the calling process exits or is interrupted. The group is sent `SIGKILL` in up to three passes on the
reap paths, and in one pass by the supervisor when the calling process dies or
the command ends; on macOS a process that forks at the very instant of a signal
can escape the passes. The CLI runs its own `netbird status` directly, without
the `sh` supervisor: it is bounded by the read deadline and is killed with its
group when the call ends or is cancelled, but a CLI killed abruptly while the
probe runs leaves that one provider process to end on its own. The daemon's
provider probes keep the supervisor. `read_connect_timeout_ms` (default 1500,
`100..=10000`) bounds connection setup and remote resolution of a single-shot
read-only call, `read_deadline_ms` (default 3000, `100..=60000`, never shorter
than `read_connect_timeout_ms`) bounds each daemon request of one read-only call
(a paged `session list` or `notifications list` spends it per page, never as one
total), and
`connecting_stale_secs` (default 10, `1..=120`) is how long a `Connecting` peer
stays dialable: a `Disconnected` peer, or a `Connecting` peer whose provider
timestamp is older than that, fails before dialing with `host_unreachable`
carrying the observed state. `Idle` peers are always dialable. A provider that
outlasts `read_connect_timeout_ms` during resolution fails the read with its
own `<provider>_state_unavailable` code naming the budget, not with a daemon
response timeout. Only that command class spends the read budget: every other command
that names a host keeps the 5 s client defaults, including the
own-overlay-name check before dispatch, so a mutation or a waiting call is never
cut at the read budget. A local command, read or mutation, never loads
`overlays.toml`. A CLI invocation reads the provider status once and shares it
across every host it resolves; the snapshot is stamped with the time it was
taken, so the `Connecting`
age is measured against that stamp (a frozen snapshot never turns a fresh peer
stale) and a command that outlives `connecting_stale_secs` reads the provider
again. The snapshot is CLI-only (`OverlayConfig::registry_sharing`); a registry
built from `OverlayConfig::registry` (the daemon, the SDK) observes every
provider read, and its transports keep the `sh` supervisor. The three keys are
additive: a binary from an older release refuses an `overlays.toml` that sets one
of them (`deny_unknown_fields`, `overlay_configuration_invalid`, and the daemon
will not start), so a rollback must drop them from the file first. A peer address that
the status lists for another peer, for this machine, or in any of the peer's
addresses (a Tailscale node lists several) is never a route: a selector that reaches
it fails as `overlay_host_ambiguous` naming every peer that lists it, and
`host list` and `host discover` keep those peers as `candidate` records without
an address and with `reason = "address_ambiguous"`. An address that peers of
two overlays (or a peer and this machine's own address on another overlay) both
list is withheld the same way across overlays, and a bare name or
`<overlay>:<selector>` that resolves to such an address fails as `overlay_host_ambiguous`. `providers`
takes a non-empty list of known ids (`netbird`, `tailscale`), each at most once,
so one host can run both; an empty list, an unknown id and a repeated id fail
with `overlay_configuration_invalid`. The `[netbird]` table is accepted whenever
`netbird` is listed. On Linux with both ids, `pohunek doctor` and `daemon.doctor`
report one `overlay_coexistence` warning about the Tailscale firewall rule
that drops `100.64.0.0/10` traffic that is not Tailscale's (see the
[Tailscale guide](knowledge/guides/tailscale.md#run-netbird-and-tailscale-together));
macOS never reports it. The environment variable
`POHUNEK_REMOTE_PORT` overrides `port` for development and tests; a service-started
daemon does not receive it, so a port that must reach both the daemon and the
CLI belongs in the file. Every failure, including an unusable
`POHUNEK_REMOTE_PORT`, is `overlay_configuration_invalid` (class
`configuration`; before this code an unusable `POHUNEK_REMOTE_PORT` reported
`netbird_configuration_invalid`). Its message names the file and at most a line
number, never a value from the file — a `netbird` table failure names the
validated key (`netbird.static_peers.<key>` and the failed field), still never
a value — and no provider is consulted before it is raised. The daemon validates the file before it takes a lock, migrates the store
or adopts a worker, and exits with the same code in its error text. The daemon
reads the file at start, so a change applies after a daemon restart. A CLI of
this release reads `port` from the file while an older daemon still binds the
environment value or 18722, and so does a client of an earlier release (a CLI
on another host, or a Rust client pinned to an earlier tag such as the
`pohunek-work` gateway): set `port` only after every daemon and every client that
dials those hosts runs this release and the daemons are restarted. A pinned
client adopts the file when it bumps its pin. With `providers = ["netbird"]` the file may also carry `[netbird]` (`subnet`, an IPv4 network inside `100.64.0.0/10` from `/10` to `/30`, no host bits) and 1–32 `[netbird.static_peers.<name>]` entries with `address`, `fqdn` and a required `host_id`; the key is a lowercase DNS label other than `local`, the `{key, first fqdn label}` sets of two entries are disjoint, `address`/`fqdn`/`host_id` are pairwise distinct across entries, the `fqdn` is a lowercase DNS name of at least two labels at most 253 bytes with no trailing dot, and `address` must lie inside `subnet` (not the network or broadcast address). Those entries are used only while the NetBird overview is restricted (NetBird 0.83+, daemon status `Connected`); the client verifies the pin with `host.governance.inspect` before any other request on each connection to the static peer (`host_identity_mismatch` on a mismatch), and before a raw stream (`connect_raw_with_options`, `attach_raw_with_options`) the pin is pre-proved on a separate framed connection on the same path to the peer, after which the raw stream itself opens unverified. Static peers never appear in `host discover`/`host list`. When a full status is available it wins and the static table is cross-checked against it (`overlay_configuration_invalid` on a contradiction). The residual gap is a different mesh member that took the pinned address and reports the pinned host id itself; the id is self-reported and not detected. The daemon (`host.resolve`, and so the TypeScript SDK) never resolves static peers; one dialing through `host.resolve` therefore refuses them as `netbird_state_restricted`. Upgrade every binary and pinned client first. An older `pohunekd` refuses to start with the new table (the file is a schema error), and an older release rejects it as an unknown key. Invalid `port`/`netbird` values are `overlay_configuration_invalid` and name only the entry key, never a value.

Diagnostics. `pohunek doctor` checks the overlays that are configured instead
of NetBird unconditionally: one `<overlay>_cli` check per overlay, in the place
`netbird_cli` held (see `daemon.doctor`). It also reports `overlay_config`: `fail`
when `overlays.toml` is refused or `POHUNEK_REMOTE_PORT` is unusable (the message
names which, and no overlay is probed), `warn` when the running daemon serves another
overlay or port than the file configures, with the text "restart the daemon to
apply", and `ok` otherwise. A daemon that reports no overlay (an older release)
or does not answer is not compared, except that a daemon that answers with no overlay check while `overlays.toml` is present is flagged the same way: it ignores the file. When `POHUNEK_REMOTE_PORT` is set in the
shell that runs `pohunek doctor`, the warning names it, because it overrides the
file's `port` for that process only.

The daemon library ties the doctor's severity to the registry it serves:
`DaemonState::new`, `DaemonState::new_with_discovery` and `ControlServer::bind`
take an `OverlaySource` (`File` when `overlays.toml` listed the providers, `Default`
for the NetBird default of an absent file; `OverlaySource::of(&OverlayConfig)`
derives it), so no state carries a source its registry did not come from.

The `tailscale` provider reads `tailscale status --json` from the local
Tailscale CLI, found through the same trusted-executable lookup as the NetBird
CLI (a missing or untrusted binary is `tailscale_cli_missing`). The listener
address is the node's IPv4 address from `Self.TailscaleIPs`; without one, or
while `BackendState` is not `Running`, or in userspace networking (`TUN` false),
the listener has no address (`tailscale_listener_address_missing`) and the
discovery and resolution calls fail with `tailscale_state_unavailable`, because
a dial in the `100.64.0.0/10` range would otherwise leave through the default
route. A peer is selectable when it is in the network map, its key has not
expired, it is not flagged `ShareeNode` (a node of a user this tailnet shared a machine to), and the
status lists an address Tailscale assigns for that exact peer: IPv4 in
`100.64.0.0/10` or IPv6 in `fd7a:115c:a1e0::/48`, never the ChromeOS block
`100.115.92.0/23`, the service addresses `100.100.100.100` and
`fd7a:115c:a1e0::53`, or the 4via6 range. Tagged peers are selectable. The
`peer_id` is the stable node `ID` and survives re-keying; the name is the
MagicDNS name without its trailing dot and the short name is its first label.
`HostName` is never used. A peer is dialed on its IPv4 address when it has one,
else on its IPv6 address; an offline peer is listed without its address and can
still be named explicitly. Tailnet ACLs are the access control: the listener
authenticates nothing beyond reachability.

Public daemon construction is registry-explicit. `DaemonState::new` and
`ControlServer::bind` require a validated `OverlayRegistry`, and the shared
discovery cache cannot be constructed without one. This keeps `host.discover`
usable through the public server constructor instead of creating a latent
registry-less state.

Connection APIs:

- `Client::connect(host, socket_path)`: `""` and `"local"` use the Unix socket;
  any other host is resolved through the default configured overlay registry.
  This machine's own overlay name selects the Unix socket like `local`, a name
  it shares with a peer is `overlay_host_ambiguous`, and an explicit `@<port>`
  route always names a peer. A peer is dialed over its exact per-overlay route. `<overlay>:<selector>` restricts
  resolution to one configured provider. The optional
  `<overlay>:<selector>@<port>` form retains an explicit discovered daemon
  port while still resolving the selector through current provider state. The
  `@` character is reserved by this route grammar. Generated stable selectors
  use `peer~<base64url>` or `fqdn~<base64url>` without padding; the registry
  decodes the value and preserves its identity kind before provider resolution.
  Providers must implement that typed resolution explicitly and cannot reinterpret
  an FQDN as a peer ID or short name. This keeps raw provider IDs containing `/`,
  `+`, `=`, or `@` out of target grammar. A bare IPv6 literal
  remains an unqualified selector; only an explicit configured-overlay prefix
  qualifies it. A socket-address literal is not a bypass and must resolve under
  current provider policy.
- `Client::connect_with_registry(host, socket_path, registry)`: the same routing
  with a caller-supplied registry; ambiguous names fail closed.
- `names_this_machine(host, connect_timeout)` and `names_this_machine_in(host,
  connect_timeout, &registry)`: whether a host name is this machine's own
  overlay identity, resolved with `OverlayRegistry::resolve_target`. A
  provider's `resolve_selector` matches its own identity at the same steps as
  a peer's, so a name both carry is `overlay_host_ambiguous`, whose message
  lists every matching host and whose `recover` text names the
  selector of each: provider-qualified for a peer, `local` for this machine.
  When an unqualified name matches on two or more overlays, the hint lists
  `<overlay>:<name>` first for each overlay that matched exactly one peer, then
  the `peer~` and `fqdn~` forms. `local`, an
  unknown name, an unavailable provider, and a `@<port>` route answer `false`.
  `Client::connect` applies the same rule, so the CLI's alias table only saves
  a lookup (see `docs/cli.md`, host resolution).
- `resolve_host_target(host, connect_timeout)` and `resolve_host_target_in(host,
  connect_timeout, &registry)`: resolve a host once to a `ResolvedHost`, which is
  `Local` or `Remote { pinned_route, display }`. `pinned_route` is
  `<overlay>:peer~<id>@<port>` (`fqdn~` when the provider reports no peer id), so
  connecting to it looks the peer up by identity and a renamed or reassigned
  short name cannot select another peer; the address may change. `display` is the
  name the caller typed. A peer with neither a peer id nor an FQDN fails with
  `host_identity_unpinnable`; a static peer whose daemon reports a different
  host id than the pinned one fails with `host_identity_mismatch`.
  `pinned_host_id(overlay, peer_id, fqdn)` builds the
  `<overlay>:<selector>` part that fan-out targets share.
- `Client::connect_resolved_with_options(&resolved, socket_path, options)`:
  connects to a `ResolvedHost`; lookup failures and connection errors name
  `display`. Use it for every connection of one logical operation.
- Assistant: `HostConfig::pinned(id, host, pinned_route)` carries a pinned
  remote host through `prepare_with_options` and `start_prepared_with_options`;
  its `attach_host()` is the pinned route.
- `Client::connect_local(socket_path)`: direct Unix socket.
- `Client::connect_trusted_tcp_addr(host, addr)`: direct TCP for a route already
  validated by configured overlay discovery, with host context preserved for
  remote errors.
- `*_with_options` variants accept `ClientOptions`.
- `Client::attach_raw(stream_id)`: opens the raw attach connection on the exact
  endpoint selected for that client, without re-resolving the peer.

Request APIs:

- `Client::call::<M: protocol::Method>(params) -> M::Output`: sends one typed
  method request, pairing the method name, params, and success payload through
  marker types in `protocol::method`.
- `Client::handshake() -> ProtocolVersion`: calls `daemon.health` and returns the
  version selected by the first valid response on that connection.
- `Client::selected_version() -> Option<ProtocolVersion>`: returns the fixed
  per-connection selection after the first response.
- `Client::session_screen(SessionScreenParams)`: reads one rendered snapshot on
  the current connection.
- `Client::session_detection(SessionDetectionParams)`: requests current active
  manifest-region previews from the live detector task.
- `Client::session_read(SessionReadParams)`: reads bounded current-screen text on
  the current connection.
- `Client::session_output(SessionOutputParams)`: uses the current connection for
  an immediate read and automatically opens a dedicated connection when
  `wait_ms` is present.
- `Client::session_input(SessionInputParams)` and generic typed
  `Client::call::<SessionInput>`: use a dedicated connection when
  `wait` is present, budgets the wire timeout as the daemon's overall
  delivery-and-wait deadline plus fixed response headroom, and rejects successful
  responses that omit epoch- and runtime-scoped activity evidence.
- `Client::session_wait(SessionWaitParams)`: automatically opens a dedicated
  connection for the bounded long poll.
- `Client::session_wait_turn(SessionWaitTurnParams)`: opens a dedicated
  connection whose response deadline is `timeout_ms` plus transport headroom,
  or `MAX_SESSION_WAIT_TURN_MS` plus headroom when the request leaves the
  duration to the daemon default, so the client deadline never cuts a valid
  wait short.
- `Client::host_governance_inspect()`: calls `host.governance.inspect` with
  exact null parameters and returns the safe `HostGovernanceStatus` projection.
  It has no local cache or mutation behavior.
- `Client::session_resume`, `session_resize`, and `session_set_metadata`: typed
  lifecycle helpers used by automation clients.
- `Client::integration_status(IntegrationStatusParams)`: reads the complete
  daemon-managed Codex/Claude install contract without mutation.
- `Client::request(&Request) -> serde_json::Value`: sends one request and returns
  the `ok` payload in the current shape for low-level callers and framing tests;
  a daemon of another protocol version is refused with `daemon/version_mismatch` before any method runs.
- `Client::subscribe(&Request) -> Subscription`: consumes the client connection
  after a subscribe ack.
- `Subscription::next_line() -> Option<String>`: returns event JSON lines in the
  current shape.
- `Subscription::next_event() -> Option<Event>`: decodes one event JSON line into
  the protocol event envelope.
- `Client::create_notification(NotificationCreateParams)`: calls
  `notification.create`.
- `Client::list_notifications(NotificationListParams)`: calls
  `notification.list`.

SDK error mapping preserves daemon protocol errors and adds host/transport
context for local and remote failures. Use `ClientError::to_protocol_error()` to
render SDK failures in the same envelope taxonomy as daemon errors.

## TypeScript SDK Surface

The `@pohunek/sdk` package mirrors the Rust SDK surface for TypeScript clients.
Its browser-safe `@pohunek/sdk/browser` entry contains no `node:net` imports and
exports only the shared runtime and WebSocket path. Domain types, method maps,
event unions, constants, and generated protocol types come from
`@pohunek/protocol`; the SDK owns envelopes, framing, transports,
request/subscription orchestration, attach helpers, and structured client
errors.

Distribution: the TypeScript packages are not published to an npm registry.
Each release attaches three npm-pack tarballs, `pohunek-ts-protocol-X.Y.Z.tgz`,
`pohunek-ts-sdk-X.Y.Z.tgz` (the `@pohunek/sdk` package) and
`pohunek-ts-testkit-X.Y.Z.tgz`, each with a `.sha256` file in the same format as
the other release checksums. A consumer pins the release asset URL in its
`package.json`, for example
`"@pohunek/sdk": "https://github.com/zajca/pohunek/releases/download/vX.Y.Z/pohunek-ts-sdk-X.Y.Z.tgz"`,
and the lockfile records the tarball integrity. URL installs need Bun
1.4.0 or later: both `@pohunek/sdk` and `@pohunek/testkit` depend on
`@pohunek/protocol` through its release-asset URL, and Bun before 1.4.0 can
fail such an install with `@pohunek/protocol@<url> failed to resolve` when
one parent tarball arrives late, although the server answers every tarball
with 200. On an older Bun, `bun install --network-concurrency=1` avoids the
failure by resolving the tarballs sequentially. Inside each tarball every
`@pohunek/*` dependency is rewritten to the exact release-asset URL of the
sibling package for the same tag, so the closure resolves from one release and
the `@pohunek` scope is never looked up on a registry. `devDependencies`,
`scripts` and `private` are dropped from the packed manifests. Each tarball
ships compiled ES modules under `dist/`, matching declarations under `types/`,
and (for `@pohunek/protocol`) the `fixtures/*` data files; no TypeScript source
is shipped. The packed `exports` map points every entry at `./dist/*.js` with
a `types` condition at `./types/*.d.ts`, so the packages load under Node without
a loader or bundler and type-check under both `moduleResolution: "bundler"` and
`"nodenext"`. The packages have no third-party runtime dependencies. Within the
repository workspace the manifests keep pointing at `src/*.ts` for the Bun dev
loop; only the packed artifact is compiled, by
`sdk/ts/scripts/build-package.ts`. `@pohunek/testkit` is shipped compiled the
same way. Its root entry uses no Bun globals and runs on Node >= 20 and Bun; the
explicit `@pohunek/testkit/bun-relay` subpath needs `Bun.serve` and is Bun-only
(under Node it loads but `startTestRelay` fails fast, naming the subpath). The `sdk/ts/scripts/test/pack-contract.test.ts` contract test
installs the packed tarballs by URL against an unreachable registry, imports
every entry point under Bun and under the Node binary named by
`POHUNEK_TEST_NODE_BIN`, type-checks a consumer with both resolvers, and checks
that the browser entry reaches no `node:` module. It also starts the installed
`@pohunek/testkit/bun-relay` under Bun and tunnels a real WebSocket to a real
Unix-socket server, and asserts the root testkit entry does not expose the
relay. CI and the release SDK gate run
it under Node 20 and Node 22.

Public exports:

- `Client`: framed request/response and subscription client.
- `nextRequestId(method)`: shared correlation-id generator used by SDK-backed
  TypeScript clients.
- `SocketTransport`: direct Unix/TCP `node:net` transport for Bun/Node; exported
  only by the root `@pohunek/sdk` entry.
- `WsTransport`: transparent WebSocket relay transport using the
  WHATWG `WebSocket` global.
- `Transport`: pluggable transport interface with `control()` for framed
  control channels and `raw()` for unframed attach channels, and the optional
  `relayed` member. `relayed` must be `false` on a transport whose frames do not
  pass through a relay service (`SocketTransport` sets it); `WsTransport` sets it
  to `true`. A transport that omits it is treated as a relay, so a custom or
  wrapping transport must pass the wrapped transport's value through: otherwise
  every `session.new` with `secret_env` fails with
  `session_new_secret_env_relay_refused`.
- `ControlChannel`: `send(line)`, async `lines`, and `close()` for one framed
  control connection.
- `RawDuplex`: `ReadableStream<Uint8Array>`, `WritableStream<Uint8Array>`, and
  `close()` for one raw attach connection.
- `ConnectOptions`: TypeScript counterpart to Rust `ClientOptions`; the package
  does not export a separate `ClientOptions` alias. It carries
  `connectTimeoutMs` and `requestTimeoutMs`, both defaulting to 5000 ms, plus an
  optional validated `origin: {sessionId, daemonId}` pair. A typed `session.new`
  uses the same dedicated 60-minute response budget and 1-second transport
  headroom unless `requestTimeoutMs` is explicitly supplied;
  an explicit value replaces the dedicated budget. A timed-out creation may
  still have completed on the daemon, so inspect sessions before any retry.
  Typed `session.resume`, `session.stop`, `session.remove` and
  `session.remove_accepting_unconfirmed` calls also use dedicated connections
  (budgets exported as `SESSION_RESUME_REQUEST_BUDGET_MS`,
  `SESSION_STOP_REQUEST_BUDGET_MS` and
  `SESSION_REMOVE_REQUEST_BUDGET_MS`, equal to the Rust client's) and report an
  elapsed deadline as the `ClientError` kinds `sessionResumeOutcomeUnknown`,
  `sessionStopOutcomeUnknown` and
  `sessionRemoveOutcomeUnknown` (codes as in the Rust client). `session.move`,
  `session.take_back` and `session.take_over` do the same with their own
  budgets and `sessionMoveOutcomeUnknown`, `sessionTakeBackOutcomeUnknown` and
  `sessionTakeOverOutcomeUnknown`; a plan times out as `requestTimeout`. A consumer that
  switches exhaustively on `ClientError.kind` must handle the new kinds.
  The typed call opts into the configured host reader grace when it sends
  initial input.
  `sandbox.take` and `session.diff` follow the Rust client: the diff of a
  sandboxed session and every take get `SANDBOX_TAKE_REQUEST_BUDGET_MS`, and an
  explicit `requestTimeoutMs` replaces it.
  A request that times out, is answered with another request's id, or is
  answered with an unparsable line (or whose `subscribe` fails) leaves its
  control connection unusable, because a late reply could be read as the answer
  to a later request. That call fails with `requestTimeout`, `framing` or
  `json` and is never sent again by the client, reads included: the caller
  decides whether to retry. The next call on the same `Client` opens a fresh
  control connection through the transport, learns the daemon's protocol
  version again and sends only its own request; the old channel is closed
  (without waiting longer than `connectTimeoutMs` for it), so its late reply is
  never delivered, and concurrent callers share one reconnect. A reconnect that
  fails rejects with the connect error and the following call tries again. A
  closed client, a client whose subscription took the channel and a connection
  that selected an incompatible protocol version stay refused. A version
  probe on a fresh connection has its own `requestTimeoutMs`, so a call that
  probes can take up to twice that; an unanswered probe rejects with
  `requestTimeout` naming the probe. Dedicated calls (`session.new`, `wait`,
  `session.stop`, ...) are unaffected: they open their own connection and do
  not depend on the shared one.
- `RequestOrigin` and `resolveRequestOrigin`: explicit browser-safe origin
  configuration and atomic identifier validation. Browser and Bun/Node defaults
  are absent; the SDK never reads `process.env`.
- `ResolvedConnectOptions`, `DEFAULT_CONNECT_TIMEOUT_MS`,
  `DEFAULT_REQUEST_TIMEOUT_MS`, and `resolveConnectOptions`.
- `Subscription`: event-line stream after a successful `subscribe`.
- `decodeProtocolEvent`: decodes one event envelope into the generated typed
  event union when the event name is known.
- `CatchAllEvent`: forward-compatible shape for unknown event names.
- `RawStream`: `ReadableStream<Uint8Array>` plus `WritableStream<Uint8Array>`
  attach duplex.
- `ClientError`: structured SDK error with `toProtocolError()`.
- `CompatError`, `downgradeRequestParams`, `upgradeResult`, and
  `upgradeEventPayload`: edge adapters between the current protocol and an
  admitted older version, which `Client` applies on a connection that
  negotiated one; in this one-version window they pass payloads through
  unchanged and refuse any other version. Also exported for low-level callers.
- `ClientErrorClass`, `ClientErrorCode`, and `ClientErrorKind`: the SDK error
  taxonomy used by `ClientError`.
- `Request`, `Response`, `OkResponse`, `ErrResponse`, and `Event`: hand-written
  control envelopes used by the runtime SDK layer.
- `decodeResponse`, `isRequest`, `isOkResponse`, `isErrResponse`, and `isEvent`:
  envelope guards and decoders for low-level callers and tests.
- Raw and attach helpers: both entries export `connectRawWs`, `attachRawWs`,
  `connectRawTransport`, and `attachRawTransport`; the root entry additionally
  exports `connectRawLocal`, `connectRawTcp`, `attachRaw`, `attachRawLocal`, and
  `attachRawTcp`.
- Host resolution (root entry only): `resolveHost`, `connectHost`, and the
  `ResolvedHost` type.
- Re-export of every symbol from `@pohunek/protocol`, including generated domain
  types, `Methods`, `ProtocolEvent`, `EventName`, `AttachPrelude`,
  `PROTOCOL_VERSION`, `MAX_CONTROL_LINE_BYTES`, `EVENT_NAMES`, and individual
  event-name constants. Generated files under `sdk/ts/protocol/src/generated/**` are
  refreshed only by `cargo xtask ts generate`, never hand-edited.

Supported runtimes:

- Bun: supports the direct socket transport and the WebSocket relay
  transport.
- Node >= 20: supports the direct Unix/TCP socket transport through `node:net`.
  Node 18 is not supported: the SDK reads the `globalThis.crypto` global, which
  Node exposes without a flag only from Node 19.
- Node >= 22: supports the WebSocket relay transport through the
  built-in WHATWG `WebSocket` global.
- Browser: import `@pohunek/sdk/browser`; it supports only the WebSocket
  relay transport because browsers cannot dial daemon Unix sockets or
  overlay TCP directly.

Connection APIs:

- `Client.defaultOptions()`: returns resolved default timeouts.
- `Client.connectWs(baseUrl, host, opts?)`: WebSocket relay transport.
  `baseUrl` may use
  `http`, `https`, `ws`, or `wss`; the SDK connects to
  `/daemon/<host>/control` under that base URL.
- `Client.connectTransport(transport, opts?, remoteHost?)`: injection point for
  tests and custom transports that implement `Transport`. The transport's
  `relayed` member decides whether `secret_env` may be sent (see `Transport`).
- `connectLocal(socketPath, opts?)` and `connectTcp(host, {host, port}, opts?)`:
  root-entry Bun/Node helpers for a direct Unix socket or daemon TCP address.
- `SocketTransport.unix(socketPath, opts?)` and `SocketTransport.tcp(host,
  {host, port}, opts?)`: construct direct socket transports.
- `WsTransport.relay(baseUrl, host, opts?)`: constructs the WebSocket
  relay transport for `/daemon/<host>/control` and
  `/daemon/<host>/attach`. The method name predates the accepted team relay.

Request APIs:

- `client.call(method, params)`: typed call keyed by the generated `Methods`
  map. A configured origin is added to the wire request.
- `client.call("host.governance.inspect", null)`: the generated method map
  returns `HostGovernanceStatus` only after runtime validation of the exact six
  required fields, canonical opaque IDs and revisions, known lifecycle and
  quarantine values, and the enrollment/owner/quarantine invariants. A missing,
  unknown, malformed, or inconsistent result fails closed as the redacted,
  SDK-originated `daemon/host_governance_inspect_contract_mismatch` error; it
  never includes the raw response payload. The TypeScript SDK deliberately has
  no governance mutation convenience API and exports only the public-safe result
  types.
- `client.sessionInput(params)`: uses a dedicated connection when `wait` is
  present, budgets the wire timeout as the daemon's overall delivery-and-wait
  deadline plus fixed response headroom, and rejects successful responses that
  omit epoch- and runtime-scoped activity evidence.
- `client.sessionWaitTurn(params)` and generic typed
  `client.call("session.wait_turn", params)`: open a dedicated connection whose
  response deadline is `timeout_ms` plus fixed headroom, or
  `MAX_SESSION_WAIT_TURN_MS` plus headroom when `timeout_ms` is omitted, so
  `requestTimeoutMs` never cuts a valid turn wait short. A `timeout_ms` that is
  not a nonzero `u32` fails with `daemon/bad_request` before sending, because
  JSON would serialize `NaN` or `Infinity` as `null`, which the daemon reads as
  "use the default".
- `client.handshake()`: calls `daemon.health` and enforces strict protocol
  version equality.
- `client.request(request)`: validates the optional atomic wire origin, applies
  the client origin when configured, sends one raw request envelope, and returns
  the `ok` payload.
- `client.subscribe(request)`: applies the same configured origin, consumes the
  control connection after the subscribe ack, and returns `Subscription`.
- `client.close()`: closes the control channel.
- `subscription.nextLine()`: returns raw event JSON text or `null` on close.
- `subscription.nextEvent()`: returns `ProtocolEvent | CatchAllEvent | null`.
  Known event names decode to the generated typed union; unknown event names are
  preserved as `CatchAllEvent` rather than rejected, so older clients tolerate
  additive daemon events.

Attach APIs:

- Root-entry `connectRawLocal` and `connectRawTcp`, plus shared `connectRawWs`,
  open unframed raw byte channels without writing the attach prelude.
- Root-entry `attachRaw(host, socketPath, streamId, opts?)` redeems the stream
  on the daemon `host` names. `""` and `"local"` use `socketPath`; any other
  route is resolved once through the local daemon (see "Host resolution"), and a
  route that names this machine's own overlay name redeems on `socketPath`.
- Root-entry `attachRawLocal` and `attachRawTcp`, plus shared `attachRawWs`, open
  a raw channel, write exactly one attach prelude, parse a failed redemption
  response as `ClientError`, and otherwise return the raw attach stream.

Host resolution:

- `resolveHost(route, socketPath, opts?)` maps a host route as `--host` accepts
  it to a `ResolvedHost`: `{target: "local"}`, or `{target: "remote", display,
  address: {host, port}, pinnedRoute, overlay, peerId?, fqdn?}`. `""` and
  `"local"` answer without contacting the daemon. Any other route is resolved by
  the local daemon on `socketPath` through `host.resolve`, so the selector rules
  (provider-qualified selectors, `peer~`/`fqdn~` identities, `@port`, ambiguity,
  this machine's own overlay name) are the CLI's and the Rust client's; the SDK
  holds no copy of them. The daemon's typed errors keep their `code`, message
  and recovery hint (`host_unknown`, `overlay_host_ambiguous`,
  `overlay_host_unavailable`, `host_identity_unpinnable`), and a daemon of
  another protocol version fails with `version_mismatch`. `display` is
  the route as the caller typed it.
- `pinnedRoute` names the peer by its stable identity. Resolving it again
  selects the same peer after a name or address change, or fails with the typed
  unknown-host error if the peer is gone; it never selects another peer. A
  caller that opens several connections for one operation resolves once and
  reuses the endpoint.
- `connectHost(route, socketPath, opts?)` resolves the route once and connects:
  to `socketPath` for a local route, otherwise to the resolved peer with
  `connectTcp`. `host.resolve` is served on the local Unix socket only, so
  `socketPath` must name the local daemon.
- The browser entry does not export these functions; it has no Unix socket.

SDK error mapping:

- Daemon protocol errors are preserved as `ClientError.kind === "protocol"` or
  `"remoteProtocol"` and retain the daemon's original `class`, `code`, `msg`,
  and `recover` fields, except for the local TypeScript decoder's
  `daemon/host_governance_inspect_contract_mismatch` result. That redacted
  contract-mismatch error is SDK-originated even though it uses the normal
  structured protocol shape, as are the pre-send parameter refusals of the
  waiting helpers (`runtime/session_input_invalid_wait` and
  `runtime/session_wait_limit_exceeded` from `sessionInput`,
  `daemon/bad_request` from `sessionWaitTurn`).
- Most SDK-originated errors map into the public protocol taxonomy through
  `ClientErrorClass` and `ClientErrorCode`: `daemon_unreachable`, `framing`,
  `host_unreachable`, `remote_daemon_unavailable`, `request_timeout`, `io_error`,
  `json_error`, `session_input_wait_contract_mismatch`, `version_mismatch`,
  `daemon_protocol_too_old`, `version_translation_failed`,
  `session_new_secret_env_unsupported`,
  `session_new_secret_env_relay_refused`, `session_new_request_id_unsupported`,
  `session_new_context_pin_unsupported`,
  `command_unsupported` and
  `package_install_commands_unsupported`. `daemon_protocol_too_old` and
  `version_translation_failed` are the window errors: `ClientError.kind` `daemonProtocolTooOld` carries
  `tooOld.{host, method, daemonVersion, requiredVersion}` and is raised before the request is sent on a connection whose version is below the version the request needs; in the current one-version window no daemon negotiates a lower version.
  `host_governance_inspect_contract_mismatch` is the separate fixed, redacted
  SDK-originated governance-response validation error.
- `session.new` with a non-empty `secret_env` (through `Client.call` or
  `Client.request` or `Client.subscribe`) is gated by the SDK before the request leaves the process:
  - On a relay (`Client.connectWs`, or any transport whose `relayed` is not
    `false`) the call fails with
    `configuration/session_new_secret_env_relay_refused` (`ClientError.kind`
    `sessionNewSecretEnvRelayRefused`) before a connection opens, because the
    relay must never see raw secrets.
  - Otherwise the SDK sends `host.inspect {skip_runtime_probes: true}` on the
    connection that then carries `session.new`. Unless the daemon reports
    `session_new_secret_env_supported`, the call fails with
    `daemon/session_new_secret_env_unsupported` (`ClientError.kind`
    `sessionNewSecretEnvUnsupported`) and no `session.new` is sent, because an
    older daemon would drop the field silently. The result is remembered per
    connection, so the check and the send always use the same daemon connection.
  - Both errors use fixed text that names no variable and no value, and no
    `ClientError` field, message or stack carries the `secret_env` contents. An
    empty `secret_env` is treated as absent and skips the check.
- `session.new` with a `client_request_id` (through `Client.call` or `Client.request`) is gated by the SDK the same way, without the relay rule: the SDK sends
  `host.inspect {skip_runtime_probes: true}` on the connection that then carries `session.new`, and unless the daemon reports
  `session_new_request_id_supported` the call fails with `daemon/session_new_request_id_unsupported` (`ClientError.kind`
  `sessionNewRequestIdUnsupported`) and no `session.new` is sent, because an older daemon would drop the key silently and a retry would create a second
  session. The result is remembered per connection.
  the call fails with `daemon/session_new_context_pin_unsupported` (`ClientError.kind` `sessionNewContextPinUnsupported`) and no
  `session.new` is sent, because an older daemon would drop the field silently and start an unpinned session. The result is
  remembered per connection.
- `session.new` with a `fetch_ref` is gated the same way: unless the daemon reports `session_new_fetch_ref_supported`
  the call fails with `daemon/session_new_fetch_ref_unsupported` (`ClientError.kind` `sessionNewFetchRefUnsupported`) and no
  `session.new` is sent, because an older daemon would drop the field silently and start the session without the extra ref. The result is
  remembered per connection.
- `session.new` with a non-empty `agent_options` is gated the same way: unless the daemon reports `session_new_agent_options_supported`
  the call fails with `daemon/session_new_agent_options_unsupported` (`ClientError.kind` `sessionNewAgentOptionsUnsupported`) and no
  `session.new` is sent, because an older daemon would drop the field silently and launch every option with its default. An empty
  map selects nothing and is sent without the check. The result is remembered per connection.
- `session.new` with `skip_repo_hooks` set to anything but `false` is gated the same way: unless the daemon reports
  `session_new_skip_repo_hooks_supported` the call fails with `daemon/session_new_skip_repo_hooks_unsupported`
  (`ClientError.kind` `sessionNewSkipRepoHooksUnsupported`) and no `session.new` is sent, because an older daemon would drop
  the field silently and run the repository's hooks. `false` is sent without the check. The result is remembered per
  connection.
- `session.new` with `sandbox` set to anything but `false` is gated the same way: unless the daemon reports
  `session_new_sandbox_supported` the call fails with `daemon/session_new_sandbox_unsupported`
  (`ClientError.kind` `sessionNewSandboxUnsupported`) and no `session.new` is sent, because an older daemon would drop
  the field silently and start the agent on the host. `x86_64` Linux daemons report the flag; daemons on other targets
  (`aarch64` Linux, macOS) leave it false, answer `daemon/session_new_sandbox_unsupported`, and create nothing. Optional `sandbox_login`
  names the stored login (see `sandbox.login.add`) the session may use to reach its model provider: it requires
  `sandbox` (`bad_request` otherwise), is omitted from the wire when unset, and is part of the `client_request_id`
  fingerprint when present. The daemon reads the login at start and at every resume: a login the owner removed
  fails the start or the resume with `sandbox_login_not_enabled` (whose remedy names
  `pohunek sandbox login add <name>`), and a login whose grant (source, protocol, origin or base path, or the
  confirmed addresses) changed refuses the resume with `sandbox_login_refused` naming both. The name is reported
  as `SessionInfo.sandbox.login`, and `session.inspect` reports its counters as `SessionInfo.sandbox.login_use`.
  `SessionInfo.sandbox` describes
  the sandbox of a session that has one, and `ProjectInfo.sandbox_required` marks a project whose sessions must have one.
  A sandboxed session starts from the commit checked out at `cwd`, or in the repository's main checkout when `repo`
  or `project` names it, unless `base_branch` or the project's default base branch says otherwise, and from the branch
  of its name where that exists. The host fetches what a worktree would fetch: the base branch, `origin/<branch>` with
  `branch_source: "remote"`, and the ref of `fetch_ref`, which is in the sandbox under the reported name. No branch of
  the host is created or moved, so `on_diverged` only says whether the session starts from the remote head of a
  diverged branch. It takes no `cwd` beside `repo` or `project` and no `cwd` below the root of its checkout; each is
  `daemon/bad_request`.
- `session.new` with attention isolation metadata (`pohunek.attention.children` set to `isolate`, sent directly, through the CLI `--meta`, or through the Rust client's `session.new` parameters) is gated the same way: unless the daemon reports
  `session_attention_isolation_supported` the call fails with `daemon/session_attention_isolation_unsupported`
  (`ClientError.kind` `sessionAttentionIsolationUnsupported`) and no `session.new` is sent, because an older daemon would keep the metadata
  but ignore the isolation. `session.set_metadata` that sets the same key is gated the same way, while clearing the key (`null`) needs no flag.
- `Client.runCommand({ package, command, timeout_ms?, max_output_bytes? })`
  (also `Client.call("command.run", ...)`) runs one package-declared command
  and returns `CommandRunResult`. Only those four fields reach the wire; the
  SDK never forwards arguments, environment, working directory or stdin.
  - The call uses a dedicated connection whose deadline is the wire timeout
    (`MAX_COMMAND_TIMEOUT_MS` when omitted) plus response headroom, so the
    budget of other calls is unchanged.
  - A `timeout_ms` or `max_output_bytes` that is not a nonzero `u32` fails with
    `daemon/bad_request` before anything is sent.
  - A `command_*` daemon error keeps its `class`, `code` and `msg` (a remote
    host prefixes the `msg` with `host '<route>':` and the kind is
    `remoteProtocol`).
    `ClientError.details` returns a copy of the structured detail the daemon
    attached, for example `{ process_exit: { exit_code } }` or
    `{ process_exit: { signal } }` for `command_failed`; it is `undefined`
    otherwise, and `toProtocolError()` carries it too.
  - A daemon that answers `method_not_found`, or whose negotiated protocol
    version never defined `command.run`, fails with
    `daemon/command_unsupported` (`ClientError.kind` `commandUnsupported`).
- `package.install` and `package.link` with `accept_commands` set are gated by
  the SDK like `secret_env`: the SDK sends `host.inspect
  {skip_runtime_probes: true}` on the connection that carries the request and
  sends `accept_commands` only when the daemon reports
  `package_install_commands_supported`. Otherwise the call fails with
  `daemon/package_install_commands_unsupported` (`ClientError.kind`
  `packageInstallCommandsUnsupported`) and nothing is sent, because an older
  daemon rejects the key. `accept_commands: false` is the default and is left
  off the wire without a capability check.
- `ClientError.toProtocolError()` returns the structured error
  (`ObservedProtocolError`, a `ProtocolError` whose `class` may be `"unknown"`)
  for CLI/API rendering, and `recoverHint()` returns the optional recovery text.
  `errorClass` is `"unknown"` for an error whose class a newer daemon defines
  and this SDK does not; its `code`, `msg` and recovery text are the daemon's.

The Bun-only `@pohunek/testkit/bun-relay` subpath (not the root entry, which
also runs on Node) exports the loopback-only test relay used by the SDK
transport tests:
`startTestRelay({bindHost, port, targets})` returns a `TestRelayHandle`
(`url`, `port`, `close()`), with the `DaemonTarget`, `DaemonTargetSource`, and
`StartTestRelayOptions` types. `bindHost` must be a loopback address; any other
bind fails. The helper implements the WebSocket framing documented above as a
transparent 1:1 tunnel and is not a deployable relay or `pohunek-relayd`.
