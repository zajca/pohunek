---
kind: added
---
`pohunek session detection` now says why the activity is what it is: the result of `session.detection` carries an optional `explain` section (also in `--json` and in the TypeScript SDK's new `sessionDetection` method) with the detection manifest in use (origin and digest), the winning rule and its flags, the outcome of every rule, why a winner did not decide the state, and the debounced candidate that has not published yet. A package or override manifest that fails to parse is refused with the kind of failure and, for a TOML error, the line and column, in the package refusal and in `pohunek doctor`, without quoting the manifest. ([#59](https://github.com/zajca/pohunek/issues/59))
