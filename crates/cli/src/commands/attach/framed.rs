//! Decodes the length-prefixed framed attach stream.

// Rust guideline compliant 2026-12-07

use super::resume::FramedResume;
use crate::error::CliError;

/// One decoded frame event of a framed attach stream.
#[derive(Debug)]
pub(super) enum FramedEvent {
    /// PTY bytes to show; the client has applied everything below `next`.
    Bytes {
        payload: Vec<u8>,
        next: Option<protocol::OutputOffset>,
    },
    /// One fragment of a terminal repaint.
    ///
    /// Applied like bytes, but the resume point moves to the snapshot
    /// watermark only once the whole repaint arrived (`complete`); a cut
    /// inside the repaint leaves no resume point, so the next attach starts
    /// from a snapshot instead of replaying onto a half-repainted screen.
    Repaint {
        payload: Vec<u8>,
        /// Terminal geometry at the snapshot point.
        dimensions: (u16, u16),
        /// Output offset the snapshot represents.
        watermark: protocol::OutputOffset,
        /// Whether this fragment completes the repaint.
        complete: bool,
    },
    /// The runtime the following offsets belong to.
    Runtime(protocol::SessionRuntimeIdentity),
    /// The stream reported an output range it no longer retains.
    ///
    /// The repaint that follows carries its own watermark, and the bytes below
    /// the gap were never applied, so the resume point goes: a resume point
    /// recorded before the gap would name an offset this client never saw.
    Gap,
    /// The runtime's output ended; the daemon closes the stream after it.
    Exit,
}

/// Incremental decoder of the length-prefixed framed attach stream.
pub(super) struct FramedDecoder {
    buffer: Vec<u8>,
}

impl FramedDecoder {
    pub(super) fn new() -> Self {
        Self { buffer: Vec::new() }
    }

    /// Decodes every complete frame in `input`, keeping the tail.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Io`] when a frame exceeds its bound or a document
    /// is malformed.
    fn feed(&mut self, input: &[u8]) -> Result<Vec<FramedEvent>, CliError> {
        self.buffer.extend_from_slice(input);
        // A refused redeem answers the attach connection with one JSON line
        // before any frame exists (the daemon validates the token before it
        // streams). Reading it as a length prefix would turn the `{` into a
        // ~2 GB frame size and report a meaningless framing error instead of
        // the daemon's typed refusal.
        if let Some(line_error) = self.take_refusal_line() {
            return Err(line_error);
        }
        if self.buffer.first() == Some(&b'{') {
            // The refusal line arrived in pieces: a frame's length prefix never
            // starts with `{`, so this is still the line. Wait for its end
            // instead of reading the partial line as a frame length.
            if self.buffer.len() > MAX_REFUSAL_LINE_BYTES {
                return Err(framing_error(format!(
                    "framed attach refusal line exceeds {MAX_REFUSAL_LINE_BYTES} bytes"
                )));
            }
            return Ok(Vec::new());
        }
        let mut events = Vec::new();
        loop {
            if self.buffer.len() < 4 {
                break;
            }
            let length = u32::from_be_bytes([
                self.buffer[0],
                self.buffer[1],
                self.buffer[2],
                self.buffer[3],
            ]);
            let length = usize::try_from(length).unwrap_or(usize::MAX);
            if length > protocol::MAX_ATTACH_FRAME_BYTES {
                return Err(framing_error(format!(
                    "framed attach frame is {length} bytes; maximum is {}",
                    protocol::MAX_ATTACH_FRAME_BYTES
                )));
            }
            if self.buffer.len() < 4 + length {
                break;
            }
            let rest = self.buffer.split_off(4 + length);
            let document = std::mem::take(&mut self.buffer);
            self.buffer = rest;
            // Decode tolerantly: a frame kind a newer daemon added maps to
            // `Unknown` and is ignored whole below, instead of failing the
            // attach. The payload rules of the known kinds still apply.
            let frame =
                protocol::tolerant::from_slice::<protocol::AttachStreamFrame>(&document[4..])
                    .map_err(|error| {
                        framing_error(format!("framed attach frame is invalid: {error}"))
                    })?;
            frame
                .validate()
                .map_err(|error| framing_error(error.to_string()))?;
            match frame.kind {
                protocol::AttachStreamFrameKind::Runtime { runtime } => {
                    events.push(FramedEvent::Runtime(runtime));
                }
                protocol::AttachStreamFrameKind::Replay { offset }
                | protocol::AttachStreamFrameKind::Output { offset } => {
                    let applied = protocol::OutputOffset::new(
                        offset.get().saturating_add(frame.payload().len() as u64),
                    );
                    events.push(FramedEvent::Bytes {
                        payload: frame.payload(),
                        next: Some(applied),
                    });
                }
                protocol::AttachStreamFrameKind::Snapshot {
                    ref snapshot,
                    ref fragment,
                } => {
                    // A snapshot repaints the screen from its watermark; the
                    // offsets below it are obsolete. The watermark becomes the
                    // resume point only once the last fragment arrived.
                    let payload = frame.payload();
                    let complete = fragment.as_ref().is_none_or(|fragment| {
                        let end = fragment
                            .offset
                            .saturating_add(u64::try_from(payload.len()).unwrap_or(u64::MAX));
                        end >= fragment.total_bytes
                    });
                    events.push(FramedEvent::Repaint {
                        payload,
                        dimensions: (snapshot.dimensions.cols(), snapshot.dimensions.rows()),
                        watermark: snapshot.watermark,
                        complete,
                    });
                }
                // The missing range is not replayed; the snapshot that follows
                // repaints and carries its own watermark, and the resume point
                // recorded before the gap would name an offset this client
                // never applied. A frame kind this build does not know is
                // ignored whole: its payload was never part of this client's
                // offset contract.
                protocol::AttachStreamFrameKind::Gap { .. } => events.push(FramedEvent::Gap),
                protocol::AttachStreamFrameKind::Unknown => {}
                protocol::AttachStreamFrameKind::Exit => events.push(FramedEvent::Exit),
            }
        }
        Ok(events)
    }
}

