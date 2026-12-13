//! Sealed offline inputs and the mandatory, independently generated host receipt.
use super::super::{invalid, observe::PolicyPin, prepare, resources, resources::is_sha, seccomp};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{self, Write},
};

pub(in super::super) const CONVERSION_SHA256: &str =
    "73175f4945d0b60b1c8427380457be37c27c64f59ff182d044379318926bbdf3";
const OFFLINE: &[u8] = include_bytes!("reference-v1.5.3.json");
const INPUT_SHA256: &str = "b2c0b2c5432dcbd0c2efbfab5e5f732d138944595d967af22e86ce233639d52e";
const INPUT: &[u8; 512] = include_bytes!("device-input-v1.5.3.bin");
const DERIVATION_SHA256: &str = "d8e4a12a8241f1c71a25f99206ccdcdb635f1fda7ed5b431a5a1daa8a0753bf7";
const SCHEMA: &str = "work-engine.root-diagnostic.device-reference.v1";
const METHOD: &str = "unattached-load-and-readback-of-sealed-ordered-input";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Export {
    release: String,
    go: String,
    libseccomp: String,
    conversion_sha256: String,
    device_ebpf_input_instructions: usize,
    device_ebpf_input_sha256: String,
    device_ebpf_translated_sha256: Option<String>,
    sampled_cbpf_derivations: usize,
    sampled_cbpf_variants: usize,
    seccomp: seccomp::Reference,
}

