---
kind: added
---
A detection manifest rule can set `skip_state_update = true` to mark a viewer overlay (a transcript pager, a diff viewer): while that rule wins, the detector keeps the previous state instead of reading the streaming viewer as `working`, and a held OSC 7501 record still publishes its own state. A package that uses the key lists the new runtime feature `detect-skip-state-v1` (since 0.47.0) in `requires`; the key cannot be combined with `visible_blocker` or `overrides_program_status`. ([#61](https://github.com/zajca/pohunek/issues/61))
