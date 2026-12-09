//! A safe, headless libghostty-vt terminal.
//!
//! PTY output is hostile input, so the terminal is configured to have no
//! effect outside itself:
//!
//! - No reply callback is installed (`WRITE_PTY`, device attributes,
//!   enquiry, XTVERSION, title report, size report). The model never answers a
//!   query; Pohunek forwards terminal queries to the attached client.
//! - `CLIPBOARD_READ` stays NULL: an OSC 52 `?` read is ignored and an OSC
//!   5522 read is refused.
//! - `CLIPBOARD_WRITE` is a capture callback that counts the writes and records
//!   the decoded length of the last one, and answers "denied". No clipboard is
//!   ever touched, and the record stays two scalars however many writes a
//!   hostile PTY stream makes.
//! - Kitty graphics are compiled out of the library; [`HeadlessTerminal::new`]
//!   checks the build info and that setting a graphics option is unsupported.
//! - Every size bound (scrollback, APC, unknown and continuation sequences,
//!   clipboard transactions) comes from [`crate::config::HeadlessConfig`].
//!
//! Every fallible call returns a [`GhosttyError`] carrying any
//! `GhosttyResult` code, not only `OUT_OF_MEMORY`: `INVALID_VALUE`,
//! `NO_VALUE`, `REJECTED`, `LIMIT_EXCEEDED`, `OUT_OF_SPACE` and `IO_ERROR`
//! are possible answers too, so a caller must handle a non-OOM error as
//! well (issue #2593 finding 8).
//!
//! Ownership: the terminal handle and its callback state are freed on drop.
//! Threading: the handle is not thread-safe, so the type is `Send` but not
//! `Sync` (it holds raw pointers; see the `Send` impl below). A grid reference
//! is used only inside one method call, before anything can mutate the
//! terminal.

// Rust guideline compliant 2026-06-26

#![allow(
    unsafe_code,
    reason = "this module is the safe wrapper around the libghostty-vt C API"
)]

use std::cell::Cell;
use std::ffi::{c_int, c_void, CStr};
use std::ptr;

use crate::config::HeadlessConfig;
use crate::ffi;

/// A libghostty call failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("libghostty {operation} failed: {name} ({code})")]
pub struct GhosttyError {
    /// The call that failed.
    pub operation: &'static str,
    /// Raw `GhosttyResult`.
    pub code: i32,
    /// The code's symbolic name.
    pub name: &'static str,
}

#[cfg(feature = "fault-injection")]
use crate::fault::injected_read_fault;

/// Without the `fault-injection` feature a read is never failed on purpose.
#[cfg(not(feature = "fault-injection"))]
#[allow(
    clippy::unnecessary_wraps,
    reason = "same signature as the feature-gated injector"
)]
#[inline]
fn injected_read_fault(_operation: &'static str) -> Result<(), GhosttyError> {
    Ok(())
}

fn check(operation: &'static str, code: ffi::GhosttyResult) -> Result<(), GhosttyError> {
    if code == ffi::SUCCESS {
        return Ok(());
    }
    Err(GhosttyError {
        operation,
        code,
        name: code_name(code),
    })
}

fn code_name(code: ffi::GhosttyResult) -> &'static str {
    match code {
        ffi::OUT_OF_MEMORY => "OUT_OF_MEMORY",
        ffi::INVALID_VALUE => "INVALID_VALUE",
        ffi::OUT_OF_SPACE => "OUT_OF_SPACE",
        ffi::NO_VALUE => "NO_VALUE",
        ffi::IO_ERROR => "IO_ERROR",
        ffi::LIMIT_EXCEEDED => "LIMIT_EXCEEDED",
        ffi::REJECTED => "REJECTED",
        ffi::UNSUPPORTED => "UNSUPPORTED",
        _ => "UNKNOWN",
    }
}

/// One cell as the model reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CellInfo {
    /// Grapheme text; empty for a blank cell.
    pub text: String,
    /// First half of a wide cell.
    pub wide: bool,
    /// Trailing half of a wide cell.
    pub spacer_tail: bool,
    /// OSC 8 target; empty for none.
    pub hyperlink: String,
}

/// State the C callbacks write into; heap allocated so its address is stable.
///
/// PTY output is hostile input, so this holds two bounded scalars, never one
/// entry per clipboard write: a program can make any number of OSC 52 writes
/// and the worker's memory must not grow with them.
#[derive(Debug, Default)]
struct CallbackState {
    /// How many clipboard writes were answered "denied" so far.
    clipboard_write_count: usize,
    /// Decoded byte length of the last clipboard write.
    last_clipboard_write_bytes: usize,
    progress: Option<String>,
}

