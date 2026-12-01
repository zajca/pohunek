//! Scan retained PTY output for sequences whose replay would answer a terminal
//! query or fire a side effect from stale bytes.
//!
//! A framed resume replays the ring range the client missed. When that range
//! holds one of the listed query shapes (sequences that ask the terminal to
//! answer — the device-attribute, device-status and cursor-position reports,
//! the mode and keyboard-protocol queries, the XTWINOPS report queries, the
//! color and palette queries, XTVERSION, DECRQSS, the OSC 7501 probe) or a
//! side-effect sequence (`OSC 52` clipboard set, `OSC 9`/`OSC 777`
//! notifications), replaying it would make the program answer from a stale point or the terminal act on
//! stale state, so the attach falls back to a full snapshot instead. The scan
//! runs over one contiguous ring range, so a sequence split across two PTY
//! reads is still seen whole.
//!
//! The scan starts one sequence earlier than the resume point: the client kept
//! its terminal across the reconnect, so a query whose head it received before
//! the disconnect completes from replayed tail bytes and answers a second time.
//! The backward look for that head reaches back to the ring start, so a
//! straddling head of any length is found; when the retained bytes before the
//! resume point hold no escape byte and the ring start is not the stream
//! origin, the head may have been evicted and the attach falls back to a
//! snapshot.
//! A sequence truncated at the end of the scanned range is not flagged: its
//! tail arrives as live output, so replaying the head is byte-identical to live
//! delivery and cannot produce a stale reply. The side-effect OSCs are the
//! deliberate exception: they are flagged as soon as their payload starts,
//! open-ended or not, because replaying a clipboard set or a notification
//! from stale bytes is the side effect the scan exists for.
//!
//! The scan dispatches on the 7-bit `ESC` forms only, matching the worker's
//! own query and probe detection, which answers the `ESC` forms too. The
//! 8-bit C1 introducers (`CSI` 0x9b, `DCS` 0x90, `OSC` 0x9d) are UTF-8
//! continuation bytes on the UTF-8 PTYs the product runs: neither the
//! worker's responder nor a UTF-8 client terminal answers them, so flagging
//! them would misparse multi-byte text into phantom queries.

/// The retained ring bytes as at most two contiguous slices.
///
/// `VecDeque::as_slices` never yields more than two slices, so a scan over the
/// deque needs no copy: `head` and `tail` are read in place under the lock.
#[derive(Clone, Copy)]
pub(crate) struct RingBytes<'a> {
    head: &'a [u8],
    tail: &'a [u8],
}

impl<'a> RingBytes<'a> {
    /// Builds the view over two contiguous slices.
    #[must_use]
    pub(crate) fn new(head: &'a [u8], tail: &'a [u8]) -> Self {
        Self { head, tail }
    }

    /// Builds the view over one contiguous slice.
    #[cfg(test)]
    #[must_use]
    fn whole(bytes: &'a [u8]) -> Self {
        Self::new(bytes, &[])
    }

    /// The length of the view.
    #[must_use]
    fn len(&self) -> usize {
        self.head.len() + self.tail.len()
    }

    /// The byte at `index`, or `None` past the view.
    #[must_use]
    fn get(&self, index: usize) -> Option<u8> {
        if index < self.head.len() {
            Some(self.head[index])
        } else {
            self.tail.get(index - self.head.len()).copied()
        }
    }

    /// The index of the last `ESC` byte before `end`, searching back to the
    /// view start.
    ///
    /// The search reads the two slices in place: one linear pass over at most
    /// `end` bytes, with no allocation.
    #[must_use]
    fn last_escape_before(&self, end: usize) -> Option<usize> {
        let in_tail = end.saturating_sub(self.head.len()).min(self.tail.len());
        if let Some(index) = self.tail[..in_tail].iter().rposition(|&byte| byte == 0x1b) {
            return Some(self.head.len() + index);
        }
        let in_head = end.min(self.head.len());
        self.head[..in_head].iter().rposition(|&byte| byte == 0x1b)
    }

