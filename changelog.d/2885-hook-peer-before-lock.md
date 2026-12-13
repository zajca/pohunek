---
kind: fixed
---
The worker now authorizes a hook's reporting peer once it has read the report, before it waits for the session state lock, instead of rechecking the reporter after the lock. A reporter that exits while the worker is busy keeps its report; a peer that never vouched for the reported process, or that exited or was replaced before the read, is still refused, and the reported process itself is revalidated under the lock. This applies to every hook claim, with no wire, journal or schema change. In the worker log, a peer verdict is now recorded before the runtime-generation verdict, so a claim from outside the reported process's subtree reads as `peer_outside_subject` even when its generation also mismatches. ([#2885](https://github.com/zajca/pohunek/issues/2885))
