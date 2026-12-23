## Unreleased (2026-12-23, stopping a sandboxed session, #2933)

- A sandboxed generation gets at least 10 seconds to stop, whatever the stop
  grace of host sessions is. The program in the guest is terminated as fast as
  one on the host; the rest of the time is the guest's to sync its disk and
  power off, and the stop ends as soon as that is done.
