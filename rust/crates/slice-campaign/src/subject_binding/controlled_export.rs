//! Controlled Gate A → exact export. Tree-first: the Host-checked Cargo Gate A record is read
//! from the Host custody the campaign owner selected and checked against independently held
//! attempt and Cargo policy pins; then exactly one single-parent export commit is verified
//! against that checked result. The export yields the admitted parent, exact commit and tree,
//! the canonical `task_patch_digest` and the Gate A identity. Commit metadata embeds the Gate A
//! digest; the Gate A record never depends on the commit.
//!
//! The gated materializer writes only the canonical commit object into the selected closed
//! object store. No installed custody reader, durable export selection or adoption is wired;
//! neither a builder workspace file nor a mutable worktree is an input.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::{
    anchored_repository, exact, full_oid, git, git_text, parse, task_patch_digest,
    verify_prebuild_baseline,
};
use crate::codec::raw_sha256;
use crate::{CampaignError, Result, require_sha};

pub const GATE_A_SCHEMA: &str = "work-engine.controlled-cargo-gate-a.v2";
pub const EXPORT_KIND: &str = "controlled_cargo_export";

fn refused<T>(message: &str) -> Result<T> {
    Err(CampaignError::Subject(message.into()))
}

pub use slice_campaign_identity::ControlledAttemptKey as ControlledAttempt;

fn attempt_value(attempt: &ControlledAttempt) -> Result<Value> {
    serde_json::to_value(attempt).map_err(|e| CampaignError::Subject(e.to_string()))
}

fn attempt_digest(attempt: &ControlledAttempt) -> Result<String> {
    Ok(raw_sha256(&to_vec(&attempt_value(attempt)?)?))
}

/// Owner pins for one controlled export: the campaign repository, the admitted attempt and the
/// independently selected Cargo policy digest.
#[derive(Clone, Debug)]
pub struct ControlledExportPins {
    pub repository: PathBuf,
    pub attempt: ControlledAttempt,
    pub cargo_policy_sha256: String,
}

/// Exact Gate A record bytes as kept by the Host gate custody.
pub struct GateACustodyRead {
    pub record: Vec<u8>,
}

/// Reader port for the Host Gate A custody selected by the campaign owner. Implementations
/// read the record kept for exactly this attempt; none is installed yet.
pub trait GateACustody {
    fn read_gate_a(&self, attempt: &ControlledAttempt) -> Result<GateACustodyRead>;
}

/// Gate A checked against owner pins: tested tree and exact path → (mode, blob) inventory.
#[derive(Debug)]
pub struct CheckedGateA {
    attempt: ControlledAttempt,
    policy_sha256: String,
    digest: String,
    tree: String,
    #[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
    source_projection_sha256: String,
    files: BTreeMap<String, (String, String)>,
    content: BTreeMap<String, (String, u64)>,
}

impl CheckedGateA {
    pub fn attempt(&self) -> &ControlledAttempt {
        &self.attempt
    }
    /// Gate A identity: SHA-256 of the exact custody record bytes.
    pub fn digest(&self) -> &str {
        &self.digest
    }
    pub fn tree(&self) -> &str {
        &self.tree
    }
    #[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
    pub(crate) fn source_projection_sha256(&self) -> &str {
        &self.source_projection_sha256
    }
}

/// The single verified export for a checked Gate A; precedes any review-subject derivation.
#[derive(Debug)]
pub struct CheckedControlledExport {
    attempt: ControlledAttempt,
    parent: String,
    commit: String,
    tree: String,
    task_patch_digest: String,
    gate_a_digest: String,
    #[cfg(feature = "controlled-builder-admission")]
    files: BTreeMap<String, (String, String)>,
}

impl CheckedControlledExport {
    pub fn attempt(&self) -> &ControlledAttempt {
        &self.attempt
    }
    pub fn parent(&self) -> &str {
        &self.parent
    }
    pub fn commit(&self) -> &str {
        &self.commit
    }
    pub fn tree(&self) -> &str {
        &self.tree
    }
    pub fn task_patch_digest(&self) -> &str {
        &self.task_patch_digest
    }
    pub fn gate_a_digest(&self) -> &str {
        &self.gate_a_digest
    }
}

