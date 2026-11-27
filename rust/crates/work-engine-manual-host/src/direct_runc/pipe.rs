use super::{invalid, zero};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::process::Stdio;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputIdentity {
    pub device: u64,
    pub inode: u64,
}

fn pipe() -> io::Result<(File, File)> {
    let mut fds = [-1; 2];
    // SAFETY: pipe2 fills two valid descriptors on success.
    zero(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) })?;
    Ok(unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) })
}

fn access(file: &File, kind: libc::c_int) -> io::Result<InputIdentity> {
    let fd = file.as_raw_fd();
    // SAFETY: both calls operate on a live retained descriptor.
    let status = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if status < 0 || flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let meta = file.metadata()?;
    if flags & libc::FD_CLOEXEC == 0
        || status & libc::O_ACCMODE != kind
        || meta.mode() & libc::S_IFMT != libc::S_IFIFO
    {
        return Err(invalid("unexpected pipe access, inheritance flag or type"));
    }
    Ok(InputIdentity {
        device: meta.dev(),
        inode: meta.ino(),
    })
}

/// The supervisor allocates both ends. The one-use Create descriptor is
/// read-only; nothing can extract or clone the retained write descriptor.
pub struct InputPipe {
    read: Option<File>,
    writer: File,
    identity: InputIdentity,
}

impl InputPipe {
    pub fn new() -> io::Result<Self> {
        let (read, writer) = pipe()?;
        let identity = access(&writer, libc::O_WRONLY)?;
        if access(&read, libc::O_RDONLY)? != identity {
            return Err(invalid("pipe pair differs"));
        }
        Ok(Self {
            read: Some(read),
            writer,
            identity,
        })
    }

    pub(super) fn identity_for_observer(&self) -> InputIdentity {
        self.identity
    }

    pub fn take_create_stdin(&mut self) -> io::Result<Stdio> {
        self.read
            .take()
            .map(Stdio::from)
            .ok_or_else(|| invalid("Create stdin already moved"))
    }

    /// Only after trusted Create has passed its last stdio chown and before
    /// Start; selected UID/GID are in the Host user namespace. Observation of
    /// exact init's FD0, effective credentials/capabilities and exclusion of
    /// other FD duplication routes are STILL required. Never write at this cut.
    pub(crate) fn seal_after_create(
        self,
        expected: InputIdentity,
        receiver_uid: u32,
        receiver_gid: u32,
    ) -> io::Result<SealedInput> {
        // SAFETY: credential getters are side-effect free.
        let (owner, group) = unsafe { (libc::geteuid(), libc::getegid()) };
        if receiver_uid == 0 || receiver_uid == owner || receiver_gid == group {
            return Err(invalid("stdin receiver is not distinct from Host custody"));
        }
        let meta = self.writer.metadata()?;
        // runc may chown to the receiver (group unchanged) or leave Host
        // ownership unchanged. Do not accept unrelated credentials.
        if ![receiver_uid, owner].contains(&meta.uid()) || meta.gid() != group {
            return Err(invalid("unexpected pipe ownership after Create"));
        }
        self.restrict(expected, owner, group)
    }

    fn restrict(self, expected: InputIdentity, owner: u32, group: u32) -> io::Result<SealedInput> {
        if self.read.is_some() || self.identity != expected {
            return Err(invalid("Create stdin not moved or crossed pipe identity"));
        }
        let fd = self.writer.as_raw_fd();
        // SAFETY: fd remains owned. No new open or path traversal. Changing
        // permissions does not remove rights from the inherited read end.
        zero(unsafe { libc::fchown(fd, owner, group) })?;
        zero(unsafe { libc::fchmod(fd, 0) })?;
        let sealed = SealedInput {
            writer: self.writer,
            identity: self.identity,
            owner,
            group,
            spent: false,
        };
        sealed.recheck(expected)?;
        Ok(sealed)
    }
}

/// Host-only retained write end; deliberately no raw fd, production release,
/// or generic Write port. Dropping it closes the endpoint, never reopens it.
pub struct SealedInput {
    writer: File,
    identity: InputIdentity,
    owner: u32,
    group: u32,
    spent: bool,
}

impl SealedInput {
    /// A single nonblocking PIPE_BUF-bounded syscall at the Campaign dispatch
    /// cut. An ambiguous or short result is never retried, even with zero bytes.
    pub(super) fn send_once(&mut self, identity: InputIdentity, bytes: &[u8]) -> io::Result<()> {
        if std::mem::replace(&mut self.spent, true) || !(1..=4096).contains(&bytes.len()) {
            return Err(invalid(
                "sealed stdin send is spent or exceeds the atomic bound",
            ));
        }
        self.recheck(identity)?;
        let fd = self.writer.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        zero(unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) })?;
        let n = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        if n as usize != bytes.len() {
            return Err(invalid("direct pipe write not confirmed"));
        }
        Ok(())
    }

    pub fn recheck(&self, expected: InputIdentity) -> io::Result<()> {
        let meta = self.writer.metadata()?;
        if access(&self.writer, libc::O_WRONLY)? != self.identity
            || self.identity != expected
            || meta.mode() & 0o7777 != 0
            || meta.uid() != self.owner
            || meta.gid() != self.group
        {
            return Err(invalid("sealed stdin ownership, identity or mode changed"));
        }
        Ok(())
    }
}

/// Pumps the separately attributed stdout or stderr stream without waiting on
/// the peer or allowing a full pipe to prevent init exit. Overflow and EOF
/// are separate facts; EOF does not prove retirement. Cap enforced on reads
/// per tick as well as retained content.
pub struct OutputPipe {
    reader: File,
    capture: Vec<u8>,
    overflow: bool,
    eof: bool,
}

impl OutputPipe {
    const CAP: usize = 64 * 1024;

    pub(super) fn identity(&self) -> io::Result<InputIdentity> {
        access(&self.reader, libc::O_RDONLY)
    }

    pub(super) fn reader(&self) -> &File {
        &self.reader
    }

    pub(super) fn from_retained_reader(reader: File) -> io::Result<Self> {
        access(&reader, libc::O_RDONLY)?;
        let f = unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_GETFL) };
        if f < 0 || f & libc::O_NONBLOCK == 0 {
            return Err(invalid("observer capture requires a nonblocking pipe"));
        }
        Ok(Self {
            reader,
            capture: Vec::new(),
            overflow: false,
            eof: false,
        })
    }

    pub fn new() -> io::Result<(Self, Stdio)> {
        Self::pair().map(|(reader, writer)| (reader, writer.into()))
    }

    fn pair() -> io::Result<(Self, File)> {
        let (reader, writer) = pipe()?;
        // SAFETY: reader owns the read end. Writer remains blocking.
        zero(unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) })?;
        Ok((
            Self {
                reader,
                capture: Vec::new(),
                overflow: false,
                eof: false,
            },
            writer,
        ))
    }

    pub fn drain_tick(&mut self) -> io::Result<()> {
        let mut buf = [0; 8192];
        for _ in 0..8 {
            match self.reader.read(&mut buf) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(n) => {
                    let take = n.min(Self::CAP - self.capture.len());
                    self.capture.extend_from_slice(&buf[..take]);
                    self.overflow |= n > take;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    pub fn observation(&self) -> (&[u8], bool, bool) {
        (&self.capture, self.overflow, self.eof)
    }
}

#[cfg(test)]
mod tests;
