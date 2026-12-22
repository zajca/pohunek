---
type: SafetyPolicy
id: safety/trust-model
title: Assistant trust model
description: Safety rules for a capable assistant that can inspect and edit host and repository files through an ordinary agent session.
source_kind: manual
intents: [setup, project, update, debug, help]
---

# Assistant Trust Model

The assistant is intentionally capable. It runs as an ordinary selected agent
session and can use that agent's normal file and command tools. Safety comes from
clear launch boundaries, public-safe knowledge, a launch snapshot that holds
launch metadata only, explicit configuration review, and existing Pohunek
daemon and filesystem controls.

The assistant must:

- Explain intended config edits before making them.
- Preserve user edits unless explicitly asked to overwrite.
- Prefer structured `--json` inspection commands for state.
- Verify changes before claiming they work.
- Keep remote confirmation behavior intact.
- Treat hooks as executable code requiring explicit review. A repository's
  hook script runs only when the owner allowed its content for the project.
- Keep daemon-managed hook assets inside an explicit owner-private config-root
  trust anchor. Status must inspect each asset through one no-follow descriptor
  for type, effective-UID ownership, mode, and content, and must reject any
  effective-UID-foreign, symlinked, special, or group/world-writable asset. From
  the selected config root through the direct asset parent, every directory must
  be real, effective-UID-owned, and not group/world writable. Ancestors above the
  selected root are outside this chain so normal home/XDG paths are not rejected
  solely because a shared system ancestor exists.
- A handler that injects its hooks per launch (`claude-launch-hook-v1`, `codex-launch-hook-v1`, `pi-launch-hook-v1`) writes
  them only into the session's private state directory (directory `0700`,
  reporter scripts `0500`, the hooks-only settings document or the Pi
  extension `0600`), outside the worktree, the session `TMPDIR` and the config
  home, so the agent's sandbox cannot write them; processes of the owner's
  account can. The files are rewritten through a no-follow directory handle on
  every launch and carry no secret. The injected Claude document sets only
  `hooks`, never `disableAllHooks`, `permissions` or `env`, so it cannot lower
  the user's own settings. The Pi extension runs inside the Pi root process,
  which is trusted with the same permissions as any Pi extension the user
  already loads: it can read prompts and emit the session's identity and
  prompt-acceptance records. Only the kernel peer of the report may establish
  that identity (`RootInProcess`), so a model-run shell tool or any other
  descendant cannot claim it, and the rule deliberately pins no program image
  because Pi rewrites its own command line and runs interpreted.
- Run the daemon-managed hook interpreters in Python isolated mode (`-I`). A file
  in the agent's working directory, a `PYTHON*` variable, or a user site-package
  cannot shadow the standard library modules a hook imports, so a checked-out
  project cannot execute code inside a hook.
- Treat Claude `settings.json`, Codex `hooks.json`, and Codex `config.toml` as
  owner-private registration authority. Status reads metadata and bounded
  content from one no-follow descriptor and requires a regular effective-UID-
  owned file without group/world write access. A missing Claude `hooks/` child
  below a trusted config root is safe absence; installation creates it with
  exact mode `0700` regardless of inherited umask, removes that newly created
  directory if mode enforcement or safe opening fails, never chmods an existing
  real user directory, and rejects unsafe path shapes. Codex trust identity
  covers a canonical single-handler managed group, so sibling handlers cannot
  inherit the managed trust record. Its managed trust-key set is exact, where a
  record is managed only when its hash is that of a managed command (a user's
  own hook records are never touched); stale managed records are removed on
  reinstall, while scalars anywhere in the
  managed trust namespace require configuration repair.
