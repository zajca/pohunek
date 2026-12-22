## Unreleased (2026-12-22, sandboxed launches, worker protocol 11, #2929)

Worker protocol 11 adds `Initialize::sandbox` and the `sandbox` capability. A
daemon sends the field only to a connection that was granted it, so an older
worker, which would ignore it and run the program on the host, is never asked.
Workers of the previous releases are adopted as before. No released daemon sets
the field yet: there is no option that starts a sandboxed session.

For a sandboxed generation the worker's child is the supervisor, which gets the
program behind `--` and the program's environment as its own. A hook report is
admitted when the peer of its connection descends from the supervisor; the
process the report names is replaced by the supervisor's, and the journal
records the instance and `attestation = channel`.

One supervisor at a time holds an instance, and every jail holds the same
lock. A free lock shows that the jails' first processes are gone, not yet that
the machine is, so the supervisor records the monitor's processes and the
provider's `stop` and `reap` wait for them too. What has not ended is
`Uncertain`, and no second machine starts for the instance meanwhile. The daemon does not call `reap` yet; a worker that ends
closes the terminal, which stops the supervisor.
