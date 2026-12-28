## Unreleased (2026-12-28, live session worktree-in-use checks, #2927)

`worktree.remove` and `project.remove` with `prune_worktrees` count a live
session (or a session stopped only because a move is running) as a user of a
worktree when it owns the worktree's binding, when its launch directory or
current directory lies inside the worktree (canonical paths compared by
component), or when its recorded `worktree_path` matches. The check is
re-verified atomically against live sessions and in-flight launches right
before each removal starts, so a session that changed directory out of its
worktree or started with `session new --cwd` inside an existing worktree is
refused with `worktree_in_use` and skipped by a prune. See
[concepts/worktrees.md](concepts/worktrees.md).
