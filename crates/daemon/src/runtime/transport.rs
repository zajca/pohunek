//! Transport seam between the daemon client and a durable session worker.
//!
//! Release builds compile only the `Unix` variant. With `test-util`, the `Sim`
//! variant routes control and data connections through an in-memory
//! [`pohunek_worker_protocol::sim::SimNetwork`].

// Rust guideline compliant 2026-06-26

use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;

use super::client::WorkerError;

/// Connected daemon-to-worker byte stream.
#[derive(Debug)]
pub enum WorkerStream {
    /// Native Unix domain stream.
    Unix(UnixStream),
    /// Deterministic in-memory stream (only under `test-util`).
    #[cfg(feature = "test-util")]
    Sim(pohunek_worker_protocol::sim::SimStream),
}

impl WorkerStream {
    /// Splits the stream into independent read and write halves.
    #[must_use]
    pub fn into_split(self) -> (WorkerReadHalf, WorkerWriteHalf) {
        match self {
            Self::Unix(stream) => {
                let (read, write) = stream.into_split();
                (WorkerReadHalf::Unix(read), WorkerWriteHalf::Unix(write))
            }
            #[cfg(feature = "test-util")]
            Self::Sim(stream) => {
                let (read, write) = stream.into_split();
                (WorkerReadHalf::Sim(read), WorkerWriteHalf::Sim(write))
            }
        }
    }
}

impl From<UnixStream> for WorkerStream {
    fn from(stream: UnixStream) -> Self {
        Self::Unix(stream)
    }
}

#[cfg(feature = "test-util")]
impl From<pohunek_worker_protocol::sim::SimStream> for WorkerStream {
    fn from(stream: pohunek_worker_protocol::sim::SimStream) -> Self {
        Self::Sim(stream)
    }
}

impl AsyncRead for WorkerStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Unix(stream) => Pin::new(stream).poll_read(cx, buf),
            #[cfg(feature = "test-util")]
            Self::Sim(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for WorkerStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            Self::Unix(stream) => Pin::new(stream).poll_write(cx, buf),
            #[cfg(feature = "test-util")]
            Self::Sim(stream) => Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Unix(stream) => Pin::new(stream).poll_flush(cx),
            #[cfg(feature = "test-util")]
            Self::Sim(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Unix(stream) => Pin::new(stream).poll_shutdown(cx),
            #[cfg(feature = "test-util")]
            Self::Sim(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

/// Independent read half of a [`WorkerStream`].
#[derive(Debug)]
pub enum WorkerReadHalf {
    /// Native Unix socket read half.
    Unix(OwnedReadHalf),
    /// Simulated read half (only under `test-util`).
    #[cfg(feature = "test-util")]
    Sim(pohunek_worker_protocol::sim::SimReadHalf),
}

impl AsyncRead for WorkerReadHalf {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Unix(half) => Pin::new(half).poll_read(cx, buf),
            #[cfg(feature = "test-util")]
            Self::Sim(half) => Pin::new(half).poll_read(cx, buf),
        }
    }
}

/// Independent write half of a [`WorkerStream`].
#[derive(Debug)]
pub enum WorkerWriteHalf {
    /// Native Unix socket write half.
    Unix(OwnedWriteHalf),
    /// Simulated write half (only under `test-util`).
    #[cfg(feature = "test-util")]
    Sim(pohunek_worker_protocol::sim::SimWriteHalf),
}

impl AsyncWrite for WorkerWriteHalf {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            Self::Unix(half) => Pin::new(half).poll_write(cx, buf),
            #[cfg(feature = "test-util")]
            Self::Sim(half) => Pin::new(half).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Unix(half) => Pin::new(half).poll_flush(cx),
            #[cfg(feature = "test-util")]
            Self::Sim(half) => Pin::new(half).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Unix(half) => Pin::new(half).poll_shutdown(cx),
            #[cfg(feature = "test-util")]
            Self::Sim(half) => Pin::new(half).poll_shutdown(cx),
        }
    }
}

/// Out-of-band handle that shuts down both directions of a worker connection.
#[derive(Debug, Clone)]
pub(crate) enum ConnectionCloser {
    /// Duplicate descriptor of a Unix control socket.
    Unix(Arc<std::os::fd::OwnedFd>),
    /// Handle to a simulated duplex link.
    #[cfg(feature = "test-util")]
    Sim(pohunek_worker_protocol::sim::SimCloser),
}

