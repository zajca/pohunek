## Unreleased (2026-12-22, repository hooks run once allowed, #2930)

- A checkout's `.pohunek/` hook scripts run only when the owner allowed them
  for the project (`pohunek project hooks allow`, `list`, `revoke`). The
  permission names each script by event and content, so a changed script is
  off until allowed again. Host hooks are unaffected. See
  [worktrees](concepts/worktrees.md) and the
  [setup guide](guides/setup.md).
- `--no-repo-hooks` also covers submodules, and its session diff shows
  submodules in the short form without a `-dirty` marker.
