---
kind: added
---
An attached client can now reattach by offset instead of taking a full repaint
(#2536). A client that sends `session.attach` with `stream_format: "framed"`
receives length-prefixed frames that carry the PTY runtime's ring offsets
(`runtime`, `replay`, `output`, `snapshot`, `gap`, `exit`; payload base64 in
`bytes`), and can present its last applied offset as a `resume` point
(`worker_instance_id`, decimal-string `runtime_generation`, decimal-string
`after_offset`) on the next attach. When the offset is still retained, the
worker replays exactly the missing bytes with no repaint; when the ring has
evicted them, the attach replays an explicit `gap` followed by the complete
snapshot repaint as before; a resume point naming another worker life is
dropped at mint and never replays stale bytes. The daemon drops a `resume`
without `stream_format: "framed"` with `bad_request`, and a daemon that
predates framing ignores both fields and echoes no `stream_format`, so a
client falls back to today's raw opaque byte stream. The retained-history size
stays the configured value. Worker protocol 9 also carries the attach role:
`AttachStart.owner` (absent means owner, so a daemon that predates the field
keeps today's single-client behaviour) and the `AttachOwnership` stream frame
that changes a live stream's role midstream; a `snapshot` frame sent at
version 9 or above may additionally be split into `fragment` parts so a large
repaint does not have to be one frame. ([#2536](https://github.com/zajca/pohunek/issues/2536))