fn sha(value: &Value, label: &str) -> Result<String> {
    let text = value
        .as_str()
        .ok_or_else(|| CampaignError::Subject(format!("{label} absent")))?;
    require_sha(text, label).map_err(|e| CampaignError::Subject(e.to_string()))?;
    Ok(text.to_owned())
}
fn strings(value: &Value) -> Option<Vec<&str>> {
    value.as_array()?.iter().map(Value::as_str).collect()
}
fn normal_path(path: &str) -> bool {
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        && !path.split('/').any(|c| c.is_empty() || c == ".git")
}
fn to_vec(value: &Value) -> Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(|e| CampaignError::Subject(e.to_string()))
}

/// Reads and checks Gate A for the pinned attempt. Missing, failed, unknown, foreign or
/// builder-authored results refuse; nothing is inferred from an absent field.
pub fn check_gate_a(
    pins: &ControlledExportPins,
    custody: &dyn GateACustody,
) -> Result<CheckedGateA> {
    pins.attempt.validate()?;
    anchored_repository(&pins.repository)?;
    require_sha(&pins.cargo_policy_sha256, "Cargo policy pin")
        .map_err(|e| CampaignError::Subject(e.to_string()))?;
    verify_prebuild_baseline(&pins.repository, &pins.attempt.baseline)?;
    let read = custody.read_gate_a(&pins.attempt)?;
    let record = parse(&read.record, "Gate A record")?;
    exact(
        &record,
        &[
            "schema",
            "attempt",
            "policy",
            "policy_sha256",
            "sealed",
            "source_before_after",
            "execution",
            "outcome",
        ],
        "Gate A record",
    )?;
    if record["schema"] != GATE_A_SCHEMA || record["outcome"] != "passed" {
        return refused("Gate A record is not a passed controlled Cargo gate");
    }
    if record["attempt"] != attempt_value(&pins.attempt)? {
        return refused("Gate A attempt differs from the admitted attempt");
    }
    let policy = &record["policy"];
    exact(
        policy,
        &[
            "argv",
            "env",
            "toolchain_sha256",
            "runner_sha256",
            "lockfile_path",
            "lockfile_sha256",
            "timeout_seconds",
        ],
        "Cargo policy",
    )?;
    let policy_sha256 = raw_sha256(&to_vec(policy)?);
    if policy_sha256 != pins.cargo_policy_sha256 || record["policy_sha256"] != policy_sha256 {
        return refused("Gate A Cargo policy differs from the independent pin");
    }
    let argv = strings(&policy["argv"])
        .ok_or_else(|| CampaignError::Subject("Cargo argv invalid".into()))?;
    if argv.first() != Some(&"cargo") || !argv.contains(&"--locked") || !argv.contains(&"--offline")
    {
        return refused("pinned Cargo policy is not locked/offline cargo");
    }
    let runner = sha(&policy["runner_sha256"], "Gate A runner pin")?;
    let lockfile = policy["lockfile_path"].as_str().unwrap_or("");
    let sealed = &record["sealed"];
    exact(sealed, &["tree", "files"], "Gate A sealed source")?;
    let tree = sealed["tree"].as_str().unwrap_or("").to_owned();
    full_oid(&tree)?;
    let mut files = BTreeMap::new();
    let mut bytes = BTreeMap::new();
    let mut projection = Map::new();
    for (path, file) in sealed["files"]
        .as_object()
        .ok_or_else(|| CampaignError::Subject("Gate A inventory absent".into()))?
    {
        exact(file, &["mode", "blob", "sha256", "size"], "Gate A file")?;
        let mode = file["mode"].as_str().unwrap_or("");
        let blob = file["blob"].as_str().unwrap_or("");
        if !normal_path(path) || !matches!(mode, "100644" | "100755") || !file["size"].is_u64() {
            return refused("Gate A inventory entry invalid");
        }
        full_oid(blob)?;
        let content = sha(&file["sha256"], "Gate A file digest")?;
        if path == lockfile && file["sha256"] != policy["lockfile_sha256"] {
            return refused("Gate A Cargo.lock differs from the pinned policy");
        }
        projection.insert(
            path.clone(),
            json!({"mode": mode, "sha256": content, "size": file["size"]}),
        );
        files.insert(path.clone(), (mode.to_owned(), blob.to_owned()));
        bytes.insert(path.clone(), (content, file["size"].as_u64().unwrap()));
    }
    if files.is_empty() || !files.contains_key(lockfile) {
        return refused("Gate A inventory lacks the pinned Cargo.lock");
    }
    let inventory = raw_sha256(&to_vec(&Value::Object(projection))?);
    let unchanged = &record["source_before_after"];
    exact(
        unchanged,
        &["before_sha256", "after_sha256"],
        "Gate A source check",
    )?;
    if unchanged["before_sha256"] != inventory || unchanged["after_sha256"] != inventory {
        return refused("Gate A source was not unchanged before and after execution");
    }
    let execution = &record["execution"];
    exact(
        execution,
        &[
            "runner_sha256",
            "argv",
            "env",
            "source_root",
            "source_read_only",
            "build_output",
            "terminal",
            "stdout_sha256",
            "stderr_sha256",
        ],
        "Gate A execution",
    )?;
    let source_root = Path::new(execution["source_root"].as_str().unwrap_or(""));
    let build_output = execution["build_output"].as_str().unwrap_or("");
    let mut env = execution["env"].clone();
    let target = env
        .as_object_mut()
        .and_then(|env| env.remove("CARGO_TARGET_DIR"));
    if execution["runner_sha256"] != runner
        || execution["argv"] != policy["argv"]
        || env != policy["env"]
        || target.as_ref().and_then(Value::as_str) != Some(build_output)
        || !source_root.is_absolute()
        || !Path::new(build_output).is_absolute()
        || source_root.starts_with(build_output)
        || Path::new(build_output).starts_with(source_root)
        || execution["source_read_only"] != true
    {
        return refused("Gate A execution is not the pinned independent sealed run");
    }
    if execution["terminal"] != json!({"kind": "exited", "code": 0}) {
        return refused("Gate A execution did not end in known success");
    }
    sha(&execution["stdout_sha256"], "Gate A stdout")?;
    sha(&execution["stderr_sha256"], "Gate A stderr")?;
    Ok(CheckedGateA {
        attempt: pins.attempt.clone(),
        policy_sha256,
        digest: raw_sha256(&read.record),
        tree,
        #[cfg(all(target_os = "linux", feature = "direct-runc-experiment"))]
        source_projection_sha256: inventory,
        files,
        content: bytes,
    })
}

