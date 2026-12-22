//! Passing open descriptors to a jailed process over its standard input, so it
//! needs no path to what it serves and opens no Unix socket of its own.

use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;

use rustix::net::{
    recvmsg, sendmsg, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags,
};

/// Most descriptors of one hand-over.
pub(crate) const MAX_DESCRIPTORS: usize = 4;

/// Sends `descriptors` over `peer`.
pub(crate) fn send(peer: &UnixStream, descriptors: &[BorrowedFd<'_>]) -> io::Result<()> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_DESCRIPTORS))];
    let mut ancillary = SendAncillaryBuffer::new(&mut space);
    if !ancillary.push(SendAncillaryMessage::ScmRights(descriptors)) {
        return Err(io::Error::other("no room for the descriptors"));
    }
    sendmsg(
        peer,
        &[IoSlice::new(b"r")],
        &mut ancillary,
        SendFlags::empty(),
    )?;
    Ok(())
}

/// Receives a hand-over of at least `least` descriptors.
///
/// The receivers run no other program, so no descriptor can leak into one.
pub(crate) fn receive(from: impl AsFd, least: usize) -> io::Result<Vec<OwnedFd>> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_DESCRIPTORS))];
    let mut ancillary = RecvAncillaryBuffer::new(&mut space);
    let mut byte = [0];
    recvmsg(
        from,
        &mut [IoSliceMut::new(&mut byte)],
        &mut ancillary,
        RecvFlags::empty(),
    )?;
    let descriptors: Vec<OwnedFd> = ancillary
        .drain()
        .filter_map(|message| match message {
            RecvAncillaryMessage::ScmRights(descriptors) => Some(descriptors),
            _ => None,
        })
        .flatten()
        .collect();
    if descriptors.len() >= least {
        Ok(descriptors)
    } else {
        Err(io::Error::other("the supervisor handed over too little"))
    }
}
