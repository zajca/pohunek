## Unreleased (2026-12-23, seed and instance on the daemon's side, #2933)

- The daemon can prepare an instance for a repository: a bare seed with the
  history of the base commit and no other ref, configuration, hook or remote,
  its disk image, the machine plan and the worker's launch. No session is
  created this way yet.
