//! Shared supervisor-side cut consumption; does not issue any observer or runtime effects.

use super::{
    InitGeneration,
    archive::{self, save_json},
    invalid,
    resources::is_sha,
};
use serde_json::json;
use std::{fs::File, io};

pub(super) const PERSISTED_REASON_CHARS: usize = 512;

pub(super) fn require_cut<T>(
    archive: &File,
    phase: &str,
    init: &InitGeneration,
    observer: &InitGeneration,
    receive_and_verify: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    receive_and_verify().map_err(|error| {
        // Complete this write before the caller's observer join and scoped
        // abort. An observer-owned raw cut can already exist or arrive late;
        // this record asserts neither its absence nor the outcome of detach.
        let record = json!({
            "schema":1,"producer":"supervisor","phase":phase,"init":init,"observer":observer,
            "status":"verified-cut-unavailable","rawArchive":"not-established-by-supervisor",
            "detach":"not-inferred","positiveCutConsumed":false,
            "reason":{"error":error.to_string().chars().take(PERSISTED_REASON_CHARS).collect::<String>(),"errno":error.raw_os_error()},
        });
        match save_json(archive, &format!("{phase}-observation-unavailable.json"), &record) {
            Ok(_) => error,
            Err(e) => invalid(format!("{error}; {phase} supervisor unavailability archive failed: {e}")),
        }
    })
}

pub(super) fn checked_cut(
    archive: &File,
    name: &str,
    phase: &str,
    digest: &str,
    init: &InitGeneration,
    observer: &InitGeneration,
) -> io::Result<()> {
    validate_cut(name, phase, digest, init, observer, |name| {
        archive::get(archive, name)
    })
}

pub(super) fn validate_cut(
    name: &str,
    phase: &str,
    digest: &str,
    init: &InitGeneration,
    observer: &InitGeneration,
    read: impl Fn(&str) -> io::Result<Vec<u8>>,
) -> io::Result<()> {
    let bytes = read(name)?;
    if !is_sha(digest) || crate::digest(&bytes) != digest {
        return Err(invalid("observer applied record digest crossed"));
    }
    let applied: serde_json::Value = serde_json::from_slice(&bytes).map_err(invalid)?;
    let pin: super::observe::ArchiveRef =
        serde_json::from_value(applied["rawObservation"].clone()).map_err(invalid)?;
    let raw = read(&format!("observed-{phase}.json"))?;
    let parsed: serde_json::Value = serde_json::from_slice(&raw).map_err(invalid)?;
    if raw.len() != pin.length
        || !is_sha(&pin.sha256)
        || crate::digest(&raw) != pin.sha256
        || parsed["schema"] != 2
        || parsed["phase"] != phase
        || parsed["init"] != json!(init)
        || parsed["observer"] != applied["observer"]
        || applied["observer"] != json!(observer)
        || applied["applied"]["running"] != (phase == "running")
        || parsed["generationStable"] != true
        || parsed["captureOverflow"] != false
        || parsed.get("refusal") != Some(&serde_json::Value::Null)
        || applied["applied"]["init"] != json!(init)
    {
        return Err(invalid("raw applied observation crossed the consumed cut"));
    }
    Ok(())
}
