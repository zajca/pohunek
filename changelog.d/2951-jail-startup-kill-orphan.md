---
kind: fixed
---
`pohunek-sandbox` now always starts bubblewrap with `--info-fd` and `--block-fd`, pins the inner PID 1 monitor with a verified `pidfd`, and signals that monitor before killing the outer bubblewrap process so a kill during startup cannot orphan the inner monitor on its `eventfd` (fixing the `import::an_import_beyond_a_limit_changes_nothing_and_leaves_nothing` 120 s hang-guard flake). ([#2951](https://github.com/zajca/pohunek/issues/2951))
