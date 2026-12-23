## Unreleased (2026-12-23, repository scripts are asked about at the start, #2937)

- `session new` in a terminal shows new or changed `.pohunek/` scripts and
  takes one key; `session resume` and `pohunek assistant` ask the same way.
  Starts that cannot ask leave such scripts off and say so.
- Scripts in use are allowed at the first start after the upgrade.
- `pohunek project hooks <project>` replaces the `list`, `allow` and `revoke`
  subcommands. See [worktrees](concepts/worktrees.md), the
  [setup guide](guides/setup.md) and [repo `.pohunek/`](safety/repo-pohunek.md).
