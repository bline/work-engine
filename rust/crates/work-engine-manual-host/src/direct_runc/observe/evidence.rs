//! Bounded diagnostic record, not a proof or an authority. Samples are taken
//! once and kept in memory; publication happens after any ptrace detach, before
//! the observer returns either a success or a refusal to its caller.
use super::{ArchiveRef, InitGeneration, ObservationRefusal, invalid};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs::File, io, io::Read, path::Path};

pub(in super::super) struct Evidence {
    pub(super) diagnostic: bool,
    values: BTreeMap<String, Value>,
    blobs: BTreeMap<String, String>,
    control: BTreeMap<String, Value>,
    bytes: usize,
    control_bytes: usize,
    overflow: bool,
}

impl Evidence {
    pub(super) fn new() -> Self {
        Self {
            diagnostic: false,
            values: BTreeMap::new(),
            blobs: BTreeMap::new(),
            control: BTreeMap::new(),
            bytes: 0,
            control_bytes: 0,
            overflow: false,
        }
    }

    pub(super) fn value(&mut self, name: impl Into<String>, value: Value) {
        let name = name.into();
        // Exact encoding on the independent values bounds the final aggregate,
        // with room left for per-entry names, digests and record metadata.
        self.bytes += value.to_string().len() + name.len() + 8;
        if self.bytes <= 900 * 1024 {
            self.values.insert(name, value);
        } else {
            self.overflow = true;
        }
    }

    pub(super) fn bytes(&mut self, name: &str, bytes: &[u8]) {
        let sha = crate::digest(bytes);
        if let Ok(text) = std::str::from_utf8(bytes) {
            self.value(name, json!({"sha256":sha,"text":text}));
        } else {
            if !self.blobs.contains_key(&sha) {
                self.bytes += bytes.len() * 2 + 80;
                if self.bytes <= 900 * 1024 {
                    self.blobs
                        .insert(sha.clone(), crate::direct_runc::resources::hex(bytes));
                } else {
                    self.overflow = true;
                }
            }
            self.value(
                name,
                json!({"sha256":sha,"encoding":"hex","bytes":bytes.len()}),
            );
        }
    }

    pub(super) fn sample<T: serde::Serialize>(
        &mut self,
        name: &str,
        result: io::Result<T>,
    ) -> io::Result<T> {
        match &result {
            Ok(v) => self.value(name, serde_json::to_value(v)?),
            Err(e) => self.error(name, e),
        }
        result
    }

    pub(in super::super) fn critical(&mut self, name: &str, v: Value) {
        self.control_bytes += name.len() + v.to_string().len() + 8;
        if self.control_bytes <= 80 * 1024 {
            self.control.insert(name.into(), v);
        } else {
            self.overflow = true;
        }
    }

    pub(in super::super) fn guard<T: serde::Serialize>(
        &mut self,
        name: &str,
        result: io::Result<T>,
    ) -> io::Result<T> {
        self.critical(
            name,
            match &result {
                Ok(v) => serde_json::to_value(v)?,
                Err(e) => error(e),
            },
        );
        result
    }

    pub(super) fn skipped(&mut self, name: &str, reason: &str) {
        self.critical(name, json!({"notObserved":reason}));
    }

    pub(super) fn error(&mut self, name: &str, e: &io::Error) {
        self.critical(name, error(e));
    }

    pub(super) fn read(
        &mut self,
        name: &str,
        path: impl AsRef<Path>,
        cap: usize,
    ) -> io::Result<Vec<u8>> {
        self.read_opened(name, File::open(path), cap)
    }

    pub(super) fn read_opened(
        &mut self,
        name: &str,
        file: io::Result<File>,
        cap: usize,
    ) -> io::Result<Vec<u8>> {
        let mut raw = Vec::new();
        let result = file.and_then(|f| f.take(cap as u64 + 1).read_to_end(&mut raw));
        let overflow = raw.len() > cap;
        if !raw.is_empty() || result.is_ok() {
            raw.truncate(cap);
            self.bytes(name, &raw);
        }
        if overflow || result.is_err() {
            let e = result
                .err()
                .unwrap_or_else(|| invalid("diagnostic source exceeds byte cap"));
            self.error(&format!("{name}.read"), &e);
            return Err(e);
        }
        Ok(raw)
    }

    pub(super) fn text(
        &mut self,
        name: &str,
        path: impl AsRef<Path>,
        cap: usize,
    ) -> io::Result<String> {
        String::from_utf8(self.read(name, path, cap)?)
            .map_err(invalid)
            .inspect_err(|e| self.error(&format!("{name}.utf8"), e))
    }

