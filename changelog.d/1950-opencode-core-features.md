---
kind: added
---
Two runtime features let a runtime package run a PTY-only agent that owns a
per-instance helper process and needs its own session-id prefix.
`placement-owned-helper-v1` adds `[placement] owned_helpers` to the runtime
descriptor: up to four helper processes, each named by an exact executable file
name and an exact first argument. The worker's placement escape check leaves a
declared helper, and any process below it, unreported while its parent chain
still reaches the PTY child's session, re-reads the matched process identities
after its walk so a reused process id never excuses a process, and keeps
reporting a helper that was reparented away from the generation.
`assigned-reference-prefix-v1` adds `[native_reference] assigned_prefix`: one to
eight bytes of `[a-z_]` that core puts in front of the generated reference, so an
agent that accepts only its own id shape resumes with `<prefix><hyphenated
uuid>` stored and passed as one argv token. A prefix next to a strategy that
generates nothing is refused, and `check = "none"` is documented as the
degraded, non-destructive existence check for an agent whose conversations live
in a database. Packages that need neither are unaffected: a descriptor without
the keys keeps its digest and its behaviour.
([#1950](https://github.com/zajca/pohunek/issues/1950))
