## Unreleased (2026-12-23, what a sandboxed session starts from, #2933)

- The host fetches for a sandboxed session what it fetches for a worktree: the
  base branch, `origin/<branch>` with `--from-remote`, and the ref of
  `fetch_ref`. The seed holds both histories, and the guest gets the extra ref
  under the reported name. No branch of the host is created or moved.
