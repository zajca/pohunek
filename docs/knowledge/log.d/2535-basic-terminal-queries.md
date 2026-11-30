## Unreleased (2026-11-29, the worker answers basic terminal queries while detached, #2535)

- A program running with no client attached used to wait out its own timeout
  for every basic terminal query it asked (`CSI c`, `CSI 5 n`, `CSI 6 n`):
  measured at the program's full wait before the change (5.0 s per query for a
  naive waiter; ~106 ms of nvim's startup), ~0 ms after it.
- The worker now answers exactly those three, while no attach stream is live:
  DA1 with the conservative identity `CSI ?62 c` (VT200-class, no optional
  feature — a program reads its finer capabilities from `TERM`), DSR 5 with
  `CSI 0 n`, and CPR from the tracked cursor at the query. Each query is
  answered once; replies are written between input plans and attach frames.
- The worker answers none while a client is attached: the attached terminal
  answers its own queries and the pass-through rule is unchanged, so a silent
  attached terminal behaves as before. The DEC private forms are not answered.
- Measured with Ghostty 1.4.0 as the reference terminal: it answers DA1 with
  `CSI ?62;22;52 c` and DSR 5 with `CSI 0 n`, promptly.
