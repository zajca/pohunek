---
kind: fixed
---
An attached client no longer strands session output whose terminal flush is still
pending when the attach loop moves on. The client read the record from the
socket and queued it for its terminal, but a flush that had not finished was
reported as already written, so the drain stopped and the bytes stayed in the
terminal writer's buffer: under a slow terminal the last record of a session
could never reach the screen. Output a pending flush still owes now counts as
queued, so the loop keeps draining until the terminal has taken it.
([#2652](https://github.com/zajca/pohunek/issues/2652))
