---
kind: fixed
---
`scripts/affected` now reports a failed placed-binary build with the intended `AffectedError` message (the binary name and the failed `cargo build` command) instead of raising `KeyError('binary')` while formatting it. ([#2883](https://github.com/zajca/pohunek/issues/2883))
