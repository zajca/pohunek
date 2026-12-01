## Unreleased (2026-11-27, worker protocol window 8..=10, #2536)

- The private worker protocol window changes: `PREVIOUS_VERSION` is now 8 (was 7)
  and `CURRENT_VERSION` is now 10 (was 8). Protocol 9 adds the framed attach
  stream, its resume point, the attach-role fields and the `snapshot` fragment
  split of #2533 and #2536; protocol 10 adds the capability-gated retained-output
  search of #2556. A worker whose newest protocol is 7 (started by a 0.35-or-older
  daemon and still running) is outside the window: the daemon does not adopt it,
  and the upgrade preflight reports its session as `would_not_be_adopted` with
  `worker_protocol_incompatible`, so the upgrade refuses without
  `--accept-runtime-loss`; the session must be relaunched.
  A worker started by 0.36 through 0.45 speaks `7..=8`, so it negotiates protocol
  8 and stays adoptable.
- Protocol 8 is the floor, so the daemon always sends `RecordActiveIdentity` and
  `ReleaseActiveIdentity`, and the worker snapshot always carries the forwarded
  claim's label, origin and reported session, the active identity revision, the
  write acknowledgement's `submit_mark_ns` and the `prompt_accepted_sequence`.
  The `session.active_identity.not_durable` cause `worker_protocol_v7` is gone.
