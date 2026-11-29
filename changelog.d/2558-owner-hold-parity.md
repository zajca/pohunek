---
kind: changed
---
`pohunek setup` now leaves a disabled selection of the assistant package, or an installed one with no selected version, as it is: the run ends with a gap naming the `plugin enable` and `plugin select` steps instead of replacing your choice with the version the plugin index lists, the same hold `pohunek service upgrade` has always reported, decided by the one shared function both commands use. ([#2558](https://github.com/zajca/pohunek/issues/2558))
