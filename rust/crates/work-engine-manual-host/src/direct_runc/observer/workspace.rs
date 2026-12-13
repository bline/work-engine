//! Observer-owned half of one hosted workspace tool transaction. This uses
//! the existing protected observer channel and never receives command bytes,
//! an effect port, a wait FD, or a caller-selected filesystem path.
use super::{ClockPin, CutBudget, CutDeadline, FirstFrameCut, Reply};
use crate::digest;
use crate::direct_runc::{
    DirectoryIdentity, InitGeneration, InputIdentity, OciPlan,
    archive::{absent, get, get_json, save_json},
    containment::{Frontier, field_read, only_dir_files},
    hosted::{CandidateDigests, FROZEN_SOURCE, HostedJob, WorkspaceAccess, inspect_candidate,
        observe_workspace, open_workspace, retain_candidate, workspace_absent_from_view},
    invalid,
    observe::{self, Cut, ObserverPolicy, StdioIdentity, Subject},
    observer::cut_clock,
    oci::workspace_tool::{self as tool, Scope},
    resources::{Prepared, checked_group, is_sha, membership, mount_ns, protected, read_private},
    runtime,
    selection::{Selection, group_empty, wall},
    wait::WorkspaceExit,
};
use crate::pi_docker::coding::CodingToolIntent;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use slice_campaign_identity::ControlledAttemptKey;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    time::Instant,
};

#[derive(Deserialize, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum WorkspaceRequest {
    Arm {
        intent: CodingToolIntent,
        deadline_ms: u64,
        cut: CutDeadline,
    },
    Held {
        init: InitGeneration,
        pipes: StdioIdentity,
        cut: CutDeadline,
    },
    Running {
        cut: CutDeadline,
    },
    End {
        cut: CutDeadline,
    },
    Settled {
        cut: CutDeadline,
    },
}

pub(super) struct Context<'a> {
    pub(super) selection: &'a Selection,
    pub(super) plan: &'a OciPlan,
    pub(super) attempt: &'a ControlledAttemptKey,
    pub(super) supervisor: &'a InitGeneration,
    pub(super) observer: &'a InitGeneration,
    pub(super) receiver: &'a InitGeneration,
    pub(super) receiver_pipes: StdioIdentity,
    pub(super) ready_digest: &'a str,
    pub(super) session: &'a str,
    pub(super) deadline_ms: u64,
    pub(super) deadline: Instant,
    pub(super) prepared: &'a Prepared,
    pub(super) policy: &'a ObserverPolicy<'a>,
    pub(super) clock: &'a ClockPin,
    pub(super) clock_evidence: &'a Value,
}

/// Exact trusted Host holder boundary. The fresh workspace is staged only
/// inside the keeper under a non-propagating parent. The three trusted tasks
/// below do not export mount or workspace descriptors. Stock runc receives
/// only the fixed endpoints and the tool is the sole granted workspace bind;
/// its observed zero-capability scope and all CLI children must be disposed.
/// No observation here purports to enumerate other namespaces or hostile root.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WriterBoundary {
    method: &'static str,
    keeper_namespace: InputIdentity,
    keeper: InitGeneration,
    supervisor: InitGeneration,
}

