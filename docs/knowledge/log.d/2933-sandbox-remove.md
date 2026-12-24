## Unreleased (2026-12-23, removing a sandboxed session, #2933)

- Removing a sandboxed session ends its machine and deletes its disk, and
  the seed no other session uses. A failed create leaves nothing behind.
- A session whose sandbox holds work that was not taken out is kept:
  `session rm` asks once at a terminal and otherwise refuses without
  `--discard-work`, and a retention sweep holds it.
