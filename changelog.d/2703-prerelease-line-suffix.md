---
kind: changed
---
No user-facing change. A runtime package's `version_probe.line` template may no
longer put a letter directly after `{version}`: such a descriptor is refused
when the package is validated (`runtime.version_probe.line`), because the letter
is read as part of a pre-release token, so the template would read one release
banner and not the pre-release banner next to it. No shipped package declares
such a template, and the version-probe reference states the rule. ([#2703](https://github.com/zajca/pohunek/issues/2703))
