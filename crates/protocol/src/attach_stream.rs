//! Framed attach stream: the opt-in output format of `session.attach`.
//!
//! A client that requests `stream_format: "framed"` receives, on the raw attach
//! connection after the newline-JSON prelude, one length-prefixed JSON document
//! per frame. Every document is a [`AttachStreamFrame`]; its `bytes` member,
//! when present, is the base64-encoded payload. The length prefix is the
//! document's byte length as an unsigned 32-bit big-endian integer.
//!
//! The frames carry the PTY runtime's ring offsets, so a reconnecting client
//! can present its last applied offset as a resume point
//! ([`AttachResumePoint`](crate::AttachResumePoint)) and replay only the bytes
//! it has not seen. A client that never asks for `framed` keeps today's raw
//! opaque byte stream.

use std::fmt::{Debug, Formatter};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::decimal::OutputOffset;
use crate::session::{ScreenModelId, SessionRuntimeIdentity, TerminalCursor, TerminalDimensions};

/// Maximum bytes of one length-prefixed frame document.
///
/// One [`MAX_ATTACH_FRAME_PAYLOAD_BYTES`] payload expands to at most
/// 1.5 MiB of base64, and the snapshot metadata a `snapshot` frame carries is
/// bounded by the worker's 256 KiB frame-header limit; 4 MiB covers both with
/// headroom.
pub const MAX_ATTACH_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Maximum payload bytes one frame carries.
///
/// Matches the worker's data-payload bound: the daemon only relays what a
/// worker already framed within this limit.
pub const MAX_ATTACH_FRAME_PAYLOAD_BYTES: usize = 1024 * 1024;

/// Terminal state a `snapshot` frame carries beside its repaint fragment.
///
/// One repaint may span several `snapshot` frames with identical metadata; a
/// client preserves the payload order of the frames for one snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AttachSnapshot.ts"))]
pub struct AttachSnapshot {
    /// Output offset the snapshot represents; live output resumes here.
    pub watermark: OutputOffset,
    /// Terminal geometry at the snapshot point.
    pub dimensions: TerminalDimensions,
    /// Cursor projection at the snapshot point.
    pub cursor: TerminalCursor,
    /// Whether the terminal is in its alternate screen buffer.
    pub alternate_screen: bool,
    /// Screen model that rendered the snapshot, when the worker reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub model: Option<ScreenModelId>,
    /// Wire format version of the snapshot payload, when the worker reports
    /// one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub format_version: Option<u32>,
    /// Sanitized terminal title when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub title: Option<String>,
    /// Sanitized terminal progress when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub progress: Option<String>,
    /// Visible terminal lines with control sequences removed.
    pub visible_lines: Vec<String>,
}

/// Position of one repaint fragment inside its complete repaint.
///
/// A `snapshot` frame carries this so a receiver can tell when a multi-frame
/// repaint is complete and only then record its watermark as a resume point.
/// Absent means the frame's payload is the whole repaint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AttachRepaintFragment.ts"))]
pub struct AttachRepaintFragment {
    /// Zero-based byte offset of this fragment's first payload byte within
    /// the complete repaint.
    pub offset: u64,
    /// Total payload bytes across every fragment of this repaint.
    pub total_bytes: u64,
}

