//! One supervisor-owned cut budget. Only the observer decodes the wire
//! timestamp, and the authenticated Arm peers must first join their active
//! CLOCK_MONOTONIC domains. This bounds admission checks, not syscall latency.
use super::super::{invalid, resources, selection::launch_clock, zero};
use rustix::fs::{self as fsx, Mode, OFlags, ResolveFlags};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io;
use std::os::{fd::AsRawFd, unix::fs::MetadataExt};
use std::time::{Duration, Instant};

pub(super) const AUX: Duration = Duration::from_secs(3);
pub(super) const CUT_RESERVE: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Domain {
    device: u64,
    inode: u64,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::direct_runc) struct ClockReading {
    pid: u32,
    tid: u32,
    domain: Domain,
}

impl ClockReading {
    pub(super) fn join(self, own_pid: u32, peer: Self, peer_pid: u32) -> io::Result<()> {
        if self.pid != own_pid
            || peer.pid != peer_pid
            || own_pid == peer_pid
            || self.tid == 0
            || peer.tid == 0
            || self.domain != peer.domain
        {
            return Err(invalid(
                "observer active monotonic clock domain or peer crossed",
            ));
        }
        Ok(())
    }
}

pub(super) struct ClockPin {
    reading: ClockReading,
    _active: File,
}

fn task() -> (u32, u32) {
    (std::process::id(), unsafe { libc::gettid() } as u32)
}

fn on_proc_mount(root: &File, path: &str, flags: OFlags) -> io::Result<File> {
    let resolve = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV;
    Ok(fsx::openat2(root, path, flags | OFlags::CLOEXEC, Mode::empty(), resolve)?.into())
}

impl ClockPin {
    pub(super) fn own() -> io::Result<Self> {
        // The pinned x86_64-unknown-linux-gnu Rust 1.92 build uses
        // CLOCK_MONOTONIC for std::time::Instant. Do not assume other targets
        // have the same implementation; audit this basis on toolchain change.
        if !cfg!(all(
            target_arch = "x86_64",
            target_os = "linux",
            target_env = "gnu"
        )) {
            return Err(invalid("no audited Instant clock source for this target"));
        }
        let proc: File = fsx::open(
            "/proc",
            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?
        .into();
        let (pid, tid) = task();
        Self::on_proc(&proc, pid, tid)
    }

    fn on_proc(proc: &File, pid: u32, tid: u32) -> io::Result<Self> {
        if resources::fs_type(proc)? != libc::PROC_SUPER_MAGIC {
            return Err(invalid("active time namespace source is not procfs"));
        }
        let task_path = format!("{pid}/task/{tid}");
        // The dynamic kernel link confirms this procfs view's actual task
        // path, not just matching numeric IDs from an arbitrary proc mount.
        let link_flags = OFlags::PATH | OFlags::NOFOLLOW;
        let current = on_proc_mount(proc, "thread-self", link_flags)?;
        if fsx::readlinkat(&current, "", Vec::new())?.to_bytes() != task_path.as_bytes() {
            return Err(invalid("procfs clock-reading task crossed"));
        }
        let task_ns = on_proc_mount(
            proc,
            &format!("{task_path}/ns"),
            OFlags::PATH | OFlags::DIRECTORY,
        )?;
        // Reject substituted mounts/entries before following only the final
        // kernel magic link. The held namespace FD must agree with that link.
        let entry = on_proc_mount(&task_ns, "time", link_flags)?;
        let link = fsx::readlinkat(&entry, "", Vec::new())?;
        let active: File = fsx::openat(
            &task_ns,
            "time",
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )?
        .into();
        // Linux _IO(0xb7, 3), NS_GET_NSTYPE for the audited target.
        const NS_GET_NSTYPE: libc::c_ulong = 0xb703;
        if resources::fs_type(&active)? != libc::NSFS_MAGIC
            || unsafe { libc::ioctl(active.as_raw_fd(), NS_GET_NSTYPE) } != libc::CLONE_NEWTIME
        {
            return Err(invalid("active time namespace FD type crossed"));
        }
        let meta = active.metadata()?;
        if link.to_bytes() != format!("time:[{}]", meta.ino()).as_bytes() {
            return Err(invalid("active time namespace link and FD crossed"));
        }
        Ok(Self {
            reading: ClockReading {
                pid,
                tid,
                domain: Domain {
                    device: meta.dev(),
                    inode: meta.ino(),
                },
            },
            _active: active,
        })
    }

    pub(super) fn on_same_task(&self) -> io::Result<ClockReading> {
        // Both sides stay in the authenticated thread through these cuts and
        // never setns/unshare or switch clock sources. Children of either side
        // cannot change the active clock namespace of the clock-reading task.
        if task() != (self.reading.pid, self.reading.tid) {
            return Err(invalid("observer clock-reading task changed after Arm"));
        }
        Ok(self.reading)
    }
}

fn monotonic_ns() -> io::Result<u64> {
    let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
    zero(unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) })?;
    let fraction = u64::try_from(ts.tv_nsec)
        .ok()
        .filter(|n| *n < 1_000_000_000);
    u64::try_from(ts.tv_sec)
        .ok()
        .and_then(|secs| secs.checked_mul(1_000_000_000))
        .zip(fraction)
        .and_then(|(ns, fraction)| ns.checked_add(fraction))
        .ok_or_else(|| invalid("invalid observer monotonic clock"))
}

