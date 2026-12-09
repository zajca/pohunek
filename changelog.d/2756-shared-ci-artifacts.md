---
kind: changed
---
CI builds the head's `xtask` once per run in a new `build xtask` job and shares it as the `xtask-bin` artifact: the docs check, the runtime package selection, the package version bump gate, the TypeScript binding drift check, the Hermes package job and the nightly test selection audit run that binary instead of compiling `xtask` themselves, and the first three no longer install a Rust toolchain, a linker or a compile cache. The Hermes package job runs its compatibility gate and release consumer on the `pohunek-bins` artifact of `build bins` instead of rebuilding the default-feature binaries. The pull request test selection still builds its selector from the merge base. ([#2756](https://github.com/zajca/pohunek/issues/2756))
