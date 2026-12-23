## Unreleased (2026-12-23, tool folders of a sandbox, #2933)

A sandboxed session sees the known tool folders of the owner (Rust, Node,
Bun, uv, mise) and those of `[sandbox] read` at their own paths, each as an
overlay of a tool disk built on the host; what it writes stays on its session
disk. `crates/daemon/src/sandbox_host/tools.rs` holds the include list. Of
`~/.local/bin` it takes the links that lead into uv's folder, and `uv` and
`uvx` where they are regular files of the owner.

The places of the tool folders that can hold a credential never go in, also
through `[sandbox] read`: Cargo's `credentials` and `config` files, npm's
`etc/npmrc` and `.npmrc` of every Node version of nvm and mise, Bun's
`.npmrc` and `bunfig.toml`, uv's credential store and tool receipts (also
those below mise), pipx's metadata below mise, `pip.conf` in the prefix of
every uv and mise interpreter and environment and in the home, git's
`~/.config/git/credentials`, and `~/.config/mise`. The same places are left out
where a variable such as `CARGO_HOME` moves their folder. Each
folder of `[sandbox] read` is judged alone: one that is too large or cannot
be read or copied is left out and named, and one inside a tool's folder goes in
beside what the tool brings. Where a disk has no room, added folders are
dropped before the tool.
