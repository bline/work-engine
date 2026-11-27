//! Default-off, private one-init experiment. No request or Server entrypoint,
//! runtime invocation, effect authorization or production successor is enabled.
use std::io;

mod oci;
mod pidfd;
mod pipe;
mod wait;

pub use crate::native_governed::HandoffSchedule;
pub use oci::{DirectoryIdentity, OciPlan, RECEIVER_GID, RECEIVER_UID, ResourcePins};
pub use pidfd::receive_standard_pidfd;
pub use pipe::{InputIdentity, InputPipe, OutputPipe, SealedInput};
pub use wait::{AttemptWaitOwner, ExitCause, ExitObservation, InitGeneration, supervisor_session};

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn zero(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
