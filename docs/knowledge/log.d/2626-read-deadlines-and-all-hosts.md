## Unreleased (2026-11-30, remote read deadlines, #2626)

- A single-shot read-only call now runs on a short budget from `overlays.toml`:
  `read_connect_timeout_ms` (default 1500) for connection setup and remote
  resolution and `read_deadline_ms` (default 3000) per daemon request. This
  covers `session list`, `session inspect`, `session screen`, `session
  detection`, `host inspect`, `host governance inspect`, `notifications list`,
  `health`/`status` and `project list`; waiting and streaming calls keep their
  existing budgets. The name lookup `session inspect`, `session screen` and
  `session detection` run before the read resolves on the read connection too,
  so a black-holed peer ends at the read deadline instead of the 5 s defaults. A paged read spends the deadline per page, never as one
  total. Every other command keeps the client defaults, and its
  own-overlay-name check too: a provider slower than the read budget never cuts
  a mutation (`stop`, `rm`, `input`, `resume`, `resize`, `metadata`, `rename`,
  `adopt`, `session new --host`, `host command run`) or a waiting call. A local
  command, read or mutation, never loads `overlays.toml` and keeps the 5 s
  client defaults, so an invalid file cannot break it. A peer that
  accepts a connection and never answers ends with `request_timeout` at the read
  deadline; a provider that outlasts the connect budget during resolution fails
  under its own `<provider>_state_unavailable` code naming the budget, not with
  a daemon response timeout.
- A peer whose overlay state is `Disconnected`, or `Connecting` for longer than
  `connecting_stale_secs` (default 10, measured on the provider's
  `lastStatusUpdate`/`lastSeen` against the time the snapshot was taken), fails
  before dialing with `host_unreachable` and the observed state in the message.
  `Idle` peers stay dialable.
- One CLI invocation reads `netbird status` once and shares the stamped snapshot
  across every host it resolves; a command that outlives
  `connecting_stale_secs` (a long `attach` or `wait`) reads the provider again
  instead of holding a frozen view. The refresh age is judged on a monotonic
  clock (`SharedStatus::with_clock`), so a wall clock that steps backwards
  cannot freeze the snapshot; only the peer-state age stays on the wall clock,
  because it compares the provider's own timestamps. The snapshot and the
  direct spawn live in the CLI layer: a registry built from `OverlayConfig` alone
  (the daemon, the SDK) has no snapshot, observes every provider read, and keeps
  the `/bin/sh` supervisor that the daemon's probes and Tailscale use. A CLI
  killed abruptly while its probe runs leaves that one provider process to end
  on its own.
- `pohunek session list --all-hosts` queries `local` and every discovered peer
  in one process, each under the per-request read deadline, and reports one
  `ok.hosts` entry per host: `host_id`, `transport_target`, `ok`, `elapsed_ms`,
  then `sessions` or `error_code`/`last_error` (one value, not three optional
  fields). One unreachable host never fails the command.
- The three new keys are additive: `deny_unknown_fields` makes a binary from an
  older release refuse an `overlays.toml` that sets one of them, and its daemon
  will not start, so a rollback must drop them from the file first (same
  precedent as `status_timeout_secs`).
