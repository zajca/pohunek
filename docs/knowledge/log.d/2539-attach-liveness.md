## Unreleased (2026-12-01, remote attach detects a half-open overlay connection, #2539)

- A remote `pohunek attach` no longer hangs when the overlay connection dies
  silently. The client sets TCP keepalive on the raw attach stream: idle and
  probe interval come from `attach_liveness_interval_seconds` and the probe
  count from `attach_liveness_timeout_seconds`, so a peer that vanished without
  a close fails the socket after about the timeout. Two new `attach.conf` keys
  carry the bounds (defaults 10 s and 30 s; the file is the one the reconnect
  settings already live in, and `pohunek setup config` installs them commented
  at their defaults). The timeout must be at least twice the interval, both are
  whole seconds of at most 32767, the pair may not ask for more than 127
  keepalive probes, and `0` turns the detection off.
- A transport failure of the attach stream now reconnects instead of ending the
  attach with an I/O error: a timeout prints
  `[pohunek] attach connection for session <id> stopped responding; reconnecting`
  on stderr, a reset or an unreachable route prints
  `[pohunek] attach connection for session <id> was reset; reconnecting`. The
  reconnect uses the existing window, interval and attempt cap, and it skips
  the detach query, which would travel the same dead path. The classification
  is scoped to the overlay transport's stream read and write errors: a framing
  or stdout failure, and a reset or a broken pipe of the local Unix socket,
  stay the fatal errors they were.
- A reattach that delivered session output starts a fresh reconnect window and
  attempt count, so a second outage later in the same attach is retried on its
  own budget instead of ending at the leftover count of the first one. At most
  eight such resets may follow each other: the daemon answers every reattach
  with a repaint, so a path that delivers the repaint and dies at once would
  otherwise reset the budget forever. A stream that outlived the liveness
  timeout (the reconnect window when the detection is off) proves the path
  forwards traffic and clears the count, so a long-running attach reconnects
  for as long as it runs instead of ending at its ninth outage.
- The client deliberately sets no Linux `TCP_USER_TIMEOUT`: it also aborts a
  peer that only advertises a zero window, which a program that does not read
  its input produces, so it would tear down a live session. The bound covers an
  idle stream; a stream whose input the daemon has not acknowledged is reported
  only when the kernel stops retransmitting (roughly fifteen minutes). The
  local unix-socket attach has no keepalive and is unchanged.
- Regression coverage: `crates/cli/tests/attach_liveness.rs` runs the built CLI
  over the overlay transport against a loopback fixture daemon; the module is
  Linux-only, because every overlay row needs the `LD_PRELOAD` interposer. One
  scenario resets the stream instead of closing it and expects a reconnect, one
  gives a reattached stream a fresh budget under a one-attempt cap and expects
  both outages retried, one delivers the repaint and resets every stream and
  expects the attach to end at `giving up` instead of reconnecting forever, one
  spends the cap with nine flaps and then keeps the stream up past the recovery
  bound and expects the attach to reconnect past it, one runs a local
  Unix-socket attach whose stream resets and expects the plain I/O error
  without a reconnect, one validates the keys (the pair, the whole-second rule
  and the `0` off switch), one keeps a receive window closed past the timeout
  and expects no teardown, and one runs in a user and network namespace with a
  packet drop on loopback and expects the kernel keepalive to report the loss
  and the attach to reattach. The row takes the unprivileged `unshare -rn`
  route, where the mapped uid keeps the run's own filesystem identity and owns
  the user namespace that grants `CAP_NET_ADMIN`, so `ip` and `nft` work and the
  hermetic fixtures stay in the runner-owned `TMPDIR` base. Ubuntu 24.04 and
  later, including the 26.04 CI runner, default to
  `kernel.apparmor_restrict_unprivileged_userns=1`, which refuses that call with
  `write failed /proc/self/uid_map: Operation not permitted`, so both workflows
  that run the shard lift the knob for their ephemeral runner before it runs;
  the `fast-tests` job of `ci.yml` and the `tests` job of `gate-tests.yml`,
  because the release gate runs the same shard. A CI run refuses the
  `sudo -n unshare -n` fallback, which runs the scenario as real root and is
  nothing a developer host exercises, so a workflow that loses the step fails
  naming it; on a developer host that fallback stays available, and a host where
  neither route works fails the row instead of skipping it, with a message
  naming both commands and the sysctl. The prerequisites (iproute2, `nftables`,
  the capability, loopback) and the wait for the client's first session byte
  each assert with the step that did not happen instead of waiting for the hang
  guard.