/// The exact export commit message: canonical metadata naming the attempt, the Gate A
/// identity, the tested tree and the canonical task patch digest.
pub fn export_message(gate: &CheckedGateA, task_patch_digest: &str) -> Result<String> {
    let metadata = json!({
        "work_engine_export": 1,
        "kind": EXPORT_KIND,
        "attempt_sha256": attempt_digest(&gate.attempt)?,
        "gate_a_digest": gate.digest,
        "tree": gate.tree,
        "task_patch_digest": task_patch_digest,
    });
    Ok(format!(
        "{}\n",
        String::from_utf8(to_vec(&metadata)?).unwrap_or_default()
    ))
}

struct PreparedExport {
    raw: Vec<u8>,
    patch: String,
}

fn prepare_export(pins: &ControlledExportPins, gate: &CheckedGateA) -> Result<PreparedExport> {
    if gate.attempt != pins.attempt {
        return refused("Gate A belongs to another attempt");
    }
    if gate.policy_sha256 != pins.cargo_policy_sha256 {
        return refused("Gate A belongs to another Cargo policy");
    }
    let repository = &pins.repository;
    verify_prebuild_baseline(repository, &pins.attempt.baseline)?;
    let tree = gate.tree();
    let parent = &pins.attempt.baseline.accepted_commit;
    let listing = git(
        repository,
        &["ls-tree", "-r", "-z", "--full-tree", tree],
        16 * 1024 * 1024,
    )?;
    let mut inventory = BTreeMap::new();
    for item in listing.split(|b| *b == 0).filter(|item| !item.is_empty()) {
        let item = std::str::from_utf8(item)
            .map_err(|_| CampaignError::Subject("export tree entry not UTF-8".into()))?;
        let (head, path) = item
            .split_once('\t')
            .ok_or_else(|| CampaignError::Subject("export tree entry malformed".into()))?;
        let fields: Vec<&str> = head.split(' ').collect();
        if fields.len() != 3 || fields[1] != "blob" {
            return refused("export tree contains a non-file entry");
        }
        inventory.insert(
            path.to_owned(),
            (fields[0].to_owned(), fields[2].to_owned()),
        );
    }
    if inventory != gate.files {
        return refused("export tree inventory differs from the Gate A inventory");
    }
    // Git object names are not the observer's SHA-256 of regular file
    // bytes. Bind both: a record that repins a different blob while keeping
    // the frozen source's claimed SHA-256 must not export that blob.
    let mut total = 0_u64;
    for (path, (_, oid)) in &inventory {
        let (sha, size) = &gate.content[path];
        total = total.saturating_add(*size);
        if *size > 64 * 1024 * 1024 || total > 1024 * 1024 * 1024 {
            return refused("export tree exceeds Gate A source bounds");
        }
        let body = git(repository, &["cat-file", "blob", oid], *size as usize)?;
        if body.len() as u64 != *size || raw_sha256(&body) != *sha {
            return refused("export tree bytes differ from the Gate A projection");
        }
    }
    let changed = git_text(
        repository,
        &[
            "diff-tree",
            "--no-commit-id",
            "--name-only",
            "-r",
            "--no-renames",
            parent,
            tree,
            "--",
        ],
        65_536,
    )?;
    if changed.is_empty() {
        return refused("export changes no path");
    }
    let patch = task_patch_digest(repository, &pins.attempt.baseline.accepted_tree, tree)?;
    let message = export_message(gate, &patch)?;
    // Mechanical Git metadata, not actor identity or execution wall-clock evidence.
    // A fixed stamp makes one checked Gate A produce one subject even after re-read.
    const STAMP: &str =
        "Work Engine Controlled Export <controlled-export@work-engine.invalid> 0 +0000";
    let raw =
        format!("tree {tree}\nparent {parent}\nauthor {STAMP}\ncommitter {STAMP}\n\n{message}")
            .into_bytes();
    Ok(PreparedExport { raw, patch })
}

