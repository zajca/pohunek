---
kind: fixed
---
`worktree.remove` and `project rm --prune-worktrees` now detect live sessions that use a worktree by binding ownership, launch directory, or current directory (canonical paths compared by component), and re-check live sessions and in-flight launches immediately before starting removal. Sessions that changed directory out of their own worktree or started with `session new --cwd` inside an existing worktree are refused with `worktree_in_use` and skipped during pruning. ([#2927](https://github.com/zajca/pohunek/issues/2927))
