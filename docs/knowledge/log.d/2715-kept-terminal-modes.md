## Unreleased (2026-12-05, kept terminal modes on a snapshot reattach, #2715)

- An attach onto a terminal the previous stream kept now resets the terminal
  modes before the snapshot repaint, whether or not the attach presents a
  resume point, and again before every later repaint of the same stream (a
  repaint cut by a subscriber overflow, a `Gap`, then a new repaint). A
  terminal resized below the menu minimum between two streams drops the resume
  point but keeps the cleanup debt, so the reattach used to skip the reset.
  The vt100 repaint writes keypad, cursor-key and bracketed-paste modes
  absolutely (`screen.rs`, `term.rs` in vt100 0.16.2) but never switches mouse
  tracking, mouse encoding or focus reporting off, and the alternate screen is
  only entered by the pohunek prologue (`?1049h`), never left. Those stayed on
  when the old stream had set them and the session had since turned them off.
  A repaint split over several frames gets one reset in front of its first
  frame. A raw stream answered to such an attach resets the modes before its
  first byte as well. A resumed reconnect served from the output ring still
  writes nothing.
