## Unreleased (2026-12-05, libghostty repaint limited to the active screen, #2596)

- The libghostty backend's repaint (`GhosttyScreen::state`) now formats the
  active screen rows only: `HeadlessTerminal::format_vt_active` sets the C
  formatter's `GHOSTTY_FORMATTER_OPT_SELECTION` to the cells from the top-left
  to the bottom-right of the active area, where `format_vt` covers the whole
  screen including the history the library retains. An attach or gap repaint
  therefore grows with the screen, not with the scrollback
  (`SCROLLBACK_MAX_BYTES`, 8 MiB, bounds the retained text, not the formatted
  output). Measured at the 5000-line flood of
  `crates/terminal/tests/screen_backend.rs`: 405,103 bytes before, 1,966 after.
- `ffi::Selection` mirrors `GhosttySelection`; its 40-byte size is asserted
  against the header's frozen layout instead of a probed value.
- The `resize-wrap` and `scrollback` libghostty goldens were regenerated with
  `cargo test --test screen_backend -- --ignored regenerate_golden`: their
  repaints no longer replay the rows that scrolled off. libghostty has not
  shipped in a release, so `CURRENT_FORMAT_VERSION` stays 1.
