//! How a transfer crosses the guest's port: chunks, each after its length, and
//! an empty one at the end. The receiver answers one byte once it has stored
//! everything, so the sender knows nothing is left in flight.
//!
//! A transfer that stops before its end is none at all.

// Rust guideline compliant 2026-12-23

use std::io::{self, Read, Write};

/// Largest chunk of a transfer.
const CHUNK_BYTES: usize = 64 * 1024;
/// The receiver's answer for a stored transfer.
const STORED: u8 = 1;

/// What [`receive`] says of a transfer above its limit.
const TOO_LARGE: &str = "the transfer is too large";

/// Whether `error` of [`receive`] is a transfer above its limit.
#[must_use]
pub fn is_too_large(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::InvalidData && error.to_string() == TOO_LARGE
}

/// Sends everything `from` holds over `to` and waits for the receiver's word.
///
/// # Errors
///
/// Returns the error of either stream, and `UnexpectedEof` when the receiver
/// ends without having stored the transfer.
pub fn send(from: &mut impl Read, to: &mut (impl Read + Write)) -> io::Result<()> {
    let mut chunk = vec![0; CHUNK_BYTES];
    loop {
        let read = match from.read(&mut chunk) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            read => read?,
        };
        let length = u32::try_from(read).map_err(io::Error::other)?;
        to.write_all(&length.to_le_bytes())?;
        to.write_all(&chunk[..read])?;
        if read == 0 {
            break;
        }
    }
    to.flush()?;
    let mut answer = [0];
    to.read_exact(&mut answer)?;
    if answer == [STORED] {
        Ok(())
    } else {
        Err(io::Error::other("the transfer was not stored"))
    }
}

/// Copies one transfer of at most `limit` bytes from `from` to `to`, without
/// looking at them. The caller stores it and then calls [`confirm`].
///
/// # Errors
///
/// Returns `InvalidData` beyond `limit`, `UnexpectedEof` for a transfer that
/// stops before its end, and the error of either stream.
pub fn receive(from: &mut impl Read, to: &mut impl Write, limit: u64) -> io::Result<()> {
    let mut chunk = vec![0; CHUNK_BYTES];
    let mut total: u64 = 0;
    loop {
        let mut length = [0; 4];
        from.read_exact(&mut length)?;
        let length = usize::try_from(u32::from_le_bytes(length))
            .ok()
            .filter(|length| *length <= CHUNK_BYTES)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "a chunk is too long"))?;
        if length == 0 {
            return Ok(());
        }
        total = total
            .checked_add(length as u64)
            .filter(|total| *total <= limit)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, TOO_LARGE))?;
        from.read_exact(&mut chunk[..length])?;
        to.write_all(&chunk[..length])?;
    }
}

/// Tells the sender that its transfer is stored.
///
/// # Errors
///
/// Returns the error of the stream.
pub fn confirm(to: &mut impl Write) -> io::Result<()> {
    to.write_all(&[STORED])?;
    to.flush()
}
