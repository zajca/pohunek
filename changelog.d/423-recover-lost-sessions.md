---
kind: added
---
After a host-wide loss, `pohunek session lost` lists the sessions the host lost together, grouped by incident, and `pohunek session recover --group <id>` (or `--latest`, `--since <time>`, or session targets, with `--dry-run` to preview) resumes them in place, one at a time, and reports any member that cannot be recovered with its reason. ([#423](https://github.com/zajca/pohunek/issues/423))
