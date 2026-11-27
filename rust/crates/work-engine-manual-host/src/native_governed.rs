//! Linux prerequisites for the default-off native governed experiment. This
//! module cannot submit an RPC, grant an effect or settle an attempt. Campaign
//! must still own authorization and the possible-effect mark for every write.
use std::fs::{canonicalize, read_to_string, symlink_metadata};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::{
    fs::{FileTypeExt, MetadataExt},
    net::UnixStream,
};
use std::path::Path;

use rustix::net::{
    AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with, sockopt,
};

pub const NAMESPACE: &str = "work-engine-governed-experiment";
pub const RUNTIME: &str = "io.containerd.runc.v2";
const ENDPOINT: &str = "/run/containerd/containerd.sock";
const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// These are protected selection inputs, not facts established by connect.
/// Only a direct daemon listener is supported. A socket activator, broker or
/// different serving generation refuses even if it has the same UID/GID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerGeneration {
    pub boot_id: String,
    pub pid: u32,
    pub start_ticks: u64,
    pub uid: u32,
    pub gid: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SocketNode {
    pub device: u64,
    pub inode: u64,
}

fn check_node(expected: SocketNode) -> io::Result<()> {
    let path = Path::new(ENDPOINT);
    let meta = symlink_metadata(path)?;
    if !meta.file_type().is_socket()
        || meta.uid() != 0
        || meta.dev() != expected.device
        || meta.ino() != expected.inode
        || canonicalize(path)? != path
    {
        return Err(invalid("stock native socket node differs"));
    }
    for dir in path.ancestors().skip(1) {
        let meta = symlink_metadata(dir)?;
        if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
            return Err(invalid("unprotected native socket ancestry"));
        }
    }
    Ok(())
}

/// An authenticated connected socket and the *same socket's* kernel pidfd.
/// No probe connection, PID-only fallback, configured proxy or retry.
/// This identity cut cannot prove the administrative exclusion of competing
/// privileged callers or that the daemon's build/artifact is the selected one.
#[derive(Debug)]
pub struct ConnectedPeer {
    socket: UnixStream,
    pidfd: OwnedFd,
    selected: PeerGeneration,
}

