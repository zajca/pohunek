## Unreleased (2026-12-22, checkout from a seed disk, #2933)

- A plan may name a checkout and a second read-only disk, the seed. The guest
  clones it on its session disk once, with the seed as alternate, removes the
  remote, and finds its work again on the next launch. `pohunek-sandbox host`
  writes a seed image from a bare repository. Nothing in the daemon asks for one
  yet.
