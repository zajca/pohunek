---
kind: added
---
Remote reads are bounded and fail fast. `overlays.toml` gains
`read_connect_timeout_ms` (default 1500), `read_deadline_ms` (default 3000) and
`connecting_stale_secs` (default 10): a single-shot read-only call uses the short
budget, a peer whose overlay state is `Disconnected`, or `Connecting` past the
threshold, fails before dialing with `host_unreachable` and the observed state,
and `Idle` peers stay dialable. One CLI invocation reads `netbird status` once
(directly, without a `/bin/sh` wrapper) and shares it across every host it
resolves. `pohunek session list --all-hosts` lists `local` and every discovered
peer in one process, each under the read deadline, with one `ok.hosts` entry per
host (`sessions`, or `error_code`/`last_error`, plus `elapsed_ms`); one
unreachable host never fails the command. ([#2626](https://github.com/zajca/pohunek/issues/2626), [#2627](https://github.com/zajca/pohunek/issues/2627))
