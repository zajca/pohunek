//! Sending one part of a session move, between daemons.

use protocol::HandoverStreamReply;
use tokio::io::BufReader;
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _,
};

use crate::{ClientError, RawStream};

/// What a part is read from.
type Content<'a> = &'a mut (dyn AsyncRead + Unpin + Send);

impl RawStream {
    /// Sends the bytes of one part of a move on this stream, whose attach
    /// prelude named a move stream: waits until the target is ready, writes
    /// `content` and returns the target's answer. `content` holds exactly the
    /// bytes the target still misses.
    ///
    /// # Errors
    ///
    /// The target's refusal, or an I/O failure; a new `handover.open` then says
    /// where to resume.
    pub async fn send_move_part(
        self,
        content: Content<'_>,
    ) -> Result<HandoverStreamReply, ClientError> {
        match self {
            RawStream::Local(stream) => send(stream, content).await,
            RawStream::Remote(stream) => send(stream, content).await,
            RawStream::Ssh(stream) => send(stream, content).await,
        }
    }
}

async fn send<S>(stream: S, content: Content<'_>) -> Result<HandoverStreamReply, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut stream = BufReader::new(stream);
    answer(&mut stream).await?;
    tokio::io::copy(content, stream.get_mut()).await?;
    stream.get_mut().flush().await?;
    answer(&mut stream).await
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
