---
kind: changed
---
The daemon fixture snapshots `features.txt`, `floor-rules.txt` and `descriptor-keys.txt` are now append-only against the merge base: `cargo xtask snapshot-append-only` in the docs CI job requires every data row at the merge base to be a prefix of the head file, so a row edited, moved, inserted above or deleted together with its source fails. Rule C6 of the descriptor key-set guard also requires the new parent table's feature to be unreleased, so a table an earlier released change appended cannot pose as the new parent of a required key. ([#2839](https://github.com/zajca/pohunek/issues/2839))