fn read_back(
    repository: &Path,
    gate: CheckedGateA,
    prepared: PreparedExport,
    commit: &str,
) -> Result<CheckedControlledExport> {
    full_oid(commit)?;
    let typed = format!("{commit}^{{commit}}");
    if git_text(
        repository,
        &["rev-parse", "--verify", "--quiet", &typed],
        128,
    )? != commit
        || git(repository, &["cat-file", "commit", commit], 65_536)? != prepared.raw
    {
        return refused("object is not the canonical commit for the checked Gate A");
    }
    Ok(CheckedControlledExport {
        parent: gate.attempt.baseline.accepted_commit.clone(),
        commit: commit.to_owned(),
        tree: gate.tree,
        task_patch_digest: prepared.patch,
        gate_a_digest: gate.digest,
        attempt: gate.attempt,
        #[cfg(feature = "controlled-builder-admission")]
        files: gate.files,
    })
}

/// Copy the checked inventory as raw blobs. Checkout filters and archive
/// attributes must not be able to change the bytes either consumer sees.
#[cfg(feature = "controlled-builder-admission")]
pub(crate) fn stage_checked_export(
    repository: &Path,
    export: &CheckedControlledExport,
    dest: &Path,
) -> Result<()> {
    use std::fs::{DirBuilder, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    let io = |err: std::io::Error| CampaignError::Io(err.to_string());
    DirBuilder::new().mode(0o700).create(dest).map_err(io)?;
    let mut total = 0usize;
    for (name, (mode, oid)) in &export.files {
        let file = dest.join(name);
        let bytes = git(repository, &["cat-file", "blob", oid], 64 * 1024 * 1024)?;
        total = total.saturating_add(bytes.len());
        if total > 1024 * 1024 * 1024 {
            return refused("staged export exceeds byte bound");
        }
        DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(file.parent().unwrap())
            .map_err(io)?;
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(if mode == "100755" { 0o700 } else { 0o600 })
            .open(file)
            .and_then(|mut f| f.write_all(&bytes))
            .map_err(io)?;
    }
    verify_checked_export_stage(repository, export, dest)
}

#[cfg(feature = "controlled-builder-admission")]
pub(crate) fn verify_checked_export_stage(
    repository: &Path,
    export: &CheckedControlledExport,
    stage: &Path,
) -> Result<()> {
    if stage == repository {
        return refused("staged export must not include Git administrative data");
    }
    super::verify_tree_projection(repository, stage, export.tree())
}

/// Verifies the canonical single-parent export object for the exact checked Gate A, including
/// the admitted parent, tested tree/inventory and recomputed task patch. Same-tree replacement
/// commits with different metadata are not interchangeable review subjects.
pub fn verify_controlled_export(
    pins: &ControlledExportPins,
    gate: CheckedGateA,
    commit: &str,
) -> Result<CheckedControlledExport> {
    let prepared = prepare_export(pins, &gate)?;
    read_back(&pins.repository, gate, prepared, commit)
}

/// Materializes one content-addressed commit object in a Campaign-selected closed Git store.
/// The caller must supply that store with the exact admitted baseline and tested objects already
/// present; no worktree, imports, refs, commit hooks, or acceptance are part of this operation.
/// This is deterministic for one checked record; selecting one record durably per attempt is
/// the owner's responsibility, not a consequence of creating a Git object.
#[cfg(any(
    test,
    feature = "controlled-builder-admission",
    feature = "offline-qualification-fixture"
))]
pub fn materialize_controlled_export(
    pins: &ControlledExportPins,
    gate: CheckedGateA,
) -> Result<CheckedControlledExport> {
    let prepared = prepare_export(pins, &gate)?;
    let output = super::git_with_input(
        &pins.repository,
        &[
            "-c",
            "protocol.allow=never",
            "-c",
            "core.fsync=loose-object",
            "-c",
            "core.fsyncMethod=fsync",
            "hash-object",
            "-t",
            "commit",
            "-w",
            "--stdin",
        ],
        128,
        Some(&prepared.raw),
    )?;
    let oid = std::str::from_utf8(&output)
        .ok()
        .and_then(|out| out.strip_suffix('\n'))
        .ok_or_else(|| CampaignError::Subject("export commit OID output malformed".into()))?;
    read_back(&pins.repository, gate, prepared, oid)
}

