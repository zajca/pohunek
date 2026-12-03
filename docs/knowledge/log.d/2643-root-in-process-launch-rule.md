## Unreleased (2026-12-01, launch-process rule, #2643)

- The worker's launch-process rules gain `RootInProcess` and the registry gains
  the schema `identity-prompt-v1`. Only the PTY root establishes the launch
  identity, only while it keeps the PID and kernel start identity the worker
  started, and only from a report whose kernel peer is the root itself; a
  descendant is refused (`not_root_peer`). Unlike `FrozenRootEntrypoint`, the
  rule pins no image and no command line, so an `exec` inside the root keeps
  the launch identity. The identity-and-prompt schema admits `identity_report`,
  `identity_release` and `prompt_accepted`, declares no subagent or
  notification surface, and carries provider lists of its own: `pi` for prompt
  acceptance, and the six agents every identity schema admits as a foreground
  identity, which a `pi` session may still host. `identity-v1` and
  `identity-subagent-v1` keep their rule, actions and provider lists exactly as
  they were: no shipped runtime gains a provider, `identity-subagent-v1` does
  not admit `pi` prompt acceptance, and no running session changes rule. A
  report under this rule may omit the
  kernel start identity, which the worker fills from the kernel peer; under any
  other rule an omission is refused as `start_identity_missing`. The Pi
  package 1.5.0's `pi-launch-hook-v1` handler drives the schema and its
  `-e` extension, so the daemon registry pairs it with that handler.
  See
  [hooks and launch rules](concepts/sessions.md#which-process-may-report-the-conversation-id).
