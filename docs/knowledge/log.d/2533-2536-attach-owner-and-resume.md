## Unreleased (2026-11-29, attach ownership and offset reattach, #2533)

- One attached client is the session's owner: the owner's size drives the PTY
  and only the owner's input is written; viewers are dropped (input) or refused
  (`session.resize` with `attach`, `not_attach_owner`). `session.inspect`
  reports the owner and the attached clients in `attach_ownership`. A CLI
  attach prints a notice when it attached as a viewer. See [Sessions](concepts/sessions.md).
- A reattaching client may ask for the framed attach stream
  (`stream_format: "framed"`) and present a resume point, so a short outage
  replays only the missing bytes instead of a full repaint; the fallback stays
  the snapshot repaint. See [Sessions](concepts/sessions.md).