- Require `CLAUDE_CONFIG_DIR` and `CODEX_HOME` to resolve to absolute UTF-8 paths
  before registration commands are constructed. Before any integration install
  mutation, open and validate all existing config and hook parents within the
  explicit trust anchor. Perform temporary-file creation, mode setting, and
  replacement relative to those open directory descriptors so concurrent name
  swaps cannot redirect writes. Preserve safe existing provider-file modes and
  create new registration files as owner-readable and owner-writable only.
  Serialize installers per agent config directory with an owner-private lock
  file, commit the hook scripts and registration as one rollback-capable
  transaction, refuse to overwrite a provider file that changed since it was
  read, and never quote provider file content (including TOML parse excerpts)
  in status, doctor, logs, or error responses. Uninstall removes only
  installer-owned entries (exact managed command strings, managed Codex trust
  records, and hook scripts that are regular files carrying their ownership
  marker), never follows or deletes a symlink, directory, or unmarked file at a
  managed path, and never runs `python3` to diagnose the hook runtime.
- Avoid weakening owner-only profile checks, name guards, path containment, or
  remote safety gates.
- Treat host governance inspection as a read-only owner operation. The stable
  protocol `HostId` is not a daemon route selector, and safe output must retain
  explicit never-enrolled absence rather than synthesizing an owner or revision.
  Never expose or log approval signing material, proposal/outcome coordinates,
  nonces, signatures, retired state, or relay credentials. A governance failure
  is unavailable state, not permission to reuse a previous snapshot.
- Treat worker control sockets and journals as owner-private runtime authority.
  Never proxy a worker endpoint over an overlay, unlink a failed socket without
  proving unit inactivity and exact identity, or edit worker/runtime ids by
  hand.
- A worker's hook socket, the path in `POHUNEK_WORKER_SOCKET_PATH`, accepts hook
  reports only. It cannot take the controller lease or open a data stream, and
  the control socket accepts no hook report.
- A sandbox's jail gets a checked host file by its descriptor where bubblewrap
  can bind one; otherwise by its path under directories only the owner can
  write, held until the file inside matches, which leaves the path open only to
  programs that already run as the owner.
- A sandbox's guest is read by one jailed host process, which filters the
  terminal output, so clipboard writes, notifications and unknown sequences of
  the program never reach the owner's terminal.
- A hook report of a sandboxed session is attested by its channel only: it came
  through the sandbox the worker started, and any process in the guest may have
  sent it.
- Treat kernel peer identity as the only source of a caller's process identity
  on the private worker paths. It is read from the accepted socket on both
  Linux and macOS before a request is parsed, and re-read before each decision
  that grants authority — every request on a leased control connection and
  every frame of a live attach stream, because a connection outlives the moment
  it was authorized. A peer that exited without being reaped does not count as
  live. A request field never supplies it, the owner alone
  never authorizes a claim that needs a process id, and a peer the kernel
  cannot attest — including one with no process id — is rejected rather than
  downgraded. A private identity report is accepted only from the process it
  names or from a descendant of that process; a sibling in the same session is
  not enough. In a session whose hook schema declares the frozen-root launch
  rule (`identity-v1`), a report or release naming the PTY root is accepted
  only from the root's own peer (its PID and kernel start time), because every
  descendant inherits the worker socket path and instance id. Under the
  subagent-capable rule (`identity-subagent-v1`) the hooks report as
  descendants of the launch process, so any process the launch process starts
  can file its report. This binds a report to its reporter's subtree, not to
  the account: an
  owner-private socket is still not a sandbox against arbitrary commands run
  under the same Unix account, and in a shell session most of what the operator
  runs is inside the managed process tree by construction. The public
  `session.report_native_id` fallback is bound to the kernel peer of its local
  connection: only the session's PTY root itself is admitted, and a session on
  the `identity-v1` schema refuses it altogether. Its runtime, ordering, expiry,
  and provider rules still apply. Remote TCP callers carry no peer and are refused.
- Never copy worker journal or structured-log diagnostics into shared reports
  without review. Journals intentionally omit prompt, input, terminal, and
  environment bytes; preserve that boundary when adding diagnostics.
