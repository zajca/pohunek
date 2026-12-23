## Unreleased (2026-12-23, resume and removal in the provider, #2933)

- `pohunek-sandbox host` can ready a stopped instance again on its session disk,
  with the monitor, kernel and guest helper of the running core. It creates no
  disk: a missing disk or image refuses.
- It can also remove an instance with its session disk, once every process of
  it is gone. Reap keeps the instance record beside a kept session disk, so the
  session can run again after a lost worker.
