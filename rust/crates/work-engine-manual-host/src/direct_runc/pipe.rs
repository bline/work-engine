use super::{invalid, zero};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::process::Stdio;

// Linux PIPE_BUF. This is the entire encoded wire frame, not the raw task.
pub(super) const ATOMIC_INPUT_BYTES: usize = 4096;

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

    /// The one-init hosted battery's single extra inherited descriptor.
    /// It comes from a second pipe, never the task endpoint. Reserve FD 3
    /// in the child only; parent descriptor numbering remains untouched.
    pub(super) fn take_create_relay(&mut self, task: InputIdentity) -> io::Result<RelayReadEnd> {
        let read = self.read.take().ok_or_else(|| invalid("Create relay already moved"))?;
        if self.identity == task || access(&read, libc::O_RDONLY)? != self.identity {
            return Err(invalid("relay reader crossed task or changed access"));
        }
        // Descriptor 3 may initially hold a different component's CLOEXEC
        // handle. The source must survive up to the final child dup2.
        let fd = unsafe { libc::fcntl(read.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 4) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(RelayReadEnd(unsafe { File::from_raw_fd(fd) }))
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

    pub(super) fn seal_unwritten(
        self,
        expected: InputIdentity,
        principal: super::ReceiverPrincipal,
    ) -> io::Result<UnwrittenInput> {
        self.seal_after_create(expected, principal.uid, principal.gid)
            .map(UnwrittenInput)
    }

    pub(super) fn seal_workspace(
        self,
        expected: InputIdentity,
        principal: super::ReceiverPrincipal,
    ) -> io::Result<WorkspaceInput> {
        self.seal_after_create(expected, principal.uid, principal.gid).map(WorkspaceInput)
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

/// Retained Host reply endpoint after Create observed the exact read end.
/// Unlike FD0, this may carry several replies, but never a task or a
/// lifecycle command. Any uncertain write closes this endpoint by refusal.
pub(super) struct RelayInput {
    sealed: SealedInput,
    failed: bool,
}

impl RelayInput {
    pub(super) fn seal(
        pipe: InputPipe,
        observed: InputIdentity,
        task: InputIdentity,
        principal: super::ReceiverPrincipal,
    ) -> io::Result<Self> {
        if observed == task {
            return Err(invalid("relay observation crossed the task endpoint"));
        }
        let sealed = pipe.seal_after_create(observed, principal.uid, principal.gid)?;
        let fd = sealed.writer.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        zero(unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) })?;
        Ok(Self { sealed, failed: false })
    }

    pub(super) fn recheck(&self, expected: InputIdentity) -> io::Result<()> {
        if self.failed {
            return Err(invalid("direct relay reply endpoint refused"));
        }
        self.sealed.recheck(expected)
    }

    pub(super) fn send(
        &mut self,
        bytes: &[u8],
        mut admit: impl FnMut(&dyn Fn() -> io::Result<usize>) -> io::Result<usize>,
    ) -> io::Result<()> {
        if self.failed {
            return Err(invalid("direct relay reply endpoint refused"));
        }
        self.failed = true;
        validate_relay_reply(bytes)?;
        self.sealed.recheck(self.sealed.identity)?;
        let mut remaining = bytes;
        while !remaining.is_empty() {
            // Only the nonblocking write belongs inside the currentness
            // cut, never the backpressure wait. A failed cut is terminal
            // even if an earlier fragment was accepted.
            let written = admit(&|| {
                let count = unsafe {
                    libc::write(
                        self.sealed.writer.as_raw_fd(),
                        remaining.as_ptr().cast(),
                        remaining.len(),
                    )
                };
                if count < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(count as usize)
            });
            match written {
                Ok(0) => return Err(invalid("direct relay write stopped")),
                Ok(count) if count <= remaining.len() => remaining = &remaining[count..],
                Ok(_) => return Err(invalid("direct relay write exceeded its fragment")),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => super::runtime::tick(),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
                Err(e) => return Err(e),
            }
        }
        self.failed = false;
        Ok(())
    }
}

fn validate_relay_reply(bytes: &[u8]) -> io::Result<()> {
    let line = bytes.strip_suffix(b"\n").ok_or_else(|| invalid("relay line was not delimited"))?;
    if line.is_empty() || line.len() > 131_072 || line.contains(&b'\n') || line.contains(&b'\r') {
        return Err(invalid("invalid direct relay frame bound"));
    }
    let frame: serde_json::Value = serde_json::from_slice(line)?;
    if !matches!(frame["type"].as_str(),
        Some("bridge_provider" | "bridge_terminal" | "tool_result" | "response-head" | "response-chunk"
            | "response-end" | "response-failure" | "response-unavailable" | "response-cancelled"))
    {
        return Err(invalid("FD3 accepts only the selected hosted replies"));
    }
    Ok(())
}

pub(super) struct RelayReadEnd(File);

impl RelayReadEnd {
    pub(super) const FD: libc::c_int = 3;

    /// In the Create child, after consuming any parent-owned FD 3 and before
    /// exec. This is deliberately not an arbitrary preserved-descriptor API.
    pub(super) fn install_in_create_child(&self) -> io::Result<()> {
        if unsafe { libc::dup2(self.0.as_raw_fd(), Self::FD) } != Self::FD {
            return Err(io::Error::last_os_error());
        }
        Ok(())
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
        if std::mem::replace(&mut self.spent, true)
            || !(1..=ATOMIC_INPUT_BYTES).contains(&bytes.len())
        {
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

/// Tool-only stdin. A complete single NUL-delimited command may exceed
/// PIPE_BUF; the fixed entry does nothing on a prefix or EOF. The final
/// delimiter never shares a write larger than PIPE_BUF. The writer is closed
/// on return (success or error), with no retry after any uncertain syscall.
pub(super) struct WorkspaceInput(SealedInput);

impl WorkspaceInput {
    pub(super) fn recheck(&self, expected: InputIdentity) -> io::Result<()> {
        self.0.recheck(expected)
    }

    pub(super) fn deliver(
        self,
        identity: InputIdentity,
        frame: &[u8],
        deadline: std::time::Instant,
        mut fenced: impl FnMut(&mut dyn FnMut() -> io::Result<usize>) -> io::Result<usize>,
    ) -> io::Result<()> {
        let body = frame.strip_suffix(&[0]).filter(|b| !b.is_empty() && b.len() <= 8192 && !b.contains(&0))
            .ok_or_else(|| invalid("invalid workspace command frame"))?;
        self.recheck(identity)?;
        let fd = self.0.writer.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 { return Err(io::Error::last_os_error()); }
        zero(unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) })?;
        for chunk in body.chunks(ATOMIC_INPUT_BYTES).chain(std::iter::once(&[0][..])) {
            loop {
                super::within(deadline)?;
                let mut entered = false;
                let n = fenced(&mut || {
                    if std::mem::replace(&mut entered, true) {
                        return Err(invalid("duplicated workspace command syscall"));
                    }
                    self.recheck(identity)?;
                    super::within(deadline)?;
                    let n = unsafe { libc::write(fd, chunk.as_ptr().cast(), chunk.len()) };
                    if n > 0 { Ok(n as usize) } else if n == 0 {
                        Err(invalid("workspace command write stopped"))
                    } else {
                        let e = io::Error::last_os_error();
                        if e.kind() == io::ErrorKind::WouldBlock { Ok(0) } else { Err(e) }
                    }
                })?;
                if !entered || (n != chunk.len() && n != 0) {
                    return Err(invalid("workspace command write not confirmed"));
                }
                if n == chunk.len() { break; }
                super::runtime::tick();
            }
        }
        Ok(())
    }
}

/// The diagnostic cannot write or extract a writable descriptor. Its only
/// release is dropping this value for EOF after both independent cuts.
pub(super) struct UnwrittenInput(SealedInput);

impl UnwrittenInput {
    pub(super) fn recheck(&self, expected: InputIdentity) -> io::Result<()> {
        self.0.recheck(expected)
    }
}

/// Pumps the separately attributed stdout or stderr stream without waiting on
/// the peer or allowing a full pipe to prevent init exit. Overflow and EOF
/// are separate facts; EOF does not prove retirement. Cap enforced on reads
/// per tick as well as retained content.
pub struct OutputPipe {
    reader: File,
    capture: Vec<u8>,
    limit: usize,
    overflow: bool,
    eof: bool,
}

impl OutputPipe {
    const CAP: usize = 64 * 1024;
    pub(super) const HOSTED_CAP: usize = 8 * 1024 * 1024;

    pub(super) fn allow_hosted_capture(&mut self) -> io::Result<()> {
        if !self.capture.is_empty() || self.overflow || self.eof {
            return Err(invalid("hosted capture must be selected before reading"));
        }
        self.limit = Self::HOSTED_CAP;
        Ok(())
    }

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
            limit: Self::CAP,
            overflow: false,
            eof: false,
        })
    }

    pub fn new() -> io::Result<(Self, Stdio)> {
        Self::pair().map(|(reader, writer)| (reader, writer.into()))
    }

    pub(super) fn pair() -> io::Result<(Self, File)> {
        let (reader, writer) = pipe()?;
        // SAFETY: reader owns the read end. Writer remains blocking.
        zero(unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) })?;
        Ok((
            Self {
                reader,
                capture: Vec::new(),
                limit: Self::CAP,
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
                    let take = n.min(self.limit - self.capture.len());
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
