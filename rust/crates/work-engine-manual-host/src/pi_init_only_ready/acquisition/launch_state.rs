//! Stock rootful Moby/containerd/runc launch inputs and retained init state.
//! These records identify the selected launch; they do not by themselves
//! establish applied policy, stdout provenance, or coverage of a Held cut.

use super::super::{ResolvedLaunch, Startup, StartupBacking, StdoutRoute, TaskKey};
use super::{Custody, Kind, Result, StartRpc, campaign_digest, full_hex, invalid, refuse, within};
use rustix::fs::OFlags;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Instant,
};

#[path = "launch_state/root.rs"]
mod root;

const BUNDLES: &str = "/run/containerd/io.containerd.runtime.v2.task/moby";
const RUNC_ROOT: &str = "/run/docker/runtime-runc";
const RUNC_ROOT_ALIAS: &str = "/var/run/docker/runtime-runc";
const MAX_FILE: u64 = 32 * 1024;
pub(super) const RUNC: &str = "/usr/bin/runc";

#[derive(Serialize)]
pub(super) struct LaunchState {
    bundle: PathBuf,
    spec: Raw,
    state: Raw,
    runtime: Raw,
    options: Raw,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "snake_case", tag = "status", content = "value")]
enum Field<T> {
    #[default]
    Absent,
    Invalid,
    Present(T),
}

impl<T> Field<T> {
    fn value(&self) -> Option<&T> {
        match self {
            Self::Present(value) => Some(value),
            _ => None,
        }
    }
}

fn field<'de, D: Deserializer<'de>, T: serde::de::DeserializeOwned>(
    d: D,
) -> std::result::Result<Field<T>, D::Error> {
    Ok(match serde_json::from_value(Value::deserialize(d)?) {
        Ok(value) => Field::Present(value),
        Err(_) => Field::Invalid,
    })
}

#[derive(Deserialize, Serialize)]
struct RuncOptions {
    #[serde(default, deserialize_with = "field")]
    binary_name: Field<String>,
    #[serde(default, deserialize_with = "field")]
    root: Field<String>,
    #[serde(default, deserialize_with = "field")]
    no_pivot_root: Field<bool>,
}

impl RuncOptions {
    fn pivot_disabled(&self) -> Option<bool> {
        match self.no_pivot_root {
            Field::Absent => Some(false),
            Field::Present(value) => Some(value),
            Field::Invalid => None,
        }
    }
}

#[derive(Serialize)]
struct Raw {
    path: PathBuf,
    device: u64,
    inode: u64,
    text: String,
}

#[derive(Deserialize)]
struct State {
    id: String,
    init_process_pid: u32,
    init_process_start: u64,
    created: String,
    external_descriptors: Option<Value>,
    cgroup_paths: BTreeMap<String, String>,
    config: Config,
}

#[derive(Deserialize)]
struct Config {
    rootfs: String,
    labels: Vec<String>,
    #[serde(default)]
    readonlyfs: bool,
    #[serde(default)]
    rootless_euid: bool,
    #[serde(default)]
    rootless_cgroups: bool,
    #[serde(default)]
    no_new_privileges: bool,
    seccomp: Option<Value>,
    mask_paths: Vec<String>,
    readonly_paths: Vec<String>,
}

#[derive(Deserialize)]
struct Spec {
    process: Process,
    root: Root,
    linux: Linux,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Process {
    #[serde(default)]
    terminal: bool,
    args: Vec<String>,
    cwd: String,
    env: Vec<String>,
    no_new_privileges: bool,
    apparmor_profile: String,
    user: User,
}

#[derive(Deserialize)]
struct User {
    uid: u32,
}

#[derive(Deserialize)]
struct Root {
    path: String,
    readonly: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Linux {
    masked_paths: Vec<String>,
    readonly_paths: Vec<String>,
    seccomp: Option<Value>,
}

pub(super) struct InitCoordinates {
    pub(super) ticks: u64,
    pub(super) cgroup: String,
}

fn pipe_inode(link: &str) -> Option<u64> {
    let inode = link.strip_prefix("pipe:[")?.strip_suffix(']')?;
    let number: u64 = inode.parse().ok()?;
    (number != 0 && inode == number.to_string()).then_some(number)
}

fn hex_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8] = b"0123456789abcdef";
    let mut text = String::with_capacity(2 * bytes.len());
    for &byte in bytes {
        text.push(HEX[usize::from(byte >> 4)] as char);
        text.push(HEX[usize::from(byte & 15)] as char);
    }
    text
}

