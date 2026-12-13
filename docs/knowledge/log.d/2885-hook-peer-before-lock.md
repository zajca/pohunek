## Unreleased (2026-12-12, hook peer authorized before the state lock, #2885)

- All seven one-shot hook arms (`identity_report`, `identity_release`,
  `subagent_start`, `subagent_stop`, `subagent_snapshot`, `prompt_accepted`,
  `notification_create`) attest the connecting peer after the request bytes
  are read and before `shared.state.lock().await`: `reverify`, the ancestry
  walk (`peer_vouches_for`), a pin of the reported `(pid, start_identity)`,
  and a trailing `reverify`. The step returns the typed `AttestedReporter`
  proof; under-lock code consumes it and runs only the state-dependent
  `validate_hook_process` (plus `root_report_from_root` where it already
  ran). Control and data streams keep their per-decision recheck. No
  protocol, worker-protocol, integration, schema or journal change.
- Consequence 1: a PTY-descendant reporter that exits during the lock wait
  keeps a report naming the PTY root (case R1; red on the old code with
  `peer_exited`). The reporter's liveness after the read is not part of the
  decision, because the peer controls its own lifetime: a recheck after the
  wait loses honest reporters without stopping a connector that hands its
  descriptor off and stays alive.
- Consequence 2: the reported process is still guarded under the lock. If
  the reported `(pid, start_identity)` exits and is reaped, or is replaced,
  during the wait, `validate_hook_process` refuses with
  `reported_process_invalid` (case N3, with a positive control). An exited
  but unreaped subject still resolves and passes, which includes the PTY
  root the worker keeps unreaped. The pid-reuse window is closed by the
  `(pid, start_identity)` pair, never by the pid alone.
- Consequence 3: on Darwin the closed-client case is settled by the
  attestation, not by `reverify` on a closed socket: a live reporter that
  drops its client end during the wait keeps its report on both operating
  systems (case M2). A foreign live peer and an exited/replaced peer are
  refused before the lock with `peer_outside_subject` / `peer_exited` and
  journal nothing (cases N1/N2; A1-A3 pin the same refusal before the lock
  for `prompt_accepted`, `subagent_start` and `notification_create`).
- `docs/public-api.md` now states the read-time verification: a reporter
  that exits before the read is refused; one that exits after the read keeps
  its report unless it is itself the named process and has been reaped. The
  shipped reporters still wait for the answer up to the announced retry
  deadline (#2882); that wait is about the worker's slow answer, not about
  keeping the reporter alive for a recheck. A peer-refused `identity_report`
  no longer logs `worker.identity.answered`: it returns through the generic
  refusal before the timed answer path, so the refusal itself is the only
  record. No contract promised one answered event per report.
- Reason order follows the move: peer reasons (`peer_outside_subject`,
  `peer_exited`, `reported_process_invalid` from the start pin) are logged
  before the under-lock schema, runtime-generation (`runtime_mismatch`) and
  phase reasons. An operator therefore sees the peer verdict first when both
  the peer binding and the generation fail; the generation verdict is unchanged
  whenever the peer attests. The wire answer stays the generic refusal, so no
  new oracle appears. The Codex package diagnostics scenario
  (`assert_private_hook_diagnostics`) connects from the test process, which is
  outside the reported process's subtree, so its first failure is now the peer
  verdict; its leak checks are unchanged.
