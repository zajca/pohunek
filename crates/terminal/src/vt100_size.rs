//! Conversions between the plain `u16` geometry used across this crate and the
//! `NonZeroU16` geometry that `vt100` requires.

use std::num::NonZeroU16;

/// A `vt100` dimension from a caller-supplied `u16`; zero becomes one cell
/// because `vt100` cannot represent an empty screen.
pub(crate) fn dimension(value: u16) -> NonZeroU16 {
    NonZeroU16::new(value).unwrap_or(NonZeroU16::MIN)
}

/// `(rows, cols)` of `screen` as plain integers.
pub(crate) fn screen_size(screen: &vt100::Screen) -> (u16, u16) {
    let (rows, cols) = screen.size();
    (rows.get(), cols.get())
}
