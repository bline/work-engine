//! Inner Gate B build worker. It can retain one unselected build artifact;
//! it cannot run the evaluator, accept a result, or write keeper evidence.

#[cfg(target_os = "linux")]
#[path = "../pi_coding_validation/gate_b_build.rs"]
mod linux;

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    if linux::run().is_ok() {
        return std::process::ExitCode::SUCCESS;
    }
    eprintln!("Gate B exact build artifact unestablished");
    std::process::ExitCode::FAILURE
}
