## Unreleased (2026-12-13, reporter follow-ups from the #2899 review, #2901)

- `apply_background` in `server.rs` takes the snapshot's `SnapshotClaim` and
  reads the sequence, the task count and the owner pair from it. The claim's
  reporter is the attested subject of the peer proof, so the same-owner check
  and the persisted `background_owner` name the process the worker verified,
  never the wire request's copy of the pair. No behaviour change: the wire
  pid and start identity the attestation binds are the same values, so
  `reporter_peer` and the subagent scenarios stay green, and no protocol,
  worker-protocol, journal or schema change is involved.
- The `clear_exited_owner` doc names both refusal points of a later claim from
  the exited owner: `attest_hook_reporter` refuses it before the state lock
  when the peer cannot be attested, and `validate_hook_process`, reached
  through `hook_claim_valid` under the lock, refuses the owner that died while
  its claim waited for the lock.
- `docs/knowledge/runbooks/debug-session-runtime.md`: the list of worker
  outcome lines now names `worker.identity.rejected` with `identity.operation`
  `subagent_start` or `subagent_stop` for a claim refused by the peer
  attestation, the hook schema admissibility or `hook_claim_valid`, and states
  that an applied start or stop legitimately writes no line because its
  outcome is the subagent row in `session inspect`.
- `config.rs` and the `worker.launch_identity.retry.drain_timeout` message
  describe the production end of an overdue retry: `pohunek-sessiond` drops
  the runtime that holds the retry task when `serve` returns, and
  `ServerHandle::terminate` is the in-process test launcher's path.
- `crates/session-worker/src/server/tests/launch_retry_off_accept.rs`: the
  tick scenario pauses the clock, holds the auto-advance inhibitor and
  advances past one retry interval while the retry is gated, so the
  one-retry-at-a-time count has a barrier instead of hoping a real tick lands;
  the shutdown-drain scenario runs `launch_retry_drain_timeout` on the paused
  clock instead of waiting out a real 10 ms budget; the failed-persist
  scenario counts the verifications of its own run at the gate and waits for
  a later increment instead of an absolute `>= 2`.
