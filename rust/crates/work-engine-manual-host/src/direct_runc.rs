//! Default-off, private one-init experiment. Not a Server or production backend.
use std::io;

mod archive;
mod containment;
mod cut;
// Private development binding. Not reachable from the governed launcher.
mod diagnostic;
mod helper;
mod hosted;
mod launch;
mod observe;
mod observer;
mod oci;
mod pidfd;
mod pipe;
#[path = "pi_init_only_ready/acquisition/policy.rs"]
mod policy;
mod preflight_trace;
mod prepare;
mod receiver;
mod resources;
mod runtime;
mod seccomp;
mod selection;
mod stock_runtime;
mod successor;
mod wait;

#[cfg(test)]
pub(crate) use hosted::{stage_fixture as stage_workspace_fixture, write_seed_fixture};
pub(crate) use hosted::{VerifiedSeed, copy_frozen_for_gate_a};
pub use launch::entry;
pub(crate) use launch::deployment_args;
pub(crate) use launch::host_boundary;

use std::time::Instant;

type Result<T> = io::Result<T>;
fn refuse<T>(why: &'static str) -> Result<T> {
    Err(invalid(why))
}
fn full_hex(value: &str) -> bool {
    resources::is_sha(value)
}
fn within(deadline: Instant) -> Result<()> {
    if Instant::now() < deadline {
        Ok(())
    } else {
        Err(invalid("direct runc observation deadline exceeded"))
    }
}

pub use crate::native_governed::HandoffSchedule;
pub use oci::{DirectoryIdentity, OciPlan, ReceiverPrincipal, ResourcePins};
pub use pidfd::receive_standard_pidfd;
pub use pipe::{InputIdentity, InputPipe, OutputPipe, SealedInput};
pub use wait::{AttemptWaitOwner, ExitCause, ExitObservation, InitGeneration, supervisor_session};

fn invalid(reason: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.to_string())
}

fn zero(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
