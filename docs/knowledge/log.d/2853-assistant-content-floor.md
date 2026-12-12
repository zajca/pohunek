## Unreleased (2026-12-12, assistant content floor at admission, #2853)

- The `core-floor` admission stage computes a context entry's floor from
  the minor of its `[source] built_with` (never below 0.42.0) instead of
  the fixed first context core, and refuses, under `predicate=core-floor`,
  a context entry whose package version tracks a different minor or whose
  range admits the next major after `built_with`. A context bundle is
  markdown content written for one core minor; its signed range now says
  so, and the package version's major.minor equals `built_with`'s so a
  client that sees only the installed version knows which core minor the
  bundle describes. Selection is unchanged (highest admitted), so a host
  gets the bundle built for its core minor or the nearest older one.
  Runtime entries are unaffected: their computed floor still ignores
  `built_with`.
- The assistant release procedure records that the entry range starts at
  the released core tag's minor (`>=X.Y.0, <1.0.0` while core is 0.x), so
  the index admission's `CORE_TAG` move to the released tag runs before
  every assistant admission; a core release without a plugin release
  still keeps selecting the newest older bundle.

See [Choosing the core floor of an index entry](guides/runtime-packages.md#choosing-the-core-floor-of-an-index-entry)
and [Admission through the index](guides/plugin-repositories.md#admission-through-the-index).
