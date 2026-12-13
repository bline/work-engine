//! Read the current selection at the existing protected Server startup cut.
//! A caller can veto by asserting the digest of its retained config read, but
//! cannot supply either the Campaign document or approval bytes to this path.
use std::fs::{self, File, Metadata};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::codec::raw_sha256;
use crate::{CampaignError, Result};

// This is also capped independently of the Server's general request parser.
const CONFIG_LIMIT: u64 = 1024 * 1024;

#[derive(Deserialize)]
struct ServerConfig {
    controlled_builder: Selection,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Selection {
    pub(super) prebuild_sha256: String,
    pub(super) prebuild_document: String,
    pub(super) current_approval: Option<String>,
    // Retained and checked by Server; not a Campaign or Host authority input.
    #[serde(rename = "operations_root")]
    _operations_root: Option<PathBuf>,
    #[serde(default, rename = "dispatch")]
    _dispatch: bool,
    pub(super) export_source: Option<super::export::Selection>,
}

fn invalid(detail: &str) -> CampaignError {
    CampaignError::Conflict(format!("protected controlled Builder startup: {detail}"))
}

fn version(m: &Metadata) -> (u64, u64, u64, u32, u32, u64, i64, i64, i64, i64) {
    (
        m.dev(),
        m.ino(),
        m.len(),
        m.uid(),
        m.mode(),
        m.nlink(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    )
}

pub(super) fn read(path: &Path, locked: &File, startup_sha256: &str) -> Result<Selection> {
    decode(&read_bytes(path, locked, startup_sha256)?)
}

pub(super) fn read_bytes(path: &Path, locked: &File, startup_sha256: &str) -> Result<Vec<u8>> {
    if !path.is_absolute() || PathBuf::from_iter(path.components()).as_os_str() != path.as_os_str()
    {
        return Err(invalid("config path is not canonical and absolute"));
    }
    let uid = rustix::process::geteuid().as_raw();
    for dir in path
        .ancestors()
        .skip(1)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        let m = fs::symlink_metadata(dir).map_err(|_| invalid("config ancestry unavailable"))?;
        if !m.is_dir() || (m.uid() != 0 && m.uid() != uid) || m.mode() & 0o022 != 0 {
            return Err(invalid("config ancestry is not protected"));
        }
    }
    retained_bytes(path, locked, startup_sha256, uid)
}

fn retained_bytes(path: &Path, locked: &File, startup_sha256: &str, uid: u32) -> Result<Vec<u8>> {
    let stat = || {
        locked
            .metadata()
            .map_err(|_| invalid("retained config unavailable"))
    };
    let before = stat()?;
    if !before.is_file()
        || before.uid() != uid
        || before.nlink() != 1
        || before.mode() & 0o7177 != 0
        || !(1..=CONFIG_LIMIT).contains(&before.len())
    {
        return Err(invalid("retained config is not a bounded private file"));
    }
    let mut bytes = vec![0; before.len() as usize];
    locked
        .read_exact_at(&mut bytes, 0)
        .map_err(|_| invalid("retained config read failed"))?;
    let visible = fs::symlink_metadata(path).map_err(|_| invalid("config path unavailable"))?;
    if version(&before) != version(&stat()?)
        || version(&before) != version(&visible)
        || raw_sha256(&bytes) != startup_sha256
    {
        return Err(invalid(
            "config changed or differs from the service startup read",
        ));
    }
    Ok(bytes)
}

fn decode(bytes: &[u8]) -> Result<Selection> {
    let config: ServerConfig = serde_json::from_slice(bytes)
        .map_err(|_| invalid("missing or malformed controlled Builder selection"))?;
    Ok(config.controlled_builder)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn reads_only_the_retained_exact_private_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = br#"{"version":1,"controlled_builder":{"prebuild_sha256":"independent","prebuild_document":"plan","current_approval":"approval"}}"#;
        let mut file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        fs::set_permissions(file.path(), fs::Permissions::from_mode(0o600)).unwrap();
        file.write_all(bytes).unwrap();
        let digest = raw_sha256(bytes);
        let uid = file.as_file().metadata().unwrap().uid();
        let read_retained = |path: &Path, locked: &File, sha: &str, uid| {
            decode(&retained_bytes(path, locked, sha, uid)?)
        };
        let selected = read_retained(file.path(), file.as_file(), &digest, uid).unwrap();
        assert_eq!(selected.current_approval.as_deref(), Some("approval"));
        assert!(read_retained(file.path(), file.as_file(), &"0".repeat(64), uid).is_err());
        let substitute = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        assert!(read_retained(substitute.path(), file.as_file(), &digest, uid).is_err());
        fs::set_permissions(file.path(), fs::Permissions::from_mode(0o640)).unwrap();
        assert!(read_retained(file.path(), file.as_file(), &digest, uid).is_err());
    }
}
