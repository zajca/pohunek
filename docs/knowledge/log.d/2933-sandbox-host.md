## Unreleased (2026-12-22, sandbox provider as a host command, #2933)

- `pohunek-sandbox host` answers one request: preflight, probe, setup, prepare
  or reap. The setup record holds one stamp per checked digest, so changed
  kernel, monitor or guest helper read as not set up, and a session disk made
  earlier stays usable. `scripts/sandbox-vm.pin.toml` also pins the sizes and
  the digests of the two Firecracker programs.
