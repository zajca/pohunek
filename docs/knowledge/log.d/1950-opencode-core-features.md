## Unreleased (2026-12-01, runtime features for a PTY-only OpenCode package, #1950)

- `[placement] owned_helpers` (runtime feature `placement-owned-helper-v1`)
  declares 1 to 4 helper processes an agent starts that leave the PTY's POSIX
  session on their own, each an exact executable file name and an exact first
  argument. The worker's placement escape check leaves a declared helper, and
  any process below it, unreported while its parent chain still reaches the PTY
  child's session, and re-reads the matched process identities after its walk so
  a reused process id never excuses a process. A helper whose owner ended is
  reparented away from the generation and is reported again. See
  [Session placement](guides/runtime-packages.md#session-placement).
- `[native_reference] assigned_prefix` (runtime feature
  `assigned-reference-prefix-v1`) puts 1 to 8 bytes of `[a-z_]` in front of the
  generated reference tail, so an agent that accepts only its own id shape
  resumes with `<prefix><hyphenated uuid>`; core stores and passes the whole
  value as one argv token. The key is valid only with `strategy = "assigned"`.
  See [Generated session references](guides/runtime-packages.md#generated-session-references).
