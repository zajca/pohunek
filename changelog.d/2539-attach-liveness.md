---
kind: fixed
---
Remote attach liveness (#2539): a remote `pohunek attach` reconnects instead of
hanging or exiting when the overlay connection dies silently. The client sets
TCP keepalive on the attach stream from two new `attach.conf` keys,
`attach_liveness_interval_seconds` (default 10) and
`attach_liveness_timeout_seconds` (default 30, at least twice the interval,
whole seconds of at most 32767, `0` turns the detection off), reports the
outage on stderr and reconnects inside the existing reconnect budget; a stream
the path resets reconnects the same way, while a reset of the local
unix-socket attach stays the fatal error it was. A reattach that delivered
output starts a fresh reconnect window and attempt count (at most eight such
resets may follow each other, and a stream that outlived the liveness timeout,
or the reconnect window when the detection is off, clears that count), so a
later outage in the same attach is retried on its own budget. The local
unix-socket attach is unchanged.
([#2539](https://github.com/zajca/pohunek/issues/2539))