/// A libghostty-vt terminal with the headless settings above.
pub struct HeadlessTerminal {
    handle: ffi::Terminal,
    /// Owned allocation from `Box::into_raw`, freed in `Drop` after the
    /// terminal; the C callbacks hold this exact pointer, so it must never be
    /// derived from a moved `Box`.
    state: *mut CallbackState,
    cell_px: u32,
    /// Cached render state of [`HeadlessTerminal::visible_text`], NULL until
    /// the first read; freed in `Drop` before the terminal it reads.
    render: Cell<ffi::RenderState>,
}

/// One render-state row iterator, freed when it goes out of scope so a failed
/// read never leaks it.
struct RowIterator(ffi::RowIterator);

impl RowIterator {
    /// Creates an unpopulated iterator.
    fn new() -> Result<Self, GhosttyError> {
        let mut iterator: ffi::RowIterator = ptr::null_mut();
        // SAFETY: a NULL allocator selects the default allocator; the call
        // writes one live handle, owned by the returned guard.
        check("render_state_row_iterator_new", unsafe {
            ffi::ghostty_render_state_row_iterator_new(ptr::null(), &raw mut iterator)
        })?;
        Ok(Self(iterator))
    }

    /// Points the iterator at the viewport rows of `state`.
    fn populate(&mut self, state: ffi::RenderState) -> Result<(), GhosttyError> {
        // SAFETY: both handles are live; the key fills this pre-allocated
        // iterator with the state's rows and leaves ownership with the caller.
        check("render_state_get row iterator", unsafe {
            ffi::ghostty_render_state_get(
                state,
                ffi::RENDER_STATE_DATA_ROW_ITERATOR,
                ptr::from_mut(&mut self.0).cast(),
            )
        })
    }

    /// Moves to the next viewport row, top to bottom.
    fn next(&mut self) -> bool {
        // SAFETY: the handle is live and owned by this guard.
        unsafe { ffi::ghostty_render_state_row_iterator_next(self.0) }
    }

    /// The raw cells of the current row, borrowed from the render state.
    fn cells(&self) -> Result<&[ffi::Packed], GhosttyError> {
        let mut view = ffi::CellsView {
            ptr: ptr::null(),
            len: 0,
        };
        // SAFETY: the iterator is positioned on a row; the key fills `view`
        // with a borrow of that row's cells.
        check("render_state_row_get cells", unsafe {
            ffi::ghostty_render_state_row_get(
                self.0,
                ffi::RENDER_ROW_DATA_CELLS_RAW,
                ptr::from_mut(&mut view).cast(),
            )
        })?;
        if view.len == 0 {
            return Ok(&[]);
        }
        // SAFETY: a successful read promises `view.len` contiguous cell values,
        // borrowed from the render state, which the caller does not update
        // before it stops reading this slice.
        Ok(unsafe { std::slice::from_raw_parts(view.ptr, view.len) })
    }

    /// Whether the current row soft-wraps into the next one.
    fn wrapped(&self) -> Result<bool, GhosttyError> {
        let mut row: ffi::Packed = 0;
        // SAFETY: the iterator is positioned on a row; the key writes the raw
        // row value.
        check("render_state_row_get raw", unsafe {
            ffi::ghostty_render_state_row_get(
                self.0,
                ffi::RENDER_ROW_DATA_RAW,
                ptr::from_mut(&mut row).cast(),
            )
        })?;
        let mut wrapped = false;
        // SAFETY: the key outputs a `bool` for the row value just read.
        check("row_get wrap", unsafe {
            ffi::ghostty_row_get(row, ffi::ROW_DATA_WRAP, ptr::from_mut(&mut wrapped).cast())
        })?;
        Ok(wrapped)
    }
}

impl Drop for RowIterator {
    fn drop(&mut self) {
        // SAFETY: the handle is live and owned by this guard.
        unsafe { ffi::ghostty_render_state_row_iterator_free(self.0) };
    }
}

impl std::fmt::Debug for HeadlessTerminal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeadlessTerminal").finish_non_exhaustive()
    }
}

// SAFETY: `HeadlessTerminal` is `Send` but not `Sync`, so at most one thread
// holds the terminal or a reference to it at any time: every call into the C
// library happens through `&mut self` or through a `&self` that cannot cross
// threads without `Sync`. The library is therefore never called concurrently,
// which is its only threading requirement, and it keeps no thread-local state,
// so sequential calls from different threads behave like calls from one. The
// callback state is owned by the terminal and freed in `Drop`, after the last
// possible callback.
unsafe impl Send for HeadlessTerminal {}

