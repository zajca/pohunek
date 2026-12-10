//! Detects whether a byte chunk carries terminal output beyond OSC strings.

// Rust guideline compliant 2026-12-10

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;

#[derive(Debug, Default)]
pub(super) struct ProcessActivityScanner {
    state: ProcessActivityState,
}

impl ProcessActivityScanner {
    pub(super) fn observe(&mut self, bytes: &[u8]) -> bool {
        let mut has_activity = false;

        for &byte in bytes {
            match self.state {
                ProcessActivityState::Ground => match byte {
                    ESC => self.state = ProcessActivityState::Escape,
                    _ => has_activity = true,
                },
                ProcessActivityState::Escape => match byte {
                    b']' => self.state = ProcessActivityState::OscString,
                    ESC => self.state = ProcessActivityState::Escape,
                    _ => {
                        self.state = ProcessActivityState::Ground;
                        has_activity = true;
                    }
                },
                ProcessActivityState::OscString => match byte {
                    BEL => self.state = ProcessActivityState::Ground,
                    ESC => self.state = ProcessActivityState::OscStringEscape,
                    _ => {}
                },
                ProcessActivityState::OscStringEscape => match byte {
                    b'\\' => self.state = ProcessActivityState::Ground,
                    b']' => self.state = ProcessActivityState::OscString,
                    ESC => self.state = ProcessActivityState::OscStringEscape,
                    _ => self.state = ProcessActivityState::Ground,
                },
            }
        }

        has_activity
    }

    pub(super) fn reset(&mut self) {
        self.state = ProcessActivityState::Ground;
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum ProcessActivityState {
    #[default]
    Ground,
    Escape,
    OscString,
    OscStringEscape,
}
