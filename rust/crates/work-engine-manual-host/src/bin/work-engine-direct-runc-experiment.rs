#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    match work_engine_manual_host::direct_runc::entry(std::env::args_os().skip(1)) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("direct runc experiment: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("direct runc experiment requires Linux");
    std::process::ExitCode::FAILURE
}
