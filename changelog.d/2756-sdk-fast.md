---
kind: changed
---
CI runs the SDK workspace typecheck, lint, unit tests and Node pack contracts in a new `SDK workspace checks` job that starts beside `build bins` instead of after it; `SDK workspace` keeps only the SDK and Hermes plugin e2e suites, which run on the built binaries. The test selection verdict and the release CI evidence require both jobs. ([#2756](https://github.com/zajca/pohunek/issues/2756))
