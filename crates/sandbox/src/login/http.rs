//! Strict HTTP/1.1 framing for the jailed login proxy role.
//!
//! One request is read from each guest connection and one response is read
//! from each upstream connection. The parser refuses the framing ambiguities
//! that request smuggling relies on: absolute-form targets, `CONNECT`,
//! `Upgrade`, folded headers, duplicate `Content-Length`, transfer encodings
//! and oversized header blocks or bodies.

// Rust guideline compliant 2026-12-22

use std::io::{self, Read};
use std::str;

/// Largest accepted header block, in bytes.
pub const MAX_HEADER_BYTES: usize = 64 * 1024;
/// Largest accepted request body, in bytes.
pub const MAX_BODY_BYTES: u64 = 64 * 1024 * 1024;
/// Most headers one message may carry.
pub const MAX_HEADERS: usize = 64;

/// Bytes read from a stream at a time.
const READ_CHUNK: usize = 4 * 1024;
/// Marks the end of an HTTP head.
const HEADER_END: &[u8] = b"\r\n\r\n";

/// One parsed guest request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Request {
    /// Request method, as written.
    pub method: String,
    /// Raw request target, compared against the route allowlist unchanged.
    pub target: String,
    /// Lower-case header names with trimmed values, in arrival order.
    pub headers: Vec<(String, String)>,
    /// Complete request body.
    pub body: Vec<u8>,
}

impl Request {
    /// The first value of `name`, compared case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// The head of one upstream response, before its body.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResponseHead {
    /// Three-digit status code.
    pub status: u16,
    /// Reason phrase, empty when the upstream sent none.
    pub reason: String,
    /// Lower-case header names with trimmed values, in arrival order.
    pub headers: Vec<(String, String)>,
}

impl ResponseHead {
    /// Whether any header named `name` is present, compared case-insensitively.
    #[must_use]
    pub fn has_header(&self, name: &str) -> bool {
        self.headers
            .iter()
            .any(|(header, _)| header.eq_ignore_ascii_case(name))
    }

