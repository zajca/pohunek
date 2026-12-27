## Unreleased (2026-12-27, sandbox-recipe-v1 and Claude recipe, #2949)

Added the `sandbox-recipe-v1` runtime feature, descriptor parser and
install-time guards for running agent runtimes inside isolated VM sandboxes
(see [Runtime packages](guides/runtime-packages.md#sandbox-recipe)). Raised
`MAX_TOOL_DISKS` from 6 to 7 to carry an agent program disk built from allowed
system directories or core's fixed home `PROGRAM_ROOTS` (`.local/share/claude`,
`.codex/packages/standalone`, `.hermes/hermes-agent`) with credential and `.env`
exclusions. Added `guest-files.json` (mode `0600`), `Start.files` with base64
encoding (`MAX_HOST_MESSAGE_BYTES` 512 KiB, guest files at most 192 KiB), and a
symlink-safe guest writer (`O_NOFOLLOW` on every path component). Wired recipe
command, environment, launch hook contribution (`private_dir =
/run/pohunek/launch`, `config_home = None`), native resume, and guest
reference validation (preserving the first launch identity against nested
reports). Added the `[sandbox]` recipe to `runtime-packages/claude` (bumped to
`2.6.0`). `session_new_sandbox_supported` remains `false` and the store schema
stays at `27` (unchanged from `main`).
