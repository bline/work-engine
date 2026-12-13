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

pub(super) fn only_dir_files(dir: &File) -> io::Result<()> {
    for f in fs::read_dir(fd_path(dir))? {
        if !f?.file_type()?.is_file() {
            return Err(invalid(
                "unexpected cgroup descendants or non-control entries",
            ));
        }
    }
    Ok(())
}

pub(super) struct LiveFields {
    fields: [io::Result<String>; 5],
    cpu: Option<io::Result<String>>,
    leaf: io::Result<DirectoryIdentity>,
    children: io::Result<Vec<String>>,
}

impl LiveFields {
    pub(super) fn read(
        dir: &File,
        cpu_required: bool,
        mut field: impl FnMut(&File, &str) -> io::Result<String>,
    ) -> Self {
        Self {
            fields: [
                "cgroup.events",
                "cgroup.procs",
                "cgroup.type",
                "pids.max",
                "memory.max",
            ]
            .map(|name| field(dir, name)),
            cpu: cpu_required.then(|| field(dir, "cpu.max")),
            leaf: DirectoryIdentity::observe(dir),
            children: (|| {
                let mut found = Vec::new();
                for (index, e) in fs::read_dir(fd_path(dir))?.enumerate() {
                    if index >= 256 {
                        return Err(invalid("workload cgroup control-entry bound exceeded"));
                    }
                    let e = e?;
                    if !e.file_type()?.is_file() {
                        found.push(e.file_name().to_string_lossy().into_owned());
                    }
                    if found.len() >= 16 {
                        return Err(invalid("workload cgroup non-control entry bound exceeded"));
                    }
                }
                Ok(found)
            })(),
        }
    }

    pub(super) fn identity(&self) -> io::Result<&DirectoryIdentity> {
        self.leaf.as_ref().map_err(invalid)
    }

    pub(super) fn children(&self) -> io::Result<&Vec<String>> {
        self.children.as_ref().map_err(invalid)
    }

    pub(super) fn verify(self, pid: u32) -> io::Result<Value> {
        let [ev, procs, kind, pids, memory] = self.fields;
        let (ev, procs) = (ev?, procs?);
        if !populated(&ev)?
            || procs != format!("{pid}\n")
            || kind? != "domain\n"
            || pids? != "48\n"
            || memory? != "536870912\n"
            || !self.children?.is_empty()
        {
            return Err(invalid(
                "workload cgroup differs from the closed effective policy",
            ));
        }
        let mut measured = json!({"leaf":self.leaf?, "events":ev, "procs":procs,
            "pidsMax":48, "memoryMax":536870912});
        if let Some(cpu) = self.cpu {
            let cpu = cpu?;
            let period = super::oci::workspace_tool::CPU_PERIOD_US;
            if cpu != format!("{period} {period}\n") {
                return Err(invalid("workspace tool CPU bound differs"));
            }
            measured["cpuMax"] = json!(cpu);
        }
        Ok(measured)
    }
}

#[cfg(test)]
#[test]
fn tool_live_scope_requires_exact_cpu_and_no_children() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = File::open(tmp.path()).unwrap();
    let read = |cpu: Option<&'static str>| {
        move |_: &File, field: &str| -> io::Result<String> {
            Ok(match field {
                "cgroup.events" => "populated 1\n",
                "cgroup.procs" => "456\n",
                "cgroup.type" => "domain\n",
                "pids.max" => "48\n",
                "memory.max" => "536870912\n",
                "cpu.max" => cpu.ok_or_else(|| invalid("cpu.max absent"))?,
                _ => return Err(invalid("unknown fixture field")),
            }.to_owned())
        }
    };
    assert!(LiveFields::read(&dir, true, read(None)).verify(456).is_err());
    assert!(LiveFields::read(&dir, false, read(None)).verify(456).is_ok());
    assert!(LiveFields::read(&dir, true, read(Some("max 100000\n"))).verify(456).is_err());
    assert_eq!(LiveFields::read(&dir, true, read(Some("100000 100000\n"))).verify(456).unwrap()["cpuMax"], "100000 100000\n");
    fs::create_dir(tmp.path().join("descendant")).unwrap();
    assert!(LiveFields::read(&dir, true, read(Some("100000 100000\n"))).verify(456).is_err());
}

