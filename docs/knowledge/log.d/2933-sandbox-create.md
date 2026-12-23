## Unreleased (2026-12-23, a sandboxed shell session can be created, #2933)

- On a daemon configured to run sandboxes, `session.new` with `sandbox` starts
  `bash` in a guest, in a clone of the base commit at the usual worktree path.
  Nothing of the daemon's environment except terminal and locale settings goes
  in, and a session with an agent runtime, secrets or a profile environment is
  refused with `sandbox_agent_unsupported`.
- Released daemons do not run sandboxes. Stop, resume, removal and taking work
  out are separate steps of the same issue.
