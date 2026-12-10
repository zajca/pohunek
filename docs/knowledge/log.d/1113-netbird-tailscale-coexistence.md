## Unreleased (2026-12-10, overlays, #1113)

- One host can run NetBird and Tailscale together. `providers` in
  `overlays.toml` takes a non-empty list of known ids, each at most once (an
  empty list, an unknown id and a repeated id are
  `overlay_configuration_invalid`), and `[netbird]` static peers are accepted
  whenever `netbird` is listed. See
  [Run NetBird and Tailscale together](guides/tailscale.md#run-netbird-and-tailscale-together).
- On Linux with both ids, `pohunek doctor` and `daemon.doctor` report one
  `overlay_coexistence` warning: the Tailscale client drops `100.64.0.0/10`
  traffic that is not Tailscale's, which stops NetBird traffic until the rule is
  removed (`disable-linux-cgnat-drop-rule` node attribute or
  `--netfilter-mode=nodivert`). macOS never reports it.
- `overlay_host_ambiguous` for a name on two overlays offers `<overlay>:<name>`
  for each overlay that matched exactly one peer, before the `peer~` and `fqdn~`
  forms.
- `pohunek host list` and `host discover` print NAME, OVERLAY, FQDN, ROUTE,
  STATUS and VERSION and keep the rows of one machine on two overlays adjacent,
  unmerged. A failed overlay is named on stderr and a listing that left an
  overlay out is never cached as complete. `pohunek-client` adds
  `discover_hosts_report` and `collect_resolution_notes`.
- An address that both overlays report is withheld from discovery
  (`reason = address_ambiguous`) and refused for a bare name or
  `<overlay>:<selector>` with `overlay_host_ambiguous`.
