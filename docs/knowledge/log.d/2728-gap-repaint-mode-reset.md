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
  one just set.
- `crates/cli/tests/attach_reconnect_loop.rs` pins both halves:
  `a_gap_repaint_on_a_stream_that_wrote_output_resets_the_modes_first` asserts
  one cleanup between the live output and the repaint bytes on a stream
  without a resume point and none before that output, and
  `a_gap_repaint_split_over_fragments_resets_the_modes_once` asserts one
  cleanup in front of the first fragment of a two-fragment repaint. Both fail
  on the code before the fix: the first sees no cleanup at all and the second
  sees none either.
