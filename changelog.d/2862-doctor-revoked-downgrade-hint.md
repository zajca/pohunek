---
kind: changed
---
`pohunek doctor` names a downgrade path when the selected indexed package version is delisted and the verified plugin index admits only lower versions for this host: the `package_revoked` failure now says `pohunek plugin update` does not downgrade and names `pohunek plugin install <id>@<highest admitted> --yes` followed by `pohunek plugin select <id> --version <highest admitted>`. A host with an admitted equal or higher version names `pohunek plugin install <id> --yes` followed by `pohunek plugin select <id> --version <highest admitted>` (by digest when that digest is already installed) (#2866); a host with no admitted version names uninstalling the delisted version. ([#2862](https://github.com/zajca/pohunek/issues/2862))