    /// The view from `from` to its end.
    #[must_use]
    pub(crate) fn tail_from(&self, from: usize) -> Self {
        if from >= self.head.len() {
            Self::new(&self.tail[from - self.head.len()..], &[])
        } else {
            Self::new(&self.head[from..], self.tail)
        }
    }
}

/// Where the side-effect scan of a replay range starts.
pub(crate) enum ReplayScanOrigin {
    /// Scan the retained bytes from this index, at or before the resume
    /// boundary.
    From(usize),
    /// The boundary cannot be proven clean of a sequence head the ring
    /// evicted: the replay falls back to a snapshot.
    Undecidable,
}

/// Decides where the side-effect scan starts for a resume boundary.
///
/// `bytes` holds the retained ring from its start and `boundary` is the resume
/// offset's index in it. `reaches_origin` says the retained bytes reach the
/// stream origin, so a backward scan over all of them that finds no escape
/// byte proves the boundary clean: nothing precedes the stream.
///
/// The boundary is clean when the last escape byte before it opens a sequence
/// that completes at or before the boundary (or when there is no escape byte
/// in reach at all). It straddles a sequence when that sequence is still open
/// at the boundary — then the scan starts at its head, so the complete
/// sequence is classified. An open sequence cannot span a later escape byte:
/// an ESC aborts a CSI and terminates a string sequence (OSC, DCS, SOS, PM,
/// APC) as its `ST`, so one backward look decides the boundary.
#[must_use]
pub(crate) fn replay_scan_origin(
    bytes: &RingBytes<'_>,
    boundary: usize,
    reaches_origin: bool,
) -> ReplayScanOrigin {
    let Some(escape) = bytes.last_escape_before(boundary) else {
        // No escape byte in the retained bytes before the boundary. When they
        // reach the stream origin nothing precedes them, so the boundary is
        // clean. Otherwise a sequence head the ring evicted could still be
        // open at the boundary (the client holds it), so the replay is not
        // decidable from the retained bytes.
        return if reaches_origin {
            ReplayScanOrigin::From(boundary)
        } else {
            ReplayScanOrigin::Undecidable
        };
    };
    // A sequence still open at the view end spans the boundary too: the
    // boundary lies before the view's end and nothing completed before it.
    let straddles = match sequence_end(bytes, escape) {
        None => true,
        Some(end) => end > boundary,
    };
    if straddles {
        ReplayScanOrigin::From(escape)
    } else {
        ReplayScanOrigin::From(boundary)
    }
}

