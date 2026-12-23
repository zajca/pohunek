## Unreleased (2026-12-23, refused connections of a sandbox, #2933)

`session inspect` lists what the network of a sandboxed session refused.
`egress` reports each refusal on its standard output, the supervisor keeps the
last 16 without repeats in `refusals.json` of the instance, and the daemon
reads it for the answer. A guest has the host name `sandbox`.
