## Unreleased (2026-12-05, kept terminal modes on a snapshot reattach, #2715)

- An attach onto a terminal the previous stream kept now resets the terminal
  modes before the snapshot repaint, whether or not the attach presents a
  resume point. A terminal resized below the menu minimum between two streams
  drops the resume point but keeps the cleanup debt, so the reattach used to
  skip the reset: the repaint (`Screen::input_mode_formatted` on vt100) only
  switches modes on, so mouse tracking, bracketed paste or application cursor
  keys the old stream set and the session had since turned off stayed on. A raw
  stream answered to such an attach resets the modes before its first byte as
  well. A resumed reconnect served from the output ring still writes nothing.
