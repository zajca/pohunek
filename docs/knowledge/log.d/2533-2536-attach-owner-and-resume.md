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

### Review round 2 (PR #2617, Opus review of the 2617 head)

- A framed resume at the ring end (`after_offset == next_offset`) is an empty
  replay range and starts the stream: the daemon treats a framed resume as
  started, so the first live `output` frame is accepted instead of failing
  with "live output before its repaint". (finding 1, R12)
- The CLI never writes the terminal mode cleanup before a resume: a framed
  stream that ends closed with a resume point keeps the screen and modes
  across the reconnect, and no retry line is printed between the streams; the
  cleanup is written lazily only when the reattach falls back to a snapshot
  repaint, which then lands on a reset terminal exactly like a fresh attach.
  (finding 2, R19/R20)
- The resume point is recorded only after a complete repaint: `snapshot`
  frames carry their fragment position (`fragment { offset, total_bytes }`,
  additive in the public window 5..=5, v9 worker wire), and a cut inside the
  repaint leaves no resume point, so the next attach starts from a snapshot.
  (finding 3, R14/R25)
- The CLI decodes frames through `tolerant::from_slice`: a frame kind a newer
  daemon added maps to `unknown` and is ignored whole while later frames still
  apply. (finding 4, R24)
- Ownership: a returning owner re-claims within the grace window through its
  stable `client_label`; when the grace lapses, the oldest connected viewer is
  promoted; `pohunek attach --take` is the explicit override; a `take` whose
  token never redeems restores the displaced owner; clients are recorded at
  redeem, not mint; ownership entries are pruned on release and on session
  removal. (finding 5 + LOWs, O7/O8/R28/R29/R30)
- Resume safety: an offset ahead of the ring, a geometry change (a resize
  after the resume point or the attach's own dimensions), or a replay range
  holding `CSI 5 n` / `CSI 6 n` / `CSI c` / `OSC 11;?` / `OSC 52` / `OSC 9` /
  `OSC 777` falls back to the snapshot seed; the list is the query set the
  terminal tracker answers, so a query answered while detached is never
  answered again from replayed bytes (#2622 merge); the scan runs over the
  contiguous ring range so split sequences are seen whole; resume never
  replays terminal-side-effect sequences. (findings 6/7, R6-R11)
- The resume identity is re-checked at redeem (mint AND redeem), and framing
  is decided once at mint: the echo appears only with a live runtime identity
  and a resume-capable (v9) worker; a framed token that lost either at redeem
  is refused with `session_runtime_changed`, never silently raw. (LOWs, R26/R27)
- A terminal shorter than the menu rows sends no resume point on the next
  attach (the stderr retry line stays as today). (R21)

### Worker protocol window 8..=10 (main at #2611, worker protocol 10 and session search)

- The private worker protocol moved to version ten for retained-output search,
  with the window at `8..=10` (`PREVIOUS_VERSION` 8, `CURRENT_VERSION` 10).
  Attach ownership and the offset resume stay gated on
  `ATTACH_RESUME_VERSION` (9): a version-nine-or-newer worker carries the
  `owner` field on `AttachStart` and the `AttachOwnership` stream frame, a
  version-eight worker gets neither and counts every attach stream as its
  owner, and the daemon clears the role on a connection that negotiated below
  nine. The search capability gate is untouched and stays on
  `OUTPUT_SEARCH_VERSION` (10).