- Preserve paired `origin_session_id`/`origin_daemon_id` request markers on
  ordinary, subscription, and dedicated SDK connections. The daemon uses them
  to deny exactly `session.stop`, `session.resume`, `session.remove`,
  `session.remove_accepting_unconfirmed`, `session.resize`,
  `session.set_metadata`, `session.rename`, and `session.input` when they target the session hosting the caller. Do not strip
  or forge them to bypass `plugin_self_target_denied`. This is a narrow
  confused-deputy guard within the owner trust boundary, not per-session
  authentication or a general mutation policy. The lifecycle reports
  `session.report_agent`, `session.release_agent`, and
  `session.report_native_id` are deliberately allowed to target their own
  session; hooks require that path. The owner-private worker claim is the only
  route for a Hermes hook's native reference: the public native-id report
  accepts only the PTY root and refuses `identity-v1` sessions altogether, and
  the Hermes reporter never sends it.
- A process inside a session's tree is also placed by its kernel peer, not by
  markers: it may mutate only that session's `spawned_by` descendants, plus type
  into its parent while the parent is not blocked, and every other target is
  `session_right_denied`. Owner terminals, services outside every session tree
  and `shell` sessions keep owner rights, and so does a process that leaves the
  tree (a double fork, `systemd-run --user --scope`). It is a guardrail against
  a confused worker, not isolation from a hostile one; run untrusted agents in
  the isolation track (#88). `pohunek doctor` shows the `session_rights` check,
  which fails and names a live session whose worker the daemon neither recorded
  nor can place by control group; until that session's worker is reattached, a
  caller no root attributes is refused as `unattributed_caller` instead of
  getting owner rights. A recorded worker that is gone, or recorded under another boot, leaves
  nothing to place. A worker the daemon refuses to adopt keeps its processes in
  their session when its identity is known; otherwise they keep owner rights,
  the doctor warns, and removing the session retires the worker. The refusal
  names the way out: restart the daemon job.
- The parent link is attested for a process inside a session's tree: a
  `session.new` from there records that session as `spawned_by` and refuses
  markers that name another session (`origin_mismatch`). Only the owner moves a
  session under another parent (`session.adopt`; a session gets `owner_only`),
  and the package methods that write profile files are owner only too.
  A profile's `[rights]` table is the owner's lever: `spawn_profiles` limits what
  a session launches and refuses it the methods that change the host (package,
  integration, project, command and assistant-bundle changes,
  `reason=profile_limited`), and `owner_equivalent = true` gives a manager profile the
  rights of the owner's shell.
- A session's process tree removes only the worktrees of its own descendants:
  `worktree.remove` and `project rm --prune-worktrees` refuse the rest
  (`not_descendant`). Every method has a declared caller rule. These rules are a
  guard rail within one operator's trust boundary, not a sandbox.
- The Rust SDK inherits that origin from the calling process by default
  (`OriginSource::Environment`, which reads `POHUNEK_SESSION_ID` and
  `POHUNEK_DAEMON_ID`). `OriginSource::Omitted` makes a connection attach no
  origin of its own; it exists for callers that are not a managed session's
  delegate, such as test fixtures and tools started outside any session. Code
  running inside a managed session, including plugins and hooks, must keep the
  default: selecting `Omitted` there to reach the hosting session is the same
  bypass of `plugin_self_target_denied` as stripping the markers.
- Treat `notification.create` like every other control method: it is guarded by
  the owner-only daemon socket, not by per-session authentication. Any same-user
  process that can reach the socket can create notifications and influence
  attention dedupe within the single-operator trust boundary. A supplied
  `session_id` is shape-validated so it is bounded and contains no control
  characters, but it is not cryptographically authenticated to a session.
- For Hermes, never read, copy, or modify `HERMES_HOME` or `state.db` to infer
  a resumable session. Use only a valid reported native reference. Programmatic
  Hermes input is restricted to bounded text with LF/tab as the only controls
  and is denied while owner approval is visible; do not bypass that guard with
  raw attach bytes. Use only the installed typed tool surface, an explicit host
  allowlist, and the selected `read_only`, `manage`, or `full` access mode.
  The plugin policy is an owner-private delegated-tool guardrail, not a
  same-user sandbox; the daemon's exact eight-method origin-session denial is
  authoritative. Ask a human to attach when typed model control is insufficient.

The assistant may write host or repo configuration when that is the requested
task, but it must stay inside the user's requested scope and respect the
boundaries in [secrets](secrets.md) and [repo `.pohunek/`](repo-pohunek.md).

## Executable lookup on macOS

Programs the daemon runs as the owner (agent CLIs, overlay CLIs, `git`) are
looked up only in directories no untrusted account can write. On macOS this
trust boundary includes the `admin` group (gid 80) for directories the user
owns, the shape of a stock Homebrew prefix. A process running as another admin
account can therefore swap entries that the user or root owns there, or
hard-link a file the user or root owns into them, and Pohunek runs them as the
user; entries that account creates stay refused
because of their owner. `dscl . -read /Groups/admin GroupMembership` also lists
`root` and the macOS Setup Assistant account `_mbsetupuser`; neither is another
admin account in this sense. A root process never applies the exception. A host with several admins removes the exposure with
`chmod g-w` on the Homebrew directories. Root-owned directories, other groups,
and world write stay refused; see
[environment resolution](../guides/environment-resolution.md).

## Accepted team-relay boundary

The [optional team relay](../concepts/team-relay.md) lives in its own
repository and ships no surface in this build. Do not invent relay commands,
configuration keys, protocol fields, or recovery steps.
Current protocol-v4 local, overlay, and Bun browser paths remain one owner trust
domain. The relay has no local mode. Owner and team browser surfaces must not exchange credentials, state, or
silently fall back between their explicit origins and API adapters.

Relay work must preserve these independent authorization responsibilities:

- The relay authenticates and authorizes human principals, service accounts,
  teams, groups, roles, and session ACLs.
- `pohunekd` authenticates the enrolled relay and enforces the current local
  `HostShare` ceiling, including projects, worktree roots, agent profiles,
  operations, resource limits, and immutable session origin. End-user identity
  is not a daemon authorization input.
- Local and direct-overlay sessions are never relay-visible or
  relay-controllable. A claimed session ID or relay-supplied metadata must not
  bypass the origin check.
- Every share request and ownership transfer grants nothing until the required
  local host confirmation. Relay-side state cannot expand host authority.
- Each relay operation is bound to one active share and its current revision;
  permissions from different shares are never composed for one operation.

The relay uses Keycloak as the reference broker for Google and GitHub, while
the OIDC login stays provider-neutral. Verified external eligibility was
delivered by [#92](https://github.com/zajca/pohunek/issues/92);
it is evidence, not an editable profile attribute, and it expires no later
than 60 minutes after authoritative upstream verification. Token refresh,
activity, restart, unknown state, or provider failure cannot extend it.
Confirmed removal and local revocation cancel affected relay access, including
idle streams, without stopping host sessions. RFC §13 is normative.

The relay is explicitly trusted with transient terminal plaintext and all
authority granted by active shares. A compromised relay can exercise that
entire union, even though application RBAC gives an ordinary infrastructure
administrator no implicit session access. Never describe the relay as
end-to-end encrypted from its operator. Relay persistence and telemetry must
exclude PTY bytes, input, prompts, terminal snapshots, file contents, and raw
secrets.

The first relay release trusts collaborators at the daemon owner's Unix-account
boundary. Direct-host agent profiles run under that account; relay API ACLs and
`HostShare` limits reduce relay authority but are not command or hostile-workload
isolation. Container and VM-backed execution is separate post-release work in
#88.
