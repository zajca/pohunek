---
kind: added
---
Sandboxed sessions are now enabled on `x86_64` Linux releases (`pohunek sandbox`, `session new --sandbox`, `--login`, `session rm --discard-work`), with daemon wiring from `[sandbox]` in `service.toml` and user documentation in `docs/knowledge/guides/sandboxed-sessions.md`; `aarch64` Linux and macOS keep reporting `off`. ([#2949](https://github.com/zajca/pohunek/issues/2949))
