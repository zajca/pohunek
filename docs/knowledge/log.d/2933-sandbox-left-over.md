## Unreleased (2026-12-23, a sandbox left without a worker, #2933)

- After reconciliation the daemon ends every sandbox machine that no worker
  owns: its session is lost, ended or not registered. The session disk stays.
  `doctor` names a machine that still runs that way. The host request that lists
  running machines signals nothing and changes no file.
