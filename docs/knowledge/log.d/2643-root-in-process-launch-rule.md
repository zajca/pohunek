## Unreleased (2026-12-01, launch-process rule, #2643)

- The worker's launch-process rules gain `RootInProcess` and the registry gains
  the schema `identity-prompt-v1`. Only the PTY root establishes the launch
  identity, only while it keeps the PID and kernel start identity the worker
  started, and only from a report whose kernel peer is the root itself; a
  descendant is refused (`not_root_peer`). Unlike `FrozenRootEntrypoint`, the
  rule pins no image and no command line, so an `exec` inside the root keeps
  the launch identity. The identity-and-prompt schema admits `identity_report`,
  `identity_release` and `prompt_accepted`, adds `pi` to the identity providers
  and to the providers that may report prompt acceptance, and declares no
  subagent or notification surface. A report under this rule may omit the
  kernel start identity, which the worker fills from the kernel peer; under any
  other rule an omission is refused as `start_identity_missing`. No integration
  handler drives the schema yet, so the daemon registry pairing is unchanged,
  and no existing schema changes rule or shape. See
  [hooks and launch rules](concepts/sessions.md#which-process-may-report-the-conversation-id).
