## Unreleased (2026-12-01, attach duration refusal, #2655)

- A duration in `attach.conf` that is too large for a duration is refused with
  the usual configuration diagnostic naming the key, the offending text and
  the accepted ceiling, instead of panicking the attach client. The
  reconnect durations still accept every value a duration can hold, including
  huge ones such as `1e19` seconds; see [Sessions](concepts/sessions.md).