#[cfg(feature = "controlled-builder-admission")]
const OWNED_EXPORT_REF: &str = "refs/work-engine/controlled-export";

#[cfg(feature = "controlled-builder-admission")]
pub(crate) fn read_export_ref(repository: &Path) -> Result<Option<String>> {
    let bare = git_text(repository, &["rev-parse", "--is-bare-repository"], 16)?;
    if bare != "true" {
        return refused("export custody is not a bare repository");
    }
    let read = git_text(
        repository,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname) %(symref)",
            OWNED_EXPORT_REF,
        ],
        256,
    )?;
    if read.is_empty() {
        return Ok(None);
    }
    let mut fields = read.split(' ');
    if fields.next() != Some(OWNED_EXPORT_REF) {
        return refused("export retention ref differs");
    }
    let oid = fields
        .next()
        .ok_or_else(|| CampaignError::Subject("export ref OID absent".into()))?;
    full_oid(oid)?;
    if fields.next() != Some("") || fields.next().is_some() {
        return refused("export retention is not one direct ref");
    }
    Ok(Some(oid.into()))
}

#[cfg(feature = "controlled-builder-admission")]
pub(crate) fn retain_export(repository: &Path, oid: &str) -> Result<()> {
    full_oid(oid)?;
    git(
        repository,
        &[
            "-c",
            "protocol.allow=never",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsync=loose-object,reference",
            "-c",
            "core.fsyncMethod=fsync",
            "update-ref",
            "--no-deref",
            OWNED_EXPORT_REF,
            oid,
            "",
        ],
        128,
    )?;
    if read_export_ref(repository)?.as_deref() != Some(oid) {
        return refused("export retention readback differs");
    }
    Ok(())
}

#[cfg(all(test, feature = "controlled-builder-admission"))]
pub(crate) use tests::{git_ok as controlled_export_test_git, inert_gate_a_record};

#[cfg(test)]
mod tests;
