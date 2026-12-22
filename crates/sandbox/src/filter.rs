//! What a sandboxed program may send to the owner's terminal.
//!
//! An allow list: text, colours, cursor and screen control, keyboard modes, the
//! queries agents wait for, titles, web links, progress and program state.
//! Everything else is dropped, among it the clipboard, notifications, the
//! working directory, images, device control strings and unknown sequences.

/// Longest parameter part of a control sequence.
const MAX_CONTROL_BYTES: usize = 64;
/// Longest operating system command; a longer one is dropped whole.
const MAX_COMMAND_BYTES: usize = 4096;
/// Longest window title, in characters.
const MAX_TITLE_CHARS: usize = 256;

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
/// Control characters passed on their own: bell, backspace, tab, line feed,
/// vertical tab, form feed, carriage return and the two shifts.
const PASSED_CONTROLS: [u8; 9] = [BEL, 0x08, b'\t', b'\n', 0x0b, 0x0c, b'\r', 0x0e, 0x0f];
/// What an invalid byte sequence becomes.
const REPLACEMENT: &[u8] = "\u{fffd}".as_bytes();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    /// After `ESC`.
    Escape,
    /// After `ESC` and intermediate bytes.
    Intermediate,
    /// Inside `ESC [`.
    Control,
    /// Inside `ESC ]`.
    Command,
    /// Inside a command, after `ESC`.
    CommandEnd,
    /// Inside a string that is dropped whole.
    Ignored,
    /// Inside a dropped string, after `ESC`.
    IgnoredEnd,
}

/// Filters a stream that may split any sequence between two calls.
#[derive(Debug)]
pub struct TerminalFilter {
    state: State,
    /// Bytes of the sequence being read, without its introducer.
    pending: Vec<u8>,
    /// The sequence outgrew its bound and is dropped at its end.
    overlong: bool,
    /// Bytes of an incomplete UTF-8 character.
    partial: Vec<u8>,
}

impl Default for TerminalFilter {
    fn default() -> Self {
        Self {
            state: State::Ground,
            pending: Vec::new(),
            overlong: false,
            partial: Vec::new(),
        }
    }
}

impl TerminalFilter {
    /// Appends to `out` what of `input` may reach the terminal.
    pub fn filter(&mut self, input: &[u8], out: &mut Vec<u8>) {
        for &byte in input {
            self.byte(byte, out);
        }
    }

    fn byte(&mut self, byte: u8, out: &mut Vec<u8>) {
        if !self.partial.is_empty() && self.continue_character(byte, out) {
            return;
        }
        // These abort any sequence, as in a terminal.
        if byte == CAN || byte == SUB {
            self.reset();
            return;
        }
        match self.state {
            State::Ground => self.ground(byte, out),
            State::Escape => self.escape(byte, out),
            State::Intermediate => self.intermediate(byte, out),
            State::Control => self.control(byte, out),
            State::Command => match byte {
                BEL => self.end_command(out),
                ESC => self.state = State::CommandEnd,
                _ => self.collect(byte, MAX_COMMAND_BYTES),
            },
            State::CommandEnd => {
                if byte == b'\\' {
                    self.end_command(out);
                } else {
                    self.reset();
                    self.state = State::Escape;
                    self.byte(byte, out);
                }
            }
            State::Ignored => match byte {
                BEL => self.reset(),
                ESC => self.state = State::IgnoredEnd,
                _ => {}
            },
            State::IgnoredEnd => {
                if byte == b'\\' {
                    self.reset();
                } else {
                    self.state = State::Escape;
                    self.byte(byte, out);
                }
            }
        }
    }

    fn reset(&mut self) {
        self.state = State::Ground;
        self.pending.clear();
        self.overlong = false;
    }

    fn collect(&mut self, byte: u8, limit: usize) {
        if self.pending.len() < limit {
            self.pending.push(byte);
        } else {
            self.overlong = true;
        }
    }

    fn ground(&mut self, byte: u8, out: &mut Vec<u8>) {
        match byte {
            ESC => self.state = State::Escape,
            b' '..=b'~' => out.push(byte),
            0x80.. => self.start_character(byte, out),
            _ if PASSED_CONTROLS.contains(&byte) => out.push(byte),
            _ => {}
        }
    }

    fn start_character(&mut self, byte: u8, out: &mut Vec<u8>) {
        if (0xc2..=0xf4).contains(&byte) {
            self.partial.push(byte);
        } else {
            out.extend_from_slice(REPLACEMENT);
        }
    }

    /// Adds `byte` to the incomplete character. Returns `false` when the byte
    /// does not belong to it and must be read on its own.
    fn continue_character(&mut self, byte: u8, out: &mut Vec<u8>) -> bool {
        self.partial.push(byte);
        match std::str::from_utf8(&self.partial) {
            Ok(text) => {
                // The 8-bit forms of the control introducers are characters
                // some terminals still obey.
                if !text.chars().any(char::is_control) {
                    out.extend_from_slice(&self.partial);
                }
                self.partial.clear();
                true
            }
            Err(error) if error.error_len().is_none() => true,
            Err(_) => {
                self.partial.clear();
                out.extend_from_slice(REPLACEMENT);
                false
            }
        }
    }

