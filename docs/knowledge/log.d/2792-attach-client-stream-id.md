## Unreleased (2026-12-10, attach client stream id in session.inspect, #2792)

- `session.inspect` → `attach_ownership.clients[]` entries carry `stream_id`,
  the id the client's `session.attach` returned. A client recognises itself by
  matching it against its latest attach and reads `owner` there; a reconnect
  mints a new id, so the match always uses the latest attach.
- The `owner` entry has no `stream_id`: the owner can be a `take` token that has
  not redeemed yet, and a token redeems by its id alone. An unredeemed token is
  not in `clients` either. A daemon without the field omits it, and the client
  keeps its fallback. See [sessions](concepts/sessions.md).
