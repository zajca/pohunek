## Unreleased (2026-12-10, loss groups and recover, #423)

- A lost session now records when the daemon committed the loss
  (`runtime.loss_detected_at`) and the incident it belongs to
  (`runtime.loss_group`, an `lg-` id). The losses of one daemon-start reconcile
  pass share a group; live losses share the open group while each is detected
  within `[recovery] loss_group_window_ms` (default 120000 ms) of the group's
  latest member. Both fields clear when the runtime leaves `lost`; a loss
  recorded before them is listed as ungrouped. See
  [debug a session runtime](runbooks/debug-session-runtime.md) and
  [setup](guides/setup.md).
- New read-only `session.loss_groups` lists the groups, and with `preflight`
  runs the checks of `session.resume` for each member, reporting
  `would_recover` or `not_recoverable` with the reason a resume would return.
  Host capability `session_loss_groups_supported` advertises it.
- New `pohunek session lost` lists the groups; `pohunek session recover`
  (`--group`, `--latest`, `--since` or session targets, with `--dry-run`)
  resumes the recoverable members one at a time through `session resume`. The
  operator procedure is in the durable session workers runbook, section
  "Recover a host-wide loss".
- Store schema 23 adds the two optional fields with a no-op migration from 22.
  No protocol bump; the method is additive.