impl ConnectedPeer {
    /// Future client connector seam. Not called by a runtime entrypoint in
    /// this revision. Caller must first establish the admin-owned trust cut.
    pub fn connect_stock(node: SocketNode, selected: PeerGeneration) -> io::Result<Self> {
        if selected.uid != 0 || selected.pid <= 1 {
            return Err(invalid("stock native serving peer is not selected"));
        }
        check_node(node)?;
        let socket = socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            None,
        )?;
        connect(&socket, &SocketAddrUnix::new(ENDPOINT)?)?;
        let proven = Self::bind(UnixStream::from(socket), selected)?;
        check_node(node)?;
        proven.recheck()?;
        Ok(proven)
    }

    fn bind(socket: UnixStream, selected: PeerGeneration) -> io::Result<Self> {
        let mut fd = -1 as libc::c_int;
        let mut len = size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: both output pointers have the expected types/length; after
        // success this call transfers ownership of a new close-on-exec pidfd.
        if unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERPIDFD,
                (&raw mut fd).cast(),
                &raw mut len,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        if fd < 0 {
            return Err(invalid("native socket did not return a peer pidfd"));
        }
        let pidfd = unsafe { OwnedFd::from_raw_fd(fd) };
        if len as usize != size_of::<libc::c_int>() {
            return Err(invalid("unexpected native peer pidfd length"));
        }
        let peer = Self {
            socket,
            pidfd,
            selected,
        };
        peer.recheck()?;
        Ok(peer)
    }

    /// Recheck the retained generation, not a replacement lookup on reconnect.
    pub fn recheck(&self) -> io::Result<()> {
        self.live()?;
        let cred = sockopt::socket_peercred(&self.socket)?;
        let same = cred.pid.as_raw_nonzero().get() as u32 == self.selected.pid
            && cred.uid.as_raw() == self.selected.uid
            && cred.gid.as_raw() == self.selected.gid
            && read_to_string(BOOT_ID)?.strip_suffix('\n') == Some(&self.selected.boot_id)
            && crate::proc_stat(self.selected.pid).and_then(|v| v.0.parse::<u64>().ok())
                == Some(self.selected.start_ticks);
        self.live()?;
        if !same {
            return Err(invalid("native same-connection peer generation differs"));
        }
        Ok(())
    }

    fn live(&self) -> io::Result<()> {
        let mut fd = libc::pollfd {
            fd: self.pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: fd remains owned and we poll one valid writable slot for 0ms.
        match unsafe { libc::poll(&raw mut fd, 1, 0) } {
            0 => Ok(()),
            n if n > 0 => Err(invalid("native socket peer no longer live")),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

/// Schedule projection for an attributed future handoff; passing these checks
/// is not authorization. No resource gains cleanup rights from a date alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandoffSchedule {
    pub start_at_ms: u64,
    pub launch_until_ms: u64,
    pub max_run_ms: u64,
    pub cleanup_until_ms: u64,
}

impl HandoffSchedule {
    pub fn validate(self) -> io::Result<()> {
        if self.start_at_ms == 0
            || self.max_run_ms == 0
            || self
                .start_at_ms
                .checked_add(self.max_run_ms)
                .is_none_or(|end| end >= self.launch_until_ms)
            || self.launch_until_ms >= self.cleanup_until_ms
        {
            return Err(invalid(
                "experiment schedule does not separate launch and cleanup",
            ));
        }
        Ok(())
    }

    /// Latest wall-clock progression bound. A future live owner must also
    /// apply a monotonic bound and Campaign currentness before each effect.
    pub fn launch_deadline(self, now_ms: u64) -> io::Result<u64> {
        self.validate()?;
        now_ms
            .checked_add(self.max_run_ms)
            .filter(|end| now_ms >= self.start_at_ms && *end <= self.launch_until_ms)
            .ok_or_else(|| invalid("experiment launch window closed or too short"))
    }

    /// Check only recovery time for the original marked attempt; this cannot
    /// mint a launch permit, identify an instance or authorize destruction.
    pub fn check_reconcile_time(self, now_ms: u64) -> io::Result<()> {
        self.validate()?;
        if (self.start_at_ms..self.cleanup_until_ms).contains(&now_ms) {
            Ok(())
        } else {
            Err(invalid("experiment cleanup window closed"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connected_peer_checks_that_socket_on_an_anonymous_pair() {
        let (local, _peer) = UnixStream::pair().unwrap();
        let pid = std::process::id();
        let creds = sockopt::socket_peercred(&local).unwrap();
        let selected = PeerGeneration {
            boot_id: read_to_string(BOOT_ID).unwrap().trim_end().into(),
            pid,
            start_ticks: crate::proc_stat(pid).unwrap().0.parse().unwrap(),
            uid: creds.uid.as_raw(),
            gid: creds.gid.as_raw(),
        };
        ConnectedPeer::bind(local.try_clone().unwrap(), selected.clone())
            .unwrap()
            .recheck()
            .unwrap();
        let crossed = PeerGeneration {
            start_ticks: selected.start_ticks + 1,
            ..selected.clone()
        };
        assert!(ConnectedPeer::bind(local.try_clone().unwrap(), crossed).is_err());
        let crossed = PeerGeneration {
            pid: pid + 1,
            ..selected
        };
        assert!(ConnectedPeer::bind(local, crossed).is_err());
    }

    #[test]
    fn expiry_fences_launch_without_abandoning_exact_reconciliation() {
        let times = HandoffSchedule {
            start_at_ms: 1000,
            launch_until_ms: 86_401_000,
            max_run_ms: 60_000,
            cleanup_until_ms: 172_801_000,
        };
        assert!(times.launch_deadline(999).is_err());
        assert_eq!(times.launch_deadline(43_201_000).unwrap(), 43_261_000);
        assert!(times.launch_deadline(86_400_999).is_err());
        assert!(times.launch_deadline(86_401_000).is_err());
        assert!(times.check_reconcile_time(86_401_000).is_ok());
        assert!(times.check_reconcile_time(172_801_000).is_err());
        assert!(
            HandoffSchedule {
                cleanup_until_ms: times.launch_until_ms,
                ..times
            }
            .validate()
            .is_err()
        );
        assert!(
            HandoffSchedule {
                max_run_ms: u64::MAX,
                ..times
            }
            .validate()
            .is_err()
        );
    }
}
