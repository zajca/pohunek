---
kind: added
---
The plugin index gained a second tier: an index key record and an index body may
carry the scope `official` or `verified`, the verifier takes the expected scope
as an input and requires both to carry it, and `cargo xtask index endorse`,
`index build`, `index attach` and `index verify` accept `--scope` (default
`official`). A verified key can never sign an official document and an official
key can never satisfy a verified one, while the official documents, the anchor
and the channel stay byte-identical and every host keeps reading the official
tier. ([#2468](https://github.com/zajca/pohunek/issues/2468))
