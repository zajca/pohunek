---
kind: changed
---
No user-facing change. The worker derives the reporting process it acts on only from the peer attestation proof: the attested-reporter type has no constructor outside the peer module, and journaled-state reconstructions use a separate type the hook authorization paths do not accept, so a hook arm cannot obtain an authorized reporter from the reported pid and start identity alone. Accepted and refused reports, rejection reasons and log events are unchanged. ([#2898](https://github.com/zajca/pohunek/issues/2898))
