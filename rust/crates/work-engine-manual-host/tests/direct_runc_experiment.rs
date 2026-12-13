//! Exercise the built entry point's negative, non-operational routes only.
#![cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]

use std::process::Command;

#[test]
fn default_off_binary_refuses_ambient_activation_and_generic_runtime_commands() {
    let binary = env!("CARGO_BIN_EXE_work-engine-direct-runc-experiment");
    for args in [
        &[][..],
        &["create"][..],
        &["start"][..],
        &["run", "/tmp/arbitrary-bundle"][..],
    ] {
        let result = Command::new(binary)
            .args(args)
            .env_clear()
            .env("WORK_ENGINE_DIRECT_RUNC_EXPERIMENT", "1")
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
        assert!(
            String::from_utf8(result.stderr)
                .unwrap()
                .contains("disabled by default")
        );
    }
}
