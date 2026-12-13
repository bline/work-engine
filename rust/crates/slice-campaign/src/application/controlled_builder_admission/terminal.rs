//! Campaign's independent read of the selected Host observer. Only the fixed
//! protected installation can select this source. The Host authenticates the
//! original Wait/pidfd/tracefs/serving readbacks; Campaign joins their archive
//! to its own confirmed marks and Held. Neither a caller receipt nor a hash of
//! an untrusted readout is evidence of retirement.

use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{Mode, OFlags, open, openat};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ControlledAttemptKey, Stage, Step};
use crate::codec::{campaign_digest, raw_sha256};
use crate::{CampaignError, Result, require_sha};

const PROFILE: &str = "/etc/work-engine/controlled-builder/host.json";
const PROFILE_LIMIT: u64 = 160 * 1024;
const RECORD_LIMIT: u64 = 512 * 1024;
const MAX_RECORDS: u64 = 128;
const DIR: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::DIRECTORY);
const READ: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProfileProjection {
    schema_version: u32,
    capture_root: PathBuf,
    capture_root_device_be: [u8; 8],
    capture_root_inode_be: [u8; 8],
    serving_sha256: String,
    commissioning_utf8: String,
}

pub(in crate::application) struct TerminalReader {
    root: File,
    uid: u32,
    selection: String,
    serving: String,
    commissioning: String,
}

fn missing(detail: &str) -> CampaignError {
    CampaignError::Conflict(format!("controlled Builder natural retirement: {detail}"))
}

fn require(condition: bool, detail: &str) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(missing(detail))
    }
}

fn directory(file: File, uid: u32, forbidden: u32) -> Result<File> {
    let meta = file
        .metadata()
        .map_err(|_| missing("directory readback unavailable"))?;
    require(
        meta.is_dir() && meta.uid() == uid && meta.mode() & forbidden == 0,
        "archive ancestry or directory is not protected",
    )?;
    Ok(file)
}

/// Walk descriptor-relative and refuse symlinks and writable ancestors.
fn protected_dir(path: &Path) -> Result<File> {
    require(
        path.is_absolute() && PathBuf::from_iter(path.components()).as_os_str() == path.as_os_str(),
        "noncanonical protected path",
    )?;
    let mut current = directory(
        File::from(open("/", DIR, Mode::empty()).map_err(|_| missing("system root unavailable"))?),
        0,
        0o022,
    )?;
    for name in path.components().skip(1) {
        let Component::Normal(name) = name else {
            return Err(missing("invalid protected path"));
        };
        current = directory(
            File::from(
                openat(&current, name, DIR, Mode::empty())
                    .map_err(|_| missing("protected directory unavailable"))?,
            ),
            0,
            0o022,
        )?;
    }
    Ok(current)
}

fn read(file: File, uid: u32, limit: u64) -> Result<Vec<u8>> {
    let stat = |f: &File| {
        f.metadata()
            .map_err(|_| missing("capture file readback unavailable"))
    };
    let before = stat(&file)?;
    require(
        before.is_file()
            && before.uid() == uid
            && before.nlink() == 1
            && before.mode() & 0o7177 == 0
            && (1..=limit).contains(&before.len()),
        "capture file is not bounded and private",
    )?;
    let mut bytes = Vec::new();
    (&file)
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| missing("capture file read failed"))?;
    let after = stat(&file)?;
    let version = |m: &std::fs::Metadata| {
        (
            m.dev(),
            m.ino(),
            m.len(),
            m.mode(),
            m.uid(),
            m.nlink(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        )
    };
    require(
        bytes.len() as u64 == before.len() && version(&before) == version(&after),
        "capture file changed during read",
    )?;
    Ok(bytes)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    position: u64,
    previous: Option<String>,
    kind: Value,
    data: Value,
}

struct Entry {
    record: Record,
    sha: String,
}

impl TerminalReader {
    #[cfg(test)]
    pub(super) fn fixture(
        root: &Path,
        selection: &str,
        serving: &Value,
        commissioning: &str,
    ) -> Self {
        Self {
            root: File::open(root).unwrap(),
            uid: rustix::process::geteuid().as_raw(),
            selection: selection.into(),
            serving: campaign_digest(&json!(["b-init-only-serving-v1", serving])).unwrap(),
            commissioning: commissioning.into(),
        }
    }

