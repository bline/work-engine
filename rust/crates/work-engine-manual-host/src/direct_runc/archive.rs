use super::resources::{fd_path, open, read_private};
use super::{DirectoryIdentity, OciPlan, invalid, wait};
use serde::{Serialize, de::DeserializeOwned};
use std::ffi::CString;
use std::fs::{self, File};
use std::io;

pub(super) fn save(dir: &File, name: &str, bytes: &[u8]) -> io::Result<String> {
    if name.is_empty()
        || name.len() > 120
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_.".contains(&b))
        || name.starts_with('.')
        || bytes.len() > 1024 * 1024
    {
        return Err(invalid("invalid direct observer archive leaf"));
    }
    let tmp = CString::new(format!(".{name}.pending")).map_err(invalid)?;
    let name = CString::new(name).map_err(invalid)?;
    wait::persist(dir, &tmp, &name, bytes)?;
    Ok(crate::digest(bytes))
}

pub(super) fn save_json(dir: &File, name: &str, val: &impl Serialize) -> io::Result<String> {
    save(dir, name, &serde_json::to_vec(val)?)
}

pub(super) fn get(dir: &File, name: &str) -> io::Result<Vec<u8>> {
    read_private(&fd_path(dir).join(name), 1024 * 1024)
}

pub(super) fn checked(archive: &File, name: &str, digest: &str) -> io::Result<()> {
    if !super::resources::is_sha(digest) || crate::digest(&get(archive, name)?) != digest {
        return Err(invalid("observer archive digest crossed"));
    }
    Ok(())
}

pub(super) fn get_json<T: DeserializeOwned>(dir: &File, name: &str) -> io::Result<(T, String)> {
    let raw = get(dir, name)?;
    Ok((serde_json::from_slice(&raw)?, crate::digest(&raw)))
}

pub(super) fn absent(dir: &File, name: &str) -> io::Result<bool> {
    match fs::symlink_metadata(fd_path(dir).join(name)) {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e),
    }
}

pub(super) fn expected_unmounted(plan: &OciPlan, identity: &DirectoryIdentity) -> io::Result<()> {
    if &DirectoryIdentity::observe(&open(&plan.allocation().join("b/rootfs"), true)?)? != identity {
        return Err(invalid(
            "prepared mount did not return to the exact unmounted target",
        ));
    }
    Ok(())
}
