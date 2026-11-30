---
kind: fixed
---
The worker now writes its detached terminal replies — the OSC 7501 probe reply and the basic-query replies (DA1, DSR 5, CPR of #2535) — in the order the program asked, from one queue and one writer task. Previously the basic-query replies could overtake a probe reply from the same output burst, and pi 1.4.0 never announces its program status (`OSC 7501;state=idle`) when the DA1 reply reaches it first, so a detached pi session's first idle was decided by screen heuristics instead of the program status. The vt100 fallback screen model also answers CPR from the last column now when the cursor has a pending wrap, matching libghostty and a real terminal. ([#2622](https://github.com/zajca/pohunek/pull/2622))
