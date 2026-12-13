## Unreleased (2026-12-13, reporter derived from the attestation proof, #2898)

- `Reporter` moves from `server.rs` into `server/hook_peer.rs` with private
  fields and no constructor outside that module. `attest_hook_reporter`
  takes the wire `(pid, start_identity)` primitives and builds the
  `Reporter` inside the peer module, after the reverify / ancestry /
  start-pin / reverify sequence; it is the only place a `Reporter` is
  constructed. All seven hook arms (`identity_report`,
  `identity_release`, `subagent_start`, `subagent_stop`,
  `subagent_snapshot`, `prompt_accepted`, `notification_create`) consume
  `attested.subject()`; `apply_prompt_accepted` and
  `apply_subagent_snapshot` read the subject from the proof they already
  receive. The hook authorization paths accept only `AttestedReporter`,
  so a `Reporter` cannot be obtained from wire fields alone.
- Journaled-state reconstructions use a separate `JournaledReporter`
  type: the forwarded daemon claims in `server/forwarded_identity.rs`
  (the lease-authenticated daemon peer, not a hook peer), `identity_pins`,
  identity marks, subagent evidence, and one unit test. No hook
  authorization path accepts a `JournaledReporter`, and there is no
  conversion back to `Reporter` or `AttestedReporter`; the only
  conversion is the one-way `Reporter -> JournaledReporter` used after
  attestation to store the subject in marks and evidence.
- No behaviour change: the reporter scenarios R1, N1-N3, M2 and A1-A3 stay
  green; accepted and refused reports, rejection reasons and log events
  are unchanged. No protocol, worker-protocol, integration, schema or
  journal change.
- The `clear_exited_owner` doc in `server.rs` now states the read-time
  verification: under the lock the attested subject is validated by
  `validate_hook_process`, so a late claim from a dead owner fails there.
  The session-runtime runbook states that a peer-refused `identity_report`
  logs only `worker.identity.rejected`, with no
  `worker.identity.answered` line.