/// What one attach stream frame carries.
///
/// Serialized with an internal `kind` tag. An unknown `kind` from a newer
/// daemon decodes, through the client's [`crate::tolerant`] entry points, to
/// [`AttachStreamFrameKind::Unknown`]; a client ignores such a frame and
/// resyncs from the next `snapshot` or `runtime` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AttachStreamFrameKind.ts"))]
pub enum AttachStreamFrameKind {
    /// First frame of every framed stream: the runtime the offsets belong to.
    Runtime {
        /// Worker instance and logical-session generation the stream emits.
        runtime: SessionRuntimeIdentity,
    },
    /// Replays retained output the client has not applied yet.
    Replay {
        /// Offset of the first payload byte.
        offset: OutputOffset,
    },
    /// Carries newly observed PTY output.
    Output {
        /// Offset of the first payload byte.
        offset: OutputOffset,
    },
    /// Carries structured terminal state and an ANSI repaint fragment.
    ///
    /// A repaint may span multiple frames with identical snapshot metadata.
    /// Receivers preserve the payload order of the frames for one snapshot.
    Snapshot {
        /// Complete terminal state beside the fragment.
        snapshot: Box<AttachSnapshot>,
        /// Position of this frame's payload inside the complete repaint.
        ///
        /// Absent when the payload is the whole repaint (an older daemon);
        /// additive within the public window, so older clients ignore it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        fragment: Option<AttachRepaintFragment>,
    },
    /// Reports an output range no longer retained; a `snapshot` follows.
    Gap {
        /// First missing byte offset.
        missing_start: OutputOffset,
        /// Offset immediately after the missing range.
        missing_end: OutputOffset,
        /// Snapshot and live-output resume watermark.
        watermark: OutputOffset,
    },
    /// The runtime's output ended; no further frame follows.
    Exit,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`crate::tolerant`] decode produces it; plain decoding rejects
    /// the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

impl<'de> Deserialize<'de> for AttachStreamFrameKind {
    // Hand-written because the `kind` tag is an object member, not a bare
    // string, so the `tolerant_enum!` unit-enum path cannot map an unknown
    // tag for an internally tagged enum.
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;

        let value = serde_json::Value::deserialize(deserializer)?;
        let tag = value
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| D::Error::custom("attach frame is missing its `kind` tag"))?
            .to_owned();
        let wire = WireFrameKind::deserialize_kind(&tag, value).map_err(D::Error::custom)?;
        Ok(wire)
    }
}

/// One known frame kind decoded from its tagged document.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WireFrameKind {
    /// See [`AttachStreamFrameKind::Runtime`].
    Runtime {
        /// See [`AttachStreamFrameKind::Runtime`].
        runtime: SessionRuntimeIdentity,
    },
    /// See [`AttachStreamFrameKind::Replay`].
    Replay {
        /// See [`AttachStreamFrameKind::Replay`].
        offset: OutputOffset,
    },
    /// See [`AttachStreamFrameKind::Output`].
    Output {
        /// See [`AttachStreamFrameKind::Output`].
        offset: OutputOffset,
    },
    /// See [`AttachStreamFrameKind::Snapshot`].
    Snapshot {
        /// See [`AttachStreamFrameKind::Snapshot`].
        snapshot: Box<AttachSnapshot>,
        /// See [`AttachStreamFrameKind::Snapshot`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fragment: Option<AttachRepaintFragment>,
    },
    /// See [`AttachStreamFrameKind::Gap`].
    Gap {
        /// See [`AttachStreamFrameKind::Gap`].
        missing_start: OutputOffset,
        /// See [`AttachStreamFrameKind::Gap`].
        missing_end: OutputOffset,
        /// See [`AttachStreamFrameKind::Gap`].
        watermark: OutputOffset,
    },
    /// See [`AttachStreamFrameKind::Exit`].
    Exit,
}

impl WireFrameKind {
    fn deserialize_kind(
        tag: &str,
        value: serde_json::Value,
    ) -> Result<AttachStreamFrameKind, String> {
        let strict = match tag {
            "runtime" | "replay" | "output" | "snapshot" | "gap" | "exit" => {
                serde_json::from_value::<WireFrameKind>(value)
                    .map(Self::into_public)
                    .map_err(|error| error.to_string())
            }
            other => {
                if crate::tolerant::is_active() {
                    return Ok(AttachStreamFrameKind::Unknown);
                }
                Err(format!("unknown attach frame kind `{other}`"))
            }
        };
        strict
    }

