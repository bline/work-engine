//! Dedicated downstream Gate B effect adapter. The protected Campaign
//! selection supplies all effect inputs; this binary accepts phase verbs only.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    use work_engine_manual_host::pi_docker::coding::validation::cargo_gate_a::hosted_gate_b_effect_entry;

    match hosted_gate_b_effect_entry(std::env::args_os().skip(1)) {
        Ok(sha256) => {
            println!("{sha256}");
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("Gate B effect: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    std::process::ExitCode::FAILURE
}