/// Whether the retained bytes from `from` hold a terminal-query or
/// side-effect sequence.
///
/// The scan flags the query shapes listed below, each matched structurally
/// (any parameters, any payload) rather than as a literal byte string.
/// Answerable shapes outside this list (DECID `ESC Z`, DECRQTSR, DECRQPSR,
/// XTQMODKEYS, XTSMGRAPHICS reads, DECRQCRA, a kitty graphics `a=q` APC)
/// replay:
///
/// - an OSC whose payload ends `?` — the color and palette queries (`OSC
///   4;…;?`, `OSC 10;?`, `OSC 11;?`, `OSC 12;?`) and the `OSC 7501;?`
///   program-status probe. A payload that merely contains `?` (a query string
///   of an `OSC 8` hyperlink URL) is not a terminal query.
/// - an `OSC 52;…`, `OSC 9;…` or `OSC 777;…` with a payload — clipboard set
///   and notifications, the side-effect set. These are flagged as soon as
///   the payload starts, even while it is still open at the end of `bytes`:
///   replaying a clipboard set or a notification from stale bytes is the
///   side effect the scan exists for, and an open payload's tail is the
///   program's own continuation.
/// - a CSI with final byte `c` — device attributes, any parameter form
///   (primary, secondary, tertiary, DEC private).
/// - a CSI with final byte `n` — the device-status/cursor-position report
///   family in any form (`CSI 5 n`, `CSI 6 n`, DEC `CSI ? 6 n`). Replies that
///   a program echoes into its output are pathological and flagged too.
/// - a CSI with final byte `p` and a `$` byte in its parameter area —
///   DECRQM (`CSI ? Ps $ p`, `CSI Ps $ p`).
/// - a CSI whose parameters start `?` and whose final byte is `u` — the kitty
///   keyboard-protocol query (`CSI ? u`); the push and pop forms
///   (`CSI > n u`, `CSI < n u`) replay normally.
/// - a CSI whose parameters start `>` or `?` and whose final byte is `q` —
///   XTVERSION (`CSI > q`) and the DEC private `?q` query.
/// - a CSI with final byte `t` and a leading parameter of 11, 13, 14, 15,
///   16, 18, 19, 20 or 21 — the XTWINOPS report queries (window state,
///   window position, text-area and screen size in pixels, cell size,
///   text-area and screen size in characters, icon and title label). The
///   mutating subcommands (title stack `22`/`23`, resize) replay normally.
/// - a DCS whose final byte is `q` — DECRQSS (`DCS $ q … ST`) and XTGETTCAP
///   (`DCS + q … ST`).
///
/// A sequence truncated at the end of `bytes` is not flagged: its tail
/// arrives as live output, so replaying the head is byte-identical to live
/// delivery and cannot produce a stale reply. The side-effect OSCs are the
/// deliberate exception (they flag as soon as their payload starts).
#[must_use]
pub(crate) fn contains_terminal_side_effects(bytes: &RingBytes<'_>) -> bool {
    let mut index = 0;
    while index < bytes.len() {
        if bytes.get(index) != Some(0x1b) {
            index += 1;
            continue;
        }
        let Some(second) = bytes.get(index + 1) else {
            return false;
        };
        match second {
            b'[' => {
                if let Some(final_byte) = csi_final(bytes, index + 2) {
                    if csi_is_query(bytes, &final_byte) {
                        return true;
                    }
                    index = final_byte.end;
                } else {
                    index += 2;
                }
            }
            b']' => {
                if let Some(osc) = osc_label(bytes, index + 2) {
                    if osc_is_flagged(bytes, &osc) {
                        return true;
                    }
                    index = osc.label_end;
                } else {
                    index += 2;
                }
            }
            b'P' => {
                if let Some(end) = dcs_end(bytes, index + 2) {
                    if dcs_is_query(bytes, index + 2) {
                        return true;
                    }
                    index = end;
                } else {
                    index += 2;
                }
            }
            _ => index += 2,
        }
    }
    false
}

/// Whether a complete CSI is query-shaped.
fn csi_is_query(bytes: &RingBytes<'_>, final_byte: &CsiFinal) -> bool {
    let params = RingParams {
        bytes,
        start: final_byte.params_start,
        end: final_byte.params_end,
    };
    match final_byte.byte {
        // Device attributes (any parameter form) and the
        // device-status/cursor-position report family.
        b'c' | b'n' => true,
        // DECRQM: a `$` byte in the parameter area.
        b'p' => params.contains(b'$'),
        // Kitty keyboard-protocol query (`CSI ? u`).
        b'u' => params.starts_with(b'?'),
        // XTVERSION (`CSI > q`) and the DEC private `?q` query.
        b'q' => params.starts_with(b'>') || params.starts_with(b'?'),
        // The XTWINOPS report queries; the mutating subcommands replay.
        b't' => params.leading_number_in(&[11, 13, 14, 15, 16, 18, 19, 20, 21]),
        _ => false,
    }
}

/// Whether a complete OSC is flagged: a payload ending `?` (query) or a
/// side-effect OSC with a payload.
fn osc_is_flagged(bytes: &RingBytes<'_>, osc: &Osc) -> bool {
    match osc.number {
        // The side-effect OSCs all carry a `;` payload; a label truncated
        // before it is not a complete sequence, so its tail arriving live
        // cannot fire a stale action.
        9 | 52 | 777 => bytes.get(osc.label_end) == Some(b';'),
        _ => osc_ends_query(bytes, osc.label_end),
    }
}