impl WriterBoundary {
    pub(super) fn observe(selection: &Selection, plan: &OciPlan,
        supervisor: &InitGeneration, observer: &InitGeneration,
    ) -> io::Result<Self> {
        let p = &selection.placement;
        let _keeper_namespace = p.keeper_namespace(plan.attempt_id())?;
        let g = checked_group(&p.supervisor_cgroup, &p.supervisor_dir)?;
        only_dir_files(&g)?;
        let mut actual = field_read(&g, "cgroup.procs")?.lines()
            .map(|s| s.parse::<u32>().map_err(invalid)).collect::<io::Result<Vec<_>>>()?;
        actual.sort_unstable();
        let mut exact = [p.mount_keeper.pid, supervisor.pid, observer.pid];
        exact.sort_unstable();
        if actual != exact || exact.windows(2).any(|w| w[0] == w[1])
            || observer.pid != std::process::id()
        {
            return Err(invalid("unowned process in workspace keeper holder boundary"));
        }
        for generation in [supervisor, observer] {
            let ns = PathBuf::from(format!("/proc/{}/ns/mnt", generation.pid));
            if mount_ns(&ns)?.1 != p.mount_namespace
                || InitGeneration::observe(plan.attempt_id(), generation.pid)? != *generation
            {
                return Err(invalid("workspace keeper holder namespace or generation crossed"));
            }
        }
        Ok(Self {
            method: "keeper-private-tmpfs-superblock-ro.v1",
            keeper_namespace: p.mount_namespace.clone(),
            keeper: p.mount_keeper.clone(),
            supervisor: supervisor.clone(),
        })
    }
}

#[derive(Default)]
pub(super) struct Tools {
    active: Option<Call>,
    used: BTreeMap<String, Option<String>>,
    origin: Option<(DirectoryIdentity, WriterBoundary)>,
    sealed: Option<Sealed>,
}

struct Sealed {
    record_sha256: String,
    candidate: CandidateDigests,
}

struct Call {
    call_key: String,
    scope: Scope,
    frontier: Frontier,
    evidence: File,
    armed: String,
    phase: Phase,
}

enum Phase {
    Armed,
    Held(InitGeneration, StdioIdentity, String),
    Running(InitGeneration, String),
    Ended(String),
}

impl Tools {
    pub(super) fn hosted(backing: DirectoryIdentity, holders: WriterBoundary) -> Self {
        Self { origin: Some((backing, holders)), ..Self::default() }
    }

    pub(super) fn idle(&self) -> bool {
        self.active.is_none()
    }

    pub(super) fn seal(
        &mut self,
        ctx: &Context<'_>,
        set_sha256: &str,
        manifest_sha256: String,
        frontier: &mut Frontier,
    ) -> io::Result<String> {
        if !self.idle()
            || self.sealed.is_some()
            || !is_sha(set_sha256)
            || !is_sha(&manifest_sha256)
            || !self.matches_settlements(set_sha256)?
        {
            return Err(invalid("workspace settlements set incomplete, crossed, or already sealed"));
        }
        ctx.clock.on_same_task()?;
        cut_clock(ctx.deadline_ms, ctx.deadline)?;
        let (root, backing) = self.check_writer_frontier(ctx, frontier, false)?;
        let candidate = inspect_candidate(&root, &|| cut_clock(ctx.deadline_ms, ctx.deadline))?;
        if candidate.manifest_sha256 != manifest_sha256 {
            return Err(invalid("read-only workspace differs from Host manifest"));
        }
        self.check_writer_frontier(ctx, frontier, false)?;
        cut_clock(ctx.deadline_ms, ctx.deadline)?;
        let record_sha256 = save_json(
            &ctx.prepared.dir,
            "workspace-sealed.json",
            &json!({
                "schema":"work-engine.direct-runc.workspace-sealed.v2",
                "attempt":ctx.attempt, "observer":ctx.observer,
                "receiver":ctx.receiver, "workspace":backing,
                "settlementsSha256":set_sha256, "manifestSha256":manifest_sha256,
                "candidateProjectionSha256":candidate.projection_sha256,
                "settledCalls":self.used.len(), "toolSlotIdle":true,
                "cliEmpty":true, "soleReceiverLeaf":true,
                "writerBoundary":self.holders()?, "workspaceSuperblockReadOnly":true,
            }),
        )?;
        self.sealed = Some(Sealed {
            record_sha256: record_sha256.clone(),
            candidate,
        });
        cut_clock(ctx.deadline_ms, ctx.deadline)?;
        Ok(record_sha256)
    }