    /// All values of header `name`, compared case-insensitively.
    pub fn header_values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.headers
            .iter()
            .filter(move |(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Why a message could not be accepted.
#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    /// The underlying stream failed.
    #[error("HTTP stream I/O error: {0}")]
    Io(#[from] io::Error),
    /// The message framing is invalid or ambiguous.
    #[error("malformed HTTP message: {0}")]
    Malformed(&'static str),
    /// The header block exceeds [`MAX_HEADER_BYTES`].
    #[error("HTTP header block exceeds {MAX_HEADER_BYTES} bytes")]
    HeaderTooLarge,
    /// The request body exceeds [`MAX_BODY_BYTES`].
    #[error("HTTP request body exceeds {MAX_BODY_BYTES} bytes")]
    BodyTooLarge,
}

/// Reads one strict HTTP/1.1 request from `reader`.
///
/// Only `Content-Length` body framing is accepted, `HTTP/1.1` only, relative
/// targets only, and no `Upgrade` or folded header. Bytes after the request
/// body stay unread on `reader`.
pub fn read_request(reader: &mut impl Read) -> Result<Request, HttpError> {
    let (head, leftover) = read_head_bytes(reader)?;
    check_header_lines(&head)?;
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut parsed = httparse::Request::new(&mut headers);
    match parsed.parse(&head) {
        Ok(httparse::Status::Complete(_)) => {}
        Ok(httparse::Status::Partial) => {
            return Err(HttpError::Malformed("incomplete request head"));
        }
        Err(error) => return Err(parse_error(error)),
    }
    if parsed.version != Some(1) {
        return Err(HttpError::Malformed("only HTTP/1.1 is supported"));
    }
    let method = parsed
        .method
        .ok_or(HttpError::Malformed("missing request method"))?;
    if method == "CONNECT" {
        return Err(HttpError::Malformed("CONNECT is not allowed"));
    }
    let target = parsed
        .path
        .ok_or(HttpError::Malformed("missing request target"))?;
    if !target.starts_with('/') || target.contains('#') {
        return Err(HttpError::Malformed(
            "only origin-form request targets are allowed",
        ));
    }
    let mut list = collect_headers(parsed.headers.iter())?;
    let mut content_length: Option<u64> = None;
    for (name, value) in &list {
        match name.as_str() {
            "content-length" => {
                if content_length.is_some() {
                    return Err(HttpError::Malformed("two content-length headers"));
                }
                content_length = Some(parse_content_length(value)?);
            }
            "transfer-encoding" => {
                return Err(HttpError::Malformed("transfer-encoding is not supported"));
            }
            "upgrade" => return Err(HttpError::Malformed("upgrade is not supported")),
            "connection" if connection_names_upgrade(value) => {
                return Err(HttpError::Malformed("upgrade is not supported"));
            }
            _ => {}
        }
    }
    let body = read_body(reader, content_length, &leftover)?;
    // Keep the list in a deterministic lower-case form after the parse borrow.
    list.shrink_to_fit();
    Ok(Request {
        method: method.to_owned(),
        target: target.to_owned(),
        headers: list,
        body,
    })
}

/// Reads one upstream response head and returns it with the body bytes already
/// buffered behind it.
pub fn read_response_head(reader: &mut impl Read) -> Result<(ResponseHead, Vec<u8>), HttpError> {
    let (head, leftover) = read_head_bytes(reader)?;
    check_header_lines(&head)?;
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut parsed = httparse::Response::new(&mut headers);
    match parsed.parse(&head) {
        Ok(httparse::Status::Complete(_)) => {}
        Ok(httparse::Status::Partial) => {
            return Err(HttpError::Malformed("incomplete response head"));
        }
        Err(error) => return Err(parse_error(error)),
    }
    if !matches!(parsed.version, Some(0 | 1)) {
        return Err(HttpError::Malformed("unsupported HTTP version"));
    }
    let status = parsed
        .code
        .ok_or(HttpError::Malformed("missing response status"))?;
    let reason = parsed.reason.unwrap_or("").trim().to_owned();
    let list = collect_headers(parsed.headers.iter())?;
    Ok((
        ResponseHead {
            status,
            reason,
            headers: list,
        },
        leftover,
    ))
}

fn parse_error(error: httparse::Error) -> HttpError {
    match error {
        httparse::Error::TooManyHeaders => HttpError::Malformed("too many headers"),
        _ => HttpError::Malformed("invalid HTTP syntax"),
    }
}

fn read_head_bytes(reader: &mut impl Read) -> Result<(Vec<u8>, Vec<u8>), HttpError> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; READ_CHUNK];
    loop {
        if let Some(index) = find_header_end(&buffer) {
            if index > MAX_HEADER_BYTES {
                return Err(HttpError::HeaderTooLarge);
            }
            let head = buffer[..index + HEADER_END.len()].to_vec();
            let leftover = buffer[index + HEADER_END.len()..].to_vec();
            return Ok((head, leftover));
        }
        if buffer.len() > MAX_HEADER_BYTES {
            return Err(HttpError::HeaderTooLarge);
        }
        let read = reader.read(&mut chunk)?;
        if read == 0 {
            return Err(HttpError::Malformed(
                "stream closed before the header block ended",
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer
        .windows(HEADER_END.len())
        .position(|window| window == HEADER_END)
}

fn check_header_lines(head: &[u8]) -> Result<(), HttpError> {
    for (index, line) in head.split(|&byte| byte == b'\n').enumerate() {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.contains(&b'\r') {
            return Err(HttpError::Malformed("bare carriage return in head"));
        }
        if line.starts_with(b" ") || line.starts_with(b"\t") {
            return Err(HttpError::Malformed("folded header line"));
        }
        if index == 0 && line.is_empty() {
            return Err(HttpError::Malformed("empty start line"));
        }
    }
    Ok(())
}

fn collect_headers<'a, I>(headers: I) -> Result<Vec<(String, String)>, HttpError>
where
    I: Iterator<Item = &'a httparse::Header<'a>>,
{
    let mut list = Vec::new();
    for header in headers {
        let name = header.name;
        if name.is_empty() {
            return Err(HttpError::Malformed("empty header name"));
        }
        let value = str::from_utf8(header.value)
            .map_err(|_utf8| HttpError::Malformed("non-ASCII header value"))?;
        let value = value.trim_matches([' ', '\t']);
        if !value
            .bytes()
            .all(|byte| byte == b'\t' || (0x20..=0x7e).contains(&byte))
        {
            return Err(HttpError::Malformed("control character in header value"));
        }
        list.push((name.to_ascii_lowercase(), value.to_owned()));
    }
    Ok(list)
}

fn parse_content_length(value: &str) -> Result<u64, HttpError> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(HttpError::Malformed("invalid content-length"));
    }
    let length = value
        .parse::<u64>()
        .map_err(|_overflow| HttpError::Malformed("invalid content-length"))?;
    if length > MAX_BODY_BYTES {
        return Err(HttpError::BodyTooLarge);
    }
    Ok(length)
}

fn connection_names_upgrade(value: &str) -> bool {
    value
        .split(',')
        .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
}

fn read_body(
    reader: &mut impl Read,
    content_length: Option<u64>,
    leftover: &[u8],
) -> Result<Vec<u8>, HttpError> {
    let Some(length) = content_length else {
        return Ok(Vec::new());
    };
    let length = usize::try_from(length).map_err(|_overflow| HttpError::BodyTooLarge)?;
    let mut body = Vec::with_capacity(length.min(READ_CHUNK * 16));
    let from_leftover = leftover.len().min(length);
    body.extend_from_slice(&leftover[..from_leftover]);
    let mut remaining = length - from_leftover;
    let mut chunk = [0u8; READ_CHUNK];
    while remaining > 0 {
        let want = remaining.min(READ_CHUNK);
        let read = reader.read(&mut chunk[..want])?;
        if read == 0 {
            return Err(HttpError::Malformed(
                "stream closed before the request body ended",
            ));
        }
        body.extend_from_slice(&chunk[..read]);
        remaining -= read;
    }
    Ok(body)
}
