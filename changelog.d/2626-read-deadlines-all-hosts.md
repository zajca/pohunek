---
kind: added
---
Remote reads are bounded and fail fast. `overlays.toml` gains
`read_connect_timeout_ms` (default 1500), `read_deadline_ms` (default 3000) and
`connecting_stale_secs` (default 10): a single-shot read-only call uses the short
budget per request (a paged read per page, never as one total; the session-name
lookup of `session inspect`/`screen`/`detection` is included), every other
command that names a host keeps its 5 s defaults (the own-overlay-name check
included) so a mutation or a waiting call is never cut at the read budget, and a
local command, read or mutation, never loads the file at all. A peer whose
overlay state is `Disconnected`, or `Connecting` past the threshold, fails before
dialing with `host_unreachable` and the observed state, and `Idle` peers stay
dialable. A provider that outlasts the connect budget during resolution fails
under its own `<provider>_state_unavailable` code, not with a daemon timeout. One CLI invocation
reads `netbird status` once (directly, without a `/bin/sh` wrapper) and shares the
stamped snapshot across every host it resolves; a command that outlives
`connecting_stale_secs` reads it again (judged on a monotonic clock, so a wall
clock step cannot freeze it), and the daemon keeps reading the provider fresh. `pohunek session list --all-hosts` lists `local` and every discovered
peer in one process, each under the read deadline, with one `ok.hosts` entry per
host (`sessions`, or `error_code`/`last_error`, plus `elapsed_ms`); one
unreachable host never fails the command. A binary from an older release refuses
an `overlays.toml` that sets one of the three keys (`deny_unknown_fields`) and
its daemon will not start, so a rollback must drop them from the file first.
([#2626](https://github.com/zajca/pohunek/issues/2626), [#2627](https://github.com/zajca/pohunek/issues/2627))
