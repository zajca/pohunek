## Unreleased (2026-11-28, owner holds in one assistant decision, #2558)

- `pohunek setup` and `pohunek service upgrade` take one decision about the
  assistant package that also honours your hold: a version you selected and
  disabled, or an installed package with no selected version, is left as it is
  by both, with a hold (`setup_incomplete`) naming the `plugin enable` (and,
  where a selection must move, `plugin select`) steps. With no selection the
  hold names the newest healthy installed version; when every installed
  version is revoked or faulted it stands only with the listing known and
  names the undo the listed digest's record gives. Setup used to replace such a selection with the
  version the index lists; it no longer does, so the promise of
  [the install guide](guides/setup.md) holds and a launch that finds the
  package held names the same steps instead of installing. Whether the upgrade
  step asks the index at all is still decided by the package's status against
  the core (a current package asks no index); the hold itself lives in the one
  shared decision. The hold stands only for a healthy listed digest: a listed
  digest the daemon holds revoked is refused, and a faulted one installed
  again, even under your hold, because a revoked digest is never something to
  enable and a faulted install is repaired, not held. Your disable wins even
  over a revoked or faulted selected version: nothing installs enabled and
  selected over it, and the hold names an install and select of the healthy
  listed version, never an `plugin enable` of a revoked digest. When an
  install restores a faulted root under your hold, both commands re-read the
  daemon and re-decide, so the upgrade reports the same `held` outcome with
  the hold's command instead of a failure.
