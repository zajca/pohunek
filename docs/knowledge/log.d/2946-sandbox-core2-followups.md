## Unreleased (2026-12-29, Sandbox Core 2 follow-ups, #2946)

Resolved all five verified follow-ups deferred from [#2945](https://github.com/zajca/pohunek/pull/2945):

- **Bounded `session.diff` notes:** `not shown for its size` note lines now shorten paths longer than 512 bytes (omitting the shell `git diff` command for shortened paths) and cap the total JSON-escaped note size at 64 KiB so responses stay within the 1 MiB control line limit.
- **Credential files outside tool homes in `[sandbox] read`:** `.npmrc`, `.netrc`, `.pypirc`, `.git-credentials`, and `.docker/config.json` are excluded by default wherever they appear inside a named `[sandbox] read` folder (including outside known tool homes).
- **Ordinary top-level `credentials/` directory in `[sandbox] read`:** an ordinary top-level `credentials/` directory inside a named `[sandbox] read` folder is allowed (matching deeper levels), while `uv/credentials/`, `credentials/` directories containing `credentials.toml`, and top-level `credentials` files remain excluded.
- **Symlink-aware `..` handling in `leads_to_what_stays`:** symlinks are resolved component by component before collapsing `..` when checking whether a link leaves a tool folder into `$HOME`, fixing both missed notes and false positives on links like `sym/../secret`.
- **Remote host named in `no_capable_agent` hint:** `pohunek assistant --host <host>` now rewrites the `no_capable_agent` recovery step through `for_host` so the install command explicitly names `on <host>`.
