## Unreleased (2026-12-22, sandbox setup, #2933)

- `sandbox.status` and `sandbox.setup`, and `pohunek sandbox status|setup`,
  hidden from help. The CLI downloads and unpacks; the daemon installs only
  files with its pinned digests and checks the host in `pohunek-sandbox host`.
  Only a test build can turn sandboxed sessions on: a released daemon reports
  `off` and refuses a setup.