    fn matches_settlements(&self, set_sha256: &str) -> io::Result<bool> {
        // A consumed but uncertain call has no settlement and no frozen
        // candidate, even if all of the other call digests match.
        if self.used.is_empty() || self.used.values().any(Option::is_none) {
            return Ok(false);
        }
        Ok(digest(&serde_json::to_vec(&self.used)?) == set_sha256)
    }

    fn holders(&self) -> io::Result<&WriterBoundary> {
        self.origin.as_ref().map(|(_, holders)| holders)
            .ok_or_else(|| invalid("no independent workspace holder origin"))
    }

    pub(super) fn rejoin_holders(&self, selection: &Selection, plan: &OciPlan,
        supervisor: &InitGeneration, observer: &InitGeneration,
    ) -> io::Result<&WriterBoundary> {
        let holders = self.holders()?;
        if *holders != WriterBoundary::observe(selection, plan, supervisor, observer)? {
            return Err(invalid("workspace holder boundary changed"));
        }
        Ok(holders)
    }

    fn check_writer_frontier(&self, ctx: &Context<'_>, frontier: &mut Frontier,
        receiver_exited: bool,
    ) -> io::Result<(File, DirectoryIdentity)> {
        let holders = self.rejoin_holders(ctx.selection, ctx.plan, ctx.supervisor, ctx.observer)?;
        frontier.only_receiver_leaf()?;
        tool::idle(ctx.plan)?;
        if !group_empty(&ctx.selection.cli()?)? {
            return Err(invalid("workspace tool CLI writer not retired"));
        }
        let (fd, backing) = open_workspace(ctx.plan, WorkspaceAccess::Sealed)?;
        if self.origin.as_ref().map(|(id, _)| id) != Some(&backing) {
            return Err(invalid("sealed workspace backing changed since pre-entry"));
        }
        let expected = if receiver_exited { String::new() } else { format!("{}\n", ctx.receiver.pid) };
        if field_read(frontier.capture()?, "cgroup.procs")? != expected {
            return Err(invalid("workspace writer cut crosses receiver holder inventory"));
        }
        if !receiver_exited {
            check_receiver_custody(ctx, &backing, &holders.keeper_namespace)?;
        }
        Ok((fd, backing))
    }

    /// Only after exact receiver exit and empty leaf were observed. The
    /// reported Host projection must match this independent full readback.
    pub(super) fn freeze(
        &self,
        ctx: &Context<'_>,
        frontier: &mut Frontier,
        wall_until_ms: u64,
        deadline: Instant,
    ) -> io::Result<String> {
        let seal = self.sealed.as_ref()
            .ok_or_else(|| invalid("hosted terminal has no independently sealed workspace"))?;
        cut_clock(wall_until_ms, deadline)?;
        let (fd, backing) = self.check_writer_frontier(ctx, frontier, true)?;
        retain_candidate(
            &fd,
            &ctx.prepared.dir,
            &seal.candidate,
            &|| cut_clock(wall_until_ms, deadline),
            || self.check_writer_frontier(ctx, frontier, true).map(drop),
        )?;
        cut_clock(wall_until_ms, deadline)?;
        save_json(
            &ctx.prepared.dir,
            "workspace-frozen.json",
            &json!({
                "schema":"work-engine.direct-runc.workspace-frozen.v2",
                "attempt":ctx.attempt, "observer":ctx.observer,
                "workspaceSealSha256":seal.record_sha256,
                "manifestSha256":seal.candidate.manifest_sha256,
                "candidateProjectionSha256":seal.candidate.projection_sha256,
                "sourceMember":FROZEN_SOURCE,
                "workspace":backing, "receiverExited":true,
                "writerBoundary":self.holders()?, "workspaceSuperblockReadOnly":true,
                "independentManifestReadback":true,
            }),
        )
    }

