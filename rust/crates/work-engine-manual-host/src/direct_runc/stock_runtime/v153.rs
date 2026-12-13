//! Pure stock v1.5.3 policy reference for the byte-identical governed OCI
//! seccomp and device requests, independently derived in the earlier offline
//! release export. Neither diagnostic startup nor its Host receipt is reused.
use super::super::{invalid, seccomp};
use serde::Deserialize;
use std::io;

pub(in crate::direct_runc) const CONVERSION_SHA256: &str =
    "73175f4945d0b60b1c8427380457be37c27c64f59ff182d044379318926bbdf3";
const DEVICE_INPUT_SHA256: &str =
    "b2c0b2c5432dcbd0c2efbfab5e5f732d138944595d967af22e86ce233639d52e";
const EXPORT_SHA256: &str =
    "700cf88baba9b62af3cf01d400d3c6fae6c8d884dbb7eaf52fb3f9a9a9e2089e";
const EXPORT: &[u8] = include_bytes!("../diagnostic/reference-v1.5.3.json");

pub(in crate::direct_runc) fn check_policy(
    conversion: &str,
    seccomp: &seccomp::Reference,
    device_input: &str,
) -> io::Result<()> {
    #[derive(Deserialize)]
    struct Reference {
        release: String,
        libseccomp: String,
        conversion_sha256: String,
        device_ebpf_input_sha256: String,
        seccomp: seccomp::Reference,
    }
    if crate::digest(EXPORT) != EXPORT_SHA256 {
        return Err(invalid("stock v1.5.3 policy export bytes changed"));
    }
    let expected: Reference = serde_json::from_slice(EXPORT)?;
    expected.seccomp.validate()?;
    if expected.release != "v1.5.3"
        || expected.libseccomp != "2.6.1"
        || expected.conversion_sha256 != CONVERSION_SHA256
        || expected.device_ebpf_input_sha256 != DEVICE_INPUT_SHA256
        || conversion != CONVERSION_SHA256
        || device_input != DEVICE_INPUT_SHA256
        || *seccomp != expected.seccomp
    {
        return Err(invalid("A11h policy differs from the independent stock v1.5.3 export"));
    }
    Ok(())
}
