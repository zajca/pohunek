## Unreleased (2026-12-10, memory pressure watching and session bounds, #425)

- `service.toml` takes two optional tables: `[memory_bounds]` sets the systemd
  `MemoryHigh`, `MemoryMax` and `MemorySwapMax` of each worker unit and of the
  session slice (Linux only), and `[memory_watch]` tunes the daemon's
  memory-pressure watcher. No schema bump; both are described in
  [the setup guide](guides/setup.md). Worker bounds reach new worker
  generations only, and the slice bounds apply at each daemon start.
- The daemon raises one `system` notification when the host enters a memory
  pressure level, with the dedupe key `memory_pressure:warning` or
  `memory_pressure:critical`. Only the daemon creates these keys, and they are
  not session attention. The record names the signals crossed, Shmem held by
  tmpfs, and the top sessions by id and agent kind.
- `pohunek doctor` and `daemon.doctor` gain `memory_bounds` and
  `memory_pressure`. On macOS nothing is sampled and no launchd memory bound
  is enforced.
- The durability boundary is stated in full: sessions survive closing a
  terminal and a daemon restart, crash or upgrade. They end as `lost` with
  `runtime_lost` on logout, reboot, a worker failure, or the end of the user
  service manager, see [debug a session runtime](runbooks/debug-session-runtime.md)
  and [the architecture concept](concepts/architecture.md).