    pub(super) fn check_retained(
        &self,
        plan: &OciPlan,
        allocation: &File,
        freeze_sha256: &str,
        check: &dyn Fn() -> io::Result<()>,
    ) -> io::Result<()> {
        let seal = self.sealed.as_ref()
            .ok_or_else(|| invalid("hosted cleanup has no independently sealed workspace"))?;
        super::archive::checked(allocation, "workspace-frozen.json", freeze_sha256)?;
        super::archive::checked(allocation, "workspace-sealed.json", &seal.record_sha256)?;
        if !super::absent(allocation, super::super::hosted::PENDING_SOURCE)? {
            return Err(invalid("pending candidate survived cleanup"));
        }
        let path = plan.allocation().join(FROZEN_SOURCE);
        let source = super::protected(&path, 0o700)?;
        let backing = DirectoryIdentity::observe(&source)?;
        let parent = DirectoryIdentity::observe(allocation)?;
        if (backing.device, backing.mount_id) != (parent.device, parent.mount_id)
            || inspect_candidate(&source, check)? != seal.candidate
            || DirectoryIdentity::observe(&super::protected(&path, 0o700)?)? != backing
        {
            return Err(invalid("retained candidate changed during hosted cleanup"));
        }
        super::archive::checked(allocation, "workspace-frozen.json", freeze_sha256)?;
        check()
    }

    pub(super) fn apply(
        &mut self,
        request: WorkspaceRequest,
        ctx: &Context<'_>,
    ) -> io::Result<(CutBudget, u64, Reply)> {
        let (cut, wall_until_ms) = match &request {
            WorkspaceRequest::Arm {
                cut, deadline_ms, ..
            } if self.idle() && self.sealed.is_none() && *deadline_ms <= ctx.deadline_ms => {
                (*cut, *deadline_ms)
            }
            WorkspaceRequest::Arm { .. } => {
                return Err(invalid("workspace tool already armed or deadline crossed"));
            }
            WorkspaceRequest::Held { cut, .. }
            | WorkspaceRequest::Running { cut }
            | WorkspaceRequest::End { cut }
            | WorkspaceRequest::Settled { cut } => (
                *cut,
                self.active
                    .as_ref()
                    .ok_or_else(|| invalid("no exact active workspace tool"))?
                    .scope
                    .deadline_ms(),
            ),
        };
        ctx.clock.on_same_task()?;
        let budget = cut.budget(ctx.deadline, wall_until_ms)?;
        let reply = match request {
            WorkspaceRequest::Arm {
                intent,
                deadline_ms,
                ..
            } => self.arm(ctx, intent, deadline_ms, budget.collect)?,
            request => {
                let call = self
                    .active
                    .as_mut()
                    .ok_or_else(|| invalid("no armed workspace tool"))?;
                let reply = call.advance(request, ctx, budget.collect)?;
                if let Reply::WorkspaceSettled { digest } = &reply {
                    let row = self.used.get_mut(&call.call_key)
                        .filter(|value| value.is_none())
                        .ok_or_else(|| invalid("workspace settlement did not join a spent call"))?;
                    *row = Some(digest.clone());
                    self.active = None;
                }
                reply
            }
        };
        cut_clock(wall_until_ms, budget.reply)?;
        Ok((budget, wall_until_ms, reply))
    }

