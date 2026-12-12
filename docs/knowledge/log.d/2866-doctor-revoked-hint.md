## Unreleased (2026-12-12, doctor package_revoked hint for admitted equal/higher and empty sets, #2866)

- When `pohunek doctor` fails the `plugin_index` check with `package_revoked`
  for the selected version and the stored verified index admits a higher
  version for this host's core and platform, the detail names
  `pohunek plugin install <id> --yes` followed by
  `pohunek plugin select <id> --version <highest admitted>`, never
  `pohunek plugin update <id>` (which takes an archive path and a trust
  flag and does not parse). When that admitted digest is already
  installed, the select names the digest, because selecting by version
  is refused as ambiguous whenever another digest of the same version is
  installed. When the admitted version is installed under an older
  digest the index no longer admits (the index republished that
  version), either the higher or the lower branch first names
  `pohunek plugin uninstall <id> --digest <older digest> --yes`, because
  the install is refused with `package_identity_installed` while that
  digest stays installed. When the highest admitted version equals the
  selected one under another digest, the detail names
  `pohunek plugin uninstall <id> --digest <delisted digest> --yes` first,
  then the same install and select, because the registry refuses a second
  digest of an installed id and version (`package_identity_installed`).
  A detail naming uninstalling a delisted digest adds that the profile
  pin or the session using it must be removed first, because uninstall is
  refused while referenced.
  When the verified index admits no version for this host, the detail says
  so and names `pohunek plugin uninstall <id> --version <delisted version>
  --yes`, or selecting another installed admitted version by its digest
  when one exists. The lower-only branch of #2862 keeps its install and
  the referenced clause and now also selects by digest when the admitted
  digest is installed. Nothing is
  fetched, installed, selected or uninstalled by doctor; the named
  commands run the usual consent and selection rules.
