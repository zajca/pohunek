## Unreleased (2026-12-23, moving a session between hosts, #1563)

- New methods `session.prepared`, `session.take_over` and `session.keep`;
  `session.remove` takes `lose_newer_work` for a moved copy that holds newer
  work ([Sessions](concepts/sessions.md#custody)).
- `move.allow_target` takes `prepare`: sessions of those repositories are sent
  to the host after each finished turn.
- `session.custody` carries `situation`, one value for each thing a person is
  told about a moved session.