fn framing_error(message: String) -> CliError {
    CliError::Io(std::io::Error::other(message))
}

/// Upper bound on the one-line JSON refusal a refused redeem may open with.
///
/// The daemon writes a single response line, so a stream that starts with `{`
/// and grows past this without a newline is not a refusal.
pub(super) const MAX_REFUSAL_LINE_BYTES: usize = 64 * 1024;

impl FramedDecoder {
    /// Consumes a one-line JSON refusal if the stream opened with one.
    ///
    /// Returns `None` while no complete line arrived yet and while the stream
    /// carries frames: a frame's length prefix never starts with `{`, so the
    /// first byte tells the two apart.
    fn take_refusal_line(&mut self) -> Option<CliError> {
        if self.buffer.first() != Some(&b'{') {
            return None;
        }
        let newline = self.buffer.iter().position(|byte| *byte == b'\n')?;
        let line: Vec<u8> = self.buffer.drain(..=newline).collect();
        Some(refusal_error(&line))
    }
}

/// Maps a refused attach's JSON line onto the daemon's typed error.
///
/// The line is a serialized [`protocol::Response`] carrying the error the
/// redeem refused with (`session_not_running`, `attach_self_feedback`, ...);
/// reporting it as such is what lets the caller decide about the session.
fn refusal_error(line: &[u8]) -> CliError {
    match protocol::tolerant::from_slice::<protocol::Response>(line) {
        Ok(response) => match response.into_result() {
            Ok(_value) => framing_error(
                "framed attach opened with a response line that carries no error".to_owned(),
            ),
            Err(error) => CliError::Protocol(error),
        },
        Err(error) => framing_error(format!(
            "framed attach opened with an undecodable refusal line: {error}"
        )),
    }
}

/// Feeds one read into the framed decoder and applies the decoded frames.
pub(super) fn feed_framed_events(
    input: &[u8],
    framed_decoder: &mut Option<FramedDecoder>,
    framed_resume: &mut FramedResume,
) -> Result<Vec<FramedEvent>, CliError> {
    let Some(decoder) = framed_decoder.as_mut() else {
        return Ok(Vec::new());
    };
    let events = decoder.feed(input)?;
    for event in &events {
        match event {
            FramedEvent::Runtime(runtime) => {
                // Offsets belong to one runtime life: a restarted worker (or a
                // recreated one) makes the remembered offset foreign, and
                // presenting it would replay another life's range onto this
                // screen. (#2536 R5, review finding 7)
                if framed_resume.runtime.as_ref() != Some(runtime) {
                    framed_resume.last_offset = None;
                }
                framed_resume.runtime = Some(runtime.clone());
            }
            FramedEvent::Gap => framed_resume.last_offset = None,
            FramedEvent::Bytes { .. } | FramedEvent::Repaint { .. } | FramedEvent::Exit => {}
        }
    }
    Ok(events)
}
