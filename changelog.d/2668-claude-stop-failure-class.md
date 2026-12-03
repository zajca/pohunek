---
kind: added
---
Claude Code's `StopFailure` hook now maps its typed `error` to the same closed `agent_error` condition Pi reports: `rate_limit`, `overloaded`, `authentication_failed` and `billing_error` become `credential`, and every other value becomes `other`. A payload with no `error` names no class, the provider's `error_details` and `last_assistant_message` never reach the daemon, a log or the wire, and the next turn clears the condition. The integration asset is version 18, so `pohunek service upgrade` refreshes an older installed hook. ([#2668](https://github.com/zajca/pohunek/issues/2668))