    fn arm(
        &mut self,
        ctx: &Context<'_>,
        intent: CodingToolIntent,
        deadline_ms: u64,
        deadline: Instant,
    ) -> io::Result<Reply> {
        let call_key = digest(intent.call_id.as_bytes());
        if self.used.contains_key(&call_key) || self.used.len() >= 256 {
            return Err(invalid(
                "workspace tool identity already spent or outside count bound",
            ));
        }
        let expected = HostedJob::load(ctx.selection, ctx.plan, ctx.attempt)?.input_digest()?;
        let workspace = observe_workspace(ctx.plan)?;
        if self.origin.as_ref().map(|(id, _)| id) != Some(&workspace) {
            return Err(invalid("workspace backing moved since independent pre-entry readback"));
        }
        let scope = Scope::project(
            ctx.plan,
            &intent,
            ctx.session,
            workspace,
            wall()?,
            deadline_ms,
        )?;
        if intent.input_digest != expected
            || InitGeneration::observe(ctx.plan.attempt_id(), ctx.receiver.pid)? != *ctx.receiver
            || !group_empty(&ctx.selection.cli()?)?
        {
            return Err(invalid(
                "workspace tool crosses exact Host, receiver, or CLI custody",
            ));
        }
        let host_state = ctx.plan.allocation().join("pi-host");
        protected(&host_state, 0o700)?;
        let raw = read_private(
            &host_state.join(format!("coding-tool-intent-{call_key}.json")),
            4096,
        )?;
        if serde_json::from_slice::<CodingToolIntent>(&raw)? != intent {
            return Err(invalid("workspace tool lacks exact recorded Host intent"));
        }
        let (_, _, release_write_sha) = FirstFrameCut {
            allocation: &ctx.prepared.dir,
            attempt: ctx.attempt,
            init: ctx.receiver,
            session: ctx.session,
            stdin: ctx.receiver_pipes.input,
            ready_digest: ctx.ready_digest,
            deadline_ms: ctx.deadline_ms,
        }
        .checked_write(None)?;
        ctx.selection.check_workspace_tool_mount(ctx.plan)?;
        tool::idle(ctx.plan)?;
        let frontier = Frontier::arm_workspace_tool(
            ctx.plan.attempt_id(),
            &scope,
            &ctx.selection.placement.workload_parent,
        )?;
        cut_clock(deadline_ms, deadline)?;
        let archives = ctx.plan.allocation().join(tool::ARCHIVE);
        if self.used.is_empty() {
            fs::DirBuilder::new().mode(0o700).create(&archives)?;
            ctx.prepared.dir.sync_all()?;
        }
        let archives_dir = protected(&archives, 0o700)?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(archives.join(scope.site().id))?;
        archives_dir.sync_all()?;
        let evidence = tool::call_archive(ctx.plan, &scope)?;
        let armed = save_json(
            &evidence,
            "arm.json",
            &json!({
                "schema":"work-engine.direct-runc.workspace-tool-arm.v1",
                "attempt":ctx.attempt, "observer":ctx.observer, "receiver":ctx.receiver,
                "subject":scope.site().id, "hostIntentSha256":digest(&raw), "callKeySha256":call_key,
                "commandSha256":intent.command_sha256, "releaseWriteSha256":release_write_sha,
                "configSha256":digest(scope.config()), "toolRoot":ctx.selection.workspace_tool_root,
                "workspace":scope.workspace(), "deadlineMs":deadline_ms, "initialLeafAbsent":true,
            }),
        )?;
        self.used.insert(call_key.clone(), None);
        self.active = Some(Call {
            call_key,
            scope,
            frontier,
            evidence,
            armed: armed.clone(),
            phase: Phase::Armed,
        });
        Ok(Reply::WorkspaceArmed { digest: armed })
    }
}

