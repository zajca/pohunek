//! Sending one part of a session move, between daemons.

use std::future::Future;
use std::time::Duration;

use protocol::HandoverStreamReply;
use tokio::io::BufReader;
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _,
};

use crate::{ClientError, RawStream};

/// Bytes of a part written at once.
const CHUNK_BYTES: usize = 64 * 1024;

/// What a part is read from.
type Content<'a> = &'a mut (dyn AsyncRead + Unpin + Send);

impl RawStream {
    /// Sends the bytes of one part of a move on this stream, whose attach
    /// prelude named a move stream: waits until the target is ready, writes
    /// `content` and returns the target's answer. `content` holds exactly the
    /// bytes the target still misses. A target that neither takes bytes nor
    /// answers for `idle` ends the call; a long part that moves does not.
    ///
    /// # Errors
    ///
    /// The target's refusal, or an I/O failure; a new `handover.open` then says
    /// where to resume.
    pub async fn send_move_part(
        self,
        content: Content<'_>,
        idle: Duration,
    ) -> Result<HandoverStreamReply, ClientError> {
        match self {
            RawStream::Local(stream) => send(stream, content, idle).await,
            RawStream::Remote(stream) => send(stream, content, idle).await,
            RawStream::Ssh(stream) => send(stream, content, idle).await,
        }
    }
}

async fn send<S>(
    stream: S,
    content: Content<'_>,
    idle: Duration,
) -> Result<HandoverStreamReply, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut stream = BufReader::new(stream);
    within(idle, answer(&mut stream)).await?;
    let mut chunk = vec![0_u8; CHUNK_BYTES];
    loop {
        let read = content.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        within(idle, async {
            Ok(stream.get_mut().write_all(&chunk[..read]).await?)
        })
        .await?;
    }
    within(idle, async { Ok(stream.get_mut().flush().await?) }).await?;
    within(idle, answer(&mut stream)).await
}

/// `step` of a part stream, which may wait for the target no longer than
/// `idle`.
async fn within<T>(
    idle: Duration,
    step: impl Future<Output = Result<T, ClientError>>,
) -> Result<T, ClientError> {
    tokio::time::timeout(idle, step)
        .await
        .map_err(|_silent| std::io::Error::from(std::io::ErrorKind::TimedOut))?
}

/// Reads one response line of a part stream.
async fn answer<S>(stream: &mut BufReader<S>) -> Result<HandoverStreamReply, ClientError>
where
    S: AsyncRead + Unpin,
{
    let mut line = String::new();
    let mut bounded = stream.take(protocol::MAX_CONTROL_LINE_BYTES as u64);
    if bounded.read_line(&mut line).await? == 0 {
        return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
    }
    let response: protocol::Response = serde_json::from_str(&line)?;
    Ok(serde_json::from_value(response.into_result()?)?)
}