unsafe extern "C" fn on_clipboard_write(
    _terminal: ffi::Terminal,
    userdata: *mut c_void,
    write: *const ffi::ClipboardWrite,
) {
    // SAFETY: libghostty passes the userdata pointer set in `new` (a live
    // `CallbackState` owned by the terminal) and a valid request that lives
    // for the duration of this call.
    let (state, write) = unsafe { (&mut *userdata.cast::<CallbackState>(), &*write) };
    let mut total = 0;
    for index in 0..write.contents_len {
        // SAFETY: `contents` points to `contents_len` entries, valid during the call.
        total += unsafe { (*write.contents.add(index)).data.len };
    }
    state.clipboard_write_count += 1;
    state.last_clipboard_write_bytes = total;
    let reply = ffi::ClipboardWriteReply {
        size: std::mem::size_of::<ffi::ClipboardWriteReply>(),
        result: ffi::CLIPBOARD_WRITE_DENIED,
        remember: false,
    };
    // SAFETY: the request's `reply` function must be called with the request
    // and a sized reply before the callback returns; both are valid here.
    unsafe { (write.reply)(write, &raw const reply) };
}

unsafe extern "C" fn on_progress(
    _terminal: ffi::Terminal,
    userdata: *mut c_void,
    report: *const ffi::ProgressReport,
) {
    // SAFETY: same contract as `on_clipboard_write`.
    let (state, report) = unsafe { (&mut *userdata.cast::<CallbackState>(), &*report) };
    state.progress = Some(if report.progress >= 0 {
        format!("4;{};{}", report.state, report.progress)
    } else {
        format!("4;{}", report.state)
    });
}

fn set_size_option(
    terminal: ffi::Terminal,
    option: c_int,
    value: usize,
    name: &'static str,
) -> Result<(), GhosttyError> {
    // SAFETY: `terminal` is live; the option takes a `size_t *` and copies it.
    check(name, unsafe {
        ffi::ghostty_terminal_set(terminal, option, ptr::from_ref(&value).cast())
    })
}

impl HeadlessTerminal {
    /// Creates a terminal of `rows` x `cols` cells and applies the headless
    /// settings from `config`.
    ///
    /// # Errors
    ///
    /// Returns a [`GhosttyError`] when libghostty rejects a call, or when the
    /// linked library still has Kitty graphics compiled in.
    pub fn new(config: &HeadlessConfig, rows: u16, cols: u16) -> Result<Self, GhosttyError> {
        let mut graphics = true;
        // SAFETY: the build-info key takes a `bool *`.
        check("build_info", unsafe {
            ffi::ghostty_build_info(
                ffi::BUILD_INFO_KITTY_GRAPHICS,
                ptr::from_mut(&mut graphics).cast(),
            )
        })?;
        if graphics {
            return Err(GhosttyError {
                operation: "build_info(kitty graphics)",
                code: ffi::REJECTED,
                name: "the library was built with Kitty graphics",
            });
        }
        let mut handle: ffi::Terminal = ptr::null_mut();
        // SAFETY: a NULL allocator selects the default; `handle` receives the terminal.
        check("terminal_new", unsafe {
            ffi::ghostty_terminal_new(ptr::null(), &raw mut handle, cols, rows)
        })?;
        let mut terminal = Self {
            handle,
            state: Box::into_raw(Box::default()),
            cell_px: config.cell_px,
            render: Cell::new(ptr::null_mut()),
        };
        terminal.configure(config)?;
        Ok(terminal)
    }

    fn configure(&mut self, config: &HeadlessConfig) -> Result<(), GhosttyError> {
        // SAFETY: `handle` is live; USERDATA stores the pointer, which stays
        // valid because `state` is freed only after the terminal (see `Drop`).
        check("set userdata", unsafe {
            ffi::ghostty_terminal_set(self.handle, ffi::OPT_USERDATA, self.state.cast())
        })?;
        // SAFETY: the option takes a callback of exactly this type.
        check("set clipboard write", unsafe {
            ffi::ghostty_terminal_set(
                self.handle,
                ffi::OPT_CLIPBOARD_WRITE,
                on_clipboard_write as ffi::ClipboardWriteFn as *const c_void,
            )
        })?;
        // SAFETY: the option takes a callback of exactly this type.
        check("set progress report", unsafe {
            ffi::ghostty_terminal_set(
                self.handle,
                ffi::OPT_PROGRESS_REPORT,
                on_progress as ffi::ProgressReportFn as *const c_void,
            )
        })?;
        for (option, value, name) in [
            (
                ffi::OPT_SCROLLBACK_MAX_BYTES,
                config.scrollback_max_bytes,
                "set scrollback bytes",
            ),
            (
                ffi::OPT_APC_MAX_BYTES,
                config.apc_max_bytes,
                "set apc max bytes",
            ),
            (
                ffi::OPT_UNKNOWN_MAX_BYTES,
                config.unknown_max_bytes,
                "set unknown max bytes",
            ),
            (
                ffi::OPT_CONTINUATION_MAX_BYTES,
                config.continuation_max_bytes,
                "set continuation max bytes",
            ),
            (
                ffi::OPT_CLIPBOARD_WRITE_MAX_BYTES,
                config.clipboard_write_max_bytes,
                "set clipboard write max bytes",
            ),
        ] {
            set_size_option(self.handle, option, value, name)?;
        }
        // Positive evidence that Kitty graphics are gone: the option is unsupported.
        let limit = 0_usize;
        // SAFETY: `handle` is live; the option takes a `size_t *`.
        let code = unsafe {
            ffi::ghostty_terminal_set(
                self.handle,
                ffi::OPT_KITTY_IMAGE_STORAGE_LIMIT,
                ptr::from_ref(&limit).cast(),
            )
        };
        if code != ffi::UNSUPPORTED {
            return Err(GhosttyError {
                operation: "set kitty image storage limit (expected UNSUPPORTED)",
                code,
                name: code_name(code),
            });
        }
        Ok(())
    }

