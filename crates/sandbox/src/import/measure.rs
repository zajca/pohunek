//! Adding up what a pack would unpack to, without writing any of it.

// Rust guideline compliant 2026-12-23

use std::io::{self, BufRead};

use flate2::{Decompress, FlushDecompress, Status};

use super::Limits;

/// Object types of a pack entry that is a delta against an earlier entry or a
/// named object.
const OFFSET_DELTA: u8 = 6;
const REFERENCE_DELTA: u8 = 7;
/// Room decompressed bytes go to before they are dropped.
const SCRAP_BYTES: usize = 64 * 1024;
/// Most bytes the two sizes at the start of a delta take.
const DELTA_SIZES_BYTES: usize = 20;

/// Reads a whole pack of `hash_bytes`-long ids from `pack` and returns how many
/// bytes its objects take unpacked.
///
/// A delta counts with the size of the object it makes, so a small pack cannot
/// hide a large one.
///
/// # Errors
///
/// Returns `InvalidData`, naming the limit, for a pack beyond `limits`, and for
/// one that is not a pack or ends early.
pub(super) fn unpacked_bytes(
    pack: &mut impl BufRead,
    hash_bytes: usize,
    limits: &Limits,
) -> io::Result<u64> {
    let mut magic = [0; 4];
    pack.read_exact(&mut magic)?;
    let version = read_u32(pack)?;
    if &magic != b"PACK" || !matches!(version, 2 | 3) {
        return Err(invalid("not a git pack"));
    }
    let objects = read_u32(pack)?;
    if objects > limits.objects {
        return Err(invalid(format!("more than {} objects", limits.objects)));
    }
    let too_large = || {
        invalid(format!(
            "more than {} bytes unpacked",
            limits.unpacked_bytes
        ))
    };
    let mut total: u64 = 0;
    let mut scrap = vec![0; SCRAP_BYTES];
    for _ in 0..objects {
        let mut byte = read_byte(pack)?;
        let kind = (byte >> 4) & 7;
        let mut size = u64::from(byte & 0x0f);
        let mut shift = 4;
        while byte & 0x80 != 0 {
            byte = read_byte(pack)?;
            size |= shifted(byte, shift)?;
            shift += 7;
        }
        match kind {
            OFFSET_DELTA => while read_byte(pack)? & 0x80 != 0 {},
            REFERENCE_DELTA => {
                let mut name = [0; 64];
                pack.read_exact(&mut name[..hash_bytes])?;
            }
            1..=4 => {}
            _ => return Err(invalid("an object of an unknown type")),
        }
        if size > limits.unpacked_bytes {
            return Err(too_large());
        }
        let start = inflate(pack, size, &mut scrap)?;
        let made = if matches!(kind, OFFSET_DELTA | REFERENCE_DELTA) {
            delta_result(&start)?
        } else {
            size
        };
        total = total
            .checked_add(made)
            .filter(|total| *total <= limits.unpacked_bytes)
            .ok_or_else(too_large)?;
    }
    let mut trailer = vec![0; hash_bytes];
    pack.read_exact(&mut trailer)?;
    if !pack.fill_buf()?.is_empty() {
        return Err(invalid("bytes after the pack"));
    }
    Ok(total)
}

/// Decompresses one zlib stream that must give exactly `size` bytes, and
/// returns its first bytes.
fn inflate(from: &mut impl BufRead, size: u64, scrap: &mut [u8]) -> io::Result<Vec<u8>> {
    let mut stream = Decompress::new(true);
    let mut start = Vec::with_capacity(DELTA_SIZES_BYTES);
    loop {
        let input = from.fill_buf()?;
        if input.is_empty() {
            return Err(invalid("the pack ends inside an object"));
        }
        let (read_before, written_before) = (stream.total_in(), stream.total_out());
        let status = stream
            .decompress(input, scrap, FlushDecompress::None)
            .map_err(|_corrupt| invalid("an object does not decompress"))?;
        let read = usize::try_from(stream.total_in() - read_before)
            .map_err(|_overflow| invalid("an object does not decompress"))?;
        let written = usize::try_from(stream.total_out() - written_before)
            .map_err(|_overflow| invalid("an object does not decompress"))?;
        from.consume(read);
        // Stops at once: a stream longer than it says is not read to its end.
        if stream.total_out() > size {
            return Err(invalid("an object is longer than it says"));
        }
        let wanted = DELTA_SIZES_BYTES.saturating_sub(start.len()).min(written);
        start.extend_from_slice(&scrap[..wanted]);
        if status == Status::StreamEnd {
            if stream.total_out() != size {
                return Err(invalid("an object is shorter than it says"));
            }
            return Ok(start);
        }
        if read == 0 && written == 0 {
            return Err(invalid("an object does not decompress"));
        }
    }
}

/// The size a delta makes: the second of the two sizes it starts with.
fn delta_result(start: &[u8]) -> io::Result<u64> {
    let mut bytes = start.iter().copied();
    let mut size = || -> io::Result<u64> {
        let mut size = 0;
        let mut shift = 0;
        loop {
            let byte = bytes.next().ok_or_else(|| invalid("a delta ends early"))?;
            size |= shifted(byte, shift)?;
            shift += 7;
            if byte & 0x80 == 0 {
                return Ok(size);
            }
        }
    };
    size()?;
    size()
}

/// The seven low bits of `byte`, `shift` bits up.
fn shifted(byte: u8, shift: u32) -> io::Result<u64> {
    let bits = u64::from(byte & 0x7f);
    bits.checked_shl(shift)
        .filter(|moved| moved >> shift == bits)
        .ok_or_else(|| invalid("a size beyond 64 bits"))
}

fn read_byte(from: &mut impl BufRead) -> io::Result<u8> {
    let mut byte = [0];
    from.read_exact(&mut byte)?;
    Ok(byte[0])
}

fn read_u32(from: &mut impl BufRead) -> io::Result<u32> {
    let mut bytes = [0; 4];
    from.read_exact(&mut bytes)?;
    Ok(u32::from_be_bytes(bytes))
}

fn invalid(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.into())
}
