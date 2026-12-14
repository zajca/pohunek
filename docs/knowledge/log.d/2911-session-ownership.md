## Unreleased (2026-12-14, attach ownership default and in-attach claim, #2911)

- A client's first attach asks for the role the daemon recommends in
  `host.inspect` as `attach_default_ownership`: `"take"` under the
  `last_wins` policy of the new `[attach] ownership` key of `service.toml`, and
  `"auto"` under `sticky`. `last_wins` is the default, so the newest attach
  takes the session and a terminal opened after a forgotten attach elsewhere is
  not left a viewer with refused geometry. The daemon never applies the policy
  itself, because it cannot tell an automatic reconnect from a fresh attach: a
  reconnect always asks for `auto` and never takes the role back, and the
  installed `attach.conf` may pin `attach_ownership` for one terminal.
- `session.claim_ownership` (`SessionClaimOwnershipParams { stream_id }`,
  `SessionClaimOwnershipResult { is_owner }`) promotes an already redeemed
  attach stream in place: the role moves in `state.clients`, the settled
  chain below the claimer is dropped the way a redeemed `take` drops it, and no
  undisplaced token or displaced-owner entry appears (#2661, #2664). An unknown
  stream and a refused claim both answer `is_owner: false`, so a guessed stream
  id reveals nothing. Capability: `session_claim_ownership_supported`.
- The attach menu grows `o  Take ownership` (the role in the header reads
  `owner` or `viewer`), and the client sends its size right after a successful
  claim, because a stream's resize is accepted only while it owns the session.
  `pohunek attach --viewer` watches a session without claiming it and conflicts
  with `--take`. `pohunek session inspect` shows an `attach_ownership` row.
  See [sessions](concepts/sessions.md) and `docs/public-api.md`.
- The new `attach_ownership` event carries the same view `session.inspect`
  reports, and the daemon publishes it whenever a role moves: a claim, a
  release, a lapsed or restored grace, a client listed or unlisted. Session
  events cannot carry the view, because a `SessionInfo` in a `session_updated`
  event names no attach ownership; a connected client therefore follows its
  own role -- a promotion after a grace lapse, a displacement by another
  client's claim -- from the event instead of reconnecting. The CLI keeps the
  menu header's `role:` row on the same event.
- The self-target refusal of the session rights rule exempts
  `session.claim_ownership` the way it exempts `session.detach`: a session that
  runs its own attach client may claim that stream, while a stream outside its
  tree stays refused and answers the unknown-id `is_owner: false` line.
