## Unreleased (2026-12-23, seeds, builds and checks of a sandbox host, #2933)

- A shallow clone gives a sandbox the same shallow history. A repository of
  either object format works whatever the owner's git settings say.
- The builds of a create end by a deadline and hold up no other sandbox
  operation. git fetches nothing for a seed: a partial clone that lacks objects
  is refused with the command that completes it. A host without room is refused
  before anything is built.
- A host that was set up runs its checks again by itself when a session starts
  or resumes after an update of its kernel or of Pohunek.
- `sandbox.status` gives the limits of a new session, its root image and a
  warning about a host kernel older than the fixes of known KVM escapes.
- The session disk takes the guest's flushes to the host's disk.
- A snapshot of an owner without a git name or address is committed as a fixed
  identity.
- `pohunek service install` takes the sandbox programs on Linux x86_64 only.