    fn escape(&mut self, byte: u8, out: &mut Vec<u8>) {
        match byte {
            b'[' => self.state = State::Control,
            b']' => self.state = State::Command,
            // Device control, application, privacy and start of string.
            b'P' | b'_' | b'^' | b'X' => self.state = State::Ignored,
            0x20..=0x2f => {
                self.pending.push(byte);
                self.state = State::Intermediate;
            }
            ESC => {}
            // Cursor save and restore, index, next line, tab set, reverse
            // index, keypad modes and reset.
            b'7' | b'8' | b'D' | b'E' | b'H' | b'M' | b'=' | b'>' | b'c' => {
                out.extend_from_slice(&[ESC, byte]);
                self.reset();
            }
            _ => self.reset(),
        }
    }

    fn intermediate(&mut self, byte: u8, out: &mut Vec<u8>) {
        match byte {
            0x20..=0x2f => self.collect(byte, MAX_CONTROL_BYTES),
            0x30..=0x7e => {
                // Character sets and the screen alignment test.
                if !self.overlong && matches!(self.pending.first(), Some(b'(' | b')' | b'#')) {
                    out.push(ESC);
                    out.extend_from_slice(&self.pending);
                    out.push(byte);
                }
                self.reset();
            }
            _ => self.reset(),
        }
    }

    fn control(&mut self, byte: u8, out: &mut Vec<u8>) {
        match byte {
            0x20..=0x3f => self.collect(byte, MAX_CONTROL_BYTES),
            0x40..=0x7e => {
                if !self.overlong && allowed_control(&self.pending, byte) {
                    out.extend_from_slice(&[ESC, b'[']);
                    out.extend_from_slice(&self.pending);
                    out.push(byte);
                }
                self.reset();
            }
            ESC => {
                self.reset();
                self.state = State::Escape;
            }
            // A terminal executes these inside a sequence.
            _ if PASSED_CONTROLS.contains(&byte) => out.push(byte),
            _ => {}
        }
    }

    fn end_command(&mut self, out: &mut Vec<u8>) {
        if !self.overlong {
            if let Some(command) = allowed_command(&self.pending) {
                out.extend_from_slice(&[ESC, b']']);
                out.extend_from_slice(command.as_bytes());
                out.extend_from_slice(&[ESC, b'\\']);
            }
        }
        self.reset();
    }
}

/// Whether `ESC [ parameters final` may reach the terminal.
fn allowed_control(parameters: &[u8], last: u8) -> bool {
    // A private marker leads the parameters; intermediates trail them.
    let private = parameters
        .first()
        .filter(|byte| (b'<'..=b'?').contains(*byte));
    let body = &parameters[usize::from(private.is_some())..];
    let digits = body
        .iter()
        .take_while(|byte| byte.is_ascii_digit() || matches!(byte, b';' | b':'))
        .count();
    let (numbers, intermediates) = body.split_at(digits);
    match (private.copied(), intermediates) {
        (None, b"") => match last {
            // Window operations: only the size queries and the title stack.
            // Others move windows or make the terminal type text back.
            b't' => matches!(
                numbers.split(|&byte| byte == b';').next(),
                Some(b"14" | b"16" | b"18" | b"22" | b"23")
            ),
            // Cursor movement, erasing, scrolling, tabs, attributes, modes,
            // device status and attribute queries, and the scroll region.
            b'@'..=b'M'
            | b'P'
            | b'S'
            | b'T'
            | b'X'
            | b'Z'
            | b'`'
            | b'a'..=b'h'
            | b'l'..=b'n'
            | b'r'
            | b's'
            | b'u' => true,
            _ => false,
        },
        // Private modes, their reports, and keyboard protocol queries.
        (Some(b'?'), b"") => matches!(last, b'h' | b'l' | b'n' | b'u' | b'J' | b'K' | b'm'),
        // Secondary device attributes, keyboard protocol and key modifiers.
        (Some(b'>'), b"") => matches!(last, b'c' | b'u' | b'm' | b'n' | b'q'),
        (Some(b'<' | b'='), b"") => last == b'u',
        // Cursor style, soft reset and mode request.
        (None, b" ") => last == b'q',
        (None, b"!" | b"$") | (Some(b'?'), b"$") => last == b'p',
        _ => false,
    }
}

/// The command to send on, or `None` to drop it.
fn allowed_command(command: &[u8]) -> Option<String> {
    let command = std::str::from_utf8(command).ok()?;
    if command.chars().any(char::is_control) {
        return None;
    }
    let (number, rest) = command.split_once(';').unwrap_or((command, ""));
    match number {
        // Window and icon titles.
        "0" | "1" | "2" => {
            let title: String = rest.chars().take(MAX_TITLE_CHARS).collect();
            Some(format!("{number};{title}"))
        }
        // Palette and default colours, set, queried and reset.
        "4" | "10" | "11" | "12" | "104" | "110" | "111" | "112" => rest
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b";:/#?".contains(&byte))
            .then(|| command.to_owned()),
        // A link: only to the web, or the end of one.
        "8" => {
            let (_, target) = rest.split_once(';')?;
            let web = ["http://", "https://"]
                .iter()
                .any(|scheme| target.starts_with(scheme));
            (target.is_empty() || web).then(|| command.to_owned())
        }
        // Numeric progress only; `9` with text is a notification.
        "9" => {
            let mut parts = rest.split(';');
            let progress = parts.next() == Some("4")
                && parts.all(|part| part.bytes().all(|byte| byte.is_ascii_digit()));
            progress.then(|| command.to_owned())
        }
        // Program state.
        "7501" => Some(command.to_owned()),
        _ => None,
    }
}
