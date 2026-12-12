---
kind: changed
---
The daemon fixture snapshots `features.txt`, `floor-rules.txt` and `descriptor-keys.txt` are now append-only against the merge base: `cargo xtask snapshot-append-only` in the docs CI job requires each snapshot body at the merge base to be an exact prefix of the head file, so a row edited, moved, inserted inside the body or deleted together with its source fails. Rule C6 of the descriptor key-set guard is likewise decided against the merge base: a new required key needs its optional parent table appended in the same change, so a table an earlier change appended can no longer pose as the new parent. ([#2839](https://github.com/zajca/pohunek/issues/2839))