impl ConnectionCloser {
    /// Shuts both directions down so the peer observes EOF immediately.
    pub(crate) fn shut_down(&self) {
        match self {
            Self::Unix(socket) => match socket.try_clone() {
                Ok(duplicate) => {
                    if let Err(error) = std::os::unix::net::UnixStream::from(duplicate)
                        .shutdown(std::net::Shutdown::Both)
                    {
                        tracing::debug!(
                            error = %error,
                            "shutting the worker control socket down failed"
                        );
                    }
                }
                Err(error) => {
                    tracing::debug!(
                        error = %error,
                        "duplicating the worker control socket failed"
                    );
                }
            },
            #[cfg(feature = "test-util")]
            Self::Sim(closer) => closer.shut_down(),
        }
    }

    /// Returns `(send_bytes, recv_bytes)` granted to the connection.
    pub(crate) fn buffer_bytes(&self, socket_path: &Path) -> Result<(usize, usize), WorkerError> {
        match self {
            Self::Unix(fd) => {
                let socket = socket2::SockRef::from(fd.as_ref());
                let read = |source| WorkerError::Socket {
                    path: socket_path.to_path_buf(),
                    source,
                };
                Ok((
                    socket.send_buffer_size().map_err(read)?,
                    socket.recv_buffer_size().map_err(read)?,
                ))
            }
            #[cfg(feature = "test-util")]
            Self::Sim(closer) => Ok(closer.buffer_bytes()),
        }
    }

    /// Returns the simulated link identifier when connected over `SimNetwork`.
    #[cfg(feature = "test-util")]
    #[expect(
        dead_code,
        reason = "used by Slice 1 simulation tests and Slice 2 adoption tests"
    )]
    pub(crate) fn sim_link_id(&self) -> Option<u64> {
        match self {
            Self::Unix(_) => None,
            Self::Sim(closer) => Some(closer.link_id()),
        }
    }
}

/// Connector selecting real Unix sockets or a simulated network.
#[derive(Debug, Clone, Default)]
pub enum WorkerDialer {
    /// Connect over real Unix domain sockets.
    #[default]
    Unix,
    /// Connect over an in-memory [`pohunek_worker_protocol::sim::SimNetwork`].
    #[cfg(feature = "test-util")]
    Sim(pohunek_worker_protocol::sim::SimNetwork),
}

impl PartialEq for WorkerDialer {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Unix, Self::Unix) => true,
            #[cfg(feature = "test-util")]
            (Self::Sim(a), Self::Sim(b)) => pohunek_worker_protocol::sim::SimNetwork::ptr_eq(a, b),
            #[cfg(feature = "test-util")]
            _ => false,
        }
    }
}

impl Eq for WorkerDialer {}

impl WorkerDialer {
    /// Opens one stream and its out-of-band closer to `socket_path`.
    pub(crate) async fn dial(
        &self,
        socket_path: &Path,
        socket_buffers: Option<usize>,
    ) -> Result<(WorkerStream, ConnectionCloser), WorkerError> {
        match self {
            Self::Unix => {
                let stream = UnixStream::connect(socket_path).await.map_err(|source| {
                    WorkerError::Socket {
                        path: socket_path.to_path_buf(),
                        source,
                    }
                })?;
                if let Some(bytes) = socket_buffers {
                    let sock = socket2::SockRef::from(&stream);
                    sock.set_send_buffer_size(bytes)
                        .and_then(|()| sock.set_recv_buffer_size(bytes))
                        .map_err(|source| WorkerError::Socket {
                            path: socket_path.to_path_buf(),
                            source,
                        })?;
                }
                let fd = std::os::fd::AsFd::as_fd(&stream)
                    .try_clone_to_owned()
                    .map(Arc::new)
                    .map_err(|source| WorkerError::Socket {
                        path: socket_path.to_path_buf(),
                        source,
                    })?;
                Ok((WorkerStream::Unix(stream), ConnectionCloser::Unix(fd)))
            }
            #[cfg(feature = "test-util")]
            Self::Sim(network) => {
                let (stream, closer) =
                    network
                        .dial(socket_path, socket_buffers)
                        .map_err(|source| WorkerError::Socket {
                            path: socket_path.to_path_buf(),
                            source,
                        })?;
                Ok((WorkerStream::Sim(stream), ConnectionCloser::Sim(closer)))
            }
        }
    }
}