fn exported() -> io::Result<Export> {
    let e: Export = serde_json::from_slice(OFFLINE)?;
    e.seccomp.validate()?;
    if e.release != "v1.5.3"
        || e.go != "go1.26.11"
        || e.libseccomp != "2.6.1"
        || e.conversion_sha256 != CONVERSION_SHA256
        || e.device_ebpf_input_instructions != 64
        || e.device_ebpf_input_sha256 != INPUT_SHA256
        || e.device_ebpf_translated_sha256.is_some()
        || e.sampled_cbpf_derivations != 24
        || !(2..=24).contains(&e.sampled_cbpf_variants)
    {
        return Err(invalid("crossed offline v1.5.3 reference"));
    }
    Ok(e)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Translation {
    schema: String,
    method: Option<String>,
    release: String,
    derivation_sha256: String,
    input_sha256: String,
    translated_sha256: String,
    kernel_version_sha256: String,
    boot_id: String,
    activation_executable_sha256: String,
}

pub(super) fn kernel_digest() -> io::Result<String> {
    Ok(crate::digest(&resources::read_limit(
        File::open("/proc/version")?,
        4096,
    )?))
}

fn boot() -> io::Result<String> {
    let raw = resources::read_limit(File::open("/proc/sys/kernel/random/boot_id")?, 128)?;
    Ok(std::str::from_utf8(&raw)
        .map_err(invalid)?
        .trim_end()
        .to_owned())
}

pub(in crate::direct_runc) fn derive() -> io::Result<()> {
    // A separate, explicitly invoked administrator measurement. Never takes
    // an input path or accepts anything from a workload or cgroup attachment.
    prepare::runtime_host_context()?;
    let exe = super::custody::protected_executable(std::process::id())?;
    let export = exported()?;
    let activation_executable_sha256 = resources::hash(&exe, 128 * 1024 * 1024)?;
    let (boot_id, kernel_version_sha256) = (boot()?, kernel_digest()?);
    let translated_sha256 = prepare::diagnostic_device_reference(INPUT)?;
    let t = Translation {
        schema: SCHEMA.into(),
        method: Some(METHOD.into()),
        release: export.release,
        derivation_sha256: DERIVATION_SHA256.into(),
        input_sha256: INPUT_SHA256.into(),
        translated_sha256,
        kernel_version_sha256,
        boot_id,
        activation_executable_sha256,
    };
    retain_then_check(t, io::stdout().lock(), || Ok((boot()?, kernel_digest()?)))
}

fn retain_then_check(
    t: Translation,
    mut evidence: impl Write,
    current_host: impl FnOnce() -> io::Result<(String, String)>,
) -> io::Result<()> {
    // The administrator directs stdout to a fresh protected file and requires
    // successful exit before using it. Measured bytes alone are not approval.
    let mut raw = serde_json::to_vec(&t)?;
    raw.push(b'\n');
    evidence.write_all(&raw)?;
    evidence.flush()?;
    let (boot, kernel) = current_host()?;
    bind(
        &raw,
        &crate::digest(&raw),
        &boot,
        &kernel,
        &t.activation_executable_sha256,
    )?;
    Ok(())
}

pub(super) fn bind(
    raw: &[u8],
    digest: &str,
    boot: &str,
    kernel: &str,
    executable: &str,
) -> io::Result<PolicyPin> {
    if crate::digest(raw) != digest {
        return Err(invalid(
            "independent translated device receipt digest differs",
        ));
    }
    let t: Translation = serde_json::from_slice(raw)?;
    let e = exported()?;
    if t.schema != SCHEMA {
        return Err(invalid("diagnostic device reference schema differs"));
    }
    match t.method.as_deref() {
        None => return Err(invalid("diagnostic device measurement provenance absent")),
        Some(METHOD) => (),
        Some(_) => return Err(invalid("diagnostic device measurement method differs")),
    }
    if t.release != e.release {
        return Err(invalid("diagnostic device reference release differs"));
    }
    if t.derivation_sha256 != DERIVATION_SHA256 {
        return Err(invalid(
            "diagnostic device reference derivation digest differs",
        ));
    }
    if t.input_sha256 != e.device_ebpf_input_sha256 {
        return Err(invalid(
            "diagnostic device reference sealed input digest differs",
        ));
    }
    // An independently loaded program need not be rewritten by the verifier.
    // The method and custody bind the measurement; byte inequality cannot.
    if !is_sha(&t.translated_sha256) {
        return Err(invalid("invalid measured diagnostic device digest"));
    }
    if !is_sha(kernel) {
        return Err(invalid("invalid selected diagnostic kernel digest"));
    }
    if !is_sha(executable) {
        return Err(invalid("invalid selected diagnostic executable digest"));
    }
    if t.boot_id != boot {
        return Err(invalid("diagnostic device reference boot differs"));
    }
    if t.kernel_version_sha256 != kernel {
        return Err(invalid("diagnostic device reference kernel digest differs"));
    }
    if t.activation_executable_sha256 != executable {
        return Err(invalid(
            "diagnostic device reference executable digest differs",
        ));
    }
    Ok(PolicyPin {
        seccomp_conversion_sha256: e.conversion_sha256,
        seccomp: e.seccomp,
        device_ebpf_sha256: t.translated_sha256,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_variants_converge_only_after_prefix_normalization() {
        let e = exported().unwrap();
        let a = include_bytes!("cbpf-stock-a.bin");
        let b = include_bytes!("cbpf-stock-b.bin");
        assert_ne!(a, b);
        e.seccomp.verify(a).unwrap();
        e.seccomp.verify(b).unwrap();
        let mut crossed = a.to_vec();
        *crossed.last_mut().unwrap() ^= 1;
        assert!(e.seccomp.verify(&crossed).is_err());
    }

    const BOOT: &str = "test-boot";

    fn kernel() -> String {
        crate::digest(b"independently selected test kernel")
    }

    fn exe() -> String {
        crate::digest(b"independently selected test executable")
    }

    // Offline test double for a completed independent kernel readback, not a
    // live fixture measurement. The expected input and readback are distinct
    // sources even when the injected bytes happen to be identical.
    fn measured(readback: &[u8]) -> Translation {
        Translation {
            schema: SCHEMA.into(),
            method: Some(METHOD.into()),
            release: "v1.5.3".into(),
            derivation_sha256: DERIVATION_SHA256.into(),
            input_sha256: INPUT_SHA256.into(),
            translated_sha256: crate::digest(readback),
            kernel_version_sha256: kernel(),
            boot_id: BOOT.into(),
            activation_executable_sha256: exe(),
        }
    }

    fn refusal(raw: &[u8], digest: &str, boot: &str, kernel: &str, exe: &str) -> String {
        bind(raw, digest, boot, kernel, exe)
            .err()
            .unwrap()
            .to_string()
    }

    #[test]
    fn independent_equal_and_different_readbacks_both_bind() {
        assert_eq!(crate::digest(INPUT), INPUT_SHA256);
        let mut rewritten = *INPUT;
        rewritten[0] ^= 1;
        for readback in [INPUT, &rewritten] {
            let mut evidence = Vec::new();
            retain_then_check(measured(readback), &mut evidence, || {
                Ok((BOOT.into(), kernel()))
            })
            .unwrap();
            let pin = bind(
                &evidence,
                &crate::digest(&evidence),
                BOOT,
                &kernel(),
                &exe(),
            )
            .unwrap();
            assert_eq!(pin.device_ebpf_sha256, crate::digest(readback));
        }
    }

    #[test]
    fn retained_measurement_is_not_acceptance() {
        let mut evidence = Vec::new();
        let err = retain_then_check(measured(INPUT), &mut evidence, || {
            Ok(("crossed-boot".into(), kernel()))
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "diagnostic device reference boot differs");
        let observed: Translation = serde_json::from_slice(&evidence).unwrap();
        assert_eq!(observed.boot_id, BOOT);
        assert_eq!(observed.translated_sha256, INPUT_SHA256);
        assert_eq!(observed.method.as_deref(), Some(METHOD));
    }

    #[test]
    fn exact_reference_binds_provenance_and_attributes_each_refusal() {
        let authentic = serde_json::to_value(measured(INPUT)).unwrap();
        for (field, changed, why) in [
            (
                "method",
                serde_json::Value::Null,
                "diagnostic device measurement provenance absent",
            ),
            (
                "method",
                "claimed-from-input".into(),
                "diagnostic device measurement method differs",
            ),
            (
                "schema",
                "other-schema".into(),
                "diagnostic device reference schema differs",
            ),
            (
                "release",
                "other-release".into(),
                "diagnostic device reference release differs",
            ),
            (
                "derivation_sha256",
                exe().into(),
                "diagnostic device reference derivation digest differs",
            ),
            (
                "input_sha256",
                exe().into(),
                "diagnostic device reference sealed input digest differs",
            ),
            (
                "translated_sha256",
                "malformed".into(),
                "invalid measured diagnostic device digest",
            ),
            (
                "boot_id",
                "other-boot".into(),
                "diagnostic device reference boot differs",
            ),
            (
                "kernel_version_sha256",
                exe().into(),
                "diagnostic device reference kernel digest differs",
            ),
            (
                "activation_executable_sha256",
                kernel().into(),
                "diagnostic device reference executable digest differs",
            ),
        ] {
            let mut changed_receipt = authentic.clone();
            changed_receipt[field] = changed;
            let raw = serde_json::to_vec(&changed_receipt).unwrap();
            assert_eq!(
                refusal(&raw, &crate::digest(&raw), BOOT, &kernel(), &exe()),
                why
            );
        }
        let mut unmarked = authentic.clone();
        unmarked.as_object_mut().unwrap().remove("method");
        let raw = serde_json::to_vec(&unmarked).unwrap();
        assert_eq!(
            refusal(&raw, &crate::digest(&raw), BOOT, &kernel(), &exe()),
            "diagnostic device measurement provenance absent"
        );
        let raw = serde_json::to_vec(&authentic).unwrap();
        let sha = crate::digest(&raw);
        assert_eq!(
            refusal(&raw, &kernel(), BOOT, &kernel(), &exe()),
            "independent translated device receipt digest differs"
        );
        assert_eq!(
            refusal(&raw, &sha, BOOT, "invalid", &exe()),
            "invalid selected diagnostic kernel digest"
        );
        assert_eq!(
            refusal(&raw, &sha, BOOT, &kernel(), "invalid"),
            "invalid selected diagnostic executable digest"
        );
        assert!(bind(b"", &crate::digest(b""), BOOT, &kernel(), &exe()).is_err());
    }
}
