## Unreleased (2026-12-03, spawned-daemon test isolation, #2592)

- A spawned test daemon can observe the host through the same test-host
  process view as the in-process harnesses. A `test-util` build of `pohunekd`
  reads `POHUNEK_TEST_HOST_VIEW=readable` and treats a process whose ownership
  markers cannot be read as one that exited, so another test's non-dumpable
  fixture process neither refuses its `session.remove` with
  `runtime_supervision_ambiguous` nor gets signalled. Tests opt in through
  `pohunek_test_support::spawned_daemon::use_test_host_view`; a release daemon
  does not compile the switch and keeps the fail-closed production view. A
  scenario whose subject is an unreadable-marker decision must not set it.
