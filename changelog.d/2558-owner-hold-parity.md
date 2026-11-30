---
kind: changed
---
`pohunek setup` now leaves a disabled selection of the assistant package, or an installed one with no selected version, as it is: the run ends with a gap naming the `plugin enable` and `plugin select` steps instead of replacing your choice with the version the plugin index lists, the same hold `pohunek service upgrade` has always reported, decided by the one shared function both commands use. A digest the daemon holds revoked is still refused, and a faulted one still installed again, even under such a hold — and a selected version that is revoked or faulted is not held at all: both commands replace it with the version the index lists. ([#2558](https://github.com/zajca/pohunek/issues/2558))
