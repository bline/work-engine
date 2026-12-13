//! Cold, owner-selected Gate B inputs. No path, digest, command or archive
//! owner is accepted from an execution request. A plan is not an effect grant.
use super::*;
use slice_campaign::controlled_builder_admission::ControlledSelectionOwner;

const FREEZE_CAP: usize = 1024 * 1024;
const ORACLE_CAP: usize = 8 * 1024 * 1024;
const EVALUATOR_FILE_CAP: u64 = 8 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Selection {
    schema: u32,
    pub(super) settlement: RootPin,
    pub(super) stage: RootPin,
    pub(super) integrity_handoff: RootPin,
    pub(super) execution_uid: u32,
    pub(super) execution_gid: u32,
    pub(super) integrity_read_gid: u32,
    pub(super) producer: String,
    launcher_sha256: String,
    effect_adapter: OwnedFilePin,
    pub(super) harness: Harness,
    build: Profile,
    run: Profile,
    integrity_archive: ArchiveLocation,
    #[serde(skip)]
    pub(super) sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RootPin {
    pub(super) root: PathBuf,
    pub(super) device: u64,
    pub(super) inode: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchiveLocation {
    root: PathBuf,
    uid: u32,
    #[serde(rename = "device")]
    _device: u64,
    inode: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    runtime: PathBuf,
    runtime_sha256: String,
    worker: OwnedFilePin,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnedFilePin {
    path: PathBuf,
    sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Harness {
    evaluator: PathBuf,
    evaluator_tree_sha256: String,
    freeze_manifest: PathBuf,
    pub(super) freeze_manifest_sha256: String,
    pub(super) harness_version: String,
    oracle: OwnedFilePin,
    pub(super) case_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Freeze {
    schema: String,
    #[serde(rename = "root")]
    _root: String,
    #[serde(rename = "label")]
    _label: String,
    #[serde(rename = "frozen_at")]
    _frozen_at: String,
    excludes: Vec<String>,
    entry_count: usize,
    entries_sha256: String,
    entries: Vec<FrozenFile>,
}

// Alphabetical key order matches custody.py's canonical JSON. The manifest
// root is provenance, not a path supplied to the sandbox.
#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct FrozenFile {
    length: u64,
    mode: u32,
    path: String,
    sha256: String,
    #[serde(rename = "type")]
    kind: String,
}

pub(super) struct CheckedHarness {
    pub(super) freeze: Vec<u8>,
    pub(super) entries_sha256: String,
    pub(super) entry_count: usize,
    pub(super) oracle_sha256: String,
    pub(super) oracle: Vec<u8>,
}

impl Selection {
    pub(super) fn read(owner: &ControlledSelectionOwner) -> Result<Self> {
        let document = owner
            .hosted_gate_b_document()
            .map_err(|e| Error::Refused(e.to_string()))?;
        let plan = Self::parse(document)?;
        if owner.is_a11h_direct_origin() {
            plan.check_a11h_inputs()?;
        }
        plan.verify_effect_adapter()?;
        Ok(plan)
    }

    fn check_a11h_inputs(&self) -> Result<()> {
        use slice_campaign::controlled_builder_admission::direct_runc::DeploymentScope;
        let bin = Path::new(DeploymentScope::A11h.libexec());
        let inputs = Path::new("/var/lib/work-engine/a11h-gate-b/inputs");
        for (actual, expected) in [
            (&self.effect_adapter.path, bin.join("work-engine-a11-gate-b-effect")),
            (&self.build.worker.path, bin.join("work-engine-a11-gate-b-build")),
            (&self.run.worker.path, bin.join("work-engine-a11-gate-b-capture")),
            (&self.build.runtime, inputs.join("build-runtime")),
            (&self.run.runtime, inputs.join("run-runtime")),
            (&self.harness.evaluator, inputs.join("evaluator")),
            (&self.harness.freeze_manifest, inputs.join("harness-freeze.json")),
            (&self.harness.oracle.path, inputs.join("oracle.json")),
        ] {
            if actual.as_os_str() != expected.as_os_str() {
                return refuse("Gate B program or input crosses A11h deployment scope");
            }
        }
        Ok(())
    }

    fn verify_effect_adapter(&self) -> Result<()> {
        let pin = self.effect_adapter.borrowed();
        verify_binary(&pin, 0, 512 * 1024 * 1024)?;
        let active = File::open("/proc/self/exe")?.metadata()?;
        let visible = fs::symlink_metadata(pin.path)?;
        if (active.dev(), active.ino()) != (visible.dev(), visible.ino()) {
            return refuse("Gate B is not executing the protected effect adapter");
        }
        Ok(())
    }

    fn parse(document: &str) -> Result<Self> {
        if !(1..=64 * 1024).contains(&document.len()) {
            return refuse("Gate B protected document is absent or oversized");
        }
        let mut plan: Self = serde_json::from_str(document)?;
        disjoint(&[
            &plan.settlement.root,
            &plan.stage.root,
            &plan.integrity_handoff.root,
            &plan.integrity_archive.root,
            &plan.harness.evaluator,
            &plan.harness.freeze_manifest,
            &plan.harness.oracle.path,
            &plan.build.runtime,
            &plan.run.runtime,
            &plan.build.worker.path,
            &plan.run.worker.path,
            &plan.effect_adapter.path,
            Path::new(BWRAP),
        ])?;
        for sha in [
            &plan.launcher_sha256,
            &plan.effect_adapter.sha256,
            &plan.harness.evaluator_tree_sha256,
            &plan.harness.freeze_manifest_sha256,
            &plan.harness.oracle.sha256,
            &plan.build.runtime_sha256,
            &plan.run.runtime_sha256,
            &plan.build.worker.sha256,
            &plan.run.worker.sha256,
        ] {
            sha256_hex(sha)?;
        }
        let ids = &plan.harness.case_ids;
        let unique: std::collections::BTreeSet<_> = ids.iter().collect();
        if plan.schema != 2
            || [0, u32::MAX, plan.integrity_archive.uid].contains(&plan.execution_uid)
            || [0, u32::MAX].contains(&plan.integrity_archive.uid)
            || [0, u32::MAX].contains(&plan.execution_gid)
            || [0, u32::MAX, plan.execution_gid].contains(&plan.integrity_read_gid)
            || [
                plan.settlement.inode,
                plan.stage.inode,
                plan.integrity_handoff.inode,
                plan.integrity_archive.inode,
            ]
            .contains(&0)
            || !label(&plan.producer)
            || !label(&plan.harness.harness_version)
            || !(1..=256).contains(&ids.len())
            || unique.len() != ids.len()
            || !ids.iter().all(|id| label(id))
            || plan.build.worker.sha256 == plan.run.worker.sha256
        {
            return refuse(
                "Gate B plan version, producer, disjoint workers or case inventory unestablished",
            );
        }
        plan.sha256 = digest(document.as_bytes());
        Ok(plan)
    }

    pub(super) fn phase<'a>(&'a self, input: PhaseInput<'a>) -> (Runtime<'a>, Phase<'a>) {
        let (profile, phase) = match input {
            PhaseInput::Build => (
                &self.build,
                Phase::Build {
                    evaluator: &self.harness.evaluator,
                    evaluator_sha256: &self.harness.evaluator_tree_sha256,
                    worker: self.build.worker.borrowed(),
                },
            ),
            PhaseInput::Run { linked, .. } => (
                &self.run,
                Phase::Run {
                    linked,
                    worker: self.run.worker.borrowed(),
                },
            ),
        };
        (
            Runtime {
                tree: &profile.runtime,
                tree_sha256: &profile.runtime_sha256,
                launcher_sha256: &self.launcher_sha256,
            },
            phase,
        )
    }

    pub(super) fn verify_harness(&self) -> Result<CheckedHarness> {
        let manifest = read_exact(
            &FilePin {
                path: &self.harness.freeze_manifest,
                sha256: &self.harness.freeze_manifest_sha256,
            },
            FREEZE_CAP,
        )?;
        let freeze = Freeze::parse(&manifest)?;
        freeze.verify_tree(&self.harness.evaluator)?;
        let oracle = read_exact(&self.harness.oracle.borrowed(), ORACLE_CAP)?;
        Ok(CheckedHarness {
            freeze: manifest,
            entries_sha256: freeze.entries_sha256,
            entry_count: freeze.entry_count,
            oracle_sha256: self.harness.oracle.sha256.clone(),
            oracle,
        })
    }
}

fn label(value: &str) -> bool {
    (1..=160).contains(&value.len())
        && value.trim() == value
        && value.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
}

impl OwnedFilePin {
    fn borrowed(&self) -> FilePin<'_> {
        FilePin {
            path: &self.path,
            sha256: &self.sha256,
        }
    }
}

impl Freeze {
    fn parse(bytes: &[u8]) -> Result<Self> {
        let freeze: Self = serde_json::from_slice(bytes)?;
        sha256_hex(&freeze.entries_sha256)?;
        if freeze.schema != "manual-orchestration.custody.freeze.v1"
            || !freeze.excludes.is_empty()
            || !(1..=256).contains(&freeze.entries.len())
            || freeze.entries.len() != freeze.entry_count
            || digest(&serde_json::to_vec(&freeze.entries)?) != freeze.entries_sha256
            || !freeze.entries.windows(2).all(|p| p[0].path < p[1].path)
        {
            return refuse("Gate B full evaluator freeze inventory is unestablished");
        }
        for entry in &freeze.entries {
            // The evaluator's portable inventory deliberately permits only
            // ASCII paths, a closed subset of the custody manifest format.
            relative_path(&entry.path)?;
            sha256_hex(&entry.sha256)?;
            if !entry.path.is_ascii()
                || entry.kind != "file"
                || entry.mode & !0o777 != 0
                || entry.mode & 0o022 != 0
                || entry.length > EVALUATOR_FILE_CAP
            {
                return refuse("Gate B evaluator freeze entry is not a bounded regular file");
            }
        }
        Ok(freeze)
    }

    fn verify_tree(&self, tree: &Path) -> Result<()> {
        protected(tree, true, 0)?;
        let expected: BTreeMap<_, _> = self.entries.iter().map(|e| (e.path.as_str(), e)).collect();
        let mut count = 0;
        walk_topology(tree, Some(0), |path, meta| {
            let relative = path
                .strip_prefix(tree)
                .ok()
                .and_then(Path::to_str)
                .ok_or_else(|| {
                    Error::Refused("Gate B evaluator member path is not portable".into())
                })?;
            let entry = expected
                .get(relative)
                .ok_or_else(|| Error::Refused("Gate B evaluator has an unfrozen file".into()))?;
            if entry.mode != meta.mode() & 0o777
                || entry.length != meta.len()
                || crate::file_digest_within(path, None, EVALUATOR_FILE_CAP)? != entry.sha256
            {
                return refuse("Gate B evaluator differs from its frozen entry");
            }
            count += 1;
            Ok(())
        })?;
        if count != self.entry_count {
            return refuse("Gate B evaluator is missing a frozen file");
        }
        Ok(())
    }
}

fn read_exact(pin: &FilePin<'_>, cap: usize) -> Result<Vec<u8>> {
    let parent = pin
        .path
        .parent()
        .ok_or_else(|| io::Error::other("Gate B input parent absent"))?;
    protected(parent, true, 0)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(pin.path)?;
    let m = file.metadata()?;
    if !m.is_file()
        || m.uid() != 0
        || m.mode() & 0o7022 != 0
        || m.nlink() != 1
        || !(1..=cap as u64).contains(&m.len())
    {
        return refuse("Gate B pinned input is not a root-protected bounded file");
    }
    let mut raw = Vec::new();
    file.take(cap as u64 + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 != m.len() || digest(&raw) != pin.sha256 {
        return refuse("Gate B input differs from its pin");
    }
    Ok(raw)
}

#[cfg(test)]
#[path = "selection/tests.rs"]
mod tests;