impl Call {
    fn advance(
        &mut self,
        request: WorkspaceRequest,
        ctx: &Context<'_>,
        deadline: Instant,
    ) -> io::Result<Reply> {
        if !group_empty(&ctx.selection.cli()?)? {
            return Err(invalid(
                "workspace tool CLI still populated at independent cut",
            ));
        }
        match (&self.phase, request) {
            (Phase::Armed, WorkspaceRequest::Held { init, pipes, .. }) => {
                if init.runtime_id != self.scope.site().id
                    || init.boot_id != ctx.supervisor.boot_id
                    || init.pid == ctx.receiver.pid
                    || !distinct_pipes(pipes)
                    || [pipes.input, pipes.stdout, pipes.stderr].iter().any(|p| {
                        [
                            ctx.receiver_pipes.input,
                            ctx.receiver_pipes.stdout,
                            ctx.receiver_pipes.stderr,
                        ]
                        .contains(p)
                            || ctx.receiver_pipes.relay.as_ref() == Some(p)
                    })
                    || runtime::read_site_init(self.scope.site())? != init
                {
                    return Err(invalid(
                        "workspace tool Created identity differs from armed subject",
                    ));
                }
                let digest = self.applied(ctx, &init, pipes, None, deadline)?;
                self.phase = Phase::Held(init, pipes, digest.clone());
                Ok(Reply::WorkspaceApplied { digest })
            }
            (Phase::Held(init, pipes, held), WorkspaceRequest::Running { .. }) => {
                let init = init.clone();
                let digest = self.applied(ctx, &init, *pipes, Some(&held.clone()), deadline)?;
                self.phase = Phase::Running(init, digest.clone());
                Ok(Reply::WorkspaceApplied { digest })
            }
            (Phase::Running(init, running), WorkspaceRequest::End { .. }) => {
                let (exit, exit_sha): (WorkspaceExit, _) = get_json(&self.evidence, "exit.json")?;
                let code = exit.ordinary_code()?;
                let (reap, reap_sha): (Value, _) = get_json(&self.evidence, "reap.json")?;
                let (wait, wait_sha): (Value, _) = get_json(&self.evidence, "wait-owner.json")?;
                let (delivery, delivery_sha): (Value, _) =
                    get_json(&self.evidence, "delivery.json")?;
                let (capture, capture_sha): (Value, _) = get_json(&self.evidence, "capture.json")?;
                let supervisor = InitGeneration {
                    runtime_id: self.scope.site().id.into(),
                    ..ctx.supervisor.clone()
                };
                let lengths = capture["stdoutBytes"]
                    .as_u64()
                    .zip(capture["stderrBytes"].as_u64());
                if exit.init != *init
                    || exit.supervisor != supervisor
                    || wait["schema"] != "work-engine.direct-runc.workspace-tool-wait-owner.v1"
                    || wait["supervisor"] != json!(supervisor)
                    || reap["schema"] != "work-engine.direct-runc.init-reap.v1"
                    || reap["exact_exit_sha256"] != exit_sha
                    || delivery["subject"] != self.scope.site().id
                    || delivery["runningSha256"] != *running
                    || !delivery["frameSha256"].as_str().is_some_and(is_sha)
                    || !delivery["bytes"]
                        .as_u64()
                        .is_some_and(|n| (2..=8193).contains(&n))
                    || capture["exitSha256"] != exit_sha
                    || capture["bothEof"] != true
                    || !capture["stdoutSha256"].as_str().is_some_and(is_sha)
                    || !capture["stderrSha256"].as_str().is_some_and(is_sha)
                    || lengths.is_none_or(|(n, m)| n.saturating_add(m) > 60_000)
                    || InitGeneration::observe(&init.runtime_id, init.pid).is_ok_and(|g| &g == init)
                    || !runtime::state_guard(self.scope.site(), &self.frontier, Some(init))?
                {
                    return Err(invalid(
                        "workspace tool writer retirement crosses running/wait scope",
                    ));
                }
                let leaf = self.frontier.end()?;
                cut_clock(self.scope.deadline_ms(), deadline)?;
                let digest = save_json(
                    &self.evidence,
                    "end.json",
                    &json!({
                        "subject":self.scope.site().id, "observer":ctx.observer, "runningSha256":running,
                        "exitSha256":exit_sha, "reapSha256":reap_sha, "waitOwnerSha256":wait_sha,
                        "actorDeliverySha256":delivery_sha, "actorCaptureSha256":capture_sha,
                        "exitCode":code, "independentEmptyLeaf":leaf, "cliEmpty":true,
                    }),
                )?;
                self.phase = Phase::Ended(digest.clone());
                Ok(Reply::WorkspaceEnd { digest })
            }
            (Phase::Ended(end), WorkspaceRequest::Settled { .. }) => {
                ctx.selection.cleanup(ctx.plan, &ctx.prepared.dir)?;
                tool::idle(ctx.plan)?;
                ctx.selection.check_workspace_tool_mount(ctx.plan)?;
                if !self.frontier.is_absent()?
                    || &observe_workspace(ctx.plan)? != self.scope.workspace()
                {
                    return Err(invalid("workspace tool settled leaf or backing crossed"));
                }
                let holders = WriterBoundary::observe(ctx.selection, ctx.plan, ctx.supervisor, ctx.observer)?;
                check_receiver_custody(ctx, self.scope.workspace(), &holders.keeper_namespace)?;
                cut_clock(self.scope.deadline_ms(), deadline)?;
                let digest = save_json(
                    &self.evidence,
                    "settled.json",
                    &json!({
                        "schema":"work-engine.direct-runc.workspace-tool-settled.v1",
                        "subject":self.scope.site().id, "attempt":ctx.attempt, "observer":ctx.observer,
                        "workspace":self.scope.workspace(), "endSha256":end, "leafAbsent":true,
                        "cliEmpty":true, "slotIdle":true,
                    }),
                )?;
                Ok(Reply::WorkspaceSettled { digest })
            }
            _ => Err(invalid("workspace tool phase crossed or repeated")),
        }
    }

