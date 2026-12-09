//! `vt100` parsers built from plain `u16` geometry.

use std::num::NonZeroU16;

/// A parser of `rows` by `cols` with `scrollback` history rows; `vt100`
/// cannot represent an empty screen, so a zero dimension is a caller bug.
pub(crate) fn new(rows: u16, cols: u16, scrollback: usize) -> vt100::Parser {
    let dimension = |value| NonZeroU16::new(value).expect("the screen dimensions are non-zero");
    vt100::Parser::new(dimension(rows), dimension(cols), scrollback)
}
