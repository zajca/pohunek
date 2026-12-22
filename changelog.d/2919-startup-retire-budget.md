---
kind: fixed
---
A worker whose process cannot be reaped (stuck in uninterruptible sleep) no longer keeps the daemon from starting. Startup waits at most 15 seconds in total for worker jobs to retire; a session whose job did not retire in time stays `reconnecting` with `runtime_supervision_unavailable` until the background retry finishes it, which can also apply to other ended sessions reconciled after it.
