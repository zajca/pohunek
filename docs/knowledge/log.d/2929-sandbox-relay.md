## Unreleased (2026-12-22, sandbox relay and terminal filter, #2929)

`pohunek-sandbox relay` runs in a jail without network that holds only its own
statically linked binary and the session's hook directory. It is the one host
process that reads a running guest: the supervisor reads only the processor
report before the launch gate and a two-byte status from the relay.

The terminal output of a sandboxed program passes an allow list: text, colours,
cursor and screen control, keyboard modes, the queries agents wait for, titles,
web links, numeric progress and program state. The clipboard, notifications,
the working directory, images, device control strings and unknown sequences are
dropped.

The guest listens at the program's `POHUNEK_WORKER_SOCKET_PATH`; the relay
passes on one line holding a JSON object per connection, of at most 64 KiB and
at a bounded rate, to the host's hook socket. The worker does not yet admit
such a report for a sandboxed session.

The provider reports `Missing` when a configured file is absent or the
supervisor does not start on its own.
