---
kind: fixed
---
`scripts/red-on-old` now builds the test reaper (`pohunek-test-reaper`) for each tree it runs, points `POHUNEK_REAPER_BIN` at that tree's own build, and builds the spawned binaries (`pohunekd`, `pohunek`, `pohunek-sessiond`) with the `test-util` feature. A `TestEnv` scenario on the old tree no longer fails for the missing reaper or the missing test seams instead of the behaviour under test, so its row no longer shows a false red. ([#2869](https://github.com/zajca/pohunek/issues/2869))
