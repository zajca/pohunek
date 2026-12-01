---
kind: fixed
---
Reattach replay safety (#2630): a framed resume no longer replays a range
that would answer a terminal query twice. The side-effect scan is a
conservative shape rule — any sequence that asks the terminal to answer falls
back to the snapshot repaint — so the previously missed queries are covered
with the known set: the OSC color and palette queries (`OSC 10;?` and every
other payload ending `?`, including the `OSC 7501;?` probe), DECRQM
(`CSI ? Ps $ p`), the kitty keyboard-protocol query (`CSI ? u`), XTVERSION
(`CSI > q`), the DEC device-status query (`CSI ? 6 n`), the window-ops report
queries (`CSI 14 t`, `CSI 16 t`, `CSI 18 t`, `CSI 20 t`, `CSI 21 t`) and the DCS queries (DECRQSS `DCS $ q … ST`,
XTGETTCAP `DCS + q … ST`). The scan now
starts at the escape sequence that straddles the resume point, so a query
whose head the reattaching client received before the disconnect is never
completed from replayed tail bytes, and a boundary the retained ring bytes
cannot prove clean of an evicted sequence head falls back to the snapshot.
The ring range is scanned in place, so the scan no longer copies up to the
whole retained history (10 MB by default) under the hub lock.
([#2630](https://github.com/zajca/pohunek/issues/2630))
