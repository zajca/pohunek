## Unreleased (2026-12-13, attach stream rights, #2809)

- `session.detach` and the attach-stream redeem now run the per-session
  rights check against the stream's (or token's) session, like
  `session.attach`. Detach is looked up from the stream id, so the
  session is only known when the stream is pending or active; an
  unknown id keeps the historical `detached: false` no-op.
- A denied detach returns the identical unknown-stream shape and
  leaves the stream live, so a denied caller cannot enumerate stream
  ids; the refusal is still audited. A denied redeem returns typed
  `session_right_denied` and does not consume the token, so a
  legitimate redeemer inside its TTL still succeeds. Both refusals are
  audited on `audit.session_change` as `outcome=refused` with the
  denial `reason` (the redeem under `kind=attach.stream`, the detach
  under `kind=session.detach`); stream ids are never logged.
- Minted stream ids are `a-` plus 32 lowercase hex digits from the
  operating-system entropy source, never a counter; entropy failure
  refuses the mint with `attach_stream_id_unavailable`. The protocol
  version stays 5, so older daemons and clients interoperate: an
  older daemon still mints sequential ids and skips these checks.
- The redeem pre-check treats an expired token as absent: it prunes
  expired tokens (releasing their ownership claim) before the rights
  check, so an expired id answers the typed
  `attach_not_found`/`attach_expired` and is never turned into a
  `session_right_denied` refusal of a stream that no longer exists.
- A pending-token detach (`session.detach` with a minted but not yet
  redeemed stream id) stays rights-checked in the same way; it is not
  a separate exempt path. See the attach stream section of
  `docs/public-api.md`.
