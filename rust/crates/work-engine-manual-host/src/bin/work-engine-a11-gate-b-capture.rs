//! Inner Gate B capture worker. Not a selector, launcher, or verdict writer.
//! The outer keeper must independently select the unchanged worker, an isolated
//! PID namespace and read-only runtime, and the exact linked evaluator and
//! export before dispatch. This process never sees a compile command or an
//! archive writer. Its successful stdout is the raw capture, not a verdict.

#[cfg(target_os = "linux")]
#[path = "../pi_coding_validation/gate_b_capture.rs"]
mod linux;

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    if linux::run().is_ok() {
        return std::process::ExitCode::SUCCESS;
    }
    eprintln!("Gate B exact child capture unestablished");
    std::process::ExitCode::FAILURE
}
