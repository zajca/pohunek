---
kind: added
---
A turn that ended on a provider error is now a session condition instead of a finished turn. Pi's OSC 7501 `state=error` record becomes `agent_error` (a closed `credential`, `rate_limit`, `overloaded` or `other` class and the time of the report) on `session list`, `session inspect`, `session wait` and the `agent_state` event; the derived session state reads `error`, the provider's own text never leaves the daemon, and the next turn clears it. A failed turn is now a `turn_error` turn event instead of a `turn_completed` one, so `session wait --until turn_error` wakes for it. ([#2656](https://github.com/zajca/pohunek/issues/2656))
