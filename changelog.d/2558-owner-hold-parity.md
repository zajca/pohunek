---
kind: changed
---
`pohunek setup` now leaves a disabled selection of the assistant package, or an installed one with no selected version, as it is: the run ends with a gap naming the `plugin enable` and `plugin select` steps instead of replacing your choice with the version the plugin index lists, the same hold `pohunek service upgrade` has always reported, decided by the one shared function both commands use. The disable wins even when the selected version is revoked or faulted — nothing installs enabled and selected over it, and the hold names an install and select of the healthy listed version instead. A listed digest the daemon holds revoked is still refused, and a faulted one still installed again, even under such a hold. ([#2558](https://github.com/zajca/pohunek/issues/2558))
