---
kind: added
---
Sandboxed sessions can use named logins (`pohunek sandbox login add|list|rm|test`, `--login <name>`) through a host-side proxy that injects API keys, gateway credentials, or Claude subscription tokens outside the VM without exposing secrets to the guest. ([#2949](https://github.com/zajca/pohunek/issues/2949))
