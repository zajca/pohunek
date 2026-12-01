---
kind: fixed
---
Reattach replay safety (#2630): a framed resume no longer replays a range
that would answer a terminal query twice. The side-effect scan matches a
listed set of query shapes structurally (any parameters, any payload), so the
previously missed queries fall back to the snapshot repaint: the OSC color
and palette queries (`OSC 10;?` and every other payload ending `?`, including
the `OSC 7501;?` probe), DECRQM (`CSI ? Ps $ p`), the kitty keyboard-protocol
query (`CSI ? u`), XTVERSION (`CSI > q`), the DEC device-status query
(`CSI ? 6 n`), the XTWINOPS report queries (`CSI Ps t` with `Ps` one of 11,
13, 14, 15, 16, 18, 19, 20, 21) and the DCS queries (DECRQSS `DCS $ q … ST`,
XTGETTCAP `DCS + q … ST`). The scan now starts at the escape sequence that
straddles the resume point, looking back as far as the retained ring reaches,
so a query or clipboard set whose head the reattaching client received before
the disconnect is not completed from replayed tail bytes; a boundary the
retained ring bytes cannot prove clean of an evicted sequence head falls back
to the snapshot. The ring range is scanned in place, so the scan no longer
copies up to the whole retained history (10 MB by default) under the hub
lock. ([#2630](https://github.com/zajca/pohunek/issues/2630))
