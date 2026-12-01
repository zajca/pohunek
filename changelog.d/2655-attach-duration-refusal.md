---
kind: fixed
---
`attach.conf` refuses a reconnect duration that cannot be represented as a
duration instead of panicking: `1e20` and every larger value now produce the
usual configuration diagnostic naming the key, the offending text and the
accepted ceiling, and a representable huge value such as `1e19` still loads.
([#2655](https://github.com/zajca/pohunek/issues/2655))
