## Unreleased (2026-12-23, what leaves a sandbox when its program ends, #2933)

- The guest sends the new commits, then a snapshot of the working tree without
  ignored files, but for those git's index holds, and without folders that hold
  their own repository. The
  supervisor stores the bytes without reading them. A stop of a sandboxed
  session leaves 20 s for this beside the program's grace.
- What does not come out is named: a repository below the checkout with work of
  its own, one under `.git/modules`, and a linked worktree, of the checkout or
  of any of these, with changes or with such a repository; one that lay in the
  guest's memory is named as gone where nothing staged of it lies on the disk,
  and commits of its submodules are named on their own. A worktree whose folder
  is gone and whose index holds staged files is named by its git directory. An
  ignored submodule that is tracked keeps
  its pointer in the snapshot. A commit counts as kept only when a remote on another
  computer holds it or the export carries it, and a tag dated after the session's first start counts as
  the session's own. Judging ends after half of those 20 s, fetches nothing,
  and names what it did not reach.
