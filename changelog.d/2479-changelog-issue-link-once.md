---
kind: changed
---
Changelog contract version 2: a folded entry carries its own issue link exactly once — the fold appends `([#N](url))` only when the entry text does not already contain it, wherever that link sits, so a fragment that ends with its own link is no longer rendered with the link twice. The shared fixtures gain the linked-fragment case and the sibling repositories adopt the amended section in their own PRs. ([#2479](https://github.com/zajca/pohunek/issues/2479))
