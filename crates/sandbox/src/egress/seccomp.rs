//! The system call filter of a process that shares the host's network.
//!
//! Such a process could reach the host's abstract Unix sockets, which no file
//! system hides. After the filter a new socket is only IPv4, IPv6 or netlink
//! route, and neither socket pairs, `io_uring` nor the x32 numbers, which
//! would pass a filter written for the x86-64 numbers, are allowed.

use std::io;

use seccompiler::sock_filter;

/// Classic BPF instructions: load a word of the call's data, compare, return.
const LOAD: u16 = 0x20;
const JUMP_IF_EQUAL: u16 = 0x15;
const JUMP_IF_AT_LEAST: u16 = 0x35;
const RETURN: u16 = 0x06;
/// Where the call's number, architecture and first argument lie.
const NUMBER: u32 = 0;
const ARCHITECTURE: u32 = 4;
const FIRST_ARGUMENT: u32 = 16;
const THIRD_ARGUMENT: u32 = 32;
/// The x86-64 audit architecture.
const X86_64: u32 = 0xc000_003e;
/// Bit that marks an x32 call number.
const X32_BIT: u32 = 0x4000_0000;
/// Verdicts.
const ALLOW: u32 = 0x7fff_0000;
const KILL: u32 = 0x8000_0000;
const DENY: u32 = 0x0005_0000 | 1;
/// Call numbers of x86-64.
const SOCKET: u32 = 41;
const SOCKETPAIR: u32 = 53;
const IO_URING_SETUP: u32 = 425;
const IO_URING_ENTER: u32 = 426;
const IO_URING_REGISTER: u32 = 427;
/// Socket families.
const INET: u32 = 2;
const INET6: u32 = 10;
const NETLINK: u32 = 16;
/// The netlink protocol that lists routes.
const NETLINK_ROUTE: u32 = 0;

const fn statement(code: u16, k: u32) -> sock_filter {
    sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

/// Jumps `yes` or `no` instructions ahead.
const fn jump(code: u16, k: u32, yes: u8, no: u8) -> sock_filter {
    sock_filter {
        code,
        jt: yes,
        jf: no,
        k,
    }
}

/// The program. Each jump's distance counts the instructions it skips.
fn program() -> Vec<sock_filter> {
    vec![
        statement(LOAD, ARCHITECTURE),
        jump(JUMP_IF_EQUAL, X86_64, 1, 0),
        statement(RETURN, KILL),
        statement(LOAD, NUMBER),
        jump(JUMP_IF_AT_LEAST, X32_BIT, 0, 1),
        statement(RETURN, DENY),
        jump(JUMP_IF_EQUAL, SOCKETPAIR, 3, 0),
        jump(JUMP_IF_EQUAL, IO_URING_SETUP, 2, 0),
        jump(JUMP_IF_EQUAL, IO_URING_ENTER, 1, 0),
        jump(JUMP_IF_EQUAL, IO_URING_REGISTER, 0, 1),
        statement(RETURN, DENY),
        jump(JUMP_IF_EQUAL, SOCKET, 1, 0),
        statement(RETURN, ALLOW),
        statement(LOAD, FIRST_ARGUMENT),
        jump(JUMP_IF_EQUAL, INET, 6, 0),
        jump(JUMP_IF_EQUAL, INET6, 5, 0),
        jump(JUMP_IF_EQUAL, NETLINK, 0, 3),
        statement(LOAD, THIRD_ARGUMENT),
        jump(JUMP_IF_EQUAL, NETLINK_ROUTE, 2, 0),
        statement(RETURN, DENY),
        statement(RETURN, DENY),
        statement(RETURN, ALLOW),
    ]
}

/// Restricts the sockets of this thread and of every thread and process it
/// starts, for good. Call it before the first other thread exists.
///
/// # Errors
///
/// Returns an error when the kernel refuses the filter, or on an architecture
/// the filter is not written for.
pub fn restrict_sockets() -> io::Result<()> {
    if !cfg!(target_arch = "x86_64") {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the socket filter is written for x86-64",
        ));
    }
    seccompiler::apply_filter(&program()).map_err(|error| io::Error::other(error.to_string()))
}
