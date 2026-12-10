---
kind: security
---
The TypeScript protocol bindings are formatted by Prettier from the Bun workspace instead of `ts-rs`' `format` feature, so the `dprint-plugin-typescript`/`swc` chain and its `smartstring` dependency (RUSTSEC-2026-0249) leave the dependency graph and `cargo audit` no longer needs the ignore. Only the whitespace of the committed `@pohunek/protocol` type files changes; their exported names and types stay the same, and `cargo xtask ts generate` and `cargo xtask ts check` now format through `sdk/ts/scripts/format-generated.ts`, which needs `bun install` in the repository root; every CI job that runs the drift check installs Bun and the locked workspace dependencies first. ([#1505](https://github.com/zajca/pohunek/issues/1505))
