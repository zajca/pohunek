---
kind: changed
---
An attached session has one explicit attach owner (#2533). The owner's
`initial_dimensions` drive the PTY and only the owner's raw input is written;
a viewer's input is acknowledged and dropped, and a viewer's `session.resize`
attributed to its stream is refused with the typed `not_attach_owner` error
that leaves the PTY untouched. The role is requested per attach with
`SessionAttachParams.ownership`: `auto` (the default when absent, so a
single-client attach behaves exactly as before) owns a session with no live
owner, `take` claims it regardless, `viewer` never does. Ownership lapses a
configurable grace period after the owner disconnects, and the next attach may
then claim it: the grace reserves the role only while another client stays
attached, so a single-client reconnect without ownership data re-claims the
session at once, and a returning owner with viewers attached re-claims at once
with `take`. `session.inspect` reports the owner and every attached client in
the new `attach_ownership` view (owner included, `connected: false` while a
disconnected owner's grace runs), and the CLI prints a one-line notice when it
attached as a viewer. Compatibility: the new fields are optional and absent on
the wire means `auto` and the previous single-client behaviour; older daemons
and clients ignore them. ([#2533](https://github.com/zajca/pohunek/issues/2533))
