use super::invalid;
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, recvmsg, sockopt,
};
use std::io::{self, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;

/// Read the one protected accept from a selected, *not yet reaped* Create
/// child. runc connects as that child, then sends the init's descriptor from
/// its inherited connection (not the connection peer's own pidfd). Call once
/// after readiness, never reaccept or fall back to PID lookup on refusal.
/// The caller still owns private socket placement, lifetime and CLI reap.
pub fn receive_standard_pidfd(
    connection: UnixStream,
    creator_pid: u32,
    creator_uid: u32,
    creator_gid: u32,
) -> io::Result<OwnedFd> {
    let cred = sockopt::socket_peercred(&connection)?;
    if cred.pid.as_raw_nonzero().get() as u32 != creator_pid
        || cred.uid.as_raw() != creator_uid
        || cred.gid.as_raw() != creator_gid
    {
        return Err(invalid("pidfd connection not made by exact Create child"));
    }
    let mut bytes = [0_u8; 9];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(4))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let msg = recvmsg(
        &connection,
        &mut [IoSliceMut::new(&mut bytes)],
        &mut control,
        RecvFlags::CMSG_CLOEXEC | RecvFlags::DONTWAIT,
    )?;
    let mut fd = None;
    for item in control.drain() {
        if let RecvAncillaryMessage::ScmRights(mut fds) = item
            && fd.is_none()
            && let Some(single) = fds.next()
            && fds.next().is_none()
        {
            fd = Some(single);
        } else {
            return Err(invalid("not exactly one transferred init descriptor"));
        }
    }
    if msg
        .flags
        .intersects(ReturnFlags::CTRUNC | ReturnFlags::TRUNC)
        || msg.bytes != 8
        || &bytes[..8] != b"standard"
    {
        return Err(invalid("not the stock standard init descriptor frame"));
    }
    // The connection is consumed, so a second frame cannot supply a second
    // binding. P_PIDFD wait and generation checks validate what fd was sent.
    fd.ok_or_else(|| invalid("missing transferred init descriptor"))
}
