## Unreleased (2026-12-13, launch-claim retry off the accept loop, #2886)

The session worker's launch-claim retry runs as its own task beside the accept
loop, so a slow deferred verification no longer stops the worker from accepting
a new connection. The retry still holds the session state lock for its whole run
and persists under it exactly as before; a request that needs the state lock waits
for the retry to finish, but the connection itself is accepted and its handler
runs. If a retry task ends abnormally, the accept loop clears its running
flag on the same path and the next tick retries again. See [Sessions](concepts/sessions.md) for the pending launch claim and its
retry.
