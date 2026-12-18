---
kind: fixed
---
`cargo xtask index check-entry --stage core-floor` now refuses a core range with no lower bound (`<1.0`, `0.*`, `<=0.46.1`) with `predicate=core-lower-bound` for runtime and context entries alike, before comparing the computed floor, instead of reporting the compared bound as `0.0.0` under `core-floor`. `core-range` is unchanged. ([#2829](https://github.com/zajca/pohunek/issues/2829))
