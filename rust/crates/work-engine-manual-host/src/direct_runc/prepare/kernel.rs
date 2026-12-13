//! Preparation-owned Linux effects. No runtime, workload, filter installation,
//! device-program attachment, persistent BPF pin, or production mount effect.
use super::super::observe::reference_device;
use super::super::resources::{LoopInfo64, fd_path, fs_type, open, open_prepared_loop};
use super::super::{DirectoryIdentity, InputIdentity, invalid, zero};
use slice_campaign::controlled_builder_admission::direct_runc::{DeploymentScope, PreparedLoop};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

const GETFLAGS: libc::c_ulong = 0x8008_6601;
const SETFLAGS: libc::c_ulong = 0x4008_6602;
const GET_STATUS: libc::c_ulong = 0x4c05;
const CONFIGURE: libc::c_ulong = 0x4c0a;
const IMMUTABLE: libc::c_long = 0x10;
const RO_AUTOCLEAR: u32 = 1 | 4;

pub(super) fn identity(file: &File) -> io::Result<InputIdentity> {
    let m = file.metadata()?;
    Ok(InputIdentity {
        device: m.dev(),
        inode: m.ino(),
    })
}

pub(super) fn flags(file: &File) -> io::Result<libc::c_long> {
    let mut flags = 0 as libc::c_long;
    zero(unsafe { libc::ioctl(file.as_raw_fd(), GETFLAGS, &raw mut flags) })?;
    Ok(flags)
}

/// Only used on a fresh attempt-owned regular inode, never on its parent.
/// The staging writer must have closed before this call.
pub(super) fn seal_backing(file: &File, path: &Path) -> io::Result<()> {
    let m = file.metadata()?;
    let old = flags(file)?;
    if fs_type(file)? != 0xef53
        || !m.is_file()
        || m.uid() != 0
        || m.gid() != 0
        || m.nlink() != 1
        || m.mode() & 0o7777 != 0o400
        || old & IMMUTABLE != 0
        || identity(file)? != identity(&open(path, false)?)?
    {
        return Err(invalid("fresh private ext4 backing identity not verified"));
    }
    let selected = old | IMMUTABLE;
    zero(unsafe { libc::ioctl(file.as_raw_fd(), SETFLAGS, &raw const selected) })?;
    if flags(file)? != selected {
        return Err(invalid("immutable flag not read back"));
    }
    // A deliberately failed writer open probes the kernel seal itself. No
    // O_TRUNC, no write. Root has DAC override, so ordinary mode cannot
    // explain the required EPERM. The private ancestor remains intact.
    match OpenOptions::new().write(true).open(path) {
        Err(e) if e.raw_os_error() == Some(libc::EPERM) => Ok(()),
        _ => Err(invalid(
            "kernel did not deny writable backing alias by immutable inode",
        )),
    }
}

#[repr(C)]
struct LoopConfig {
    backing_fd: u32,
    block_size: u32,
    info: LoopInfo64,
    reserved: [u64; 8],
}

pub(super) struct Loop {
    pub file: File,
    pub path: PathBuf,
    pub number: u32,
    pub rdev: u64,
}

// The status sample only avoids journaling an already busy node. The one
// configure ioctl is the acquisition point and may still lose the race.
fn acquire_exact(
    is_busy: impl FnOnce() -> io::Result<bool>,
    intent: impl FnOnce() -> io::Result<()>,
    attach: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    if is_busy()? {
        return Err(io::Error::from_raw_os_error(libc::EBUSY));
    }
    intent()?;
    attach()
}

impl Loop {
    pub(super) fn configure_for(
        scope: DeploymentScope,
        role: PreparedLoop,
        backing: &File,
        mut intent: impl FnMut(u32, u64) -> io::Result<()>,
    ) -> io::Result<Self> {
        let Some((number, rdev)) = scope.exact_prepared_loop(role) else {
            return Self::configure(backing, intent);
        };
        let file = open_prepared_loop(scope, role, number, rdev)?;
        acquire_exact(
            || Ok(Self::status(&file)?.is_some()),
            || intent(number, rdev),
            || Self::attach(&file, backing),
        )?;
        // The subsequent mount must use the same held block-node path,
        // not resolve /dev/loopN a second time after acquisition.
        Ok(Self {
            path: fd_path(&file),
            file,
            number,
            rdev,
        })
    }

    fn attach(file: &File, backing: &File) -> io::Result<()> {
        let mut config = LoopConfig {
            backing_fd: backing.as_raw_fd() as u32,
            block_size: 0,
            // SAFETY: Linux loop_info64 consists entirely of integers/bytes.
            info: unsafe { std::mem::zeroed() },
            reserved: [0; 8],
        };
        config.info.flags = RO_AUTOCLEAR;
        zero(unsafe { libc::ioctl(file.as_raw_fd(), CONFIGURE, &raw const config) })
    }

