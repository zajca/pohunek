## Unreleased (2026-12-10, crash-recovery note, #424)

- A session resumed after the host lost its runtime now receives one
  crash-recovery note, so the agent continues the interrupted work instead of
  asking what happened. The note is rendered from a closed variable set
  (`${session_id}`, `${session_name}`, `${loss_detected_at}`, `${lost_at}`,
  `${cause}`, `${cause_code}`, `${last_activity_at}`, `${recovered_at}`) and
  never from transcript content or environment values.

  ```toml
  [recovery_note]
  mode = "submit"        # off | prefill | submit; submit is the default
  template = "…"         # optional; core's one-line default when absent
  ready_grace_ms = 5000  # optional; how long to wait for an editable prompt
  ```

- `[recovery_note]` is read from `service.toml` and from an agent profile. A
  profile's table overrides the host in either direction, key by key, and is
  excluded from the profile revision, so editing it never causes
  `agent_profile_changed`. A preset may carry one too; it layers over its
  parent's.
- A caller that resumes the session itself opts out for that call:
  `recovery_note: false` on `session.resume`, or `--no-recovery-note` on
  `pohunek session resume` and `pohunek session recover`.
- The delivery never blocks or fails a resume. `session.resume` answers with
  `SessionInfo.recovery_note` as `pending` (or `disabled`), and the delivery
  settles afterwards as `prefilled`, `submitted`, `blocked` (the agent showed a
  dialog such as a trust prompt), `not_ready` (no editable prompt within the
  grace), `template_invalid` (an unknown variable; nothing is written and
  `pohunek doctor` reports the name for the host table and for every installed
  profile template), `refused` (the render holds a control byte, or a
  multi-line note on a runtime without bracketed paste), or `failed`. A
  template that can never render says `template_invalid` in the answer itself,
  because no delivery is started for it. The state is live-only: it is never
  stored, and a daemon restart ends it.
- A delivery belongs to the runtime generation it started for. A resumed
  runtime that is lost again and replaced neither receives the older note nor
  loses the state its own delivery settled, so two generations never fight over
  one session's note.
- The note is delivered only when the runtime being replaced was `lost`. A
  session resumed after a clean exit gets none, and `recovery_note` stays
  absent.
- `pohunek session recover` waits, per member, until the note left `pending`
  (bounded by the client's own 60 s budget) before it resumes the next member,
  so two agents are never typing a note at once. `recover_sessions` in the Rust
  client and `recoverSessions` in the TypeScript SDK take the same opt-out.
- No protocol bump and no store schema change: `recovery_note` on
  `SessionResumeParams` and `SessionInfo` is additive, and the note never
  reaches the durable record.
- See [sessions](concepts/sessions.md), [agent profiles]
  (concepts/agent-profiles.md), [setup](guides/setup.md) and the "Recover a
  host-wide loss" section of the durable-session-workers runbook.
