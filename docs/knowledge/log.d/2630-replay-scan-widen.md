## Unreleased (2026-12-01, replay scan widening, #2630)

- A framed resume falls back to the snapshot repaint when its replay range
  holds one of the listed query shapes, matched structurally rather than as
  literal bytes: an OSC payload ending `?`, a CSI final byte `c` or `n`, a
  DECRQM `$p`, the kitty `?u` query, XTVERSION `>q`, the XTWINOPS report
  queries `11`/`13`/`14`/`15`/`16`/`18`/`19`/`20`/`21` t, a DECRQSS `$q` or an
  XTGETTCAP `+q`, beside the side-effect OSCs `52`/`9`/`777`. It replaces the
  literal scan list of #2617, so the OSC color and palette queries, the
  `OSC 7501;?` probe, `CSI ? 6 n`, the window size queries and the DCS queries
  are caught. Answerable shapes outside the list (DECID, DECRQTSR, DECRQPSR,
  XTQMODKEYS, XTSMGRAPHICS reads, DECRQCRA, kitty graphics queries) replay.
  See [Sessions](concepts/sessions.md).
- The scan starts at the escape sequence that straddles the resume point: the
  reattaching client kept its terminal, so a query whose head it received
  before the disconnect would complete from replayed tail bytes and answer a
  second time. The backward look reaches the ring start, so a head of any
  length is found; a boundary the retained bytes cannot prove clean of an
  evicted sequence head falls back to the snapshot.
- The scan reads the ring in place, so the hub lock never copies the replay
  range (up to the ring's whole history budget before this change).
