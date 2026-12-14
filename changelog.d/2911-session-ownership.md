---
kind: changed
---
The newest attach owns the session by default, so a terminal opened after another
device left an attach running takes the input and geometry instead of landing a
viewer whose resize the daemon refuses; set `[attach] ownership = "sticky"` in
`service.toml` for the previous behaviour. `pohunek attach --viewer` watches a
session deliberately without claiming it, and an attached viewer takes the
session without reconnecting through the new `o  Take ownership` entry of the
`Ctrl-\` attach menu, which shows the role this terminal holds in its header.
`pohunek session inspect` reports the owner under `attach_ownership`, and the
daemon publishes every role change as the new `attach_ownership` event, so an
attached terminal's role header follows a claim, a displacement or a promotion
without reconnecting. An
automatic reconnect after a network drop still never takes the role back.
([#2911](https://github.com/zajca/pohunek/issues/2911))