    pub(super) fn finish<T>(
        self,
        sink: &File,
        init: &InitGeneration,
        observer: &InitGeneration,
        running: bool,
        generation_stable: bool,
        result: io::Result<T>,
    ) -> io::Result<(T, ArchiveRef)> {
        let phase = if running { "running" } else { "held" };
        let original = result.as_ref().err().map(error);
        let result = if !generation_stable || self.overflow {
            let scope = "diagnostic observation crossed generation or bound";
            // If archive persistence also fails, the returned refusal must
            // still carry the earlier safety/detach cause held in memory.
            Err(match result {
                result if self.diagnostic => ObservationRefusal::Scope(result.err()).into_error(),
                Ok(_) => invalid(scope),
                Err(prior) => invalid(format!("{scope}; prior cut refusal: {prior}")),
            })
        } else {
            result
        };
        let bytes = serde_json::to_vec(&json!({
            "schema":2, "phase":phase, "init":init,"observer":observer,
            "generationStable":generation_stable,"captureOverflow":self.overflow,
            "refusal":result.as_ref().err().map(error),"predicateRefusal":original,
            "sources":self.values,"control":self.control,"hexBySha256":self.blobs,
        }))?;
        let written = super::super::archive::save(sink, &format!("observed-{phase}.json"), &bytes);
        match (result, written) {
            (result, Ok(sha256)) => result.map(|v| {
                (
                    v,
                    ArchiveRef {
                        sha256,
                        length: bytes.len(),
                    },
                )
            }),
            (result, Err(write)) if self.diagnostic => Err(ObservationRefusal::Archive {
                phase,
                write,
                prior: result.err(),
            }
            .into_error()),
            (Ok(_), Err(e)) => Err(invalid(format!("{phase} observation archive failed: {e}"))),
            (Err(prior), Err(e)) => Err(invalid(format!(
                "{phase} observation archive failed: {e}; original refusal: {prior}"
            ))),
        }
    }
}

pub(in super::super) fn error(e: &io::Error) -> Value {
    let errno = match e.get_ref().and_then(|e| e.downcast_ref::<ObservationRefusal>()) {
        // A single-cause wrapper adds a transport label, not a new cause.
        Some(ObservationRefusal::Detach(cause) | ObservationRefusal::ScanStopped(cause)) => {
            cause.raw_os_error()
        }
        _ => e.raw_os_error(),
    };
    json!({"error": e.to_string().chars().take(400).collect::<String>(),"errno":errno})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    fn sink() -> (tempfile::TempDir, File, InitGeneration) {
        let tmp = tempfile::tempdir().unwrap();
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let dir = File::open(tmp.path()).unwrap();
        let g = InitGeneration {
            runtime_id: "a".repeat(64),
            boot_id: "fixture".into(),
            pid: 404,
            start_ticks: 33,
        };
        (tmp, dir, g)
    }

    #[test]
    fn refusal_preserves_exact_mount_bytes_and_never_writes_applied_file() {
        let (tmp, dir, g) = sink();
        let input = b"23 22 7:42 / / ro,relatime - squashfs /dev/loop42 ro\n";
        let p = tmp.path().join("in");
        fs::write(&p, input).unwrap();
        let mut e = Evidence::new();
        let raw = e.text("mountinfo", &p, 65536).unwrap();
        let nodes = super::super::MountNodes::new();
        let decision = super::super::mounts(&raw, &nodes, super::super::Payload::Receiver);
        assert!(
            e.finish(&dir, &g, &g, false, true, decision)
                .unwrap_err()
                .to_string()
                .contains("applied mount differs: /")
        );
        let v: Value =
            serde_json::from_slice(&fs::read(tmp.path().join("observed-held.json")).unwrap())
                .unwrap();
        assert_eq!(v["sources"]["mountinfo"]["text"], raw);
        assert_eq!(v["sources"]["mountinfo"]["sha256"], crate::digest(input));
        assert_eq!(v["init"], json!(g));
        assert!(
            v["refusal"]["error"]
                .as_str()
                .unwrap()
                .contains("applied mount differs: /")
        );
        assert!(!tmp.path().join("applied-created.json").exists());
    }

    #[test]
    fn read_failure_binary_prefix_stale_generation_and_no_replace_fail_closed() {
        let (tmp, dir, g) = sink();
        let p = tmp.path().join("in");
        fs::write(&p, [255, 0, 1, 2]).unwrap();
        let mut e = Evidence::new();
        assert!(e.read("bounded", &p, 3).is_err());
        assert!(e.text("absent", tmp.path().join("absent"), 4096).is_err());
        assert!(e.finish(&dir, &g, &g, true, false, Ok(())).is_err());
        let target = tmp.path().join("observed-running.json");
        let raw = fs::read(&target).unwrap();
        let v: Value = serde_json::from_slice(&raw).unwrap();
        let sha = crate::digest(&[255, 0, 1]);
        assert_eq!(v["hexBySha256"][sha], "ff0001");
        assert_eq!(v["control"]["absent.read"]["errno"], libc::ENOENT);
        assert_eq!(v["generationStable"], false);
        let e = Evidence::new()
            .finish(&dir, &g, &g, true, true, Ok(()))
            .unwrap_err();
        assert!(e.to_string().contains("observation archive failed"));
        assert_eq!(fs::read(&target).unwrap(), raw);
    }
}