    fn into_public(self) -> AttachStreamFrameKind {
        match self {
            Self::Runtime { runtime } => AttachStreamFrameKind::Runtime { runtime },
            Self::Replay { offset } => AttachStreamFrameKind::Replay { offset },
            Self::Output { offset } => AttachStreamFrameKind::Output { offset },
            Self::Snapshot { snapshot, fragment } => {
                AttachStreamFrameKind::Snapshot { snapshot, fragment }
            }
            Self::Gap {
                missing_start,
                missing_end,
                watermark,
            } => AttachStreamFrameKind::Gap {
                missing_start,
                missing_end,
                watermark,
            },
            Self::Exit => AttachStreamFrameKind::Exit,
        }
    }
}

/// One frame of a framed attach stream.
///
/// The payload stays separate from the kind: byte-carrying kinds
/// (`replay`, `output`, `snapshot`) require one, metadata-only kinds
/// (`runtime`, `gap`, `exit`) forbid one.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AttachStreamFrame.ts"))]
pub struct AttachStreamFrame {
    /// What the frame carries.
    #[serde(flatten)]
    pub kind: AttachStreamFrameKind,
    /// Base64-encoded payload bytes. Absent for metadata-only frames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub bytes: Option<String>,
}

impl Debug for AttachStreamFrame {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        // The payload is terminal bytes; the derived debug would print them.
        f.debug_struct("AttachStreamFrame")
            .field("kind", &self.kind)
            .field("payload_len", &self.bytes.as_deref().map(str::len))
            .finish()
    }
}

impl AttachStreamFrame {
    /// Creates a byte-carrying frame.
    ///
    /// # Errors
    ///
    /// Returns [`AttachFrameError::PayloadTooLarge`] when the payload exceeds
    /// [`MAX_ATTACH_FRAME_PAYLOAD_BYTES`].
    pub fn with_payload(
        kind: AttachStreamFrameKind,
        payload: &[u8],
    ) -> Result<Self, AttachFrameError> {
        if payload.len() > MAX_ATTACH_FRAME_PAYLOAD_BYTES {
            return Err(AttachFrameError::PayloadTooLarge {
                actual: payload.len(),
                maximum: MAX_ATTACH_FRAME_PAYLOAD_BYTES,
            });
        }
        let bytes = if payload.is_empty() {
            None
        } else {
            Some(base64_encode(payload))
        };
        Ok(Self { kind, bytes })
    }

    /// Creates a metadata-only frame.
    ///
    /// # Errors
    ///
    /// Returns [`AttachFrameError::UnexpectedPayload`] for a byte-carrying
    /// kind, which must use [`Self::with_payload`].
    pub fn metadata(kind: AttachStreamFrameKind) -> Result<Self, AttachFrameError> {
        if matches!(
            kind,
            AttachStreamFrameKind::Replay { .. }
                | AttachStreamFrameKind::Output { .. }
                | AttachStreamFrameKind::Snapshot { .. }
        ) {
            return Err(AttachFrameError::UnexpectedPayload);
        }
        Ok(Self { kind, bytes: None })
    }

    /// Decoded payload bytes; empty for metadata-only frames.
    #[must_use]
    pub fn payload(&self) -> Vec<u8> {
        self.bytes.as_deref().map(base64_decode).unwrap_or_default()
    }

    /// Encodes the frame with its big-endian length prefix.
    ///
    /// # Errors
    ///
    /// Returns [`AttachFrameError::FrameTooLarge`] when the encoded document
    /// exceeds [`MAX_ATTACH_FRAME_BYTES`], or [`AttachFrameError::Serialization`]
    /// when the frame does not serialize.
    pub fn encode(&self) -> Result<Vec<u8>, AttachFrameError> {
        let mut document = serde_json::to_vec(self)
            .map_err(|error| AttachFrameError::Serialization(error.to_string()))?;
        if document.len() > MAX_ATTACH_FRAME_BYTES {
            return Err(AttachFrameError::FrameTooLarge {
                actual: document.len(),
                maximum: MAX_ATTACH_FRAME_BYTES,
            });
        }
        let length =
            u32::try_from(document.len()).map_err(|_error| AttachFrameError::FrameTooLarge {
                actual: document.len(),
                maximum: MAX_ATTACH_FRAME_BYTES,
            })?;
        let mut encoded = Vec::with_capacity(4 + document.len());
        encoded.extend_from_slice(&length.to_be_bytes());
        encoded.append(&mut document);
        Ok(encoded)
    }

