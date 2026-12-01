---
kind: changed
breaking: true
---
The private worker protocol window of 0.46 is 8..=10 (`PREVIOUS_VERSION` is now 8,
`CURRENT_VERSION` is now 10; protocol 9 carries the framed attach stream, its resume
point, the attach-role fields and the `snapshot` fragment split, and protocol 10 adds
the capability-gated retained-output search, which the daemon sends only to a worker
negotiated at that version). A worker whose newest protocol is 7 (started by a 0.35-or-older daemon and
still running) is outside the window: the daemon does not adopt it,
`pohunek service check` reports its session as `would_not_be_adopted` with
`worker_protocol_incompatible`, and the session becomes unreachable after the upgrade
until it is relaunched. A worker started by 0.36 through 0.45 speaks `7..=8`, so it
negotiates protocol 8 and stays adoptable.
([#2536](https://github.com/zajca/pohunek/issues/2536), [#2556](https://github.com/zajca/pohunek/issues/2556))