/// Whether the OSC payload starting at `from` ends `?` before its terminator.
fn osc_ends_query(bytes: &RingBytes<'_>, from: usize) -> bool {
    let Some((question, _)) = osc_payload_end(bytes, from) else {
        return false;
    };
    question
}

/// Walks the OSC payload from `from` to its terminator.
///
/// Returns `None` while no terminator is reached: `Some((payload ends ?…,
/// index past the terminator))` otherwise. A `;` right after the label is
/// part of the payload.
fn osc_payload_end(bytes: &RingBytes<'_>, from: usize) -> Option<(bool, usize)> {
    let mut index = from;
    let mut last_question = false;
    while let Some(byte) = bytes.get(index) {
        match byte {
            // BEL terminates the OSC.
            0x07 => return Some((last_question, index + 1)),
            // ESC starts the ST terminator.
            0x1b => {
                return if bytes.get(index + 1) == Some(b'\\') {
                    Some((last_question, index + 2))
                } else {
                    // A bare ESC before the terminator aborts the string.
                    Some((last_question, index))
                };
            }
            b'?' => {
                last_question = true;
                index += 1;
            }
            _ => {
                last_question = false;
                index += 1;
            }
        }
    }
    None
}

/// Whether the DCS starting at `from` asks the terminal for a report.
///
/// A DCS whose final byte is `q` requests a response — DECRQSS (`DCS $ q`)
/// and XTGETTCAP (`DCS + q`); the tmux passthrough (`DCS tmux;…`) ends in a
/// different final byte and replays normally.
fn dcs_is_query(bytes: &RingBytes<'_>, from: usize) -> bool {
    let mut index = from;
    while index < bytes.len() && (0x20..=0x3f).contains(&bytes.get(index).unwrap_or(0)) {
        index += 1;
    }
    bytes.get(index) == Some(b'q')
}

/// One parsed CSI: the parameter bytes and the final byte.
struct CsiFinal {
    /// Index of the first parameter byte.
    params_start: usize,
    /// Index of the final byte (just past the parameters).
    params_end: usize,
    /// The final byte.
    byte: u8,
    /// Index just past the final byte.
    end: usize,
}

/// The parameter area of a parsed CSI.
struct RingParams<'a, 'b> {
    bytes: &'b RingBytes<'a>,
    start: usize,
    end: usize,
}

impl RingParams<'_, '_> {
    /// Whether any parameter byte equals `byte`.
    fn contains(&self, byte: u8) -> bool {
        (self.start..self.end).any(|index| self.bytes.get(index) == Some(byte))
    }

    /// Whether the parameter area starts with `byte`.
    fn starts_with(&self, byte: u8) -> bool {
        self.start < self.end && self.bytes.get(self.start) == Some(byte)
    }

    /// Whether the leading decimal number of the parameter area is one of
    /// `numbers`.
    fn leading_number_in(&self, numbers: &[u64]) -> bool {
        let mut number: u64 = 0;
        let mut digits = 0;
        for index in self.start..self.end {
            let Some(byte) = self.bytes.get(index) else {
                break;
            };
            if !byte.is_ascii_digit() {
                break;
            }
            number = number
                .saturating_mul(10)
                .saturating_add(u64::from(byte - b'0'));
            digits += 1;
        }
        digits > 0 && numbers.contains(&number)
    }
}

/// Parses the CSI that starts at `from` (just after `ESC [`).
///
/// Returns `None` when the sequence is truncated before its final byte.
fn csi_final(bytes: &RingBytes<'_>, from: usize) -> Option<CsiFinal> {
    let mut index = from;
    // Parameter bytes 0x30..=0x3f and intermediate bytes 0x20..=0x2f both
    // precede the final byte; scanning the union finds the final either way.
    while index < bytes.len() && (0x20..=0x3f).contains(&bytes.get(index)?) {
        index += 1;
    }
    let byte = bytes.get(index)?;
    (0x40..=0x7e).contains(&byte).then(|| CsiFinal {
        params_start: from,
        params_end: index,
        byte,
        end: index + 1,
    })
}

