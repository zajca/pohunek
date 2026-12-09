//! Input writer over the PTY master description.

use std::io;
use std::time::{Duration, Instant};

use rustix::event::{poll, PollFd, PollFlags};
use rustix::fd::OwnedFd;

use crate::input::InputWriter;

/// Input writer over the non-blocking PTY master description.
///
/// Output reads need the shared description non-blocking, so a write that
/// meets a full input queue waits for writability. The wait is bounded by the
/// stall passed to each write: control writes are bounded so they can never
/// wedge the control connection, while attach writes pass `None` and wait like
/// a real terminal.
pub(crate) struct MasterWriter {
    inner: Box<dyn io::Write + Send>,
    /// Duplicate of the master used only to wait for writability.
    master: OwnedFd,
}

impl MasterWriter {
    /// Wraps `inner`, waiting for writability on `master`.
    pub(crate) fn new(inner: Box<dyn io::Write + Send>, master: OwnedFd) -> Self {
        Self { inner, master }
    }
}

impl InputWriter for MasterWriter {
    fn write_within(&mut self, buf: &[u8], stall: Option<Duration>) -> io::Result<usize> {
        // The stall window starts at the first refused write. Any accepted byte
        // returns from this call, so each call measures time without progress.
        let mut deadline = None;
        loop {
            match self.inner.write(buf) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let deadline =
                        *deadline.get_or_insert_with(|| stall.map(|stall| Instant::now() + stall));
                    wait_writable(&self.master, deadline)?;
                }
                result => return result,
            }
        }
    }

    /// The master description is non-blocking, so a refused write returns
    /// [`io::ErrorKind::WouldBlock`] instead of parking the caller.
    fn try_write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Waits until the PTY master accepts input or reports why it cannot.
///
/// `deadline` bounds the whole wait, so interrupted or spurious wake-ups
/// continue with the remaining time instead of restarting the bound. `None`
/// waits indefinitely, which only attach writes request.
///
/// # Errors
///
/// Returns an I/O error when `poll` fails or the master reports a hangup or
/// error without writability, so a closed PTY cannot spin its writer. Returns
/// [`io::ErrorKind::TimedOut`] once `deadline` has passed without writability.
fn wait_writable(master: &OwnedFd, deadline: Option<Instant>) -> io::Result<()> {
    loop {
        let timeout = match deadline {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "PTY master accepted no input before the stall bound",
                    ));
                }
                Some(duration_timespec(remaining))
            }
            None => None,
        };
        let mut fds = [PollFd::new(master, PollFlags::OUT)];
        match poll(&mut fds, timeout.as_ref()) {
            Ok(_woken) => {
                let revents = fds[0].revents();
                if revents.contains(PollFlags::OUT) {
                    return Ok(());
                }
                if revents.intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL) {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "PTY master cannot accept input",
                    ));
                }
            }
            Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(io::Error::from(error)),
        }
    }
}

/// Converts a bounded wait into the timespec `poll` expects.
///
/// Callers bound the duration by `WorkerConfig` validation, so the seconds
/// value fits `i64` in practice; the saturating conversion only guards the type.
fn duration_timespec(duration: Duration) -> rustix::event::Timespec {
    rustix::event::Timespec {
        tv_sec: i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        tv_nsec: i64::from(duration.subsec_nanos()),
    }
}
