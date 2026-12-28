## Unreleased (2026-12-27, Codex, Pi, and Hermes sandbox recipes, #2949)

Added `sandbox-recipe-v1` `[sandbox]` recipes to the official Codex
(`1.14.0`), Pi (`1.7.0`), and Hermes (`1.4.0`) runtime packages (see
[Runtime packages](guides/runtime-packages.md#sandbox-recipe)). Added three
optional descriptor fields under `sandbox-recipe-v1`:
`sandbox.program[].siblings` (required sibling executables beside `exec`, used
to enforce `codex-code-mode-host`), `sandbox.login[].args` (per-login launch
argument templates, used by Pi to select the provider and model per protocol),
and `sandbox.file[].protocol` (protocol-scoped static guest files, used by
Hermes for `chat_completions` vs `codex_responses`). Fixed duplicate path
collision checks across unscoped and protocol-scoped guest files, scoped
`needs_model` to matching protocol files, and tightened guest-file placeholder
validation to reject whitespace-padded tokens while allowing structural braces
in JSON, YAML, and source files. Added a generic Python virtualenv
self-containment check refusing venvs whose interpreter or `pyvenv.cfg` `home`
points outside the resolved program root. Hermes configures
`provider: custom:pohunek` with `context_length: 64000`, `codex_responses` for
Responses logins, and offline metadata/Copilot-suppression seed files; sandbox
native resume is not enabled for Hermes `0.20.0` because materialized user
plugins start `"not enabled"` without `hermes plugins enable`.
`session_new_sandbox_supported` remains `false` and the store schema stays at
`27`.
