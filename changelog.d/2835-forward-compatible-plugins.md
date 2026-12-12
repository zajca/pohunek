---
kind: changed
---
Plugin releases stay forward compatible: a published plugin's index `core` range runs from its computed floor to the next major release, so later core releases of the same major install it without a new plugin release, and the release process no longer makes a plugin release a mandatory step of every core release. A new plugin release is required only when the runtime API, the descriptor or bundle schema, or the protocol changes. ([#2835](https://github.com/zajca/pohunek/issues/2835))
