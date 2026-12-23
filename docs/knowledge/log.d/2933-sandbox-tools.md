## Unreleased (2026-12-23, tool folders of a sandbox, #2933)

A sandboxed session sees the known tool folders of the owner (Rust, Node,
Bun, uv, mise) and those of `[sandbox] read` at their own paths, each as an
overlay of a tool disk built on the host; what it writes stays on its session
disk. `crates/daemon/src/sandbox_host/tools.rs` holds the include list. Of
`~/.local/bin` it takes the links that lead into uv's folder, and `uv` and
`uvx` where they are regular files of the owner.
