## Unreleased (2026-12-22, session custody, #1563)

- A session record can carry `custody`: the ownership epoch and whether this host
  may start it or give it input. A session being moved, or owned by another host,
  refuses resume, input, attach, `session adopt` and tree removal with
  `session_moving` or `session_moved` ([Sessions](concepts/sessions.md#custody)).
- New method `session.take_back` (local control socket, owner only) returns a
  moved session to this host. No CLI command and no move exist yet.
- Store schema 25 adds `custody` and the `move` record kind.
- `move.peers`, `move.allow_target`, `move.allow_source` manage the move
  allow-list `move.toml`; `handover.resolve` and `handover.supersede` answer
  admitted peer daemons.
- `[transfer.trust]` says where an agent records a trusted folder; the move
  preflight reads it and answers `folder_trust_missing` or `folder_trust_unknown`.
- `handover.open` and a second connection carry a move's manifest and parts to the
  target, resumable after a cut.
- `handover.stage` imports a received move and `handover.commit` makes the
  target own the session and start it. A revoked or abandoned import is
  reverted, also after a restart.
