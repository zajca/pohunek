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
where a variable such as `CARGO_HOME` moves their folder, where a link on the
way to them leads, and below every folder of `[sandbox] read`, where a plain
`config` or `config.toml` counts only in a Cargo home (one holding `registry` or
`bin/cargo`). At any depth of such a folder the same places are recognised for
a tool home that lies there, and a file an agent keeps its login in
(`auth.json`, `.credentials.json`, `oauth_creds.json`, and every name that
starts with `.claude.json`) is left out wherever it is. A place of more than
one name shows its tool home also above the folder and behind a link to a
folder. Cargo's own three count only as a file or a link. A folder of `read`
named through links is recognised by each link on the way. Where the links of
one added folder lead stays out of every other one, under whichever name a
folder is reached. `doctor` looks at the folders under a bound and names one it
cannot read. A folder of
secrets below `.config`, `.local/share` or `.local/state` is refused where its
XDG variable moves it too. Each folder of `[sandbox] read` is judged alone: one
that does not answer, is too large or cannot be read or copied is left out and
named, and one inside a tool's folder arrives with the tool or, without it, on
its own. Where a disk has no room, added folders are dropped before the tool.
The copy a disk is written from writes through no link; an entry that changed
since it was read fails its folder only.