pub(super) struct Frontier {
    pub path: PathBuf,
    parent: File,
    parent_identity: DirectoryIdentity,
    leaf: Option<(File, DirectoryIdentity)>,
    cpu_required: bool,
}

impl Frontier {
    pub(super) fn arm(attempt: &str, selected_parent: &DirectoryIdentity) -> io::Result<Self> {
        if !super::resources::is_sha(attempt) {
            return Err(invalid("invalid workload frontier id"));
        }
        Self::arm_under(
            attempt,
            service_cgroup(attempt)?.join("workload"),
            selected_parent,
            false,
        )
    }

    pub(super) fn arm_workspace_tool(
        attempt: &str,
        scope: &super::oci::workspace_tool::Scope,
        selected_parent: &DirectoryIdentity,
    ) -> io::Result<Self> {
        let id = scope.site().id;
        let parent = service_cgroup(attempt)?.join("workload");
        if id == attempt || !super::resources::is_sha(id) || scope.cgroup() != parent.join(id) {
            return Err(invalid("workspace tool frontier crosses selected attempt"));
        }
        Self::arm_under(id, parent, selected_parent, true)
    }

    pub(super) fn arm_diagnostic(
        attempt: &str,
        selected_parent: &DirectoryIdentity,
    ) -> io::Result<Self> {
        if !super::resources::is_sha(attempt) {
            return Err(invalid("invalid diagnostic workload frontier id"));
        }
        Self::arm_under(
            attempt,
            super::diagnostic::custody::cgroup_base(attempt).join("workload"),
            selected_parent,
            false,
        )
    }

    fn arm_under(
        attempt: &str,
        workload: PathBuf,
        selected_parent: &DirectoryIdentity,
        cpu_required: bool,
    ) -> io::Result<Self> {
        let parent = group_file(&workload)?;
        let parent_identity = DirectoryIdentity::observe(&parent)?;
        let result = Self {
            path: workload.join(attempt),
            parent,
            parent_identity,
            leaf: None,
            cpu_required,
        };
        if &result.parent_identity != selected_parent
            || !field_read(&result.parent, "cgroup.procs")?.is_empty()
            || field_read(&result.parent, "cgroup.type")? != "domain\n"
            || !result.is_absent()?
            || (cpu_required && !field_read(&result.parent, "cgroup.subtree_control")?
                .split_ascii_whitespace().any(|controller| controller == "cpu"))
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

    /// The selected receiver is the only leaf still on the workload
    /// frontier. Its liveness is a separate observation; it may be empty.
    pub(super) fn only_receiver_leaf(&mut self) -> io::Result<()> {
        if self.cpu_required || self.leaf.is_none() {
            return Err(invalid("receiver frontier not retained"));
        }
        only_dir_files(self.capture()?)?;
        if !field_read(&self.parent, "cgroup.procs")?.is_empty() {
            return Err(invalid("uncontained workload parent process"));
        }
        let name = self.path.file_name().ok_or_else(|| invalid("receiver leaf name absent"))?;
        let mut found = false;
        for (index, row) in fs::read_dir(fd_path(&self.parent))?.enumerate() {
            if index >= 256 {
                return Err(invalid("workload parent control-entry bound exceeded"));
            }
            let row = row?;
            let kind = row.file_type()?;
            if kind.is_dir() && row.file_name() == name && !found {
                found = true;
            } else if !kind.is_file() {
                return Err(invalid("workspace or unknown workload leaf still present"));
            }
        }
        if !found {
            return Err(invalid("retained receiver leaf absent from selected parent"));
        }
        Ok(())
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

    /// Safety-only preflight. Bind the actual task and new leaf without
    /// consuming the independent observer's limits/topology verdict.
    pub(super) fn bind_live(&mut self, init: &InitGeneration) -> io::Result<&File> {
        if membership(init.pid)? != self.path
            || InitGeneration::observe(&init.runtime_id, init.pid)? != *init
        {
            return Err(invalid(
                "init generation outside exact workload containment",
            ));
        }
        self.capture()
    }

    pub(super) fn cpu_required(&self) -> bool { self.cpu_required }

    pub(super) fn live(&mut self, init: &InitGeneration) -> io::Result<Value> {
        let cpu_required = self.cpu_required;
        let dir = self.bind_live(init)?;
        LiveFields::read(dir, cpu_required, field_read).verify(init.pid)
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