fn serialize_hex<S: Serializer>(
    bytes: &[u8],
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.serialize_str(&hex_bytes(bytes))
}

#[derive(Serialize)]
struct Input {
    path: PathBuf,
    node: Option<root::Node>,
    start_stamp: Option<(u64, i64, i64, i64, i64)>,
    #[serde(flatten)]
    read: Observation<Bytes>,
}

#[derive(Serialize)]
struct Bytes {
    sha256: String,
    #[serde(serialize_with = "serialize_hex")]
    bytes_hex: Vec<u8>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case", tag = "status", content = "detail")]
enum Observation<T> {
    Observed(T),
    Unavailable { reason: String, errno: Option<i32> },
}

impl<T> Observation<T> {
    fn value(&self) -> Option<&T> {
        match self {
            Self::Observed(value) => Some(value),
            Self::Unavailable { .. } => None,
        }
    }

    fn result(result: Result<T>) -> Self {
        match result {
            Ok(value) => Self::Observed(value),
            Err(error) => Self::Unavailable {
                errno: match &error {
                    crate::Error::Io(io) => io.raw_os_error(),
                    _ => None,
                },
                reason: error.to_string(),
            },
        }
    }
}

fn bundle_file(path: &Path) -> Result<File> {
    if fs::canonicalize(path)? != path {
        return refuse("selected launch records are not on the canonical stock path");
    }
    for dir in path.ancestors().skip(1) {
        let m = fs::symlink_metadata(dir)?;
        // A POSIX ACL write grant to a named user/group must also be in
        // the group-class mask; do not allow either outside write bit.
        if !m.is_dir() || m.uid() != 0 || m.mode() & 0o022 != 0 {
            return refuse("selected launch record has unprotected ancestry");
        }
    }
    Ok(OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?)
}

impl Input {
    fn read(path: PathBuf, open: impl Fn(&Path) -> Result<File>, deadline: Instant) -> Self {
        let mut node = None;
        let mut start_stamp = None;
        let result = (|| {
            within(deadline)?;
            let file = open(&path)?;
            let m = file.metadata()?;
            let stamp = |m: &fs::Metadata| {
                (
                    m.len(),
                    m.mtime(),
                    m.mtime_nsec(),
                    m.ctime(),
                    m.ctime_nsec(),
                )
            };
            let identity = root::node(&file)?;
            node = Some(identity);
            start_stamp = Some(stamp(&m));
            if !m.is_file() || m.uid() != 0 || m.mode() & 0o022 != 0 || m.nlink() != 1 {
                return refuse("selected launch record is not root-controlled");
            }
            if m.len() > MAX_FILE {
                return refuse("selected launch record exceeds the byte bound");
            }
            let mut bytes = Vec::new();
            (&file).take(MAX_FILE + 1).read_to_end(&mut bytes)?;
            let after = open(&path)?;
            if bytes.len() as u64 != m.len()
                || identity != root::node(&after)?
                || stamp(&m) != stamp(&after.metadata()?)
            {
                return refuse("selected launch record changed during the read");
            }
            Ok(Bytes {
                sha256: crate::digest(&bytes),
                bytes_hex: bytes,
            })
        })();
        Self {
            path,
            node,
            start_stamp,
            read: Observation::result(result),
        }
    }

    fn text(&self) -> Result<&str> {
        let bytes = self
            .read
            .value()
            .ok_or_else(|| invalid("protected launch input unavailable"))?;
        let text = std::str::from_utf8(&bytes.bytes_hex)
            .map_err(|_| invalid("launch input is not UTF-8"))?;
        if text.is_empty() {
            return refuse("launch input is empty");
        }
        Ok(text)
    }

