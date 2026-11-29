---
kind: fixed
---
A program running in a session with no client attached no longer waits out its own timeout for the basic terminal queries it asks its terminal. The worker now answers `CSI c` (primary device attributes, with the conservative VT200-class identity `CSI ?62 c`), `CSI 5 n` (status report, `CSI 0 n`) and `CSI 6 n` (cursor position, from the tracked cursor at the query) while no attach stream is live — measured at the program's full wait before the change (5.0 s per query for a naive waiter, ~106 ms of nvim's startup) and ~0 ms after it. Once a client is attached the worker answers none: the attached terminal answers its own queries and the documented pass-through is unchanged. ([#2535](https://github.com/zajca/pohunek/issues/2535))