    /// Decodes one length-prefixed frame document.
    ///
    /// `bytes` starts with the big-endian length prefix; any trailing bytes
    /// after the frame belong to the caller's next read.
    ///
    /// # Errors
    ///
    /// Returns [`AttachFrameError`] when the prefix or the document is
    /// malformed, oversized, or contradicts the frame kind.
    pub fn decode(bytes: &mut &[u8]) -> Result<Self, AttachFrameError> {
        let Some(length) = read_be_u32(bytes)? else {
            return Err(AttachFrameError::UnexpectedEof);
        };
        let Ok(length) = usize::try_from(length) else {
            // A length that does not even fit the target's `usize` exceeds the
            // bound by construction.
            return Err(AttachFrameError::FrameTooLarge {
                actual: MAX_ATTACH_FRAME_BYTES + 1,
                maximum: MAX_ATTACH_FRAME_BYTES,
            });
        };
        if length > MAX_ATTACH_FRAME_BYTES {
            return Err(AttachFrameError::FrameTooLarge {
                actual: length,
                maximum: MAX_ATTACH_FRAME_BYTES,
            });
        }
        if bytes.len() < length {
            return Err(AttachFrameError::UnexpectedEof);
        }
        let (document, rest) = bytes.split_at(length);
        *bytes = rest;
        let frame = serde_json::from_slice::<AttachStreamFrame>(document)
            .map_err(|error| AttachFrameError::InvalidDocument(error.to_string()))?;
        frame.validate()?;
        Ok(frame)
    }

    /// Decodes one frame document without its length prefix.
    ///
    /// This is the decode of last resort for a caller that already split the
    /// stream into documents; [`Self::decode`] is the streaming entry point.
    ///
    /// # Errors
    ///
    /// Returns [`AttachFrameError`] like [`Self::decode`].
    pub fn decode_document(document: &[u8]) -> Result<Self, AttachFrameError> {
        let frame = serde_json::from_slice::<AttachStreamFrame>(document)
            .map_err(|error| AttachFrameError::InvalidDocument(error.to_string()))?;
        frame.validate()?;
        Ok(frame)
    }

    /// Checks the payload presence rules of the frame's kind.
    ///
    /// Called by the streaming decoders; a caller that decodes through
    /// [`crate::tolerant`] must call this itself, because the tolerant entry
    /// points decode without it.
    ///
    /// # Errors
    ///
    /// Returns [`AttachFrameError`] like [`Self::decode`].
    pub fn validate(&self) -> Result<(), AttachFrameError> {
        let payload = self.payload();
        match &self.kind {
            AttachStreamFrameKind::Replay { .. }
            | AttachStreamFrameKind::Output { .. }
            | AttachStreamFrameKind::Snapshot { .. } => {
                if payload.is_empty() {
                    return Err(AttachFrameError::PayloadRequired);
                }
            }
            AttachStreamFrameKind::Runtime { .. }
            | AttachStreamFrameKind::Gap { .. }
            | AttachStreamFrameKind::Exit => {
                if !payload.is_empty() {
                    return Err(AttachFrameError::UnexpectedPayload);
                }
            }
            // An unknown kind was decoded tolerantly; its payload was never
            // decoded into an offset contract, so any shape is accepted and
            // the client ignores the whole frame.
            AttachStreamFrameKind::Unknown => {}
        }
        Ok(())
    }
}

