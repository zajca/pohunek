//! Raw attach-stream marker reads that preserve bytes past a marker
//! between calls, plus the single-process Python fixture for the
//! attach-query scenario (#2881, moved out of `health_socket.rs` for the
//! file-size ratchet).

use super::*;

/// Accumulates bytes read from a raw attach stream between
/// [`read_until_marker`] calls, so a chunk that carries two markers (the
/// fixture's query and its dump can now arrive together) keeps the second
/// marker for the next read instead of discarding it.
pub(super) struct MarkerReader {
    buffered: Vec<u8>,
}

impl MarkerReader {
    pub(super) fn new() -> Self {
        Self {
            buffered: Vec::new(),
        }
    }

    pub(super) async fn read_until(&mut self, stream: &mut UnixStream, marker: &[u8]) -> Vec<u8> {
        wait::guard("marker arrives before timeout", async {
            loop {
                if let Some(start) = self
                    .buffered
                    .windows(marker.len())
                    .position(|window| window == marker)
                {
                    let end = start + marker.len();
                    let rest = self.buffered.split_off(end);
                    let found = std::mem::replace(&mut self.buffered, rest);
                    return found;
                }
                let mut buf = [0_u8; 1024];
                let n = stream.read(&mut buf).await.expect("read raw stream");
                assert_ne!(n, 0, "raw stream closed before marker arrived");
                self.buffered.extend_from_slice(&buf[..n]);
            }
        })
        .await
    }
}

pub(super) async fn read_until_marker(stream: &mut UnixStream, marker: &[u8]) -> Vec<u8> {
    MarkerReader::new().read_until(stream, marker).await
}

/// The Python fixture program for `basic_queries_are_answered_for_a_viewer_and_not_for_an_owner`:
/// one process owns the terminal, discards input byte by byte until the
/// gate byte `g`, then until the carriage return behind it, prints one
/// cursor-position query, reads exactly six reply bytes, prints their hex
/// before `:SIX`, and stays alive holding the terminal so the daemon does
/// not close the attach stream before the test reads the marker.
pub(super) const QUERY_FIXTURE_SOURCE: &str = r#"import os
import termios
import tty

tty.setraw(0, termios.TCSANOW)
os.write(1, b"QUERY-READY")

# Discard every buffered byte until the test's gate byte.
while os.read(0, 1) != b"g":
    pass
# The daemon submits with a carriage return behind the gate byte; read until
# that CR arrives instead of swallowing exactly one byte.
while os.read(0, 1) != b"\r":
    pass
os.write(1, b"\x1b[6n")
reply = bytearray()
while len(reply) < 6:
    chunk = os.read(0, 6 - len(reply))
    if not chunk:
        break
    reply.extend(chunk)
os.write(1, reply.hex().encode() + b":SIX\n")
# Stay alive holding the terminal until the session is shut down: exiting
# here would make the daemon close the attach stream before the test reads
# the marker.
while True:
    os.read(0, 1)
"#;
