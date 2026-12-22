## Unreleased (2026-12-22, sandbox network, #2929)

A plan with a network policy gives the session a network without a network card.
The guest hands out stand-in addresses in its own DNS responder, sends every TCP
connection to a local listener and passes name and port to
`pohunek-sandbox egress` over vsock. There is no UDP and no ICMP.

`egress` runs in a jail with the host's network and restricts its own sockets to
IPv4, IPv6 and netlink routes before it serves, so it reaches no Unix socket of
the host. It accepts only strictly written names and addresses on the ports of
the policy, resolves names itself, and refuses an address by its class and by
the route the kernel would use: only a default route is accepted, or two IPv4
`/1` routes through one device and gateway. So this computer, home networks, a
server on the same link and every VPN that takes only a part are refused. Names
are asked with a final dot, so the hosts file is not consulted.

The jail's `/etc` is a read-only directory that holds only a copy of the host's
resolver file. The supervisor renews the copy by a rename while the session
runs, so a change of network is followed.

A process that takes over `egress` can still open TCP connections from the
host, private networks included.
