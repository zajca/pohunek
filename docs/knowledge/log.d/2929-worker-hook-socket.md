## Unreleased (2026-12-22, hook-only worker socket, #2929)

Each session worker listens for hook reports on a socket of its own,
`workers/<session-id>/h/hook.sock`, and `POHUNEK_WORKER_SOCKET_PATH` names it.
The control socket accepts no hook report. Workers already running keep their
single socket. See [the trust model](safety/trust-model.md).
