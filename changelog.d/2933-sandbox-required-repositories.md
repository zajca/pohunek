---
kind: changed
---
A repository that commits `.pohunek/sandbox.toml` with `required = true` now starts no session on the host: no release can run a sandbox yet, so the create or resume is refused with `sandbox_required`. The project's owner lifts the requirement with `pohunek project set <project> --sandbox off`. ([#2933](https://github.com/zajca/pohunek/issues/2933))
