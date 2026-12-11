---
kind: changed
---
The plugin-authoring guides state that a runtime package's supported upstream range runs to the next major release of its minimum (`below` is that major, never the next minor, and an official package always declares it), and how to choose an index entry's `core` floor from the required features, `runtime_api` and the first core whose descriptor schema accepts the package, never from `built_with`. ([#2825](https://github.com/zajca/pohunek/issues/2825))
