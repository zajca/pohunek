## Unreleased (2026-12-27, Codex, Pi, and Hermes sandbox recipes, #2949)

Added `sandbox-recipe-v1` `[sandbox]` recipes to the official Codex
(`1.14.0`), Pi (`1.7.0`), and Hermes (`1.4.0`) runtime packages (see
[Runtime packages](guides/runtime-packages.md#sandbox-recipe)). Added three
optional descriptor fields under `sandbox-recipe-v1`:
`sandbox.program[].siblings` (required sibling executables beside `exec`, used
to enforce `codex-code-mode-host`), `sandbox.login[].args` (per-login launch
argument templates, used by Pi to select the provider and model per protocol),
and `sandbox.file[].protocol` (protocol-scoped static guest files, used by
Hermes for `chat_completions` vs `responses`). Relaxed static guest-file
placeholder validation to allow structural braces in JSON, YAML, and Python
while still rejecting unknown bare `{<ident>}` placeholders. Added a generic
Python virtualenv self-containment check refusing venvs whose interpreter or
`pyvenv.cfg` `home` points outside the program root. Added a lightweight
hook-only Hermes sandbox plugin under `sandbox/plugin/` (no host CLI tools).
`session_new_sandbox_supported` remains `false` and the store schema stays at
`27`.
