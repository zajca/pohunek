## Unreleased (2026-12-23, a repository git does not open, #2933)

`project add` and `session new --repo` of a repository git refuses to open, for
example under `safe.bareRepository` or for another owner's directory, say git's
own reason instead of only that the path is not a git repository.
