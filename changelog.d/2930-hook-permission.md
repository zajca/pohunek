---
kind: changed
breaking: true
---
Hook scripts in a repository's `.pohunek/` run only after you allow them: `pohunek project hooks allow <project>`. A changed script needs a new permission. If `service.toml` requires `post-create`, new worktrees of a project with its own `post-create` fail until you allow it. Before you remove sessions started by an earlier release, allow the hooks their cleanup needs. Host hooks are not affected. `--no-repo-hooks` also covers submodules; the `session diff` of such a session shows a submodule in the short form, names moved submodule commits, and no longer marks uncommitted work inside a submodule with `-dirty`.
