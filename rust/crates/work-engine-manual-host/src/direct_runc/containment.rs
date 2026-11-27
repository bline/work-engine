//! Independent kernel cgroup sources. A missing or crossed directory cannot
//! establish retirement. A retained exact leaf is required for normal settle.
use super::resources::{fd_path, group_file, membership, read_limit, service_cgroup};
use super::{DirectoryIdentity, InitGeneration, invalid};
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

fn missing(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound
}

pub(super) fn field_read(dir: &File, name: &str) -> io::Result<String> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(fd_path(dir).join(name))?;
    String::from_utf8(read_limit(f, 16 * 1024)?).map_err(|_| invalid("invalid cgroup field text"))
}

fn populated(events: &str) -> io::Result<bool> {
    match events
        .lines()
        .filter_map(|line| line.strip_prefix("populated "))
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["0"] => Ok(false),
        ["1"] => Ok(true),
        _ => Err(invalid("invalid cgroup populated readback")),
    }
}

fn only_dir_files(dir: &File) -> io::Result<()> {
    for f in fs::read_dir(fd_path(dir))? {
        if !f?.file_type()?.is_file() {
            return Err(invalid(
                "unexpected cgroup descendants or non-control entries",
            ));
        }
    }
    Ok(())
}

pub(super) struct Frontier {
    pub path: PathBuf,
    parent: File,
    parent_identity: DirectoryIdentity,
    leaf: Option<(File, DirectoryIdentity)>,
}

impl Frontier {
    pub(super) fn arm(attempt: &str, selected_parent: &DirectoryIdentity) -> io::Result<Self> {
        if !super::resources::is_sha(attempt) {
            return Err(invalid("invalid workload frontier id"));
        }
        let workload = service_cgroup(attempt)?.join("workload");
        let parent = group_file(&workload)?;
        let parent_identity = DirectoryIdentity::observe(&parent)?;
        let result = Self {
            path: workload.join(attempt),
            parent,
            parent_identity,
            leaf: None,
        };
        if &result.parent_identity != selected_parent
            || !field_read(&result.parent, "cgroup.procs")?.is_empty()
            || field_read(&result.parent, "cgroup.type")? != "domain\n"
            || !result.is_absent()?
        {
            return Err(invalid(
                "workload parent/leaf is not the fresh selected frontier",
            ));
        }
        Ok(result)
    }

    fn check_parent(&self) -> io::Result<()> {
        let visible = group_file(
            self.path
                .parent()
                .ok_or_else(|| invalid("missing workload parent"))?,
        )?;
        if DirectoryIdentity::observe(&visible)? != self.parent_identity
            || DirectoryIdentity::observe(&self.parent)? != self.parent_identity
        {
            return Err(invalid("selected workload parent changed"));
        }
        Ok(())
    }

    pub(super) fn is_absent(&self) -> io::Result<bool> {
        self.check_parent()?;
        match fs::symlink_metadata(&self.path) {
            Ok(_) => Ok(false),
            Err(e) if missing(&e) => Ok(true),
            Err(e) => Err(e),
        }
    }

    /// Bind once. This is an independent observation from the same protected
    /// named frontier that was absent before Create, never a PID lookup.
    pub(super) fn capture(&mut self) -> io::Result<&File> {
        self.check_parent()?;
        let visible = group_file(&self.path)?;
        let identity = DirectoryIdentity::observe(&visible)?;
        if self.leaf.as_ref().is_some_and(|(_, id)| id != &identity) {
            return Err(invalid("workload leaf was replaced"));
        }
        if self.leaf.is_none() {
            self.leaf = Some((visible, identity));
        }
        Ok(&self.leaf.as_ref().unwrap().0)
    }

    pub(super) fn live(&mut self, init: &InitGeneration) -> io::Result<Value> {
        if membership(init.pid)? != self.path
            || InitGeneration::observe(&init.runtime_id, init.pid)? != *init
        {
            return Err(invalid(
                "init generation outside exact workload containment",
            ));
        }
        let dir = self.capture()?;
        let ev = field_read(dir, "cgroup.events")?;
        let procs = field_read(dir, "cgroup.procs")?;
        if !populated(&ev)?
            || procs != format!("{}\n", init.pid)
            || field_read(dir, "cgroup.type")? != "domain\n"
            || field_read(dir, "pids.max")? != "48\n"
            || field_read(dir, "memory.max")? != "536870912\n"
        {
            return Err(invalid(
                "workload cgroup differs from the closed effective policy",
            ));
        }
        only_dir_files(dir)?;
        Ok(
            json!({"leaf":DirectoryIdentity::observe(dir)?, "events":ev, "procs":procs,
            "pidsMax":48, "memoryMax":536870912}),
        )
    }

    /// Empty-held leaf, prior to runc delete. Absent source is an error.
    pub(super) fn end(&mut self) -> io::Result<Value> {
        if self.leaf.is_none() {
            return Err(invalid("workload cgroup was never observed live"));
        }
        let dir = self.capture()?;
        let ev = field_read(dir, "cgroup.events")?;
        if populated(&ev)? || !field_read(dir, "cgroup.procs")?.is_empty() {
            return Err(invalid("exact workload scope is still populated"));
        }
        only_dir_files(dir)?;
        Ok(json!({"leaf":DirectoryIdentity::observe(dir)?, "events":ev, "procs":""}))
    }

    /// Exact cleanup-only effect. Never signals a PID found by lookup or a
    /// broader parent group. The administrative sole-writer premise excludes
    /// crossing the newly created leaf after a possibly accepted Create.
    pub(super) fn kill_marked_leaf(&mut self) -> io::Result<()> {
        let dir = self.capture()?;
        OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(fd_path(dir).join("cgroup.kill"))?
            .write_all(b"1")
    }

    pub(super) fn empty(&mut self) -> io::Result<bool> {
        let dir = self.capture()?;
        Ok(!populated(&field_read(dir, "cgroup.events")?)?
            && field_read(dir, "cgroup.procs")?.is_empty())
    }
}
