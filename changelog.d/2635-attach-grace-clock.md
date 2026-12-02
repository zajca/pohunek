---
kind: fixed
---
An attach owner's grace now lapses on the daemon's timer at the deadline
(#2635). Previously the lapse ran only when some ownership read happened to
look, so an owner that left could remain the worker's owner while a connected
`auto` client was still a viewer; the next terminal query was then answered by
the worker and by the client's terminal, and the program read two replies. The
daemon now promotes the role at the deadline and publishes the change to the
worker first, so exactly one answerer handles the query. The `session.inspect`
view and a returning owner's reclaim are unchanged.
([#2635](https://github.com/zajca/pohunek/issues/2635))
