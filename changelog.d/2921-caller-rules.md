---
kind: changed
---
A session whose agent profile sets `[rights] spawn_profiles` can no longer change the host: installing, linking, selecting, enabling or removing packages, applying a plugin index, installing or removing integrations, running package commands, adding, renaming or removing projects and materializing the assistant bundle are refused with `session_right_denied` (`reason=profile_limited`). Sessions whose profile sets no limit and the owner are unaffected. From inside any session, `worktree.remove` and `project rm --prune-worktrees` now remove only worktrees of that session's own descendants. ([#2921](https://github.com/zajca/pohunek/issues/2921))
