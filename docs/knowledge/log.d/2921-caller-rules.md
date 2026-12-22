## Unreleased (2026-12-22, caller rules for every method, #2921)

- Every control method has a declared caller rule. A session whose profile sets
  `[rights] spawn_profiles` is refused the methods that change the host
  (`session_right_denied`, `reason=profile_limited`); a session without the
  list, the owner and the owner's shells keep them.
- A session launched from a bare runtime name has no profile and so no limit,
  also while the package of its runtime is disabled.
- `worktree.remove` and `project.remove` with pruning delete only worktrees of
  the calling session's descendants; a refused prune removes nothing.
- The rules are a guard rail within one operator's trust boundary, not a
  sandbox. See [trust model](safety/trust-model.md),
  [agent profiles](concepts/agent-profiles.md) and `docs/public-api.md`.