    /// Applies the next PTY output chunk.
    pub fn feed(&mut self, bytes: &[u8]) {
        // SAFETY: `handle` is live and `bytes` is a valid slice for the call.
        unsafe { ffi::ghostty_terminal_vt_write(self.handle, bytes.as_ptr(), bytes.len()) };
    }

    /// Resizes the terminal.
    ///
    /// # Errors
    ///
    /// Returns a [`GhosttyError`] when libghostty rejects the size.
    pub fn resize(&mut self, rows: u16, cols: u16) -> Result<(), GhosttyError> {
        // SAFETY: `handle` is live.
        check("terminal_resize", unsafe {
            ffi::ghostty_terminal_resize(self.handle, cols, rows, self.cell_px, self.cell_px)
        })
    }

    fn get<T: Default>(&self, key: c_int, name: &'static str) -> Result<T, GhosttyError> {
        injected_read_fault(name)?;
        let mut out = T::default();
        // SAFETY: `handle` is live; every key used here documents an output
        // of exactly `T` (u16, bool, u8, usize or c_int).
        check(name, unsafe {
            ffi::ghostty_terminal_get(self.handle, key, ptr::from_mut(&mut out).cast())
        })?;
        Ok(out)
    }

    /// Rows and columns.
    ///
    /// # Errors
    ///
    /// Returns a [`GhosttyError`] when a read fails.
    pub fn size(&self) -> Result<(u16, u16), GhosttyError> {
        Ok((
            self.get(ffi::DATA_ROWS, "get rows")?,
            self.get(ffi::DATA_COLS, "get cols")?,
        ))
    }

    /// Cursor row and column, zero based.
    ///
    /// # Errors
    ///
    /// Returns a [`GhosttyError`] when a read fails.
    pub fn cursor(&self) -> Result<(u16, u16), GhosttyError> {
        Ok((
            self.get(ffi::DATA_CURSOR_Y, "get cursor y")?,
            self.get(ffi::DATA_CURSOR_X, "get cursor x")?,
        ))
    }

    /// Whether the cursor has a pending wrap: the next printed character
    /// soft-wraps to the next row.
    ///
    /// # Errors
    ///
    /// Returns a [`GhosttyError`] when the read fails.
    pub fn cursor_pending_wrap(&self) -> Result<bool, GhosttyError> {
        self.get(ffi::DATA_CURSOR_PENDING_WRAP, "get cursor pending wrap")
    }

    /// Whether the cursor is visible.
    ///
    /// # Errors
    ///
    /// Returns a [`GhosttyError`] when the read fails.
    pub fn cursor_visible(&self) -> Result<bool, GhosttyError> {
        self.get(ffi::DATA_CURSOR_VISIBLE, "get cursor visible")
    }

    /// Whether the alternate screen is active.
    ///
    /// # Errors
    ///
    /// Returns a [`GhosttyError`] when the read fails.
    pub fn alternate_screen(&self) -> Result<bool, GhosttyError> {
        let screen: c_int = self.get(ffi::DATA_ACTIVE_SCREEN, "get active screen")?;
        Ok(screen == ffi::SCREEN_ALTERNATE)
    }

    /// The Kitty keyboard flag bits.
    ///
    /// # Errors
    ///
    /// Returns a [`GhosttyError`] when the read fails.
    pub fn kitty_keyboard_flags(&self) -> Result<u8, GhosttyError> {
        self.get(ffi::DATA_KITTY_KEYBOARD_FLAGS, "get kitty keyboard flags")
    }

    /// Rows scrolled off the primary screen.
    ///
    /// # Errors
    ///
    /// Returns a [`GhosttyError`] when the read fails.
    pub fn scrollback_rows(&self) -> Result<usize, GhosttyError> {
        self.get(ffi::DATA_SCROLLBACK_ROWS, "get scrollback rows")
    }

