---
kind: fixed
---
A launch through a host profile whose override detection manifest does not parse now fails with `invalid_profile` naming the line and column of the failure instead of the TOML parser's message, which echoed the offending manifest line with its rule id and matcher values. `pohunek doctor` already reported the sanitized form. ([#2811](https://github.com/zajca/pohunek/issues/2811))
