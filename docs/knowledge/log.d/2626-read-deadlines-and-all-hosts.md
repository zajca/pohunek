## Unreleased (2026-11-30, remote read deadlines, #2626)

- A single-shot read-only call now runs on a short budget from `overlays.toml`:
  `read_connect_timeout_ms` (default 1500) for connection setup and remote
  resolution and `read_deadline_ms` (default 3000) for the whole call. This
  covers `session list`, `session inspect`, `session screen`, `session
  detection`, `host inspect`, `host governance inspect`, `notifications list`,
  `health`/`status` and `project list`; waiting and streaming calls keep their
  existing budgets. A peer that accepts a connection and never answers ends with
  `request_timeout` at the read deadline.
- A peer whose overlay state is `Disconnected`, or `Connecting` for longer than
  `connecting_stale_secs` (default 10, measured on the provider's
  `lastStatusUpdate`/`lastSeen`), fails before dialing with `host_unreachable`
  and the observed state in the message. `Idle` peers stay dialable.
- One CLI invocation reads `netbird status` once and shares the snapshot across
  every host it resolves; the CLI runs it directly, without the `/bin/sh`
  supervisor that the daemon's probes and Tailscale keep.
- `pohunek session list --all-hosts` queries `local` and every discovered peer
  in one process, each under the read deadline, and reports one `ok.hosts` entry
  per host: `host_id`, `transport_target`, `ok`, `elapsed_ms`, then `sessions` or
  `error_code`/`last_error`. One unreachable host never fails the command and
  never delays the others past the deadline.
