## Unreleased (2026-12-22, sandbox contract and jail, #2929)

New crate `crates/sandbox` (`pohunek-sandbox`): the provider contract
(`probe`, `prepare`, `launch`, `stop`, `reap`), the machine plan of one
instance, and the bubblewrap jail of the sandbox's host processes. Nothing
starts a sandboxed session yet. The jail scenarios need unprivileged user
namespaces; a host without them skips them with a message, and
`POHUNEK_SANDBOX_E2E=1` makes the skip a failure.
