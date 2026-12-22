---
kind: added
---
Runtime packages can declare a `[transfer]` table (runtime feature `transfer-v1`) that says what of a conversation a session move carries; the Claude Code, Codex and Pi packages declare it. `service.toml` accepts an optional `[move]` table with the size, age and time limits of staged moves. ([#1563](https://github.com/zajca/pohunek/issues/1563))
