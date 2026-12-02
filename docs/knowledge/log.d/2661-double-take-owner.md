## Unreleased (2026-12-01, double take owner, #2661)

- A `take` whose token never redeems still restores the owner it displaced, and
  that now holds for a second `take` minted before the first one redeems:
  ownership keeps the displaced owners in order instead of one slot, so a
  released token cannot leave behind an owner with neither an attached client
  nor a pending token. The session keeps the still-connected owner instead of
  silently demoting every later `auto` attach to a viewer. See
  [Sessions](concepts/sessions.md).
