---
kind: fixed
---
`sandbox_policy` now batches revision and policy-blob `git cat-file` reads, deduplicates commit checks, combines repository detection `rev-parse` calls, and skips duplicate `cwd` checks during `session.new`. The attach menu also routes `session.new` through the dedicated creation request budget instead of the 5 s default request timeout. ([#2947](https://github.com/zajca/pohunek/issues/2947))
