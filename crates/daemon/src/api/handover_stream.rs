//! The connection that carries one part of a move.
//!
//! The client sends the attach prelude with a move stream id. The daemon
//! checks that the caller is the peer the id was minted for and is still on the
//! `receive` list, answers one line that it is ready, reads exactly the bytes
//! the part still misses and answers one line with the result.

// Rust guideline compliant 2026-06-26

use std::io;

use futures::SinkExt as _;
use protocol::{HandoverStreamReply, ProtocolError, Response};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::mpsc;
use tokio_util::codec::{Framed, LinesCodec};

use super::audit;
use super::connections::{Connection, ConnectionState};
use super::handler::{self, DaemonState};
use crate::session::{content_error, OpenStream};

/// Bytes read from the connection at once.
const READ_CHUNK_BYTES: usize = 64 * 1024;
/// Chunks waiting for the disk.
const WRITE_QUEUE: usize = 4;

/// Serves the connection that redeemed `stream_id`.
pub(super) async fn run<S>(
    framed: Framed<S, LinesCodec>,
    state: &DaemonState,
    stream_id: String,
    connection: &Connection,
) -> Result<(), io::Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let mut framed = framed;
    let caller = audit::Caller::of(state);
    let opened = match open(state, &stream_id).await {
        Ok(opened) => opened,
        Err(error) => {
            audit::record_move_stream(caller, None, Some(error.code.as_str()));
            return reply(&mut framed, &stream_id, Err(error)).await;
        }
    };
    let session_id = opened.pending.session_id.clone();
    connection.set_state(ConnectionState::Request("handover.stream".to_owned()));
    reply(
        &mut framed,
        &stream_id,
        Ok(HandoverStreamReply {
            received: opened.offset,
            complete: false,
        }),
    )
    .await?;
    let outcome = receive(&mut framed, state, opened, connection).await;
    audit::record_move_stream(
        caller,
        Some(session_id.0.as_str()),
        outcome.as_ref().err().map(|error| error.code.as_str()),
    );
    reply(&mut framed, &stream_id, outcome).await
}

/// Admits the caller and opens the part its stream id stands for.
async fn open(state: &DaemonState, stream_id: &str) -> Result<OpenStream, ProtocolError> {
    let pending = state.sessions.take_move_stream(stream_id)?;
    // The port differs from the control connection's; the peer must not.
    let caller = handler::admitted_move_source(state, &pending.source.host_id).await?;
    if caller.overlay != pending.source.overlay || caller.peer_id != pending.source.peer_id {
        return Err(ProtocolError::move_peer_not_allowed("another_peer"));
    }
    let root = handler::move_staging_root(state)?;
    state.sessions.begin_move_stream(pending, root).await
}

/// Writes the bytes of the part, then verifies and records it.
async fn receive<S>(
    framed: &mut Framed<S, LinesCodec>,
    state: &DaemonState,
    opened: OpenStream,
    connection: &Connection,
) -> Result<HandoverStreamReply, ProtocolError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let OpenStream {
        pending,
        mut writer,
        offset,
        mut remaining,
        cancel,
        slot,
    } = opened;
    let idle = state.sessions.move_stream_idle_timeout();
    let (chunks, mut queued) = mpsc::channel::<Vec<u8>>(WRITE_QUEUE);
    // The writer keeps the move's place until the disk work ends.
    let disk = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let mut received = offset;
        while let Some(chunk) = queued.blocking_recv() {
            writer.write(&chunk)?;
            received += chunk.len() as u64;
        }
        if received == offset + remaining {
            writer.finish()?;
        }
        Ok::<(), crate::checkpoint::ContentError>(())
    });
    // Bytes sent right after the prelude are already in the codec's buffer.
    let mut early = std::mem::take(framed.read_buffer_mut()).to_vec();
    let mut failure = None;
    let mut buffer = vec![0_u8; READ_CHUNK_BYTES];
    while remaining > 0 {
        let chunk = if early.is_empty() {
            let wanted = usize::try_from(remaining)
                .map_or(READ_CHUNK_BYTES, |left| left.min(READ_CHUNK_BYTES));
            let read = tokio::select! {
                biased;
                () = cancel.cancelled() => Err("move_stream_replaced"),
                () = connection.token().cancelled() => Err("daemon_shutting_down"),
                read = tokio::time::timeout(idle, framed.get_mut().read(&mut buffer[..wanted])) => {
                    match read {
                        Ok(Ok(0) | Err(_)) => Err("move_stream_cut"),
                        Ok(Ok(length)) => Ok(length),
                        Err(_elapsed) => Err("move_stream_idle"),
                    }
                }
            };
            match read {
                Ok(length) => buffer[..length].to_vec(),
                Err(code) => {
                    failure = Some(code);
                    break;
                }
            }
        } else {
            std::mem::take(&mut early)
        };
        let Some(left) = remaining.checked_sub(chunk.len() as u64) else {
            failure = Some("move_stream_too_long");
            break;
        };
        if chunks.send(chunk).await.is_err() {
            break;
        }
        remaining = left;
    }
    drop(chunks);
    disk.await
        .map_err(|_joined| stream_failure("move_staging_failed"))?
        .map_err(|error| content_error(&error))?;
    if let Some(code) = failure {
        return Err(stream_failure(code));
    }
    let root = handler::move_staging_root(state)?;
    state.sessions.finish_move_part(&pending, root).await?;
    Ok(HandoverStreamReply {
        received: pending.size(),
        complete: true,
    })
}

fn stream_failure(code: &'static str) -> ProtocolError {
    ProtocolError::new(
        protocol::ErrorClass::Daemon,
        code,
        "the part did not arrive; open it again to resume",
        None,
    )
}

/// Sends one response line.
async fn reply<S>(
    framed: &mut Framed<S, LinesCodec>,
    stream_id: &str,
    outcome: Result<HandoverStreamReply, ProtocolError>,
) -> Result<(), io::Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let response = match outcome {
        Ok(reply) => Response::ok(
            protocol::PROTOCOL_VERSION,
            stream_id,
            serde_json::to_value(reply).map_err(io::Error::other)?,
        ),
        Err(error) => Response::err(protocol::PROTOCOL_VERSION, stream_id, error),
    }
    .map_err(io::Error::other)?;
    framed
        .send(handler::serialize_response(&response))
        .await
        .map_err(|error| io::Error::other(error.to_string()))?;
    framed.get_mut().flush().await
}