/// Where the CSI starting at `from` ends, for the boundary decision.
///
/// `Some(end)` when the sequence completes or aborts at `end`: a final byte
/// completes it; a byte outside the parameter and final ranges aborts it. A
/// run that reaches the end of the view without a final byte leaves the
/// sequence open (`None`).
fn csi_end(bytes: &RingBytes<'_>, from: usize) -> Option<usize> {
    let mut index = from;
    while index < bytes.len() {
        let byte = bytes.get(index)?;
        if (0x20..=0x3f).contains(&byte) {
            index += 1;
            continue;
        }
        // A final byte completes the sequence; anything else aborts it.
        return Some(index + usize::from((0x40..=0x7e).contains(&byte)));
    }
    None
}

/// Where the DCS starting at `from` ends, for the boundary decision.
///
/// `Some(end)` when the sequence completes at `end`: an `ESC \` terminator
/// completes it, a bare ESC aborts it. Reaching the end of the view without a
/// terminator leaves the sequence open (`None`).
fn dcs_end(bytes: &RingBytes<'_>, from: usize) -> Option<usize> {
    let mut index = from;
    while let Some(byte) = bytes.get(index) {
        if byte == 0x1b {
            return if bytes.get(index + 1) == Some(b'\\') {
                Some(index + 2)
            } else {
                Some(index)
            };
        }
        index += 1;
    }
    None
}

/// Where the escape sequence starting at `escape` ends, for the boundary
/// decision.
///
/// The two-byte escapes and the string sequences that never carry a query
/// (`ESC X`, `ESC ^`, `ESC _`) are treated as complete at the second byte:
/// their payload bytes reach no client-terminal query, so treating the
/// boundary after them can over-trigger the scan, never under-trigger it.
fn sequence_end(bytes: &RingBytes<'_>, escape: usize) -> Option<usize> {
    match bytes.get(escape + 1)? {
        b'[' => csi_end(bytes, escape + 2),
        b']' => osc_payload_end(bytes, escape + 2).map(|(_, end)| end),
        b'P' => dcs_end(bytes, escape + 2),
        _ => Some(escape + 2),
    }
}

/// One parsed OSC label: its numeric code and where the label ends.
struct Osc {
    number: u64,
    /// Index just past the digits (at the `;` or the terminator).
    label_end: usize,
}

/// Parses the OSC label that starts at `from` (just after `ESC ]`).
///
/// Returns `None` when no digit follows, so `ESC ]` begins no OSC label here.
fn osc_label(bytes: &RingBytes<'_>, from: usize) -> Option<Osc> {
    let mut index = from;
    let mut number: u64 = 0;
    let mut digits = 0;
    while let Some(byte) = bytes.get(index) {
        if !byte.is_ascii_digit() {
            break;
        }
        number = number
            .saturating_mul(10)
            .saturating_add(u64::from(byte - b'0'));
        digits += 1;
        index += 1;
    }
    if digits == 0 {
        return None;
    }
    Some(Osc {
        number,
        label_end: index,
    })
}

#[cfg(test)]
mod tests {
    use super::{contains_terminal_side_effects, RingBytes};

    fn side_effects(bytes: &[u8]) -> bool {
        contains_terminal_side_effects(&RingBytes::whole(bytes))
    }

    #[test]
    fn plain_output_has_no_side_effects() {
        assert!(!side_effects(b"hello \x1b[31mworld\x1b[0m\r\n"));
        assert!(!side_effects(b""));
        assert!(!side_effects(b"\x1b]0;title\x07"));
        assert!(!side_effects(b"\x1b]11;rgb:0000/0000/0000\x1b\\"));
        // A payload that merely contains `?` is not a query: an OSC 8
        // hyperlink URL keeps its query string.
        assert!(!side_effects(b"\x1b]8;;https://x.example/?q=1\x07"));
        // The mutating forms replay normally: the kitty keyboard push and
        // pop, the title stack, a soft reset, a cursor style and a DCS that
        // is not DECRQSS.
        assert!(!side_effects(b"\x1b[>1u"));
        assert!(!side_effects(b"\x1b[<u"));
        assert!(!side_effects(b"\x1b[22;0t"));
        assert!(!side_effects(b"\x1b[23;0t"));
        assert!(!side_effects(b"\x1b[!p"));
        assert!(!side_effects(b"\x1b[2 q"));
        assert!(!side_effects(b"\x1bPtmux;mode\x1b\\"));
    }

