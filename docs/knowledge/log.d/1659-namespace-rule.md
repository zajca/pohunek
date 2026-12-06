## Unreleased (2026-12-06, official package namespace rule, #1659)

- A runtime package id inside the official `pohunek.` namespace installs only
  with official authorization: the signed release catalog or the signed
  official plugin index. Both local trust paths, an explicit owner digest
  (`--sha256`) and a linked developer directory (`plugin link`), refuse the
  archive with `package_id_reserved` before anything is written, a dry run
  included, and the check covers every package shape, a context or commands
  package that serves no runtime too. The error keeps the fixed message and
  recovery text of the package error contract.
- The plugin kit's isolated `smoke` and `prove` roots keep testing an
  unadmitted `pohunek.*` archive: they install their own throwaway anchor and
  index channel only beside their private copy of the daemon, and a normal
  host reads its anchor only from beside the daemon executable, so there is no
  override to add.
- The `prove --pre-install` archive is authorized by the same throwaway index
  as the proved archive instead of an owner digest, because a second version
  of a `pohunek.*` package can no longer install locally. The commands-only
  kit fixture uses a third-party package id for the same reason.
- `docs/public-api.md` names `package_id_reserved`, and the runtime packages
  guide, the plugin repositories guide, the architecture's "Runtime Packages
  and Trust" section, the plugin index concept, the recovery runbook and the
  Pi install pages describe the namespace rule.
