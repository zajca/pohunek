---
kind: changed
---
The plugin-authoring guides state that a runtime package's supported upstream range runs to the next major release of its minimum (`below` is that major, never the next minor, and an official package always declares it), and how to choose an index entry's `core` floor from the required features, `runtime_api` and the first core whose descriptor schema accepts the package, never from `built_with`. The committed official-plugin lock is synced to the signed index `index-1796988460`, admitting vibe 0.2.0, agy 0.1.1, cline 0.2.1, muse 0.2.1 and opencode 0.1.0. ([#2825](https://github.com/zajca/pohunek/issues/2825))
