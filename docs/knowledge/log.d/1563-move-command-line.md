## Unreleased (2026-12-23, session move commands and waits, #1563)

Commands printed about a moved session name the host they belong to and quote
their arguments. `take-back`, `take-over`, `move allow-to` and `move
allow-from` run only on their own host, so for another host they are printed as
`on <host>, run: <command>`, and `--json` carries that host in `host`. Every
wait of `session move` and of an attached terminal ends when the move is over,
a request that waits for the owner is its own situation (`awaiting_approval`),
and pairing a host again replaces its earlier entry. See
[Moving a session to another host](guides/remote-hosts.md#moving-a-session-to-another-host).
