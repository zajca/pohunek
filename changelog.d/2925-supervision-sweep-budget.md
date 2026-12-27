---
kind: fixed
---
A stuck worker job in the background supervision retry no longer delays other healthy sessions behind it; retries run concurrently (up to eight sessions at once, one pass per session). Process sweeps during daemon startup now share the 15 s startup budget with job retirements, deferring uncovered sessions to the background retry without publishing them as ended. ([#2925](https://github.com/zajca/pohunek/issues/2925), [#2928](https://github.com/zajca/pohunek/issues/2928))