    fn raw(&self) -> Result<Raw> {
        let text = self.text()?.to_owned();
        let node = self
            .node
            .ok_or_else(|| invalid("launch input identity unavailable"))?;
        Ok(Raw {
            path: self.path.clone(),
            device: node.device,
            inode: node.inode,
            text,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "status", content = "reason")]
enum Predicate {
    Pass,
    Fail(&'static str),
    Unavailable(&'static str),
}

fn matches(test: Option<bool>, failure: &'static str) -> Predicate {
    match test {
        Some(true) => Predicate::Pass,
        Some(false) => Predicate::Fail(failure),
        None => Predicate::Unavailable("missing_or_invalid_operand"),
    }
}

#[derive(Serialize)]
struct Operands {
    runtime_text: Observation<String>,
    options: Observation<RuncOptions>,
    no_pivot_root_effective: Option<bool>,
    command_equal: Predicate,
    command_allowed: Predicate,
    root_spelling: Predicate,
    pivot_mode: Predicate,
}

impl Operands {
    fn project(runtime: Result<&str>, options: Result<&str>) -> Self {
        let runtime_text = Observation::result(runtime.map(str::to_owned));
        // Require an options object (serde also accepts structs as arrays).
        // Duplicate named fields cannot produce a selection.
        let options = Observation::result(options.and_then(|text| {
            if !text.trim_start().starts_with('{') {
                return refuse("launch options are not a JSON object");
            }
            Ok(serde_json::from_str::<RuncOptions>(text)?)
        }));
        let options_value = options.value();
        let command_equal = matches(
            runtime_text
                .value()
                .zip(options_value.and_then(|o| o.binary_name.value()))
                .map(|(a, b)| a == b),
            "binary_name_disagrees_with_runtime_file",
        );
        let command_allowed = matches(
            runtime_text
                .value()
                .map(|s| matches!(s.as_str(), "runc" | RUNC)),
            "non_stock_runc_command",
        );
        let root_spelling = matches(
            options_value
                .and_then(|o| o.root.value())
                .map(|s| matches!(s.as_str(), RUNC_ROOT | RUNC_ROOT_ALIAS)),
            "non_stock_root_spelling",
        );
        let no_pivot_root_effective = options_value.and_then(RuncOptions::pivot_disabled);
        let pivot_mode = matches(
            no_pivot_root_effective.map(|disabled| !disabled),
            "pivot_disabled",
        );
        Self {
            runtime_text,
            options,
            no_pivot_root_effective,
            command_equal,
            command_allowed,
            root_spelling,
            pivot_mode,
        }
    }
}

/// An opened filesystem root (not just its printable procfs link) and the
/// mount namespace in which the protected runtime paths must be interpreted.
pub(super) struct FilesystemView {
    file: File,
    pub(super) identity: ViewIdentity,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
pub(super) struct ViewIdentity {
    pub(super) namespace: (u64, u64),
    root: root::Node,
}

impl ViewIdentity {
    pub(super) fn root_coordinates(self) -> (u64, u64) {
        (self.root.device, self.root.inode)
    }
}

impl FilesystemView {
    pub(super) fn open(proc: &Path) -> Result<Self> {
        let namespace = || -> io::Result<_> {
            let m = fs::metadata(proc.join("ns/mnt"))?;
            Ok((m.dev(), m.ino()))
        };
        let before = namespace()?;
        let open = || {
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY)
                .open(proc.join("root"))
        };
        let file = open()?;
        let root = root::node(&file)?;
        if before != namespace()? || root != root::node(&open()?)? {
            return refuse("filesystem view changed during original launch observation");
        }
        Ok(Self {
            file,
            identity: ViewIdentity {
                namespace: before,
                root,
            },
        })
    }
}

#[derive(Default, Serialize)]
struct RootEvidence {
    controller: Option<ViewIdentity>,
    original_shim: Option<ViewIdentity>,
    original_shim_after: Option<ViewIdentity>,
    controller_after: Option<ViewIdentity>,
    anchor: root::Lookup,
    canonical: root::Lookup,
    selected: root::Lookup,
    reason: Option<String>,
}

pub(super) struct LaunchObservation {
    bundle: PathBuf,
    spec: Input,
    state: Input,
    runtime: Input,
    options: Input,
    operands: Operands,
    root: RootEvidence,
    anchor: Result<File>,
}

impl LaunchObservation {
    pub(super) fn read(start: &StartRpc, deadline: Instant) -> Result<Self> {
        if !full_hex(&start.full_id) {
            return refuse("selected launch requires a full ID");
        }
        let bundle = Path::new(BUNDLES).join(&start.full_id);
        let runtime = Input::read(bundle.join("runtime"), bundle_file, deadline);
        let options = Input::read(bundle.join("options.json"), bundle_file, deadline);
        let operands = Operands::project(runtime.text(), options.text());
        let spec = Input::read(bundle.join("config.json"), bundle_file, deadline);
        let mut root = RootEvidence::default();
        let anchor = (|| {
            within(deadline)?;
            let view = FilesystemView::open(Path::new("/proc/self"))?;
            root.controller = Some(view.identity);
            root::stock(&view.file, RUNC_ROOT, &mut root.anchor)
        })();
        let state = Input::read(
            Path::new(RUNC_ROOT)
                .join("moby")
                .join(&start.full_id)
                .join("state.json"),
            |_| {
                let root = anchor.as_ref().map_err(|err| invalid(err.to_string()))?;
                let dir = root::state_parent(root, &start.full_id)?;
                root::at(&dir, "state.json", OFlags::RDONLY | OFlags::NONBLOCK)
            },
            deadline,
        );
        Ok(Self {
            bundle,
            spec,
            state,
            runtime,
            options,
            operands,
            root,
            anchor,
        })
    }

    pub(super) fn bundle(&self) -> &Path {
        &self.bundle
    }

    pub(super) fn init_coordinates(&self, id: &str, pid: u32) -> Result<InitCoordinates> {
        init_coordinates(&self.bundle, self.spec.text()?, self.state.text()?, id, pid)
    }

    fn root_identity(
        &mut self,
        shim_view: impl Fn() -> Result<FilesystemView>,
        deadline: Instant,
    ) -> Predicate {
        // Do not report the controller-only anchor as an original-shim observation.
        let valid_spelling = self.operands.root_spelling == Predicate::Pass;
        let result = (|| {
            within(deadline).map_err(|_| Predicate::Unavailable("selection_window_elapsed"))?;
            let anchor = self.anchor.as_ref().map_err(|e| {
                self.root.reason = Some(e.to_string());
                if self.root.anchor.error.is_some() && matches!(e, crate::Error::Refused(_)) {
                    Predicate::Fail("canonical_anchor_unprotected_or_changed")
                } else {
                    Predicate::Unavailable("canonical_anchor_unavailable")
                }
            })?;
            let original = shim_view().map_err(|e| {
                self.root.reason = Some(e.to_string());
                Predicate::Unavailable("original_shim_view_unavailable")
            })?;
            self.root.original_shim = Some(original.identity);
            if self.root.controller != Some(original.identity) {
                return Err(Predicate::Fail("original_shim_filesystem_view_mismatch"));
            }
            if !valid_spelling {
                return Err(Predicate::Unavailable("no_eligible_root_operand"));
            }
            let spelling = self
                .operands
                .options
                .value()
                .and_then(|o| o.root.value())
                .ok_or(Predicate::Unavailable("missing_or_invalid_operand"))?;
            let canonical = root::stock(&original.file, RUNC_ROOT, &mut self.root.canonical);
            let selected = root::stock(&original.file, spelling, &mut self.root.selected);
            let after = shim_view();
            let controller_after = FilesystemView::open(Path::new("/proc/self"));
            self.root.original_shim_after = after.as_ref().ok().map(|v| v.identity);
            self.root.controller_after = controller_after.as_ref().ok().map(|v| v.identity);
            let verify = |directory: Result<File>| {
                directory.map_err(|e| match e {
                    crate::Error::Refused(_) => {
                        Predicate::Fail("unprotected_or_changed_runtime_root")
                    }
                    _ => Predicate::Unavailable("protected_directory_lookup_unavailable"),
                })
            };
            // Identities from rejected reads remain in the report, but only
            // complete directory and view proofs can yield Pass.
            let canonical = verify(canonical)?;
            let selected = verify(selected)?;
            if self.root.original_shim_after.is_none() || self.root.controller_after.is_none() {
                self.root.reason = after
                    .err()
                    .or_else(|| controller_after.err())
                    .map(|e| e.to_string());
                return Err(Predicate::Unavailable(
                    "filesystem_view_continuity_unavailable",
                ));
            }
            if self.root.original_shim_after != self.root.original_shim
                || self.root.controller_after != self.root.controller
            {
                return Err(Predicate::Fail("filesystem_view_changed"));
            }
            let identify = |file, observed| {
                let now = root::node(file)
                    .map_err(|_| Predicate::Unavailable("missing_directory_identity"))?;
                if Some(now) != observed {
                    return Err(Predicate::Fail("runtime_root_directory_changed"));
                }
                Ok(now)
            };
            root::same_directory(
                identify(anchor, self.root.anchor.directory)?,
                identify(&canonical, self.root.canonical.directory)?,
                identify(&selected, self.root.selected.directory)?,
            )
            .map_err(|_| Predicate::Fail("runtime_root_directory_identity_mismatch"))?;
            Ok(())
        })();
        result.map_or_else(|status| status, |()| Predicate::Pass)
    }

    pub(super) fn retain(
        mut self,
        journal: &mut Custody,
        start: &StartRpc,
        tasks_get_position: u64,
        shim_view: impl Fn() -> Result<FilesystemView>,
        deadline: Instant,
    ) -> Result<(LaunchState, ViewIdentity)> {
        let root_identity = self.root_identity(shim_view, deadline);
        let record = json!({
            "start": start, "tasks_get_position": tasks_get_position, "namespace": "moby",
            "runtime_file": self.runtime, "options_file": self.options,
            "config_file": self.spec, "state_file": self.state,
            "operands": self.operands,
            "policy": {
                "runc_commands": ["runc", RUNC], "canonical_root": RUNC_ROOT,
                "root_spellings": [RUNC_ROOT, RUNC_ROOT_ALIAS], "no_pivot_root": false,
            },
            "root_evidence": self.root, "root_identity": root_identity,
        });
        retain_before_decision(journal, record, || {
            if [
                self.operands.command_equal,
                self.operands.command_allowed,
                self.operands.root_spelling,
                root_identity,
                self.operands.pivot_mode,
            ]
            .iter()
            .any(|p| *p != Predicate::Pass)
            {
                return refuse(
                    "original shim launch policy failed or was unavailable; see NaturalLaunchAssessment",
                );
            }
            within(deadline)?;
            let view = self
                .root
                .original_shim
                .ok_or_else(|| invalid("original filesystem view unavailable"))?;
            Ok((
                LaunchState {
                    bundle: self.bundle,
                    spec: self.spec.raw()?,
                    state: self.state.raw()?,
                    runtime: self.runtime.raw()?,
                    options: self.options.raw()?,
                },
                view,
            ))
        })
    }
}

fn retain_before_decision<T>(
    journal: &mut Custody,
    record: Value,
    decide: impl FnOnce() -> Result<T>,
) -> Result<T> {
    journal
        .record(Kind::NaturalLaunchAssessment, record)
        .map_err(|e| {
            invalid(format!(
                "original launch assessment retention failed; launch unresolved: {e}"
            ))
        })?;
    decide()
}

impl LaunchState {
    /// Selection has already checked both original command operands and the
    /// independently anchored state root. PATH and the loaded artifact are
    /// still checked against the pinned original shim, not a runtime label.
    pub(super) fn runc_command(&self) -> &str {
        &self.runtime.text
    }

    /// Pinned stock Moby supplies the mounted layer's absolute BaseFS as
    /// spec.Root.Path. runc keeps an absolute root unchanged when converting
    /// its spec. A bundle-relative root can be valid OCI but is not evidence
    /// of this selected Moby materialization path.
    pub(super) fn materialized_root(&self) -> Result<PathBuf> {
        let spec: Spec = serde_json::from_str(&self.spec.text)?;
        let state: State = serde_json::from_str(&self.state.text)?;
        let root = PathBuf::from(&spec.root.path);
        if !root.is_absolute()
            || root == Path::new("/")
            || spec.root.path != state.config.rootfs
            || !spec.root.readonly
            || !state.config.readonlyfs
        {
            return refuse("retained root is not the selected stock read-only BaseFS");
        }
        Ok(root)
    }

    /// Project observed fields from the retained OCI bundle. The selected
    /// image has its own metadata/local-inspect join. Neither is a substitute
    /// for rooted startup observations or materialization continuity.
    pub(super) fn project_launch(
        &self,
        task: &TaskKey,
        image: &Startup,
        apparmor_profile: &str,
        root_mount_id: u64,
        startup_backing: StartupBacking,
        stdout_route: StdoutRoute,
    ) -> Result<ResolvedLaunch> {
        let spec: Spec = serde_json::from_str(&self.spec.text)?;
        let [stdout, _] = self.output_pipes()?;
        let observed = ResolvedLaunch {
            task: task.clone(),
            // This reader is for the stock runc state path only. The private
            // selector must separately bind the actual shim and runc artifacts.
            runtime: "runc".into(),
            platform: "linux/amd64".into(),
            argv: spec.process.args,
            cwd: spec.process.cwd,
            env: spec.process.env,
            image: image.clone(),
            root_mount_id,
            io_pipe_inode: stdout,
            startup_backing,
            stdout_route,
            proc_readonly_paths: spec.linux.readonly_paths,
            masked_paths: spec.linux.masked_paths,
        };
        self.check_launch(&observed, apparmor_profile)?;
        Ok(observed)
    }

    /// Join the startup and mount-policy inputs to the authoritative bundle
    /// retained at live selection. Live executable, mount and loaded-policy
    /// checks are still required; the bundle is not applied-state evidence.
    pub(super) fn check_launch(
        &self,
        launch: &ResolvedLaunch,
        apparmor_profile: &str,
    ) -> Result<u32> {
        let spec: Spec = serde_json::from_str(&self.spec.text)?;
        if !spec.root.readonly
            || spec.process.user.uid != super::super::artifact_contract::USER
            || spec.process.terminal
            || !spec.process.no_new_privileges
            || spec.process.args != launch.argv
            || spec.process.cwd != launch.cwd
            || spec.process.env != launch.env
            || spec.process.apparmor_profile != apparmor_profile
            || spec.linux.masked_paths != launch.masked_paths
            || spec.linux.readonly_paths != launch.proc_readonly_paths
        {
            return refuse("applied startup or mount protections crossed the original OCI bundle");
        }
        Ok(spec.process.user.uid)
    }

    /// The pin designates the exact converted runc input, not the Docker
    /// request, a raw BPF measurement, or the kernel's filter count. In the
    /// pinned standard-init path a successful exec with NNP first loads this
    /// Config.Seccomp and aborts on a load error. The controller requires that
    /// same original task, checked serving semantics and a live kernel cut.
    pub(super) fn seccomp_pin(&self) -> Result<String> {
        let spec: Spec = serde_json::from_str(&self.spec.text)?;
        let state: State = serde_json::from_str(&self.state.text)?;
        let converted = state.config.seccomp.as_ref().and_then(Value::as_object);
        if !state.config.no_new_privileges
            || !spec.linux.seccomp.as_ref().is_some_and(Value::is_object)
        {
            return refuse("selected OCI launch lacks NNP/seccomp policy inputs");
        }
        let config =
            converted.ok_or_else(|| invalid("selected runc launch lacks converted seccomp"))?;
        if !config.get("default_action").is_some_and(Value::is_number)
            || !config
                .get("syscalls")
                .and_then(Value::as_array)
                .is_some_and(|rules| !rules.is_empty())
            || config
                .get("listener_path")
                .is_some_and(|path| path.as_str() != Some(""))
        {
            return refuse("unknown or externally mediated runc seccomp configuration");
        }
        campaign_digest(&json!(["b-runc-v1.4.3-converted-seccomp-v1", config])).map_err(invalid)
    }

    #[cfg(test)]
    fn init_coordinates(&self, id: &str, pid: u32) -> Result<InitCoordinates> {
        init_coordinates(&self.bundle, &self.spec.text, &self.state.text, id, pid)
    }

    pub(super) fn output_pipes(&self) -> Result<[u64; 2]> {
        let state: State = serde_json::from_str(&self.state.text)?;
        // Pinned runc saves these links before the init can move its FDs.
        // After pivot it reopens the null input but preserves output pipes.
        let Some([_, Value::String(out), Value::String(err)]) = state
            .external_descriptors
            .as_ref()
            .and_then(Value::as_array)
            .map(Vec::as_slice)
        else {
            return refuse("stock runc launch did not retain original output pipes");
        };
        pipe_inode(out)
            .zip(pipe_inode(err))
            .filter(|(out, err)| out != err)
            .map(|(out, err)| [out, err])
            .ok_or_else(|| invalid("stock runc launch lacks the selected stdout/stderr endpoints"))
    }
}

fn init_coordinates(
    bundle: &Path,
    spec: &str,
    state: &str,
    id: &str,
    pid: u32,
) -> Result<InitCoordinates> {
    let spec: Spec = serde_json::from_str(spec)?;
    let state: State = serde_json::from_str(state)?;
    let bundle_label = format!("bundle={}", bundle.display());
    let mut bundles = state
        .config
        .labels
        .iter()
        .filter(|s| s.starts_with("bundle="));
    let rootfs = bundle.join(&spec.root.path);
    if state.id != id
        || pid == 0
        || state.init_process_pid != pid
        || state.init_process_start == 0
        || state.created.is_empty()
        || bundles.next() != Some(&bundle_label)
        || bundles.next().is_some()
        || rootfs != Path::new(&state.config.rootfs)
        || !spec.root.readonly
        || !state.config.readonlyfs
        || state.config.rootless_euid
        || state.config.rootless_cgroups
        || spec.linux.masked_paths != state.config.mask_paths
        || spec.linux.readonly_paths != state.config.readonly_paths
        || state.cgroup_paths.len() != 1
    {
        return refuse("stock OCI bundle and retained runc init state do not join");
    }
    let cgroup = state
        .cgroup_paths
        .get("")
        .ok_or_else(|| invalid("selected init lacks a unified runtime cgroup"))?;
    if !cgroup.starts_with("/sys/fs/cgroup/") {
        return refuse("selected init lacks an absolute stock cgroup path");
    }
    Ok(InitCoordinates {
        ticks: state.init_process_start,
        cgroup: cgroup.clone(),
    })
}

#[cfg(test)]
#[path = "launch_state/tests.rs"]
mod tests;

#[test]
fn stock_state_joins_exact_init_bundle_and_unified_cgroup() {
    let id = "1".repeat(64);
    let bundle = Path::new(BUNDLES).join(&id);
    let launch = super::super::tests::Synthetic::new().cut().launch.clone();
    let spec = json!({"process":{"args":launch.argv,"cwd":launch.cwd,"env":launch.env,"user":{"uid":65534},"apparmorProfile":"docker-default","noNewPrivileges":true},"root":{"path":"rootfs","readonly":true},"linux":{"maskedPaths":["/proc/kcore"],"readonlyPaths":["/proc/sys"],"seccomp":{"defaultAction":"SCMP_ACT_ERRNO"}}});
    let state = json!({"id":id,"init_process_pid":633,"init_process_start":741,"created":"2026-11-24T00:00:00Z","external_descriptors":["/dev/null","pipe:[112]","pipe:[113]"],"cgroup_paths":{"":"/sys/fs/cgroup/system.slice/test.scope"},"config":{"rootfs":bundle.join("rootfs"),"labels":[format!("bundle={}",bundle.display())],"readonlyfs":true,"mask_paths":["/proc/kcore"],"readonly_paths":["/proc/sys"],"no_new_privileges":true,"seccomp":{"default_action":2,"syscalls":[{"name":"read","action":1}]}}});
    let raw = |value: serde_json::Value| Raw {
        path: PathBuf::new(),
        device: 1,
        inode: 2,
        text: value.to_string(),
    };
    let build = |value| LaunchState {
        bundle: bundle.clone(),
        spec: raw(spec.clone()),
        state: raw(value),
        runtime: Raw {
            path: PathBuf::new(),
            device: 1,
            inode: 3,
            text: "runc".into(),
        },
        options: raw(json!({"binary_name":"runc","root":RUNC_ROOT})),
    };
    assert_eq!(build(state.clone()).runc_command(), "runc");
    let mut applied = launch;
    let launch = build(state.clone());
    assert!(launch.materialized_root().is_err());
    let stock_root = "/var/lib/docker/rootfs/overlayfs/selected";
    let mut materialized = build(state.clone());
    let mut stock_spec = spec.clone();
    stock_spec["root"]["path"] = json!(stock_root);
    materialized.spec = raw(stock_spec);
    assert!(materialized.materialized_root().is_err());
    let mut stock_state = state.clone();
    stock_state["config"]["rootfs"] = json!(stock_root);
    materialized.state = raw(stock_state);
    assert_eq!(
        materialized.materialized_root().unwrap(),
        Path::new(stock_root)
    );
    assert!(materialized.init_coordinates(&id, 633).is_ok());
    applied.masked_paths = vec!["/proc/kcore".into()];
    applied.proc_readonly_paths = vec!["/proc/sys".into()];
    assert_eq!(
        launch.check_launch(&applied, "docker-default").unwrap(),
        65534
    );
    assert!(launch.check_launch(&applied, "other").is_err());
    let mut changed_uid = build(state.clone());
    let mut wrong_spec = spec.clone();
    wrong_spec["process"]["user"]["uid"] = json!(0);
    changed_uid.spec = raw(wrong_spec);
    assert!(
        changed_uid
            .check_launch(&applied, "docker-default")
            .is_err()
    );
    let mut crossed = applied.clone();
    crossed.env.push("EXTRA=1".into());
    assert!(launch.check_launch(&crossed, "docker-default").is_err());
    applied.masked_paths.push("/proc/keys".into());
    assert!(launch.check_launch(&applied, "docker-default").is_err());
    let got = launch.init_coordinates(&id, 633).unwrap();
    assert_eq!(got.ticks, 741);
    assert_eq!(got.cgroup, "/sys/fs/cgroup/system.slice/test.scope");
    assert_eq!(launch.output_pipes().unwrap(), [112, 113]);
    for (slot, invalid) in [(1, "pipe:[113]"), (2, "/run/alternate")] {
        let mut changed = state.clone();
        changed["external_descriptors"][slot] = json!(invalid);
        let changed = build(changed);
        assert!(changed.init_coordinates(&id, 633).is_ok());
        assert!(changed.output_pipes().is_err());
    }
    let pin = launch.seccomp_pin().unwrap();
    let mut changed = state.clone();
    changed["config"]["seccomp"]["default_action"] = json!(3);
    assert_ne!(build(changed.clone()).seccomp_pin().unwrap(), pin);
    changed["config"]["seccomp"]["listener_path"] = json!("/alternate");
    assert!(build(changed).seccomp_pin().is_err());
    let mut changed = state.clone();
    changed["config"]["seccomp"] = Value::Null;
    assert!(build(changed).seccomp_pin().is_err());
    assert!(launch.init_coordinates(&id, 634).is_err());
    assert!(launch.init_coordinates(&"2".repeat(64), 633).is_err());
    for (pointer, value) in [
        ("/config/labels", json!(["bundle=/unrelated"])),
        ("/config/rootfs", json!("/unrelated")),
        ("/config/mask_paths", json!(["/proc/keys"])),
        ("/cgroup_paths/", json!("/other/test.scope")),
    ] {
        let mut changed = state.clone();
        *changed.pointer_mut(pointer).unwrap() = value;
        assert!(
            build(changed).init_coordinates(&id, 633).is_err(),
            "{pointer}"
        );
    }
}
