---
kind: changed
---
The spawned test binaries now have one table (`scripts/spawned_binaries.py`): the package, binary, build features and override variable of every binary a scenario can start, shared by `scripts/affected` and `scripts/red-on-old` and pinned against `BINARY_OVERRIDE_VARS` in `crates/test-support` by a script test, so a binary added to one copy alone can no longer miss its per-tree build and override. `scripts/red-on-old` also removes the own-package bin variables (`POHUNEK_XTASK_BIN`, `POHUNEK_PLUGIN_KIT_BIN` and the doubled form `bin_exe` derives) from each tree's environment, so a caller-exported value cannot outrank `CARGO_BIN_EXE_<name>` and reach both trees. ([#2879](https://github.com/zajca/pohunek/issues/2879))
