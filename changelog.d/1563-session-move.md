---
kind: added
---
A session moves to another of your hosts with its conversation, branch and
uncommitted work: `pohunek session move <host>`, or `--all` for every running
session. A host can be told to receive each session ahead, after every finished
turn (`pohunek move allow-to <host> --prepare`), so that
`pohunek session take-over` starts it there while the first host is off.
`session rm` refuses to delete work that only a moved copy holds unless you
agree. The SDKs give `session.take_over` the time of a session creation.
([#1563](https://github.com/zajca/pohunek/issues/1563))