/// Reports a malformed framed attach stream.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AttachFrameError {
    /// The stream ended partway through a frame.
    #[error("framed attach stream ended partway through a frame")]
    UnexpectedEof,
    /// An encoded frame document exceeded its allocation bound.
    #[error("framed attach frame is {actual} bytes; maximum is {maximum}")]
    FrameTooLarge {
        /// Observed encoded length.
        actual: usize,
        /// Maximum accepted length.
        maximum: usize,
    },
    /// A payload exceeded its allocation bound.
    #[error("framed attach payload is {actual} bytes; maximum is {maximum}")]
    PayloadTooLarge {
        /// Observed payload length.
        actual: usize,
        /// Maximum accepted length.
        maximum: usize,
    },
    /// A frame document was malformed.
    #[error("framed attach frame document is invalid: {0}")]
    InvalidDocument(String),
    /// A frame did not serialize.
    #[error("framed attach frame did not serialize: {0}")]
    Serialization(String),
    /// A byte-carrying frame omitted its payload.
    #[error("framed attach frame kind requires a nonempty payload")]
    PayloadRequired,
    /// A metadata-only frame unexpectedly carried bytes.
    #[error("framed attach frame kind does not permit a payload")]
    UnexpectedPayload,
}

fn read_be_u32(bytes: &mut &[u8]) -> Result<Option<u32>, AttachFrameError> {
    if bytes.is_empty() {
        return Ok(None);
    }
    if bytes.len() < 4 {
        return Err(AttachFrameError::UnexpectedEof);
    }
    let (prefix, rest) = bytes.split_at(4);
    *bytes = rest;
    Ok(Some(u32::from_be_bytes([
        prefix[0], prefix[1], prefix[2], prefix[3],
    ])))
}

fn base64_encode(payload: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(payload)
}

