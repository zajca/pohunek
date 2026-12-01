---
kind: fixed
---
`attach.conf` refuses a reconnect duration above its accepted ceiling instead of
panicking: `1e20`, `1e400` and `inf` used to abort the parser, and a huge value
that fits a `Duration`, such as `1e19`, used to abort the attach on its first
unexpected stream close, where the retry window is added to an `Instant`. Every
one of them now produces the usual configuration diagnostic naming the key, the
offending text and the accepted ceiling of 9007199254740991 seconds.
([#2655](https://github.com/zajca/pohunek/issues/2655))
