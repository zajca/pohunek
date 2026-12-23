## Unreleased (2026-12-23, what leaves a sandbox when its program ends, #2933)

- The guest sends the new commits, then a snapshot of the working tree without
  ignored files and without folders that hold their own repository. The
  supervisor stores the bytes without reading them. A stop of a sandboxed
  session leaves 20 s for this beside the program's grace.
