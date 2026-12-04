# pohunek Documentation

This directory turns the product idea into implementation-oriented planning.

## Reference

- [Features and architecture overview](features.md) — what the core does,
  how a host is put together, and the trust boundary.
- [Manual installation](install.md) — release archives, the login service,
  upgrades, building from source, and a first session.
- [CLI guide](cli.md) — every command, multihost targeting, automation,
  notifications, the assistant, and Hermes.
- [SDKs and building your own client](sdk.md) — Rust and TypeScript SDK
  examples.
- [Development](development.md) — workspace layout, gates, fast loops, and
  release.
- [Triage of LOW and flaky findings](triage-low-and-flaky.md) — the severity
  ladder, the flaky ledger, the backlog sweep rules, and what is never filed.
- [Roadmap](ROADMAP.md) — the reconciled index of tracks, epics, and
  milestones; GitHub holds the scope and status.

## Source of Truth

- [Project idea](../idea.md) — the original, broad brainstorm (kept for context).
- [Application architecture](architecture.md) — the **authoritative current
  direction**. Where it disagrees with `idea.md`, it wins.

## Committed Direction (summary)

The shipped protocol 5 product is an **owner-operated personal multi-host
tool**: durable coding-agent sessions across the owner's machines locally or on
a NetBird (default) or Tailscale network. The optional team relay, developed in its own
repository ([`pohunekd/pohunek-relay`](https://github.com/pohunekd/pohunek-relay)), adds a public
multi-team control plane without replacing either owner path.

- CLI-first; Rust daemon + Rust CLI.
- Daemon owns PTYs; clients attach/detach. Agents run PTY/TUI-first.
- Codex, Claude Code, and the local interactive Hermes Agent runtime are
  first-class, each served only by its official runtime package from the signed
  release catalog; only `shell` is built in. Hermes is verified on 0.20.0, and its package
  accepts later 0.x releases. Its operator plugin
  comes from the installed Hermes package and is installed explicitly per
  profile or custom owner-private home; it provides typed tools, generated
  skill, and best-effort lifecycle reporting without reading Hermes
  `state.db`.
- Remote transport is **direct over the configured overlay** (NetBird by
  default, Tailscale opt-in), not an SSH bridge.
- Discovery is **tokenless overlay-local** + live capability query (no signed
  manifests, no mesh crypto).
- Control protocol: newline-delimited JSON over a Unix socket (local) and a TCP
  listener bound to the overlay's address (remote). Attach uses a **separate
  raw-byte connection** per PTY.
- Protocol v4 has no multi-user authorization; socket permissions and the
  configured overlay are its owner trust boundary. The planned relay owns principals, service
  accounts, teams, roles, and session ACLs, while `pohunekd` enforces only the
  enrolled relay and host-approved `HostShare` ceilings.
- The Rust SDK, native desktop app, and optional owner-path browser control
  center are shipped; the desktop app and the browser control center live in
  `zajca/pohunek-work`. The accepted team relay adds a separate team web surface;
  it does not replace the owner WebUI or require a relay local mode.

## Phases

- [Phase 1: Core Local Sessions](phases/01-core-local-sessions.md)
- [Phase 2: Remote Hosts over NetBird](phases/02-remote-netbird.md)
- [Phase 3 (superseded): Later Providers and libghostty GUI](phases/03-later-providers-and-gui.md)
  — historical; replaced by the SDK-first and native-desktop direction in the roadmap.
- [Phase 4: Browser Control Center](phases/04-browser-control-center.md)
  — historical plan behind the shipped optional owner-path browser control center.
- [Phase 5: rofi / sway Launcher](phases/05-rofi-sway-launcher.md)
  — historical; the launcher now lives in `zajca/pohunek-work`.

## Detailed Plans

- [Phase 1 implementation plan](plan-phase-1.md)
- [Public API](public-api.md) — versioned control protocol, envelopes, methods,
  errors, events, attach stream, and Rust SDK surface.

## Design Notes (proposals, pre-phase)

- [Track B web control center plan](design/track-b-web-control-center-plan-2026-07-22.md)
  — milestone split and reconciled decisions for the browser control center
  (thin owner gateway + browser-side aggregation in the client-core package,
  now in `zajca/pohunek-work`).

- [Delegated task runs RFC](design/delegated-task-runs-rfc.md) — accepted:
  task and turn records over ordinary sessions, causal turn settlement, blocking
  `task.wait`, typed results with repository evidence and checks, OpenCode
  2.x as the first provider with structured turn evidence, and
  manager/auditor composition above the daemon (the relay dark factory).
  Amended 2026-10-08 (design-only): durable client work items, a client
  acceptance eligibility policy, and host-enforced human input control
  (`task.input_control`). Amended 2026-11-06 (design-only): the owner answers,
  routed asks as the addressed answer path, and the shared `task` and ask MCP server.
  Its routed asks, ask tools, MCP session tools, and worker-attested path are not planned:
  the ask channel RFC was withdrawn on 2026-11-12 (#1987); the task MCP server stays;
  per-session rights continue rescoped as #2002 and #2005 in milestone 0.44.
- [Ask channel RFC](design/ask-channel-rfc.md) — withdrawn 2026-11-12 (#1987): the ask channel (Part A) is not planned,
  and its routed-ask and ask-tool amendments to the delegated task runs RFC are not planned. Part B per-session
  rights continue rescoped as #2002 and #2005 in milestone 0.44 (#2003 and #2004 closed as not planned;
  the MCP session tools and the worker-attested path dropped). The RFC keeps a durable ask
  primitive between a running agent and its operator (answer kinds, outcomes,
  expiry, refine), emission through the MCP server and a CLI ask command, routing
  of native permission prompts where a hook can answer them, owner surfaces, a
  `secret` answer kind that returns references, and the Pohunek MCP server with
  per-session rights (a guardrail, not a boundary); MCP now, an A2A gateway
  later.
- [Relay dark factory RFC](https://github.com/pohunekd/pohunek-relay/blob/main/docs/design/relay-dark-factory-rfc.md) — accepted
  (in the relay repository): relay authorization, budgets, audit, task projections and escalation for
  unattended manager/auditor delegation over the team relay; the factory is a
  client, never relay or daemon logic. Amended 2026-10-08 (design-only):
  protected audit reserves, the versioned FactorySpec run manifest, and a
  bounded semantic progress policy; factory tracking and recovery state stay
  client-owned.
- [Universal Pohunek Assistant](design/universal-assistant.md) - one ordinary
  session-backed assistant, steered by intent and launch context, for setup,
  project configuration, updates, troubleshooting, and general help.
- [First-class Hermes agent integration](design/hermes-agent-integration.md) —
  managed Hermes runtime plus a profile-scoped Hermes plugin with typed Pohunek
  tools, lifecycle hooks, and a generated skill.
  - [Implementation plan](design/hermes-agent-integration-plan.md) — complete
    protocol, worker, daemon, CLI, plugin, client, security, testing, and release
    workstreams.
- [Hermes operator guide](knowledge/guides/hermes-operator.md) — explicit
  profile/home selection, install/status/doctor/update/uninstall, access modes,
  safe tool loop, and recovery.
- [Hermes plugin rollout and recovery](runbooks/hermes-operator-plugin.md) —
  ordinary M3 rollout, canary verification, incident recovery, and safe removal.
- [Hermes plugin migration and rollback](migrations/hermes-operator-plugin.md) —
  one-time M1 context, upgrade-forward limits, and rollback boundaries.
- [Claude OSC 7501 canary](runbooks/claude-canary.md) — the Claude status-record
  table, the `claude canary compare` command, and how a difference is handled.
- [Projects: automatic git-repo awareness](design/projects.md) — detect the repo
  / worktree a session runs in and record lightweight projects; auto on session
  start or manual via CLI, no filesystem scan.
  - [Implementation plan](design/projects-plan.md) — milestones M1–M5, code
    touch-points, protocol compatibility.

## Dated Reviews and Audits (records, not current direction)

- [Architecture review 2026-07-04](architecture-review-2026-07-04.md) — the
  full-codebase review of v0.15.1.
  - [Remaining work](architecture-review-2026-07-04-remaining.md) — the items
    that stayed open after its fixup branch.
  - [Follow-up prompt](architecture-review-2026-07-04-codex-prompt.md) — the
    session prompt for that remaining work.
- [Rust guidelines audit 2026-06-26](refactor-ms-rust-guidelines-audit.md) —
  the audit and refactoring plan of the Rust guidelines pass.