    pub(super) fn open(selection: &str) -> Result<Self> {
        require(
            rustix::process::geteuid().is_root(),
            "controller is not the protected observer",
        )?;
        let dir = protected_dir(Path::new(PROFILE).parent().expect("fixed profile parent"))?;
        let file = openat(&dir, "host.json", READ, Mode::empty())
            .map_err(|_| missing("fixed Host profile unavailable"))?;
        let bytes = read(File::from(file), 0, PROFILE_LIMIT)?;
        require(
            raw_sha256(&bytes) == selection,
            "independent Host profile differs from approval",
        )?;
        let profile: ProfileProjection =
            serde_json::from_slice(&bytes).map_err(|_| missing("malformed fixed Host profile"))?;
        require(
            profile.schema_version == 1,
            "unsupported fixed Host profile",
        )?;
        require_sha(&profile.serving_sha256, "selected serving generation")?;
        let root = directory(protected_dir(&profile.capture_root)?, 0, 0o077)?;
        let m = root
            .metadata()
            .map_err(|_| missing("capture root unavailable"))?;
        require(
            (m.dev().to_be_bytes(), m.ino().to_be_bytes())
                == (
                    profile.capture_root_device_be,
                    profile.capture_root_inode_be,
                ),
            "protected capture root differs from selected inode",
        )?;
        Ok(Self {
            root,
            uid: 0,
            selection: selection.into(),
            serving: profile.serving_sha256,
            commissioning: profile.commissioning_utf8,
        })
    }

    pub(super) fn observe(
        &self,
        key: &ControlledAttemptKey,
        digest: &str,
        steps: &[Step],
    ) -> Result<String> {
        require(
            self.selection == key.host_selection_sha256,
            "archive selection crossed the commit",
        )?;
        require_sha(&key.attempt_id, "archive attempt id")?;
        let dir = directory(
            File::from(
                openat(&self.root, key.attempt_id.as_str(), DIR, Mode::empty())
                    .map_err(|_| missing("exact attempt archive unavailable"))?,
            ),
            self.uid,
            0o077,
        )?;
        let mut entries: Vec<Entry> = Vec::new();
        for pos in 1..=MAX_RECORDS {
            let name = format!("{pos:03}.json");
            let file = openat(&dir, name.as_str(), READ, Mode::empty())
                .map_err(|_| missing("missing or unreadable natural end archive"))?;
            let raw = read(File::from(file), self.uid, RECORD_LIMIT)?;
            let record: Record =
                serde_json::from_slice(&raw).map_err(|_| missing("malformed archive record"))?;
            require(
                record.position == pos
                    && record.previous.as_ref() == entries.last().map(|p| &p.sha),
                "archive position or predecessor differs",
            )?;
            let terminal = record.kind == "Settlement";
            entries.push(Entry {
                record,
                sha: raw_sha256(&raw),
            });
            if terminal {
                let next = format!("{:03}.json", pos + 1);
                require(
                    matches!(
                        openat(&dir, next.as_str(), READ, Mode::empty()),
                        Err(rustix::io::Errno::NOENT)
                    ),
                    "capture has a later or unreadable disposition",
                )?;
                return self.join(key, digest, steps, &entries);
            }
        }
        Err(missing("no completed natural end within archive bound"))
    }

