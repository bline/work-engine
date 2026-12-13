//! Physical egress for the one-init Host. No resolver, provider protocol or
//! credential owner here. Every connect/send syscall is individually fenced;
//! readiness, cryptography and socket retirement are outside the cut.
use super::hosted::{OneInitNetworkFence, READ_IDLE_MS, Upstream, left_ms};
use crate::{Error, Result, refuse};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
    net::{self, AddressFamily, SendFlags, SocketFlags, SocketType},
};
use std::{
    io::{self, Read, Write},
    net::{Shutdown, SocketAddr, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const IO_TIMEOUT_MS: u64 = 5_000;
const CHECK_INTERVAL: Duration = Duration::from_millis(25);
// A single admitted send never attempts more than this much ciphertext.
const EDGE_BYTES: usize = 4 * 1024;
// Don't buffer an entire request or precompute its TLS flight under the fence.
const PLAINTEXT_BYTES: usize = 16 * 1024;

/// A connected TLS writer without an unfenced `Write` or a background task.
/// Dropping it closes the socket; there is no TLS close-notify write on drop.
/// Only the one-shot send can turn it into a response reader.
pub struct OneInitConnection {
    tcp: TcpStream,
    tls: rustls::ClientConnection,
}

impl OneInitConnection {
    pub(super) fn connect(
        address: SocketAddr,
        host: &'static str,
        config: Arc<rustls::ClientConfig>,
        until_ms: i64,
        fence: &dyn OneInitNetworkFence,
    ) -> Result<Self> {
        let cut = Cut::new(until_ms, fence)?;
        let name = rustls::pki_types::ServerName::try_from(host)
            .map_err(|_| Error::Refused("one-init TLS server name invalid".into()))?;
        if config.enable_early_data {
            return refuse("one-init TLS early data is not allowed");
        }
        let tls = rustls::ClientConnection::new(config, name)
            .map_err(|_| Error::Refused("one-init TLS client setup failed".into()))?;
        let family = if address.is_ipv4() {
            AddressFamily::INET
        } else {
            AddressFamily::INET6
        };
        let fd = net::socket_with(
            family,
            SocketType::STREAM,
            SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            Some(net::ipproto::TCP),
        )
        .map_err(io::Error::from)?;
        let tcp = TcpStream::from(fd);
        match cut.edge(|| net::connect(&tcp, &address))? {
            Ok(()) => (),
            Err(Errno::INPROGRESS) => {
                cut.ready(&tcp, PollFlags::OUT)?;
                net::sockopt::socket_error(&tcp)
                    .and_then(|e| e)
                    .map_err(io::Error::from)?;
            }
            Err(e) => return Err(io::Error::from(e).into()),
        }
        cut.check()?;
        let mut conn = Self { tcp, tls };
        // Separate TLS processing and I/O: `complete_io` can make hidden
        // writes, including on a read error. Do not use it on this path.
        loop {
            conn.flush(&cut)?;
            cut.check()?;
            if !conn.tls.is_handshaking() {
                return Ok(conn);
            }
            match read_tls(&mut conn.tls, &conn.tcp) {
                Ok(0) => return refuse("one-init peer closed during TLS handshake"),
                Ok(_) => (),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    cut.ready(&conn.tcp, PollFlags::IN)?
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn flush(&mut self, cut: &Cut<'_>) -> Result<()> {
        while self.tls.wants_write() {
            let mut writer = EdgeWriter {
                tcp: &self.tcp,
                cut,
                refused: None,
            };
            let n = self.tls.write_tls(&mut writer);
            if let Some(e) = writer.refused {
                return Err(e);
            }
            match n {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero).into()),
                Ok(_) => (),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    cut.ready(&self.tcp, PollFlags::OUT)?
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    pub(super) fn send(
        mut self,
        head: &[u8],
        body: &[u8],
        until_ms: i64,
        fence: &dyn OneInitNetworkFence,
    ) -> Result<Upstream> {
        let cut = Cut::new(until_ms, fence)?;
        cut.check()?;
        for plain in [head, body]
            .into_iter()
            .flat_map(|bytes| bytes.chunks(PLAINTEXT_BYTES))
        {
            self.tls.writer().write_all(plain)?;
            self.flush(&cut)?;
        }
        // The last send may have happened just before revocation. In that
        // case, hand off the read-only socket for independent observation;
        // neither obtaining nor reading it grants another effect.
        let deadline = Instant::now()
            .checked_add(left_ms(until_ms, u64::MAX).unwrap_or_default())
            .ok_or_else(|| Error::Refused("one-init response deadline invalid".into()))?;
        let killer = self.tcp.try_clone()?;
        let stopped = Arc::new(AtomicBool::new(false));
        let reader = Response {
            tcp: self.tcp,
            tls: self.tls,
            deadline,
            stopped: stopped.clone(),
        };
        Ok((
            Box::new(reader),
            Box::new(move || {
                stopped.store(true, Ordering::Release);
                let _ = killer.shutdown(Shutdown::Both);
            }),
        ))
    }
}

struct Cut<'a> {
    until_ms: i64,
    deadline: Instant,
    fence: &'a dyn OneInitNetworkFence,
}

impl<'a> Cut<'a> {
    fn new(until_ms: i64, fence: &'a dyn OneInitNetworkFence) -> Result<Self> {
        Ok(Self {
            until_ms,
            deadline: Instant::now() + left_ms(until_ms, IO_TIMEOUT_MS)?,
            fence,
        })
    }

    fn check(&self) -> Result<()> {
        time_left(self.deadline)?;
        self.fence.check(self.until_ms)
    }

    /// Keep a failed nonblocking syscall distinct from a refusal to run it.
    fn edge<T>(
        &self,
        attempt: impl FnOnce() -> rustix::io::Result<T>,
    ) -> Result<rustix::io::Result<T>> {
        time_left(self.deadline)?;
        let mut attempt = Some(attempt);
        let mut outcome = None;
        self.fence.edge(self.until_ms, &mut || {
            time_left(self.deadline)?;
            outcome = Some(attempt
                .take()
                .ok_or_else(|| io::Error::other("repeated one-init edge"))?(
            ));
            Ok(())
        })?;
        outcome.ok_or_else(|| Error::Refused("one-init fence omitted the requested edge".into()))
    }

    fn ready(&self, tcp: &TcpStream, events: PollFlags) -> Result<()> {
        loop {
            self.check()?;
            let wait = time_left(self.deadline)?.min(CHECK_INTERVAL);
            if ready(tcp, events, wait)? {
                return Ok(());
            }
        }
    }
}

struct EdgeWriter<'a, 'f> {
    tcp: &'a TcpStream,
    cut: &'a Cut<'f>,
    refused: Option<Error>,
}

impl Write for EdgeWriter<'_, '_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self.cut.edge(|| {
            net::send(
                self.tcp,
                &bytes[..bytes.len().min(EDGE_BYTES)],
                SendFlags::NOSIGNAL,
            )
        }) {
            Ok(n) => n.map_err(io::Error::from),
            Err(e) => {
                self.refused = Some(e);
                Err(io::Error::other("one-init send cut refused"))
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// Only receive/decrypt. Rustls may queue a TLS alert or a key-update reply;
// this type has no code path that can transmit it, even after revocation.
struct Response {
    tcp: TcpStream,
    tls: rustls::ClientConnection,
    deadline: Instant,
    stopped: Arc<AtomicBool>,
}

impl Read for Response {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        let until = self
            .deadline
            .min(Instant::now() + Duration::from_millis(READ_IDLE_MS));
        loop {
            if self.stopped.load(Ordering::Acquire) {
                return Err(io::Error::other("one-init response aborted"));
            }
            let wait = time_left(until)?;
            match self.tls.reader().read(dst) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                r => return r,
            }
            match read_tls(&mut self.tls, &self.tcp) {
                Ok(_) => (), // rustls records EOF; the next reader call sees it
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    ready(&self.tcp, PollFlags::IN, wait.min(CHECK_INTERVAL))?;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
                Err(e) => return Err(e),
            }
        }
    }
}

fn time_left(end: Instant) -> io::Result<Duration> {
    end.checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))
}

fn ready(tcp: &TcpStream, events: PollFlags, wait: Duration) -> io::Result<bool> {
    let mut fds = [PollFd::new(tcp, events)];
    let timeout = Timespec::try_from(wait).map_err(io::Error::other)?;
    match poll(&mut fds, Some(&timeout)) {
        Ok(n) => Ok(n != 0),
        Err(Errno::INTR) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn read_tls(tls: &mut rustls::ClientConnection, mut tcp: &TcpStream) -> io::Result<usize> {
    let n = tls.read_tls(&mut tcp)?;
    tls.process_new_packets()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "one-init TLS receive failed"))?;
    Ok(n)
}