    /// The window title, when one was set.
    ///
    /// # Errors
    ///
    /// Returns a [`GhosttyError`] when the read fails.
    pub fn title(&self) -> Result<Option<String>, GhosttyError> {
        let mut title = ffi::GhosttyString {
            ptr: ptr::null(),
            len: 0,
        };
        // SAFETY: `handle` is live; the key outputs a `GhosttyString`, which
        // borrows terminal memory valid until the next mutation (copied below).
        check("get title", unsafe {
            ffi::ghostty_terminal_get(
                self.handle,
                ffi::DATA_TITLE,
                ptr::from_mut(&mut title).cast(),
            )
        })?;
        if title.len == 0 {
            return Ok(None);
        }
        // SAFETY: `ptr` and `len` describe a live byte range per the header.
        let bytes = unsafe { std::slice::from_raw_parts(title.ptr, title.len) };
        Ok(Some(String::from_utf8_lossy(bytes).into_owned()))
    }

    /// The latest progress report in OSC 9;4 payload form.
    #[must_use]
    pub fn progress(&self) -> Option<&str> {
        // SAFETY: `state` is live until `Drop`, and no callback runs during `&self`.
        unsafe { (*self.state).progress.as_deref() }
    }

    /// How many clipboard writes the program made; each was answered "denied".
    ///
    /// A count, not a list: untrusted PTY output can produce any number of
    /// writes, so the product never records one entry per write.
    #[must_use]
    pub fn clipboard_write_count(&self) -> usize {
        // SAFETY: `state` is live until `Drop`, and no callback runs during `&self`.
        unsafe { (*self.state).clipboard_write_count }
    }

    /// Decoded byte length of the last clipboard write the program made.
    #[must_use]
    pub fn last_clipboard_write_bytes(&self) -> usize {
        // SAFETY: as in `clipboard_write_count`.
        unsafe { (*self.state).last_clipboard_write_bytes }
    }

    fn grid_ref(&self, row: u16, col: u16) -> Result<ffi::GridRef, GhosttyError> {
        injected_read_fault("grid_ref")?;
        let point = ffi::Point {
            tag: ffi::POINT_TAG_ACTIVE,
            value: ffi::PointValue {
                coordinate: ffi::PointCoordinate {
                    x: col,
                    y: u32::from(row),
                },
            },
        };
        let mut grid_ref = ffi::GridRef {
            node: ptr::null_mut(),
            x: 0,
            y: 0,
        };
        // SAFETY: `handle` is live; `grid_ref` receives an untracked reference
        // that the callers use before the next mutating call.
        check("grid_ref", unsafe {
            ffi::ghostty_terminal_grid_ref(self.handle, point, &raw mut grid_ref)
        })?;
        Ok(grid_ref)
    }

    /// Whether `row` of the active screen soft-wraps into the next one.
    ///
    /// # Errors
    ///
    /// Returns a [`GhosttyError`] when libghostty rejects the row.
    pub fn row_wrapped(&self, row: u16) -> Result<bool, GhosttyError> {
        let grid_ref = self.grid_ref(row, 0)?;
        let mut packed: ffi::Packed = 0;
        // SAFETY: `grid_ref` was just obtained and the terminal is unchanged.
        check("grid_ref_row", unsafe {
            ffi::ghostty_grid_ref_row(&raw const grid_ref, &raw mut packed)
        })?;
        let mut wrapped = false;
        // SAFETY: the key outputs a `bool`.
        check("row_get wrap", unsafe {
            ffi::ghostty_row_get(
                packed,
                ffi::ROW_DATA_WRAP,
                ptr::from_mut(&mut wrapped).cast(),
            )
        })?;
        Ok(wrapped)
    }

    /// Reads the cell at `row`, `col` of the active screen.
    ///
    /// # Errors
    ///
    /// Returns a [`GhosttyError`] when libghostty rejects the position or a read.
    pub fn cell(&self, row: u16, col: u16) -> Result<CellInfo, GhosttyError> {
        let grid_ref = self.grid_ref(row, col)?;
        let mut packed: ffi::Packed = 0;
        // SAFETY: `grid_ref` was just obtained and the terminal is unchanged.
        check("grid_ref_cell", unsafe {
            ffi::ghostty_grid_ref_cell(&raw const grid_ref, &raw mut packed)
        })?;
        let mut wide: c_int = 0;
        // SAFETY: the key outputs a `GhosttyCellWide` (an int).
        check("cell_get wide", unsafe {
            ffi::ghostty_cell_get(packed, ffi::CELL_DATA_WIDE, ptr::from_mut(&mut wide).cast())
        })?;
        Ok(CellInfo {
            text: Self::graphemes(&grid_ref)?,
            wide: wide == ffi::CELL_WIDE_WIDE,
            spacer_tail: wide == ffi::CELL_WIDE_SPACER_TAIL,
            hyperlink: Self::hyperlink(&grid_ref)?,
        })
    }

