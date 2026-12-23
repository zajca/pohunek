## Unreleased (2026-12-23, taking code out of a sandbox: the import jail, #2933)

- What a guest exports is read only in a jail without network or
  configuration, which adds up every object before unpacking, checks the pack
  and writes a new one. The host takes the bounded answer and the named packs.
  Nothing calls it yet.
