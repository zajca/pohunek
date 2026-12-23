## Unreleased (2026-12-23, logout and shutdown of a sandboxed session, #2933)

- A stop of a sandboxed worker's job (logout, shutdown) signals the worker
  alone (`KillMode=mixed`). The worker ends the program, the supervisor stops
  the machine with its disk synced, and only then does the job end. Its stop
  timeout covers that. Unsandboxed workers keep `KillMode=control-group`.