    fn join(
        &self,
        key: &ControlledAttemptKey,
        digest: &str,
        steps: &[Step],
        entries: &[Entry],
    ) -> Result<String> {
        let [spent, create, _, start, _, held] = steps else {
            return Err(missing("no exact durable Held chain"));
        };
        require(
            held.stage == Stage::Held && spent.stage == Stage::Spent,
            "no exact durable Held chain",
        )?;
        let get = |pos: u64| -> Result<&Entry> {
            pos.checked_sub(1)
                .and_then(|n| usize::try_from(n).ok())
                .and_then(|i| entries.get(i))
                .ok_or_else(|| missing("cut references missing observation"))
        };
        let at = |pos, kind: Value| -> Result<&Entry> {
            let entry = get(pos)?;
            require(
                entry.record.kind == kind,
                "cut references a different observation kind",
            )?;
            Ok(entry)
        };
        let sole = |kind: Value| -> Result<&Entry> {
            let mut matches = entries.iter().filter(|e| e.record.kind == kind);
            let first = matches
                .next()
                .ok_or_else(|| missing("observation absent"))?;
            require(matches.next().is_none(), "duplicate observation")?;
            Ok(first)
        };
        let first = &at(1, json!("Selection"))?.record.data;
        let selected = first
            .get("key")
            .cloned()
            .and_then(|v| serde_json::from_value::<ControlledAttemptKey>(v).ok());
        require(
            first["schema"] == "work-engine.a11.controlled-builder-capture.v1"
                && selected.as_ref() == Some(key)
                && first["key_sha256"] == digest
                && campaign_digest(&json!(["b-init-only-serving-v1", first["serving"]]))?
                    == self.serving
                && sole(json!("Spent"))?.record.data["campaign_step"] == spent.sha256,
            "archive selection, serving or owner spend crossed",
        )?;
        require(
            !entries.iter().any(|e| {
                let k = &e.record.kind;
                k == "NaturalAbortArmed"
                    || k == "NaturalAbortDisposition"
                    || k == "StopResolution"
                    || k["Armed"] == "Stop"
                    || k["Intended"] == "Stop"
            }),
            "archive contains intervention",
        )?;
        let end_record = entries
            .last()
            .ok_or_else(|| missing("natural end absent"))?;
        let end = &end_record.record.data;
        let pos = |v: &Value| {
            v.as_u64()
                .ok_or_else(|| missing("invalid natural cut position"))
        };
        let scope = sole(json!("NaturalAuthority"))?;
        require(
            scope.record.data["selection"] == digest
                && scope.record.data["raw_operator_readout"] == self.commissioning
                && scope.record.data["sha256"] == raw_sha256(self.commissioning.as_bytes()),
            "archive not commissioned for this original",
        )?;
        let closure = at(pos(&end["closure_read"])?, json!("NaturalClosure"))?;
        let close = &closure.record.data;
        let cut = &close["cut"];
        let create_read = pos(&cut["start"]["checked_create"])?;
        let route = pos(&cut["start"]["registration"])?;
        let retire_arm = pos(&end["retirement_arm"])?;
        let arm = pos(&end["start_arm"])?;
        let written = pos(&cut["start"]["written"])?;
        let accepted = pos(&cut["start"]["accepted"])?;
        let live = pos(&cut["live"])?;
        let wait_arm = pos(&end["wait_arm"])?;
        let held_pos = pos(&end["held_position"])?;
        let reply = pos(&end["wait_reply"])?;
        let retire = pos(&end["retirement_read"])?;
        let order = [
            scope.record.position,
            create_read,
            route,
            retire_arm,
            arm,
            written,
            accepted,
            live,
            wait_arm,
            held_pos,
            reply,
            retire,
            closure.record.position,
            end_record.record.position,
        ];
        require(
            order.windows(2).all(|p| p[0] < p[1])
                && closure.record.position + 1 == end_record.record.position
                && cut["scope"] == scope.record.position
                && cut["retirement_arm"] == retire_arm
                && cut["start"]["arm"] == arm
                && cut["wait_arm"] == wait_arm
                && cut["held"] == held_pos
                && cut["wait_reply"] == reply
                && cut["retirement_read"] == retire
                && cut["final_position"] == closure.record.position,
            "original observations out of order",
        )?;
        let create_arm = sole(json!({"Armed":"Create"}))?;
        let rpc = &at(arm, json!({"Armed":"Start"}))?.record.data["rpc"];
        let links = &rpc["links"];
        let intent = sole(json!({"Intended":"Start"}))?;
        let start_wire = bytes(&intent.record.data["request"])?;
        let start_reply = &at(accepted, json!({"Reply":"Start"}))?.record.data;
        require(
            create_arm.record.position > scope.record.position
                && create_arm.record.position < create_read
                && create_arm.record.data["mark"] == create.sha256
                && at(create_read, json!("CreateChecked"))?.record.data["campaign_request"]
                    == create.witness_sha256
                && links["selection"] == digest
                && links["create_request"] == create.witness_sha256
                && links["create_mark"] == create.sha256
                && links["start_request"] == start.witness_sha256
                && links["start_mark"] == start.sha256
                && raw_sha256(&start_wire) == start.witness_sha256
                && intent.record.position < route
                && at(route, json!("NaturalStartRoute"))?.record.data["start"] == *rpc
                && at(written, json!({"Written":"Start"}))?
                    .record
                    .data
                    .is_null()
                && start_reply["response"]["status"] == 204
                && start_reply["response"]["body"] == json!([])
                && close["start"] == *rpc
                && rpc["serving"] == first["serving"],
            "original owner Start does not join",
        )?;
        at(retire_arm, json!("SubtreeRetirementArm"))?;
        let verdict = at(held_pos, json!("Verdict"))?;
        let running = sole(json!("Running"))?;
        let task = &running.record.data["task"];
        let cut_sample = sole(json!("HeldCapture"))?;
        let at_ns = pos(&cut_sample.record.data["at_ns"])?;
        let held_digest =
            campaign_digest(&json!(["b-init-only-held-capture-v1", links, task, at_ns]))?;
        let prefix = verdict
            .record
            .previous
            .as_ref()
            .ok_or_else(|| missing("missing Held predecessor"))?;
        let held_witness = json!([
            "work-engine.a11.checked-held.v1",
            digest,
            held_digest,
            prefix
        ]);
        require(
            verdict.record.data["held"] == "checked"
                && cut_sample.record.position > wait_arm
                && cut_sample.record.position < held_pos
                && raw_sha256(&json_bytes(&held_witness)?) == held.witness_sha256
                && task["container"] == rpc["full_id"]
                && task["task_id"] == rpc["full_id"]
                && running.record.data["start"] == *rpc
                && task.is_object()
                && task["serving"] == rpc["serving"]
                && close["task"] == *task,
            "original Held witness does not join the Campaign chain",
        )?;
        let execution = &end["execution"];
        let wait = &at(reply, json!("NaturalWaitReply"))?.record.data;
        let retirement = at(retire, json!("SubtreeRetirementCapture"))?;
        let r = &retirement.record.data;
        let rv = &end["retirement"];
        let cgroup = &execution["live"]["cgroup"];
        let wire = bytes(&wait["exit"]["wire"])?;
        require(
            close["execution"] == *execution
                && wait["execution"] == *execution
                && at(wait_arm, json!("NaturalWaitArm"))?.record.data == *execution
                && at(live, json!("LiveSubtree"))?.record.data == execution["live"]
                && execution["selection"] == digest
                && execution["create_request"] == create.witness_sha256
                && execution["create_mark"] == create.sha256
                && execution["start_mark"] == start.sha256
                && execution["live"]["running"]["start_request_digest"] == start.witness_sha256
                && execution["live"]["running"]["task_id"] == task["task_id"]
                && execution["live"]["running"]["exec_generation"] == task["exec_generation"]
                && execution["live"]["capture_position"] == live
                && execution["live"]["runtime_namespace"] == "moby"
                && end["exit"]["lifetime"].is_string()
                && end["exit"]["lifetime"] == execution["live"]["running"]["lifetime"]
                && wait["exit"]["status"] == 0
                && end["exit"]["status"] == 0
                && !wire.is_empty()
                && end["exit"]["runtime_wire_sha256"] == raw_sha256(&wire)
                && close["original_wait_wire_sha256"] == end["exit"]["runtime_wire_sha256"],
            "original Wait does not join the anchored execution",
        )?;
        require(
            r["arm"] == retire_arm
                && r["task"] == *task
                && r["original_exited"] == true
                && r["capture_error"].is_null()
                && r["pidfd_error"].is_null()
                && r["sample"]["trace"].as_str().is_some_and(|s| !s.is_empty())
                && r["sample"]["stats"]
                    .as_array()
                    .is_some_and(|s| !s.is_empty())
                && r["sample"]["coverage_error"].is_null()
                && cgroup["capture"] == task["subtree_capture"]
                && cgroup["mount_id"] == task["subtree_mount_id"]
                && cgroup["inode"] == task["subtree_inode"]
                && rv["cgroup"] == *cgroup
                && rv["original_pidfd_exited"] == true
                && close["original_pidfd_exited"] == true
                && rv["retirement_archive_sha256"] == retirement.sha
                && close["retirement_archive_sha256"] == retirement.sha,
            "subtree retirement does not join the original pidfd and cgroup",
        )?;
        let final_serving = at(closure.record.position - 1, json!("Serving"))?;
        require(
            final_serving.record.position > retire
                && final_serving.record.data == first["serving"]
                && close["scope_sha256"] == scope.record.data["sha256"]
                && close["final_docker"].is_object()
                && close["final_containerd"].is_object()
                && end["closure"]["no_intervention"] == true
                && end["closure"]["evidence_sha256"] == raw_sha256(&json_bytes(close)?),
            "selected serving closure was not independently joined",
        )?;
        Ok(end_record.sha.clone())
    }
}

fn json_bytes(value: &Value) -> Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(|_| missing("archive value cannot be encoded"))
}

fn bytes(value: &Value) -> Result<Vec<u8>> {
    serde_json::from_value(value.clone()).map_err(|_| missing("archive wire bytes malformed"))
}
