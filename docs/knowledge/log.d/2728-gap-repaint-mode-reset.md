## Unreleased (2026-12-13, gap repaint mode reset on a stream that wrote bytes, #2728)

- A repaint that follows a `Gap` is now preceded by the terminal mode cleanup
  even when the attach did not keep the terminal from a previous stream. The
  cleanup used to be gated on the kept terminal ([#2715](https://github.com/zajca/pohunek/issues/2715)),
  so a first attach whose stream set a mode and then lost the matching
  off-switch inside the dropped range kept that mode on: mouse tracking, focus
  reporting and the alternate screen a TUI quit left behind. Any output the
  client applied to the terminal now arms the cleanup, so it covers the
  session's own bytes and not only a terminal a previous stream handed over.
- `RepaintModes` in `crates/cli/src/commands/attach/resume.rs` owns the arming
  state: the construct takes the kept terminal, `output_applied` arms it, `gap`
  disarms the reset again (the off-switches it held are gone) and `repaint`
  writes the cleanup in front of a repaint fragment and keeps it out of the
  rest. Only the first fragment of a multi-fragment repaint gets the reset,
  because a reset between the fragments would switch off the modes the first
  one just set. An open attach menu owns the screen the repaint paints, so the
  cleanup joins the buffer the menu replays at its close instead of going to
  the terminal under the dialog, and only the first fragment restarts the
  shadow grid and clears that buffer: a continuation fragment carries the rest
  of the same screen, so clearing there would drop the reset and the fragments
  before it. A `Gap` ends the repaint in flight as well: the worker abandons
  the snapshot it was yielding and starts a new one, so the fragment that
  follows opens a repaint again and restarts the shadow grid and the buffer
  rather than continuing the abandoned repaint.
- `crates/cli/tests/attach_reconnect_loop.rs` pins all five halves:
  `a_gap_repaint_on_a_stream_that_wrote_output_resets_the_modes_first` asserts
  one cleanup between the live output and the repaint bytes on a stream
  without a resume point and none before that output,
  `a_gap_repaint_split_over_fragments_resets_the_modes_once` asserts one
  cleanup in front of the first fragment of a two-fragment repaint, and
  `a_gap_repaint_under_the_open_menu_keeps_the_cleanup_for_the_close` asserts
  the user sees no cleanup while the dialog is up and one in front of the
  repaint the close replays, and
  `a_gap_repaint_split_under_the_open_menu_keeps_both_fragments` asserts the
  close replays both fragments of a two-fragment gap repaint behind that
  cleanup, and
  `a_gap_mid_repaint_under_the_open_menu_replays_the_replacement_repaint`
  asserts a `Gap` in the middle of a repaint leaves the buffer with the
  replacement repaint alone, behind one cleanup. All five fail on the code
  before the fix: the first two see no cleanup at all, the next two fail the
  no-cleanup-under-the-dialog assertion (with the widening in place) or the
  close assertion (without it), and the last one replays the fragment the gap
  abandoned ahead of the replacement.