fn base64_decode(encoded: &str) -> Vec<u8> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RuntimeGeneration;

    fn identity() -> SessionRuntimeIdentity {
        SessionRuntimeIdentity::new("worker-1", RuntimeGeneration::new(3))
            .expect("valid runtime identity")
    }

    fn dimensions() -> TerminalDimensions {
        TerminalDimensions::new(80, 24).expect("valid dimensions")
    }

    #[test]
    fn runtime_frame_roundtrips_without_payload() {
        let frame = AttachStreamFrame::metadata(AttachStreamFrameKind::Runtime {
            runtime: identity(),
        })
        .expect("metadata frame");
        let encoded = frame.encode().expect("encode");
        let decoded = AttachStreamFrame::decode(&mut encoded.as_slice()).expect("decode");
        assert_eq!(decoded, frame);
        let AttachStreamFrameKind::Runtime { runtime } = &decoded.kind else {
            panic!("expected a runtime frame");
        };
        assert_eq!(runtime.runtime_generation(), RuntimeGeneration::new(3));
        assert!(decoded.payload().is_empty());
    }

    #[test]
    fn output_frame_roundtrips_payload() {
        let frame = AttachStreamFrame::with_payload(
            AttachStreamFrameKind::Output {
                offset: OutputOffset::new(42),
            },
            b"hello pty",
        )
        .expect("payload frame");
        let encoded = frame.encode().expect("encode");
        let decoded = AttachStreamFrame::decode(&mut encoded.as_slice()).expect("decode");
        assert_eq!(decoded.kind, frame.kind);
        assert_eq!(decoded.payload(), b"hello pty".to_vec());
    }

    #[test]
    fn byte_carrying_kind_requires_a_payload() {
        let frame = AttachStreamFrame {
            kind: AttachStreamFrameKind::Output {
                offset: OutputOffset::new(1),
            },
            bytes: None,
        };
        assert_eq!(
            frame.validate().unwrap_err(),
            AttachFrameError::PayloadRequired
        );
    }

    #[test]
    fn metadata_kind_forbids_a_payload() {
        let encoded = AttachStreamFrame {
            kind: AttachStreamFrameKind::Exit,
            bytes: Some("Ynl0ZXM=".to_owned()),
        }
        .encode()
        .expect("encode");
        assert_eq!(
            AttachStreamFrame::decode(&mut encoded.as_slice()).unwrap_err(),
            AttachFrameError::UnexpectedPayload
        );
    }

    #[test]
    fn oversized_payload_is_refused() {
        let error = AttachStreamFrame::with_payload(
            AttachStreamFrameKind::Output {
                offset: OutputOffset::new(1),
            },
            &vec![0_u8; MAX_ATTACH_FRAME_PAYLOAD_BYTES + 1],
        )
        .expect_err("oversized payload");
        assert!(matches!(error, AttachFrameError::PayloadTooLarge { .. }));
    }

    #[test]
    fn truncated_prefix_is_reported() {
        let encoded = AttachStreamFrame::metadata(AttachStreamFrameKind::Exit)
            .expect("frame")
            .encode()
            .expect("encode");
        let short = encoded[..encoded.len() - 1].to_vec();
        assert_eq!(
            AttachStreamFrame::decode(&mut short.as_slice()).unwrap_err(),
            AttachFrameError::UnexpectedEof
        );
    }

    #[test]
    fn unknown_kind_from_a_newer_daemon_decodes_tolerantly() {
        let document = br#"{"kind":"rewrite-all","offset":"1","bytes":"aGk="}"#;
        let frame =
            crate::tolerant::from_slice::<AttachStreamFrame>(document).expect("tolerant decode");
        assert_eq!(frame.kind, AttachStreamFrameKind::Unknown);
        assert!(
            frame.validate().is_ok(),
            "an unknown frame accepts any shape"
        );
    }

    #[test]
    fn unknown_kind_is_rejected_by_plain_decode() {
        let document = br#"{"kind":"rewrite-all"}"#;
        let error = serde_json::from_slice::<AttachStreamFrame>(document)
            .expect_err("plain decode refuses an unknown kind");
        assert!(
            error.to_string().contains("rewrite-all"),
            "the refusal names the unknown kind: {error}"
        );
    }

    #[test]
    fn snapshot_frame_carries_metadata_and_fragment() {
        let snapshot = AttachSnapshot {
            watermark: OutputOffset::new(7),
            dimensions: dimensions(),
            cursor: TerminalCursor {
                row: 0,
                col: 3,
                visible: true,
            },
            alternate_screen: false,
            model: Some(ScreenModelId::Vt100),
            format_version: Some(1),
            title: None,
            progress: None,
            visible_lines: vec!["line".to_owned()],
        };
        let frame = AttachStreamFrame::with_payload(
            AttachStreamFrameKind::Snapshot {
                snapshot: Box::new(snapshot),
                fragment: Some(AttachRepaintFragment {
                    offset: 3,
                    total_bytes: 6,
                }),
            },
            b"\x1b[2J",
        )
        .expect("frame");
        let encoded = frame.encode().expect("encode");
        let decoded = AttachStreamFrame::decode(&mut encoded.as_slice()).expect("decode");
        let AttachStreamFrameKind::Snapshot { snapshot, fragment } = &decoded.kind else {
            panic!("expected a snapshot frame");
        };
        assert_eq!(snapshot.watermark, OutputOffset::new(7));
        assert_eq!(snapshot.dimensions, dimensions());
        assert_eq!(
            fragment,
            &Some(AttachRepaintFragment {
                offset: 3,
                total_bytes: 6
            })
        );
        assert_eq!(decoded.payload(), b"\x1b[2J".to_vec());
    }

    #[test]
    fn a_snapshot_frame_without_fragment_decodes_for_an_older_sender() {
        let document = br#"{"kind":"snapshot","snapshot":{"watermark":"7","dimensions":{"cols":80,"rows":24},"cursor":{"row":0,"col":3,"visible":true},"alternate_screen":false,"visible_lines":["line"]},"bytes":"G1sySg=="}"#;
        let frame = AttachStreamFrame::decode_document(document).expect("decode without fragment");
        let AttachStreamFrameKind::Snapshot { fragment, .. } = &frame.kind else {
            panic!("expected a snapshot frame");
        };
        assert_eq!(*fragment, None);
        // And a tolerant decode keeps the same default.
        let tolerant = crate::tolerant::from_slice::<AttachStreamFrame>(document)
            .expect("tolerant decode without fragment");
        let AttachStreamFrameKind::Snapshot { fragment, .. } = &tolerant.kind else {
            panic!("expected a snapshot frame");
        };
        assert_eq!(*fragment, None);
        tolerant.validate().expect("payload present");
    }
}