    fn graphemes(grid_ref: &ffi::GridRef) -> Result<String, GhosttyError> {
        let mut codepoints = [0_u32; 32];
        let mut written = 0_usize;
        // SAFETY: `codepoints` holds `len` entries; `grid_ref` is current.
        let mut code = unsafe {
            ffi::ghostty_grid_ref_graphemes(
                grid_ref,
                codepoints.as_mut_ptr(),
                codepoints.len(),
                &raw mut written,
            )
        };
        let mut heap;
        let slice: &[u32] = if code == ffi::OUT_OF_SPACE {
            heap = vec![0_u32; written];
            // SAFETY: `heap` holds `written` entries as the call asked for.
            code = unsafe {
                ffi::ghostty_grid_ref_graphemes(
                    grid_ref,
                    heap.as_mut_ptr(),
                    heap.len(),
                    &raw mut written,
                )
            };
            &heap
        } else {
            &codepoints
        };
        check("grid_ref_graphemes", code)?;
        Ok(slice[..written]
            .iter()
            .map(|cp| char::from_u32(*cp).unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect())
    }

    fn hyperlink(grid_ref: &ffi::GridRef) -> Result<String, GhosttyError> {
        let mut needed = 0_usize;
        // SAFETY: a NULL buffer of length 0 asks only for the size.
        let code = unsafe {
            ffi::ghostty_grid_ref_hyperlink_uri(grid_ref, ptr::null_mut(), 0, &raw mut needed)
        };
        if code == ffi::SUCCESS {
            return Ok(String::new());
        }
        if code != ffi::OUT_OF_SPACE {
            return Err(GhosttyError {
                operation: "grid_ref_hyperlink_uri",
                code,
                name: code_name(code),
            });
        }
        let mut buf = vec![0_u8; needed];
        // SAFETY: `buf` holds `needed` bytes as the call asked for.
        check("grid_ref_hyperlink_uri", unsafe {
            ffi::ghostty_grid_ref_hyperlink_uri(
                grid_ref,
                buf.as_mut_ptr(),
                buf.len(),
                &raw mut needed,
            )
        })?;
        Ok(String::from_utf8_lossy(&buf[..needed]).into_owned())
    }

    /// The visible text of the active screen, without styling: the view
    /// `pohunek-terminal`'s snapshot reports as `visible_text` (and therefore
    /// what `session.screen` returns), built cell by cell.
    ///
    /// Only the active screen rows are read — the library's scrollback is
    /// never included, so a long history cannot grow the text past the screen
    /// (issue #2538 M2). The layout mirrors what the vt100 backend's
    /// `Screen::contents()` reports (the `Grid::write_contents` algorithm), so
    /// the two backends agree: a cell with text emits its graphemes, the gap
    /// before it is filled with spaces up to its column, a wide cell advances
    /// two columns and its spacer emits nothing, a soft-wrapped row joins the
    /// previous one instead of breaking the line, and trailing line breaks
    /// are removed.
    ///
    /// The cells come from the library's render state, the frame view of the
    /// grid, rather than from one grid reference per cell: a grid reference
    /// resolves a screen position in the page list on every read, so a
    /// repaint of a 50x200 screen cost 429 µs on the `repaint_subscriber`
    /// benchmark of issue #2247, and 411 µs of it was this function (issue
    /// #2751). The render state hands out one borrowed view of a row's raw
    /// cells ([`ffi::CellsView`]), and one `cell_get` per cell reads what the
    /// text needs; a cell that holds a grapheme cluster is the only one that
    /// still goes through a grid reference, because the cluster's codepoints
    /// live outside the raw cell.
    ///
    /// For the history view — the same text plus the scrollback rows the
    /// library retained — use [`HeadlessTerminal::format_plain`].
    ///
    /// # Errors
    ///
    /// Returns a [`GhosttyError`] when the render state or a cell read fails.
    pub fn visible_text(&self) -> Result<String, GhosttyError> {
        let state = self.render_state()?;
        injected_read_fault("render_state_update")?;
        // SAFETY: both handles are live; the update refreshes the state from
        // the terminal and does not touch `self.render`.
        check("render_state_update", unsafe {
            ffi::ghostty_render_state_update(state, self.handle)
        })?;
        let mut iterator = RowIterator::new()?;
        iterator.populate(state)?;
        let mut text = String::new();
        let mut wrapping = false;
        let mut row: u16 = 0;
        while iterator.next() {
            injected_read_fault("render_state_row")?;
            let cells = iterator.cells()?;
            let wrapped = iterator.wrapped()?;
            let mut prev_was_wide = false;
            let mut prev_col: u16 = 0;
            for (index, cell) in cells.iter().enumerate() {
                // A terminal row is at most `u16::MAX` cells wide, so the
                // conversion cannot fail for a row the library reports.
                let Ok(col) = u16::try_from(index) else {
                    break;
                };
                injected_read_fault("cell_get")?;
                let mut codepoint: u32 = 0;
                // SAFETY: `cell` is one value of the current row's view, and
                // the key documents a `uint32_t` output.
                check("cell_get codepoint", unsafe {
                    ffi::ghostty_cell_get(
                        *cell,
                        ffi::CELL_DATA_CODEPOINT,
                        ptr::from_mut(&mut codepoint).cast(),
                    )
                })?;
                let mut wide: c_int = 0;
                // SAFETY: as above; the key documents a `GhosttyCellWide`
                // output, which is an `int`.
                check("cell_get wide", unsafe {
                    ffi::ghostty_cell_get(
                        *cell,
                        ffi::CELL_DATA_WIDE,
                        ptr::from_mut(&mut wide).cast(),
                    )
                })?;
                if prev_was_wide {
                    // The spacer half of a wide cell emits nothing.
                    prev_was_wide = false;
                    continue;
                }
                prev_was_wide = wide == ffi::CELL_WIDE_WIDE;
                if codepoint == 0 {
                    continue;
                }
                let mut content_tag: c_int = ffi::CELL_CONTENT_CODEPOINT;
                // SAFETY: as above; the key documents a
                // `GhosttyCellContentTag` output, which is an `int`.
                check("cell_get content tag", unsafe {
                    ffi::ghostty_cell_get(
                        *cell,
                        ffi::CELL_DATA_CONTENT_TAG,
                        ptr::from_mut(&mut content_tag).cast(),
                    )
                })?;
                for _ in 0..(col - prev_col) {
                    text.push(' ');
                }
                prev_col = col;
                if content_tag == ffi::CELL_CONTENT_CODEPOINT {
                    text.push(char::from_u32(codepoint).unwrap_or(char::REPLACEMENT_CHARACTER));
                } else {
                    // A grapheme cluster: its extra codepoints are not in the
                    // raw cell, so read the whole cluster through its grid
                    // reference, like every cell was read before issue #2751.
                    let grid_ref = self.grid_ref(row, col)?;
                    text.push_str(&Self::graphemes(&grid_ref)?);
                }
                prev_col += if wide == ffi::CELL_WIDE_WIDE { 2 } else { 1 };
            }
            // An empty row that continues the previous soft-wrapped line still
            // breaks the text line, as in the vt100 grid.
            if prev_col == 0 && wrapping {
                text.push('\n');
            }
            if !wrapped {
                text.push('\n');
            }
            wrapping = wrapped;
            row = row.saturating_add(1);
        }
        while text.ends_with('\n') {
            text.pop();
        }
        Ok(text)
    }

    /// The cached render state of [`HeadlessTerminal::visible_text`].
    ///
    /// Creating a render state allocates the whole frame view, which measured
    /// 43 µs on a 50x200 screen; every later update after output costs about
    /// 1.4 µs. One state per terminal therefore keeps the per-snapshot cost on
    /// the update path (issue #2751).
    fn render_state(&self) -> Result<ffi::RenderState, GhosttyError> {
        let cached = self.render.get();
        if !cached.is_null() {
            return Ok(cached);
        }
        let mut state: ffi::RenderState = ptr::null_mut();
        // SAFETY: a NULL allocator selects the default allocator; the call
        // writes one live handle, freed in `Drop`.
        check("render_state_new", unsafe {
            ffi::ghostty_render_state_new(ptr::null(), &raw mut state)
        })?;
        self.render.set(state);
        Ok(state)
    }

    /// The full text, without styling: the history view.
    ///
    /// UNWRAP joins soft-wrapped rows into one logical line and TRIM drops the
    /// trailing spaces of each line, which is what the vt100 backend reports as
    /// its visible text. History rows the library retained are included, so
    /// this view is unbounded by the screen and must not back a bounded
    /// snapshot; the active-rows view is [`HeadlessTerminal::visible_text`].
    ///
    /// # Errors
    ///
    /// Returns a [`GhosttyError`] when formatting fails.
    pub fn format_plain(&self) -> Result<Vec<u8>, GhosttyError> {
        self.format(ffi::FORMATTER_FORMAT_PLAIN, 0, Some((true, true)), false)
    }

    /// A byte stream that recreates the screen, with the `extras` state the
    /// caller names (cursor, modes, styles, hyperlinks, keyboard, ...).
    ///
    /// The attach repaint passes [`FORMATTER_EXTRAS_ATTACH`](crate::FORMATTER_EXTRAS_ATTACH)
    /// so it never rewrites the user's palette;
    /// [`FORMATTER_EXTRAS_ALL`](crate::FORMATTER_EXTRAS_ALL) keeps every
    /// extra for callers that want the full state.
    ///
    /// # Errors
    ///
    /// Returns a [`GhosttyError`] when formatting fails.
    pub fn format_vt(
        &self,
        unwrap: bool,
        trim: bool,
        extras: u32,
    ) -> Result<Vec<u8>, GhosttyError> {
        self.format(
            ffi::FORMATTER_FORMAT_VT,
            extras,
            Some((unwrap, trim)),
            false,
        )
    }

    /// Like [`HeadlessTerminal::format_vt`], limited to the active screen
    /// rows: the history rows the library retained are not emitted, so the
    /// output is bounded by the screen size and not by the scrollback.
    ///
    /// # Errors
    ///
    /// Returns a [`GhosttyError`] when the size, a grid reference or the
    /// formatting fails.
    pub fn format_vt_active(
        &self,
        unwrap: bool,
        trim: bool,
        extras: u32,
    ) -> Result<Vec<u8>, GhosttyError> {
        self.format(ffi::FORMATTER_FORMAT_VT, extras, Some((unwrap, trim)), true)
    }

    fn format(
        &self,
        format: c_int,
        extras: u32,
        line_options: Option<(bool, bool)>,
        active_only: bool,
    ) -> Result<Vec<u8>, GhosttyError> {
        let mut formatter: ffi::Formatter = ptr::null_mut();
        // SAFETY: `handle` is live; a NULL allocator selects the default.
        check("formatter_new", unsafe {
            ffi::ghostty_formatter_terminal_new(ptr::null(), &raw mut formatter, self.handle)
        })?;
        let result = (|| {
            // SAFETY: `formatter` is live; EMIT takes the format enum, EXTRAS a `uint32_t`.
            check("formatter_set emit", unsafe {
                ffi::ghostty_formatter_set(
                    formatter,
                    ffi::FORMATTER_OPT_EMIT,
                    ptr::from_ref(&format).cast(),
                )
            })?;
            // SAFETY: as above.
            check("formatter_set extras", unsafe {
                ffi::ghostty_formatter_set(
                    formatter,
                    ffi::FORMATTER_OPT_EXTRAS,
                    ptr::from_ref(&extras).cast(),
                )
            })?;
            if active_only {
                let (rows, cols) = self.size()?;
                // The formatter copies the selection, so the local value need
                // not outlive the call; it is valid because the terminal is
                // unchanged until the format below returns.
                let selection = ffi::Selection {
                    start: self.grid_ref(0, 0)?,
                    end: self.grid_ref(rows.saturating_sub(1), cols.saturating_sub(1))?,
                    rectangle: false,
                };
                // SAFETY: SELECTION takes a `GhosttySelection` built from live refs.
                check("formatter_set selection", unsafe {
                    ffi::ghostty_formatter_set(
                        formatter,
                        ffi::FORMATTER_OPT_SELECTION,
                        ptr::from_ref(&selection).cast(),
                    )
                })?;
            }
            if let Some((unwrap, trim)) = line_options {
                for (option, value, operation) in [
                    (ffi::FORMATTER_OPT_UNWRAP, unwrap, "formatter_set unwrap"),
                    (ffi::FORMATTER_OPT_TRIM, trim, "formatter_set trim"),
                ] {
                    // SAFETY: UNWRAP and TRIM take a `bool`.
                    check(operation, unsafe {
                        ffi::ghostty_formatter_set(formatter, option, ptr::from_ref(&value).cast())
                    })?;
                }
            }
            let mut out: *mut u8 = ptr::null_mut();
            let mut len = 0_usize;
            // SAFETY: the buffer is allocated by libghostty with the default allocator.
            check("formatter_format_alloc", unsafe {
                ffi::ghostty_formatter_format_alloc(
                    formatter,
                    ptr::null(),
                    &raw mut out,
                    &raw mut len,
                )
            })?;
            let bytes = if out.is_null() {
                Vec::new()
            } else {
                // SAFETY: `out` holds `len` bytes until freed below.
                unsafe { std::slice::from_raw_parts(out, len) }.to_vec()
            };
            // SAFETY: `out` came from `format_alloc` with the default allocator and length `len`.
            unsafe { ffi::ghostty_free(ptr::null(), out, len) };
            Ok(bytes)
        })();
        // SAFETY: `formatter` is live and not used afterwards.
        unsafe { ffi::ghostty_formatter_free(formatter) };
        result
    }
}

impl Drop for HeadlessTerminal {
    fn drop(&mut self) {
        // SAFETY: `handle` is live and owned. `state` came from `Box::into_raw`
        // and is freed only after the terminal, so no callback can run on a
        // freed state.
        unsafe {
            let render = self.render.get();
            if !render.is_null() {
                ffi::ghostty_render_state_free(render);
            }
            ffi::ghostty_terminal_free(self.handle);
            drop(Box::from_raw(self.state));
        }
    }
}

/// The library version string reported at run time.
#[must_use]
pub fn version() -> String {
    // SAFETY: `ghostty_version` returns a static NUL-terminated string.
    unsafe { CStr::from_ptr(ffi::ghostty_version()) }
        .to_string_lossy()
        .into_owned()
}
