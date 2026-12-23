## Unreleased (2026-12-23, `session new --sandbox`, #2933)

- `pohunek session new --sandbox` (hidden while no release runs sandboxed
  sessions) checks the daemon first. A sandbox that only lacks its files is set
  up on the spot: a download is offered as one question on a terminal and is
  refused with `pohunek sandbox setup` in a script or inside a session.
- A sandboxed session starts from the commit checked out in the directory the
  command names, and refuses target options it cannot honour.