    fn applied(
        &mut self,
        ctx: &Context<'_>,
        init: &InitGeneration,
        pipes: StdioIdentity,
        held: Option<&str>,
        deadline: Instant,
    ) -> io::Result<String> {
        let running = held.is_some();
        let root = ctx
            .selection
            .workspace_tool_root
            .as_ref()
            .ok_or_else(|| invalid("distinct workspace tool root not selected"))?
            .open_keeper_view(ctx.plan.deployment_scope(), ctx.plan.allocation())?;
        let subject = Subject::workspace_tool(ctx.prepared, &root, &self.scope, ctx.plan)?;
        let cut = Cut {
            sink: &self.evidence,
            observer: ctx.observer,
            init,
            pipes,
            running,
            deadline,
            wall_until_ms: self.scope.deadline_ms(),
        };
        let bundle = protected(&self.scope.site().allocation.join("b"), 0o700)?;
        let config = self.scope.config();
        let call_id = self.scope.site().id;
        let (applied, raw) = ctx.policy.attest(&subject, &mut self.frontier, cut, |ev, exact| {
            ev.critical("entry.clockDomain", ctx.clock_evidence.clone());
            ev.critical("entry.workspace.subject", json!({"id":call_id,"armSha256":self.armed,"heldSha256":held,"configSha256":digest(config)}));
            if !exact || get(&bundle, "config.json")? != config || !absent(&self.evidence, "delivery.json")? {
                return Err(invalid("workspace tool config/generation/undelivered cut crossed"));
            }
            ev.guard("entry.workspace.stdinSeal", observe::sealed_read_pipe(init.pid, 0, pipes.input))?;
            ev.guard("entry.workspace.clock", cut.check())
        })?;
        cut.check()?;
        save_json(
            &self.evidence,
            if running {
                "applied-running.json"
            } else {
                "applied-created.json"
            },
            &json!({
                "subject":call_id, "attempt":ctx.attempt, "observer":ctx.observer,
                "armSha256":self.armed, "heldSha256":held, "applied":applied, "rawObservation":raw,
            }),
        )
    }
}

