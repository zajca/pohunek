---
kind: changed
---
CI runs the test-selection coverage check inside the `tests (fast)` job instead of a separate `test selection check` job, so a narrowed pull request starts one fewer runner and the test-selection chain is two jobs (`test selection` and `test selection verdict`) per pull request; the nightly `test selection audit (G3)` job is unchanged. The `libghostty-vt spike` workflow now runs on manual dispatch only and never on a pull request. ([#2815](https://github.com/zajca/pohunek/issues/2815))