    pub(super) fn status(file: &File) -> io::Result<Option<LoopInfo64>> {
        let mut info = std::mem::MaybeUninit::<LoopInfo64>::zeroed();
        match zero(unsafe { libc::ioctl(file.as_raw_fd(), GET_STATUS, info.as_mut_ptr()) }) {
            Ok(()) => Ok(Some(unsafe { info.assume_init() })),
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Try only already-present block nodes. LOOP_CONFIGURE atomically owns
    /// the match or returns EBUSY; a concurrent winner is never a target.
    pub(super) fn configure(
        backing: &File,
        mut intent: impl FnMut(u32, u64) -> io::Result<()>,
    ) -> io::Result<Self> {
        let mut numbers = Vec::new();
        for dir in fs::read_dir("/dev")? {
            let entry = dir?;
            if entry.file_type()?.is_block_device() {
                if let Some(n) = entry
                    .file_name()
                    .to_str()
                    .and_then(|s| s.strip_prefix("loop"))
                    .and_then(|s| s.parse::<u32>().ok())
                {
                    numbers.push(n);
                }
            }
        }
        numbers.sort_unstable();
        for n in numbers {
            let path = PathBuf::from(format!("/dev/loop{n}"));
            let file = open(&path, false)?;
            let m = file.metadata()?;
            let rdev = m.rdev();
            if !m.file_type().is_block_device() || libc::major(rdev) != 7 || libc::minor(rdev) != n
            {
                return Err(invalid("loop device node disagrees with kernel identity"));
            }
            if Self::status(&file)?.is_some() {
                continue;
            }
            intent(n, rdev)?;
            match Self::attach(&file, backing) {
                Ok(()) => {
                    return Ok(Self {
                        file,
                        path,
                        number: n,
                        rdev,
                    });
                }
                Err(e) if e.raw_os_error() == Some(libc::EBUSY) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(invalid(
            "no existing inactive loop device; no new loop node created",
        ))
    }
}

fn cpath(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_encoded_bytes()).map_err(invalid)
}

pub(super) fn local_parent(path: &Path) -> io::Result<()> {
    // Never modify the host mount or global propagation. The systemd unit
    // must already be in its own private namespace, checked by the caller.
    let path = cpath(path)?;
    zero(unsafe {
        libc::mount(
            path.as_ptr(),
            path.as_ptr(),
            std::ptr::null(),
            libc::MS_BIND,
            std::ptr::null(),
        )
    })?;
    zero(unsafe {
        libc::mount(
            std::ptr::null(),
            path.as_ptr(),
            std::ptr::null(),
            libc::MS_PRIVATE,
            std::ptr::null(),
        )
    })
}

pub(super) fn mount_root(device: &Path, target: &Path) -> io::Result<DirectoryIdentity> {
    let src = cpath(device)?;
    let dst = cpath(target)?;
    zero(unsafe {
        libc::mount(
            src.as_ptr(),
            dst.as_ptr(),
            c"squashfs".as_ptr(),
            libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV,
            std::ptr::null(),
        )
    })?;
    DirectoryIdentity::observe(&open(target, true)?)
}

pub(super) const DEVICE_INPUT_SHA256: &str =
    "b2c0b2c5432dcbd0c2efbfab5e5f732d138944595d967af22e86ce233639d52e";

pub(super) fn check_device_source(input: &[u8]) -> io::Result<()> {
    if input.len() != 512 || crate::digest(input) != DEVICE_INPUT_SHA256 {
        return Err(invalid("not the independent stock device policy bytes"));
    }
    Ok(())
}

pub(super) fn device_reference(input: &[u8]) -> io::Result<String> {
    check_device_source(input)?;
    reference_device(input)
}

#[cfg(test)]
mod tests {
    #[test]
    fn strict_device_input_rejects_before_kernel_call() {
        assert!(super::device_reference(&[0; 512]).is_err());
        assert!(super::device_reference(&[]).is_err());
    }

    #[test]
    fn exact_claim_stops_on_busy_or_status_failure_before_intent() {
        for (status, errno) in [
            (Ok(true), libc::EBUSY),
            (Err(std::io::Error::from_raw_os_error(libc::ENODEV)), libc::ENODEV),
        ] {
            let err = super::acquire_exact(
                || status,
                || panic!("unavailable loop must not record an intent"),
                || panic!("unavailable loop must not attach"),
            ).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(errno));
        }
    }

    #[test]
    fn exact_claim_journals_before_one_attempt_and_returns_race_loss() {
        use std::{cell::Cell, io};
        let step = Cell::new(0);
        let err = super::acquire_exact(
            || { assert_eq!(step.replace(1), 0); Ok(false) },
            || { assert_eq!(step.replace(2), 1); Ok(()) },
            || {
                assert_eq!(step.replace(3), 2);
                Err(io::Error::from_raw_os_error(libc::EBUSY))
            },
        ).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EBUSY));
        assert_eq!(step.get(), 3);
        let err = super::acquire_exact(
            || Ok(false),
            || Err(io::Error::from_raw_os_error(libc::EIO)),
            || panic!("cannot attach before intent is durable"),
        ).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
    }

    #[test]
    fn loop_config_matches_x86_64_uapi() {
        assert_eq!(size_of::<super::LoopInfo64>(), 232);
        assert_eq!(size_of::<super::LoopConfig>(), 304);
    }
}
