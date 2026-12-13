//! Readback only, from the pinned protected archive. No directory traversal,
//! workload /export contents, runtime log, hidden writes or operator inputs.
use super::{
    super::{DirectoryIdentity, archive, invalid, resources},
    custody::Custody,
};
use std::{fs::File, io, os::unix::fs::MetadataExt};

const MEMBERS: &[&str] = &[
    "wait-owner.json",
    "config.selected.json",
    "prepared-mountinfo.raw",
    "prepared-mount.json",
    "diagnostic-setup-refused.json",
    "diagnostic-create-intent.json",
    "diagnostic-create-cli.json",
    "held-preflight-refused.json",
    "observed-held.json",
    "applied-created.json",
    "held-observation-unavailable.json",
    "diagnostic-start-intent.json",
    "diagnostic-start-cli.json",
    "observed-running.json",
    "applied-ready.json",
    "running-observation-unavailable.json",
    "diagnostic-eof.json",
    "exit.json",
    "reap.json",
    "diagnostic-stdout.raw",
    "diagnostic-terminal.json",
    "failure-stdout.raw",
    "failure-stderr.raw",
    "observer-failure.json",
    "diagnostic-abort.json",
    "diagnostic-outcome.json",
];

#[derive(Debug)]
pub(super) struct Member {
    pub name: &'static str,
    pub bytes: Vec<u8>,
    pub sha256: String,
}

#[derive(Debug)]
pub(super) struct Evidence {
    pub present: Vec<Member>,
    pub absent: Vec<&'static str>,
}

impl Evidence {
    pub(super) fn manifest(&self) -> serde_json::Value {
        let members: Vec<_> = self
            .present
            .iter()
            .map(|m| {
                serde_json::json!({
                    "name":m.name, "sha256":m.sha256, "length":m.bytes.len()
                })
            })
            .collect();
        serde_json::json!({"present":members, "absent":self.absent})
    }
}

pub(super) fn read(custody: &Custody, archive: &File) -> io::Result<Evidence> {
    if DirectoryIdentity::observe(&custody.archive()?)? != DirectoryIdentity::observe(archive)? {
        return Err(invalid(
            "export archive does not match the root-held readback",
        ));
    }
    read_allowed(archive)
}

fn read_allowed(dir: &File) -> io::Result<Evidence> {
    let mut result = Evidence {
        present: Vec::new(),
        absent: Vec::new(),
    };
    let mut total = 0usize;
    let mut errors = Vec::new();
    for &name in MEMBERS {
        let bytes = (|| {
            if archive::absent(dir, name)? {
                return Ok(None);
            }
            if matches!(name, "failure-stdout.raw" | "failure-stderr.raw") {
                // Empty bounded streams are meaningful. Still require the
                // exact root-private regular archive leaf; no symlink fallback.
                let f = resources::open(&resources::fd_path(dir).join(name), false)?;
                let m = f.metadata()?;
                if !m.is_file() || m.uid() != 0 || m.nlink() != 1 || m.mode() & 0o7177 != 0 {
                    return Err(invalid("not a protected diagnostic stream"));
                }
                let bytes = resources::read_limit(f, 64 * 1024)?;
                if bytes.len() as u64 != m.len() {
                    return Err(invalid("protected diagnostic stream changed size"));
                }
                Ok(Some(bytes))
            } else {
                archive::get(dir, name).map(Some)
            }
        })();
        match bytes {
            Ok(None) => result.absent.push(name),
            Ok(Some(bytes)) => {
                total += bytes.len();
                if total > 8 * 1024 * 1024 {
                    return Err(invalid("bounded diagnostic evidence export exceeded"));
                }
                result.present.push(Member {
                    name,
                    sha256: crate::digest(&bytes),
                    bytes,
                });
            }
            Err(e) => errors.push(format!("{name}: {e}")),
        }
    }
    if !errors.is_empty() {
        return Err(invalid(errors.join("; ")));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_runtime_logs_pending_bytes_or_arbitrary_names_can_be_exported() {
        let temp = tempfile::tempdir().unwrap();
        let dir = File::open(temp.path()).unwrap();
        for name in [
            "runc.log",
            ".exit.pending",
            "anything.json",
            "diagnostic-selection.json",
        ] {
            std::fs::write(temp.path().join(name), b"not evidence").unwrap();
        }
        let report = read_allowed(&dir).unwrap();
        assert!(report.present.is_empty());
        assert_eq!(report.absent, MEMBERS);
    }
}
