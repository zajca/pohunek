## Unreleased (2026-12-24, taking sandboxed work again after an earlier take, #2949)

A `sandbox.take` after a `take --uncommitted` replaces the branch when it
names exactly the snapshot that take wrote, the commit taken then is an
ancestor of the new tip, and nothing holds the branch. The outcome is
`replaced`; the old snapshot id is in `state.branch_at` and in a note. A take
without `--uncommitted` while those files are still loose replaces the
snapshot too and says they left the branch, which `--uncommitted` brings.
The branch is replaced by one compare-and-swap `update-ref --stdin`
transaction after the commit is fetched without a destination ref, so no
repository hook runs and a lost race is `sandbox_result_changed`. A branch
that a worktree holds in any way, including a bisect or a rebase's
`--update-refs`, is `sandbox_branch_checked_out`
(`crates/daemon/src/session/sandbox/take.rs`).
