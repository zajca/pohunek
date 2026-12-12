---
kind: fixed
---
`pohunek doctor` no longer names `pohunek plugin update <id>` for a delisted selected package version, a form the CLI does not accept. When the verified plugin index admits a higher version for this host, the `package_revoked` failure names `pohunek plugin install <id> --yes` followed by `pohunek plugin select <id> --version <highest admitted>`; when the highest admitted version equals the selected one under another digest, it names `pohunek plugin uninstall <id> --digest <delisted digest> --yes` first. When the index admits no version for this host, the detail names uninstalling the delisted version instead of an install that cannot succeed. ([#2866](https://github.com/zajca/pohunek/issues/2866))
