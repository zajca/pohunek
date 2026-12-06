## Unreleased (2026-12-06, SSH remote transport, #2554)

- An owner can now reach a host over `ssh` instead of an overlay. The
  owner-private `~/.config/pohunek/hosts.toml` names a host's transport
  (`overlay` or `ssh`) and, for SSH, the destination, an optional user and port
  and extra `-o` options. Every connection
  of an SSH host runs `ssh -T -o BatchMode=yes -o StrictHostKeyChecking=yes -o
  ConnectTimeout=<s> [-p <port>] [-o <Key=Value>...] <destination> pohunek
  bridge`; the new `pohunek bridge` subcommand forwards its standard streams to
  the machine's owner-only daemon socket, so the remote daemon accepts an
  ordinary local owner connection. No listener is opened for an SSH host, no
  wire verb, request field or authentication mode is added, and the relay is
  untouched.
- The two decisive host key options are fixed and nothing in the file can relax
  them: `BatchMode=yes` and `StrictHostKeyChecking=yes` are sent first, OpenSSH
  keeps the first value it is given, and a command-line value wins over
  `~/.ssh/config`. That pinning covers those two keys only: `ssh` still reads the
  user's own config for the destination, and a trust key set there
  (`KnownHostsCommand`, `UserKnownHostsFile`, `HostKeyAlias`, `ProxyCommand` and
  the rest) is honoured and can change which key
  `StrictHostKeyChecking=yes` accepts, so the docs say so instead of promising
  more.
  An entry's `options` is an allowlist of the keys that cannot influence which
  host key the client trusts (`ConnectionAttempts`, `ServerAliveInterval`,
  `ServerAliveCountMax`, `TCPKeepAlive`, `IdentityFile`, `IdentitiesOnly`,
  `CertificateFile`, exported as `ADMITTED_OPTION_KEYS` with the reason each one
  is safe). Every other key is refused at load time with
  `ssh_option_not_allowed`, which names the key and never a value from the file;
  the list is an allowlist because a denylist of trust keys goes stale with the
  next OpenSSH release, and there is no opt-in that admits a refused key. A key
  the transport emits itself is refused the same way: `ConnectTimeout` is derived
  from the caller's connect budget and always sent first, so an entry value could
  only be shadowed.
  `host_configuration_invalid` and `ssh_unavailable` are the other two transport
  errors; a broken `hosts.toml` or `overlays.toml` never breaks the other route,
  and neither breaks a local command.
- Discovery is unchanged for overlay hosts: `host discover` and `host list`
  report overlay peers only, and an SSH host is never resolved on an overlay
  (nor checked for this machine's own identity there). An `--all-hosts` fan-out,
  such as `session list --all-hosts` or `notifications watch --all-hosts`, adds
  every host configured as SSH, because it is explicit configuration rather than
  a discovered peer. `pohunek bridge` refuses a remote `--host` with
  `local_only_command`, since it runs on the machine whose daemon it reaches.
- Scenarios in `crates/cli/tests/ssh_transport.rs` run the real CLI against a
  real `pohunekd` in a second home whose daemon serves its owner-only socket
  alone (`--local-only`), with a fake `ssh` that records its argv and pid and
  then runs the real `pohunek bridge`: `session new` and `session list` over
  SSH, attach with the Ctrl-] detach and a reattach, `notifications
  watch --all-hosts` across the local and the SSH host, a dropped SSH link
  during an attach, the refusal of a hostile host key option, the documented
  opt-in, and the absence of the SSH host from overlay discovery. The waits in
  those scenarios poll through `pohunek_test_support::wait::poll_until`, so the
  timing ratchet sees no real-time sleep except the one justified keystroke
  retry cadence after a link drop.