    #[test]
    fn device_queries_are_flagged() {
        assert!(side_effects(b"\x1b[6n"));
        assert!(side_effects(b"\x1b[5n"));
        assert!(side_effects(b"\x1b[0c"));
        assert!(side_effects(b"\x1b[>c"));
        assert!(side_effects(b"\x1b[?c"));
        assert!(side_effects(b"before \x1b[6n after"));
        // The report family is flagged in every form, the DEC private one
        // included; a report a program echoes into its output is flagged
        // conservatively too.
        assert!(side_effects(b"\x1b[?6n"));
        assert!(side_effects(b"\x1b[0n"));
        assert!(side_effects(b"\x1b[3n"));
        // DECRQM, the kitty keyboard query, XTVERSION with its DEC private
        // form, the XTWINOPS report queries and DECRQSS.
        assert!(side_effects(b"\x1b[?2004$p"));
        assert!(side_effects(b"\x1b[?1$p"));
        assert!(side_effects(b"\x1b[?u"));
        assert!(side_effects(b"\x1b[>q"));
        assert!(side_effects(b"\x1b[?q"));
        assert!(side_effects(b"\x1b[14t"));
        assert!(side_effects(b"\x1b[18t"));
        assert!(side_effects(b"\x1b[16t"));
        assert!(side_effects(b"\x1b[11t"));
        assert!(side_effects(b"\x1b[13t"));
        assert!(side_effects(b"\x1b[15t"));
        assert!(side_effects(b"\x1b[19t"));
        assert!(side_effects(b"\x1b[20t"));
        assert!(side_effects(b"\x1b[21t"));
        assert!(side_effects(b"\x1bP$qm\x1b\\"));
        assert!(side_effects(b"\x1bP+q(dec)\x1b\\"));
    }

    #[test]
    fn clipboard_and_notification_sequences_are_flagged() {
        assert!(side_effects(b"\x1b]52;c;Zm9v\x07"));
        assert!(side_effects(b"\x1b]52;c;Zm9v\x1b\\"));
        assert!(side_effects(b"\x1b]9;message\x07"));
        assert!(side_effects(b"\x1b]777;notify\x1b\\"));
        // Every OSC whose payload ends `?` is query-shaped: the color and
        // palette queries and the 7501 program-status probe.
        assert!(side_effects(b"\x1b]10;?\x07"));
        assert!(side_effects(b"\x1b]11;?\x07"));
        assert!(side_effects(b"\x1b]11;?\x1b\\"));
        assert!(side_effects(b"\x1b]4;255;?\x07"));
        assert!(side_effects(b"\x1b]12;?\x1b\\"));
        assert!(side_effects(b"\x1b]7501;?\x1b\\"));
    }

    #[test]
    fn a_sequence_split_across_reads_is_seen_whole() {
        let whole = b"\x1b[6n";
        let (head, tail) = whole.split_at(3);
        let split = RingBytes::new(head, tail);
        assert!(contains_terminal_side_effects(&split));
    }

    #[test]
    fn a_truncated_tail_is_not_flagged() {
        assert!(!side_effects(b"\x1b["));
        assert!(!side_effects(b"\x1b[6"));
        assert!(!side_effects(b"\x1b[?"));
        assert!(!side_effects(b"\x1b]52"));
        assert!(!side_effects(b"\x1b]10;?"));
        assert!(!side_effects(b"\x1b]10"));
        assert!(!side_effects(b"\x1bP$q"));
        assert!(!side_effects(b"\x1b"));
    }
}
