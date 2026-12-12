---
kind: changed
---

- Index admission now computes a context entry's core floor from the core
  minor its `[source] built_with` names instead of the fixed 0.42.0: a
  context package's signed `core` range must start at that minor, exclude
  the next major, and its package version's major.minor must equal
  `built_with`'s, so the installed version tells which core minor the
  bundle's content describes (`predicate=core-floor`). The assistant
  release procedure now moves the pinned `CORE_TAG` to the released core
  tag before admitting an entry whose range would exclude it.
