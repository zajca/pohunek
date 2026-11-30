//! Scan retained PTY output for sequences whose replay would answer a terminal
//! query or fire a side effect from stale bytes.
//!
//! A framed resume replays the ring range the client missed. When that range
//! holds a device query (`CSI 5 n`, `CSI 6 n`, `CSI c`, `OSC 11;?`) or a
//! side-effect sequence (`OSC 52` clipboard set, `OSC 9`/`OSC 777`
//! notifications), replaying it would make the program answer from a stale
//! point or the terminal act on stale state, so the attach falls back to a full
//! snapshot instead. The scan runs over one contiguous ring range, so a
//! sequence split across two PTY reads is still seen whole.
//!
//! The query set is the one the terminal tracker answers (`Query::Status`,
//! `Query::Cursor`, `Query::Attributes` in `crates/terminal/src/snapshot.rs`):
//! a query the worker answers while detached must not be answered a second
//! time by the client's terminal from replayed bytes.
///
/// Whether `bytes` hold a terminal-query or side-effect sequence.
///
/// Recognized: `CSI ... c` (primary device attributes, any parameters),
/// `CSI 5 n` (device status report) and `CSI 6 n` (cursor position report),
/// `OSC 11;? ...` (background color query), and `OSC 52;...`, `OSC 9;...`,
/// `OSC 777;...` (clipboard set, OSC 9 and OSC 777 notifications). A sequence
/// truncated at the end of `bytes` is not flagged: its tail arrives as live
/// output, so replaying the head is byte-identical to live delivery and cannot
/// produce a stale reply.
#[must_use]
pub(crate) fn contains_terminal_side_effects(bytes: &[u8]) -> bool {
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != 0x1b {
            index += 1;
            continue;
        }
        let Some(second) = bytes.get(index + 1) else {
            return false;
        };
        match second {
            b'[' => {
                if let Some(final_byte) = csi_final(bytes, index + 2) {
                    let params = &bytes[final_byte.params_start..final_byte.params_end];
                    if final_byte.byte == b'c'
                        || (final_byte.byte == b'n' && (params == b"5" || params == b"6"))
                    {
                        return true;
                    }
                    index = final_byte.end;
                } else {
                    index += 2;
                }
            }
            b']' => {
                if let Some(osc) = osc_label(bytes, index + 2) {
                    // The side-effect OSCs all carry a `;` payload; a label
                    // truncated before it is not a complete sequence, so its
                    // tail arriving live cannot fire a stale action.
                    let has_payload = bytes.get(osc.label_end) == Some(&b';');
                    let flagged = match osc.number {
                        9 | 52 | 777 => has_payload,
                        11 => has_payload && bytes.get(osc.label_end + 1) == Some(&b'?'),
                        _ => false,
                    };
                    if flagged {
                        return true;
                    }
                    index = osc.label_end;
                } else {
                    index += 2;
                }
            }
            _ => index += 2,
        }
    }
    false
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

/// Parses the CSI that starts at `from` (just after `ESC [`).
///
/// Returns `None` when the sequence is truncated before its final byte.
fn csi_final(bytes: &[u8], from: usize) -> Option<CsiFinal> {
    let mut index = from;
    // Parameter bytes 0x30..=0x3f and intermediate bytes 0x20..=0x2f both
    // precede the final byte; scanning the union finds the final either way.
    while index < bytes.len() && (0x20..=0x3f).contains(&bytes[index]) {
        index += 1;
    }
    (index < bytes.len() && (0x40..=0x7e).contains(&bytes[index])).then(|| CsiFinal {
        params_start: from,
        params_end: index,
        byte: bytes[index],
        end: index + 1,
    })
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
fn osc_label(bytes: &[u8], from: usize) -> Option<Osc> {
    let mut index = from;
    let mut number: u64 = 0;
    let mut digits = 0;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        number = number
            .saturating_mul(10)
            .saturating_add(u64::from(bytes[index] - b'0'));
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
    use super::contains_terminal_side_effects;

    #[test]
    fn plain_output_has_no_side_effects() {
        assert!(!contains_terminal_side_effects(
            b"hello \x1b[31mworld\x1b[0m\r\n"
        ));
        assert!(!contains_terminal_side_effects(b""));
        assert!(!contains_terminal_side_effects(b"\x1b]0;title\x07"));
        assert!(!contains_terminal_side_effects(
            b"\x1b]11;rgb:0000/0000/0000\x1b\\"
        ));
    }

    #[test]
    fn device_queries_are_flagged() {
        assert!(contains_terminal_side_effects(b"\x1b[6n"));
        assert!(contains_terminal_side_effects(b"\x1b[5n"));
        assert!(contains_terminal_side_effects(b"\x1b[0c"));
        assert!(contains_terminal_side_effects(b"\x1b[>c"));
        assert!(contains_terminal_side_effects(b"\x1b[?c"));
        assert!(contains_terminal_side_effects(b"before \x1b[6n after"));
        // The other DSR finals are not queries: `CSI 0 n` is the reply to
        // `CSI 5 n`, and replaying a reply fires nothing.
        assert!(!contains_terminal_side_effects(b"\x1b[0n"));
        assert!(!contains_terminal_side_effects(b"\x1b[3n"));
    }

    #[test]
    fn clipboard_and_notification_sequences_are_flagged() {
        assert!(contains_terminal_side_effects(b"\x1b]52;c;Zm9v\x07"));
        assert!(contains_terminal_side_effects(b"\x1b]52;c;Zm9v\x1b\\"));
        assert!(contains_terminal_side_effects(b"\x1b]9;message\x07"));
        assert!(contains_terminal_side_effects(b"\x1b]777;notify\x1b\\"));
        assert!(contains_terminal_side_effects(b"\x1b]11;?\x07"));
        assert!(contains_terminal_side_effects(b"\x1b]11;?\x1b\\"));
    }

    #[test]
    fn a_sequence_split_across_reads_is_seen_whole() {
        let whole = b"\x1b[6n";
        let (head, tail) = whole.split_at(3);
        let mut joined = head.to_vec();
        joined.extend_from_slice(tail);
        assert!(contains_terminal_side_effects(&joined));
    }

    #[test]
    fn a_truncated_tail_is_not_flagged() {
        assert!(!contains_terminal_side_effects(b"\x1b["));
        assert!(!contains_terminal_side_effects(b"\x1b[6"));
        assert!(!contains_terminal_side_effects(b"\x1b]52"));
        assert!(!contains_terminal_side_effects(b"\x1b"));
    }
}
