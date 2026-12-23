## Unreleased (2026-12-23, export of a running sandbox, #2933)

`session.diff` and a `sandbox.take` preview of a running sandboxed session ask
its supervisor (`request.sock` in the instance directory) for an export first,
and so does a session turning idle, at most once per interval. Only the export
a guest makes once its program ended marks a session fully exported.
