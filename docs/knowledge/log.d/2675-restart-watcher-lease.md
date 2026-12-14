## Unreleased (2026-12-13, worker controller handoff on daemon shutdown, #2675)

- `DaemonShutdown::run` now hands the controller leases back after the registry
  phase: once `SessionRegistry::shutdown` reports quiescent background work, it
  calls the new `SessionRegistry::hand_off_worker_controllers`, which asks every
  live `RuntimeHandle::Worker` for a `ControllerReleased` answer and reports the
  count as `DaemonShutdownReport::released_controllers`. The registry phase and
  the handoff share one `shutdown_timeout` budget measured from the start of the
  phase, so a slow registry shutdown leaves the handoff only the remainder and a
  phase that used the budget up skips the handoff with a warning: two budgets
  would let them take up to twice `registry_shutdown_ms` and overrun the margin
  the exit timeout reserves. The release is worker state, not a store write, so
  the "shutdown writes nothing more" contract holds. A worker that is gone, slow
  or refusing is logged and left to the next daemon's startup reconciliation; a
  registry shutdown whose tracked work outlived the deadline skips the handoff,
  because a watcher still running could reconnect and take the lease back.
- The handoff asks the workers concurrently (`futures::future::join_all` over
  per-worker `tokio::time::timeout_at`). The sequential form it replaced broke
  out of the loop on the first worker that did not answer before the deadline,
  so one wedged worker starved the healthy siblings behind it: they kept their
  leases until the process dropped them and the next daemon retried
  `ControllerBusy` for exactly the workers the handoff exists to free. The unit
  tests in `crates/daemon/src/session/handoff.rs` cover that case (a wedged
  worker and a refusing worker next to a healthy one: all three are asked, only
  the acknowledging one counts) and the skip path (a spent budget asks no
  worker at all).
- The handoff stays out of `SessionRegistry::shutdown` on purpose: the worker
  closes the control connection when it answers the release, so a caller that
  keeps a worker handle across a registry shutdown loses it. The in-crate restart
  fixtures (`crates/daemon/src/session/tests/native_supersede.rs`,
  `crates/daemon/src/session/package_scenarios/test_fixture.rs`) do exactly that
  to steer a worker while no daemon runs, and releasing from the registry broke
  16 of those scenarios; the documented contract there is that shutdown stops the
  watchers and its owner hands the workers over.
- The stale connection came from `spawn_worker_exit_watcher`, a cooperative task
  holding a `SessionRegistry` clone that outlives `drop(registry)`: its
  reconnect branch stopped only on the daemon shutdown token, and the worker's
  lease recheck verified the still-running peer, so the lease never lapsed. A
  daemon starting in that window retried `ControllerBusy` until
  `worker_connect_deadline` and then settled on the record alone, so the stall
  never showed in `pohunek session inspect`.
- `crates/daemon/tests/health_socket/restart_adoption.rs` (moved out of
  `crates/daemon/tests/health_socket.rs`, which is back under the file-size
  ratchet at 10797 lines): the two live restart scenarios share one
  `SubprocessWorkerLauncher` across both daemons, as a service manager outlives
  a daemon process, keep the stopped registry alive while the next daemon
  starts, and stop the first daemon through the real `DaemonShutdown::run`, so
  only the handoff frees the lease. They assert the quiescent report and
  `released_controllers == 1`, and bound the restarted daemon's startup with
  `RESTART_ADOPTION_BOUND` (5 s): a daemon that has to wait out a held lease now
  fails the scenario instead of passing about 30 s later at the
  `worker_connect_deadline` the two scenarios used to allow. The adoption itself
  measured 47-60 ms over 16 sightings, so the bound is headroom, not a slow path,
  and it stays under half the 10 s deadline the missing release has to wait out.
- `docs/architecture.md` and `docs/runbooks/durable-session-workers.md`
  describe the handoff and what a stalled `reconnecting` restart means.
