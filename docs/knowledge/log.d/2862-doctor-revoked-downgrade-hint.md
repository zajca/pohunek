## Unreleased (2026-12-12, doctor package_revoked downgrade hint, #2862)

- When `pohunek doctor` fails the `plugin_index` check with `package_revoked`
  for the selected version and the stored verified index admits only lower
  versions for this host's core and platform, the detail names
  `pohunek plugin install <id>@<highest admitted> --yes` followed by
  `pohunek plugin select <id> --version <highest admitted>` and notes that
  `pohunek plugin update` does not downgrade. An admitted equal or higher
  version, an empty admitted set, or a non-semantic version keeps the plain
  `pohunek plugin update <id>` hint. The admitted predicate is the plugin
  index selection predicate (`IndexEntry::supports`) with the daemon's own
  version reduced to its release triple, so a pre-release daemon matches
  release ranges the same way `plugin install <id>` picks a version. Nothing is
  fetched, installed or selected by doctor; the named commands run the usual
  consent (install repeats with `--yes`) and selection rules.
