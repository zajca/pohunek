//! Single owner of the terminal output of an attach.
//!
//! Every writer of the attach loop (stream output, dialog paints, shortcut
//! flushes, terminal restore) appends to one byte queue, and only a dedicated
//! loop arm, `flush` or `shutdown` moves the queue to the terminal. A write
//! never waits for the terminal, so a slow terminal does not keep the loop from
//! reading terminal input, and a partially written chunk is only ever the head
//! of the queue, so dialog escape sequences cannot land inside it. The caller
//! bounds the queue by not reading more stream output while it holds
//! [`OUTPUT_QUEUE_BYTES`].

use std::io;
use std::pin::Pin;
use std::task::{ready, Context, Poll};

use tokio::io::AsyncWrite;

/// Queued bytes at which the caller stops reading stream output.
pub(super) const OUTPUT_QUEUE_BYTES: usize = 32 * 1024;

#[derive(Debug)]
pub(super) struct BufferedOutput<O> {
    inner: O,
    queue: Vec<u8>,
    /// Queue bytes the terminal already took.
    written: usize,
    /// Bytes the terminal took whose flush has not completed.
    ///
    /// A flush is what puts the bytes on the terminal, and an async writer may
    /// accept bytes in one poll and finish their flush in a later one. Reporting
    /// those bytes as already written would let the caller stop draining while
    /// the terminal still owes the output, so they stay counted until the flush
    /// resolves.
    flush_owed: usize,
}

impl<O: AsyncWrite + Unpin> BufferedOutput<O> {
    pub(super) fn new(inner: O) -> Self {
        Self {
            inner,
            queue: Vec::new(),
            written: 0,
            flush_owed: 0,
        }
    }

    /// Bytes queued for the terminal, a flush still owed included.
    pub(super) fn queued(&self) -> usize {
        let queued = self.queue.len() - self.written;
        queued + self.flush_owed
    }

    /// Writes the queue to the terminal and flushes it. Cancel-safe: the
    /// progress lives in the queue, and bytes a pending flush still owes stay
    /// counted as queued until the flush resolves.
    pub(super) async fn drain(&mut self) -> io::Result<()> {
        std::future::poll_fn(|cx| self.poll_drain(cx)).await
    }

    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.written < self.queue.len() {
            let taken =
                ready!(Pin::new(&mut self.inner).poll_write(cx, &self.queue[self.written..]))?;
            if taken == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.written += taken;
            self.flush_owed += taken;
            if self.written >= OUTPUT_QUEUE_BYTES {
                self.queue.drain(..self.written);
                self.written = 0;
            }
        }
        if self.flush_owed > 0 {
            ready!(Pin::new(&mut self.inner).poll_flush(cx))?;
            self.flush_owed = 0;
        }
        self.queue.clear();
        self.written = 0;
        Poll::Ready(Ok(()))
    }
}

impl<O: AsyncWrite + Unpin> AsyncWrite for BufferedOutput<O> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        self.queue.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_drain(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.poll_drain(cx))?;
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll, Waker};

    use tokio::io::AsyncWrite;

    use super::BufferedOutput;

    /// A terminal that takes writes at once and whose flush waits for a gate.
    #[derive(Default)]
    struct GatedTerminal {
        accepted: Vec<u8>,
        flushes: usize,
        open: bool,
    }

    impl AsyncWrite for GatedTerminal {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.accepted.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            if !self.open {
                return Poll::Pending;
            }
            self.flushes += 1;
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    fn context() -> Context<'static> {
        Context::from_waker(Waker::noop())
    }

    /// A flush that has not finished still owes the terminal the bytes it took,
    /// so `queued` must not report an empty queue: the attach loop drains only
    /// while `queued` is non-zero, and an empty queue abandons the flush, which
    /// leaves the record off the screen (#2652).
    #[test]
    fn a_pending_flush_keeps_its_bytes_queued() {
        let mut output = BufferedOutput::new(GatedTerminal::default());
        let mut cx = context();
        assert!(matches!(
            Pin::new(&mut output).poll_write(&mut cx, b"record"),
            Poll::Ready(Ok(6))
        ));

        assert!(output.poll_drain(&mut cx).is_pending());
        assert_eq!(output.queued(), b"record".len());

        output.inner.open = true;
        assert!(output.poll_drain(&mut cx).is_ready());
        assert_eq!(output.queued(), 0);
        assert_eq!(output.inner.accepted, b"record");
        assert_eq!(output.inner.flushes, 1);
    }

    /// Bytes queued while a flush is owed are queued on top of it, and the
    /// terminal never receives the flushed bytes twice.
    #[test]
    fn a_pending_flush_and_new_output_are_both_queued() {
        let mut output = BufferedOutput::new(GatedTerminal::default());
        let mut cx = context();
        assert!(matches!(
            Pin::new(&mut output).poll_write(&mut cx, b"first"),
            Poll::Ready(Ok(5))
        ));
        assert!(output.poll_drain(&mut cx).is_pending());

        assert!(matches!(
            Pin::new(&mut output).poll_write(&mut cx, b"second"),
            Poll::Ready(Ok(6))
        ));
        assert_eq!(output.queued(), b"firstsecond".len());

        output.inner.open = true;
        assert!(output.poll_drain(&mut cx).is_ready());
        assert_eq!(output.queued(), 0);
        assert_eq!(output.inner.accepted, b"firstsecond");
    }
}