/// The exact receiver has no workspace bind or transferred workspace FD.
/// At settled cuts it waits for its FD3 reply; disagreement or unreadable
/// proc state refuses the cut. This is not a survey of unrelated tasks.
fn check_receiver_custody(ctx: &Context<'_>, backing: &DirectoryIdentity,
    keeper_namespace: &InputIdentity,
) -> io::Result<()> {
    let init = ctx.receiver;
    let observe_generation = || InitGeneration::observe(ctx.plan.attempt_id(), init.pid);
    let proc = PathBuf::from(format!("/proc/{}", init.pid));
    let leaf = super::super::resources::service_cgroup(ctx.plan.attempt_id())?
        .join("workload").join(ctx.plan.attempt_id());
    let namespace = mount_ns(&proc.join("ns/mnt"))?.1;
    if &observe_generation()? != init || &namespace == keeper_namespace
        || membership(init.pid)? != leaf
    {
        return Err(invalid("receiver workspace exclusion crosses its exact live generation"));
    }
    workspace_absent_from_view(&proc.join("mountinfo"), backing)?;
    let outside_workspace = |path: &Path| -> io::Result<()> {
        if fs::metadata(path)?.dev() == backing.device {
            return Err(invalid("receiver retains a workspace descriptor or path"));
        }
        Ok(())
    };
    for name in ["cwd", "root", "exe"] {
        outside_workspace(&proc.join(name))?;
    }
    for (i, row) in fs::read_dir(proc.join("fd"))?.enumerate() {
        if i >= 256 { return Err(invalid("receiver descriptor inventory exceeded bound")); }
        outside_workspace(&row?.path())?;
    }
    if &observe_generation()? != init || mount_ns(&proc.join("ns/mnt"))?.1 != namespace {
        return Err(invalid("receiver generation or mount view changed during workspace exclusion"));
    }
    Ok(())
}

fn distinct_pipes(p: StdioIdentity) -> bool {
    p.relay.is_none()
        && p.input != p.stdout
        && p.input != p.stderr
        && p.stdout != p.stderr
        && [p.input, p.stdout, p.stderr]
            .iter()
            .all(|pin| pin.inode != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct_runc::InputIdentity;

    #[test]
    fn workspace_pipe_set_refuses_relay_and_aliases() {
        let pipe = |inode| InputIdentity { device: 7, inode };
        let mut p = StdioIdentity {
            input: pipe(1),
            stdout: pipe(2),
            stderr: pipe(3),
            relay: None,
        };
        assert!(distinct_pipes(p));
        p.relay = Some(pipe(4));
        assert!(!distinct_pipes(p));
        p.relay = None;
        p.stderr = p.input;
        assert!(!distinct_pipes(p));
    }

    #[test]
    fn observer_settlement_join_refuses_missing_unknown_and_unresolved_calls() {
        let mut tools = Tools::default();
        let a = digest(b"call-a");
        let b = digest(b"call-b");
        let sa = digest(b"settlement-a");
        let sb = digest(b"settlement-b");
        let observed = |rows: BTreeMap<String, String>| digest(&serde_json::to_vec(&rows).unwrap());
        let one = observed(BTreeMap::from([(a.clone(), sa.clone())]));
        let two = observed(BTreeMap::from([(a.clone(), sa.clone()), (b.clone(), sb.clone())]));
        assert!(!tools.matches_settlements(&one).unwrap());
        tools.used.insert(a.clone(), Some(sa));
        assert!(tools.matches_settlements(&one).unwrap());
        assert!(!tools.matches_settlements(&two).unwrap());
        tools.used.insert(b.clone(), None);
        assert!(!tools.matches_settlements(&one).unwrap());
        assert!(!tools.matches_settlements(&two).unwrap());
        tools.used.insert(b, Some(sb));
        assert!(!tools.matches_settlements(&one).unwrap());
        assert!(tools.matches_settlements(&two).unwrap());
    }

    #[test]
    fn observer_workspace_request_cannot_carry_a_command_or_a_path() {
        for extra in ["command", "workspacePath", "rootPath"] {
            let mut doc = json!({"phase":"arm", "intent":{
                "job_id":"job", "input_digest":"input", "session_id":"session",
                "call_id":"call", "command_sha256":"digest",
            }, "deadline_ms":10, "cut":80});
            assert!(serde_json::from_value::<WorkspaceRequest>(doc.clone()).is_ok());
            doc[extra] = json!("untrusted");
            assert!(serde_json::from_value::<WorkspaceRequest>(doc).is_err());
        }
    }
}
