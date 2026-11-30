## Unreleased (2026-11-29, pohunek attach reports itself through OSC 7577, #2541)

- `pohunek attach` now reports itself to the terminal through OSC 7577, the
  Program Resume Protocol (rev 0.5): when the terminal set `OSC7577_TOKEN`, the
  client sends one report naming its own absolute path, `attach` and the
  session target as the resume command right after the stream is up, and
  `clear=1` when the user detaches on purpose (Ctrl-] or the menu detach).
- Without the token the attach sends nothing; the token never leaves the
  environment, only the mac proves it was read. A stream that ends for any
  other reason sends nothing — the terminal ending is when the record is still
  needed.
- The mac computation is pinned against the specification's four published
  test vectors (token `dummy-token-replace-me`), and the emitted bytes are
  pinned end to end: a real `pohunek attach` on a pseudo terminal is captured
  and its report's mac recomputed in the test from the specification's
  formula. Terminal-side acceptance and resume are not verified here — no
  installed terminal implements the protocol yet (Ghostty 1.4.0 sets no
  `OSC7577_TOKEN`) — so the issue stays open for that confirmation.
- Pohunek's native resume binding stays the source of truth for sessions; the
  report only brings the attach client back.
