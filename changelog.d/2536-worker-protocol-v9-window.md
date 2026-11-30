---
kind: changed
breaking: true
---
The private worker protocol window of 0.46 is 8..=10 (`PREVIOUS_VERSION` is now 8,
`CURRENT_VERSION` is now 10; protocol 9 adds no wire change of its own and opens the
window for the framed offset-based reattach, and protocol 10 adds the capability-gated
retained-output search, which the daemon sends only to a worker negotiated at that
version). A session still running on a worker started by a 0.44-era daemon (worker
protocol 7) is outside the window: the daemon does not adopt it, `pohunek service check`
reports its session as `would_not_be_adopted` with `worker_protocol_incompatible`, and
the session becomes unreachable after the upgrade until it is relaunched.
([#2536](https://github.com/zajca/pohunek/issues/2536), [#2556](https://github.com/zajca/pohunek/issues/2556))
