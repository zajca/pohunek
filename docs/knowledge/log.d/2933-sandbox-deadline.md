## Unreleased (2026-12-22, how long the daemon waits for a sandboxed launch, #2933)

- A sandboxed `initialize` is answered within the daemon's answer deadline plus
  the worker's 90 s confirmation wait and its stop bounds, also when the caller
  dropped the request, so the daemon never gives up before the worker does.
