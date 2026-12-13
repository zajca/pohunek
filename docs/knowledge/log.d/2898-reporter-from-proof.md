## Unreleased (2026-12-13, reporter derived from the attestation proof, #2898)

- `Reporter` moves from `server.rs` into `server/hook_peer.rs` with private
  fields. `attest_hook_reporter` takes the wire `(pid, start_identity)`
  primitives and builds the `Reporter` inside the peer module, after the
  reverify / ancestry / start-pin / reverify sequence. All seven hook arms
  (`identity_report`, `identity_release`, `subagent_start`,
  `subagent_stop`, `subagent_snapshot`, `prompt_accepted`,
  `notification_create`) consume `attested.subject()`; no arm calls
  `Reporter::journaled` to authorize a report from wire fields. That is a
  convention, not a compiler guarantee: `journaled` is visible to every
  module under `server`, hook dispatch included. `apply_prompt_accepted`
  and `apply_subagent_snapshot` read the subject from the proof they
  already receive.
- The only remaining constructions are crate-internal reconstructions of
  journaled state (`Reporter::journaled`): the forwarded daemon claims in
  `server/forwarded_identity.rs` (the lease-authenticated daemon peer, not
  a hook peer), `identity_pins`, and one unit test. They never authorize a
  hook report from wire fields.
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
