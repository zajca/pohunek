## Unreleased (2026-12-01, attach duration refusal, #2655)

- A duration in `attach.conf` that is too large is refused with the usual
  configuration diagnostic naming the key, the offending text and the accepted
  ceiling of 9007199254740991 seconds. That covers both the values that used to
  abort the parser (`1e20`, `1e400`, `inf`) and the huge ones that fit a
  duration but used to abort the attach at its first unexpected stream close
  (`1e19`), where the retry window becomes the reconnect deadline. See
  [Sessions](concepts/sessions.md).
