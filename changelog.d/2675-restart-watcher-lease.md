---
kind: fixed
---
A daemon that stops releases the controller lease of every live worker before it
exits, so a daemon that starts over the same workers adopts them at once. A
restart used to keep the lease held by a runtime watcher the stopping daemon left
behind, and the new daemon retried `ControllerBusy` for its whole
`worker_connect_deadline` (10 s by default) before it settled on the record
alone: sessions stayed `reconnecting` for that long and two restart scenarios
spent the deadline on every run. The release asks run together, so one worker
that never answers does not hold up the releases of the other workers. A worker
that is gone, slow or refuses its release is logged and left to the new daemon's
startup reconciliation.
([#2675](https://github.com/zajca/pohunek/issues/2675))