pub(in crate::direct_runc) fn cut_clock(wall_until_ms: u64, deadline: Instant) -> io::Result<()> {
    launch_clock(wall_until_ms, deadline)?;
    super::super::within(deadline)
}

/// Kept on the supervisor as the actual transport AND consumption bound.
/// Neither a serialized timestamp nor any observer reply can rebase it.
#[derive(Clone, Copy)]
pub(in crate::direct_runc) struct SupervisorCut {
    reply_by: Instant,
    wall_until_ms: u64,
}

impl SupervisorCut {
    pub(in crate::direct_runc) fn new(governing: Instant, wall_until_ms: u64) -> Self {
        Self {
            reply_by: governing.min(Instant::now() + AUX),
            wall_until_ms,
        }
    }

    pub(in crate::direct_runc) fn check(self) -> io::Result<()> {
        cut_clock(self.wall_until_ms, self.reply_by)
    }

    pub(in crate::direct_runc) fn verify<T>(
        self,
        readback: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        self.check()?;
        let result = readback()?;
        self.check()?;
        Ok(result)
    }

    pub(super) fn reply_by(self) -> Instant {
        self.reply_by
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(transparent)]
pub(super) struct CutDeadline(u64);

pub(super) struct CutBudget {
    pub(super) collect: Instant,
    pub(super) reply: Instant,
}

impl CutDeadline {
    pub(super) fn issue(limit: SupervisorCut) -> io::Result<Self> {
        limit.check()?;
        let ns_before = monotonic_ns()?;
        Self::encode_at(limit.reply_by, ns_before, Instant::now())
    }

    pub(super) fn encode_at(
        reply_by: Instant,
        ns_before: u64,
        instant_after: Instant,
    ) -> io::Result<Self> {
        let remaining = reply_by
            .checked_duration_since(instant_after)
            .filter(|remaining| *remaining <= AUX && *remaining > CUT_RESERVE)
            .ok_or_else(|| {
                invalid("observer cut absent, too long, or leaves no collection time")
            })?;
        let remaining = u64::try_from(remaining.as_nanos()).map_err(invalid)?;
        ns_before
            .checked_add(remaining)
            .map(Self)
            .ok_or_else(|| invalid("observer cut clock overflow"))
    }

    pub(super) fn budget(self, governing: Instant, wall_until_ms: u64) -> io::Result<CutBudget> {
        let instant_before = Instant::now();
        let budget = self.budget_at(instant_before, monotonic_ns()?, governing)?;
        cut_clock(wall_until_ms, budget.collect)?;
        Ok(budget)
    }

    pub(super) fn budget_at(
        self,
        instant_before: Instant,
        ns_after: u64,
        governing: Instant,
    ) -> io::Result<CutBudget> {
        let remaining = Duration::from_nanos(
            self.0
                .checked_sub(ns_after)
                .ok_or_else(|| invalid("observer cut wire deadline expired"))?,
        );
        if remaining > AUX {
            return Err(invalid("observer cut reply horizon exceeds protocol limit"));
        }
        let reply = instant_before
            .checked_add(remaining)
            .ok_or_else(|| invalid("observer cut reply clock overflow"))?
            .min(governing);
        let collect = reply
            .checked_sub(CUT_RESERVE)
            .filter(|cut| *cut > instant_before)
            .ok_or_else(|| invalid("observer cut deadline leaves no collection time"))?;
        Ok(CutBudget { collect, reply })
    }
}

#[cfg(test)]
mod tests;
