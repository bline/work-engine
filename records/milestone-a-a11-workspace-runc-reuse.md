# A11 governed workspace tool: direct-runc reuse (offline)

The operator selected an attempt-owned workspace-tool scope in the keeper's
private mount view, retaining the FD3 `workspace_exec` protocol. The exact task,
atomic FD0 release, Campaign authority, D7 receiver cut, and acceptance conditions
are unchanged. No runtime effect is authorized by this record.

## Decision

Use the existing keeper, protected launcher, stock runc closure, runtime CLI
containment, and independent direct observer. Project one fresh, short-lived OCI
subject per admitted workspace call, in a **sibling leaf of the receiver leaf**.
Reuse the Create / held-policy / Start / observe / reap / empty / delete mechanisms
where their checks apply. Give the tool subject distinct exact state names and
bind cleanup to those names, not to a generic runc `delete` or to the broader
attempt cgroup. Do not add a supervisor, daemon, or container management system.
A per-call OCI subject is an implementation choice, not an acceptance condition.

The alternatives were evaluated against direct source in the exact dirty
candidate (`index_unavailable` for this worktree), plus the selected hosted image
inventory `0bbe863cd8dfb52778209149cb38654071e28df3400db495b26fafd7cf169363`:

- Receiver in-place / `exec`: `direct_runc/oci.rs::project_config` gives Pi no
  tool workspace or toolchain mount. The selected hosted image contains
  `/usr/bin/node` but no `/bin/sh`, Git, linker, or `/toolchain` mountpoint.
  `runtime.rs::Op` supports only Create/Start/Delete and `Frontier::end` proves
  emptiness for an exact retained whole leaf, not completion of one process in a
  still-live receiver leaf. Expanding the receiver's authority and inventing an
  `exec`-specific wait/isolation path would change its D7 observation subject and
  would not prove the per-call writer exclusion used before workspace hashing.
- New container manager or global Docker bind: rejected. The keeper volume is
  not daemon-visible and daemon/name-list readback is not independent exact-scope
  settlement. See `milestone-a-a11-hosted-tool-custody-blocker.md` for the prior
  path analysis.
- Sibling leaf: `prepare.rs::keeper` provisions one protected workload parent
  with delegated memory/pids controllers and a separate exact CLI leaf.
  `containment.rs::Frontier` independently pins a fresh path, observes its
  generation, enumerates children, and requires the retained leaf to become
  empty before accepting retirement. `runtime.rs::Cli` uses the sealed executable
  and exact CLI leaf; operation arguments and state checks currently hard-bind
  the receiver plan. `wait.rs::WaitOwnerCore` has the exact pidfd adoption,
  exit-before-reap, and separate reap observation; it must retain independent
  per-subject evidence rather than consuming the receiver's wait slot. The
  keeper view, stock runtime and those primitives can be reused without expanding
  the receiver's mount table or tool authority.

## Conditions on the implementation

1. Stage the exact workspace under a bounded volatile mount in the private keeper
   view. Pin its directory identity and verify the actual tool bind against its
   device/inode, mount row, access and propagation flags. The tool needs a pinned
   immutable executable/root and offline toolchain closure; the existing
   receiver image is not that root. No task source, provider state, receiver
   spool, host runtime socket, or unrelated mount enters the tool.
2. Bind create/start, actual tool identity, effective credentials, capabilities,
   namespace/network, confinement policy, resource/time limits and exact input
   endpoint before exposing the command. Hold typed Campaign currentness and a
   durable exact tool intent. A trusted fixed tool entry can remain behind its
   own input gate until the independent cut; do not put the arbitrary command in
   the OCI plan or introduce a second task release.
3. Treat output, exact exit/reap, retained-leaf emptiness (including descendants),
   runtime and CLI settlement, and workspace readback as distinct checks. On
   uncertainty, close dispatch and preserve the unsettled obligation; any cutoff
   is the exact marked tool leaf under existing cleanup authority. No success
   from timeout, absent cgroup, successful shell exit alone, or Docker booleans.
4. Gate A needs the final frozen backing with all prospective writers fenced:
   receiver and tool scopes, pending/future commands, Host/provider/relay access,
   and mutable staging. Read back that exact source before the single export.
   Keep actual D7 and all downstream verdicts independently bound to the attempt.

The Host no longer routes one-init `tool_request` through Docker: it writes
an unresolved digest-bound intent, asks only the installed private effect gate,
and will issue the same FD3 reply only on bounded, typed tool settlement. Its
volatile direct journal refuses Docker reopening. These are source seams, not
an installed tool actuator or runtime qualification. The hosted launch remains
fail-closed. No task release, provider call, privilege, live probe, Gate A/export,
Gate B, or native review was performed.

The direct Host admission now requires the selected workspace to have been
copied into a separate, retained keeper-private `noswap` tmpfs (256 MiB,
32,768 inodes, `nosuid,nodev,noexec`). The copier resolves each input below the
opened public seed without following links or traversing nested mounts, copies
only matching ordinary-file bytes, bounds file size/count/depth, and does not
interpret source mode bits as an extra pin. Workspace files are data; an
executable build output needs a separate, bounded tool scratch mount. The
retained workspace identity is rechecked alongside, but never substituted for,
the unrelated journal and receiver spool. The copy is not evidence of final
workspace writer exclusion.

`runtime::Site` consolidates the existing fixed stock-runc names and argv used
by the receiver's real spawn, pidfile readback and exact-state cleanup guard.
This is reuse groundwork, not a second manager or an installed tool launcher.
The historical battery record measures a `TOOL_IMAGE` reference and mounted
toolchain manifest separately. `LinuxCargoRunner` is an unselected consumer of
a separately measured `/usr` tree, not a prepared tool root. Neither those
sources nor the selected hosted receiver inventory supply an exact immutable
shell/loader/offline-Rust root with the tool's workspace/scratch mount points.
That closure must be supplied and checked before the sibling can be armed.

The offline tool projection now uses the same closed stock OCI policy, the
same sealed runc spawn port and CLI group, and a fresh sibling leaf keyed by
full digest of the exact tool intent. It projects only the retained workspace
bind, stock proc/dev, and separately bounded nonswappable tmpfs mounts for
scratch and temporary files. The workspace and `/tmp` are noexec; scratch is
executable but nodev and nosuid. The tool variant requires a one-CPU ceiling
in addition to the existing memory and process ceilings; only the fresh hosted
keeper requests CPU delegation. On the observer side, the tool-specific cut
requires the exact backing inode joined to the effective mount row, distinct
bounded scratch and temp mounts, the exact running entry vector and descriptors,
and independent checks of the effective cgroup and CPU ceiling. It does not
add an observer channel or modify receiver D7. The fixed entry waits for the
complete digest-bound command, not for the receiver's task frame. No authorized
input writer or real observer transaction is installed for it yet.

**Executable composition prerequisite:** a distinct immutable tool root with
identified source, exact image and inventory digests, the closed shell and ELF
startup chain, offline Cargo/Rust and its registry/toolchain data, and actual
mount-point directories for the projected tool mounts. A reference to the old
Docker image, a separately measured toolchain tree, and the receiver root are
not interchangeable with this closure. No runtime inspection, mounting,
network fetch, Docker export, daemon access, or arbitrary Host-root substitute
has been used to fill the gap. Tool entry and all downstream workspace consumers
remain held. Once the exact offline bytes are available, the existing keeper
and independent observer still have to bind the mounted root and establish
per-call and final all-writer retirement; the projection is not that proof.

## Exact offline tool-root package

The offline artifact prerequisite above is now met under the operator's
separate one-time export and 79-file re-baseline approval. The exact files are
retained in
`/home/bline/cbm-work/milestone-a-a11-tool-source-20261129/workspace-tool-package/`:

| File | Bytes | SHA-256 |
| --- | ---: | --- |
| `workspace-tool.squashfs` | 722800640 | `64a4404f1b5133ca4aabcdd9524b039d36a2d09306cee2f0bcec30835c13baf0` |
| `workspace-tool-startup-inventory.json` | 14080595 | `e4bd89ba779502edb90edd3bd63e104af6a132bfd4b74adc8d0c5a8fd96eb32e` |
| `workspace-tool-image.json` | 30578 | `8ee34c9aa3db5b66c6fa1cd4617cf05541c1ff3f1bde87677617f105323401d7` |

The existing deterministic SquashFS packer produced a byte-identical replay;
a fresh full extraction matched the source inventory and had zero hardlinks.
Published files were individually read back by SHA-256, length, link count
and mode. One bounded read-only export preserved the pinned local OCI index
`sha256:dda6d32b2c2df1064f056db0db4cff894c833089ccf92862331359c0e6072754`,
with exact linux/amd64 manifest, config and ordered layer digests checked by the
adapter. That export is retained separately; no image pull, load, or execution.

Before projection the private toolchain copy differed from the preserved
historical manifest at exactly the approved 79 Cargo sparse-index files. The
historical manifest and mismatch evidence were not changed. The new input
manifest is `21dff28d8734b92b8412843c48b388a8f143ae681b59157505268e1f2b798fd7`.
No inherited expanded registry source was projected; the archive-based
projection reconstructed clean sources from all 382 external `.crate` files
checked against `Cargo.lock`. Locked offline metadata with a nonwritable Cargo
home against Work Engine `a18fc7ff21e39741967a1a5f98a90c2c83e0558e` resolved 390
packages and 56 workspace members; normalized graph SHA-256
`20c34069e693a9908d7caf592cb34981a87816f351890cd25e323ab8c28688eb`.
The packer verified the static transitive closure of 75 ELF files. None of this
is a build inside the prepared image or a claim about mounted runtime behavior.

Hosted preparation source now requires the exact package and keeps the tool
mount and backing distinct from the receiver. The keeper, selected preparation
and separate cleanup projection bind the same tool-root identity; launch and
observer preflight recheck it in the keeper view. No operator grant to stage it
on the real Host, start the tool, read or release the task, or contact a provider
is implied.

The per-call source now composes the stock Create/Start/Delete CLI, a separate
PIDFD slot on the existing wait owner, and phases on the same independent
observer channel. The observer reprojects the tool from the checked one-use
FD0 delivery, the selected Host's digest-bound tool intent, and the measured
keeper workspace. It checks the immutable root, held and gated Bash running
cuts, the exact empty leaf before Delete, and the absent leaf and idle slot
afterward. Command bytes are passed only through the tool's separate stdin
under bounded currentness checks, not in the observer protocol or a durable
log. The tool writer closes on failure; partial input cannot dispatch the
command. Acting capture is bounded; only its digests, the exact wait receipts
and observer cuts are recorded in nonvolatile evidence. A failed call is not a
settlement and cannot authorize a reply, replay or Gate A.

Initial feature-enabled locked/offline Host library validation: 352 passed,
15 ignored (`bgs_2ff8dce600a74e02f05e`). The scoped FD3 tool join now lends
one independent observer connection sequentially to both attributed reads and
tool actuation. The Host sends a tool result only if it matches the journaled
settled result. The direct FD3 writer admits each nonblocking fragment under
the release fence minted after the durable FD0 write; it stops on a refusal
and never waits for pipe space while holding Campaign or revocation locks.
The serial Host suite for this cut passed 353 tests, with 15 ignored
(`bgs_c614bbe1a09e0f0f2369`).

The independent observer also tracks every spent call and its settlement
in memory, checks the exact set against the Host, verifies there is no other
workload leaf or populated CLI group, and seals the workspace against future
tool entry. After exact receiver exit it reopens the same workspace backing
and independently hashes the regular-file projection, rejecting a mismatch.
The serial locked/offline Host suite passed 355 tests, with 15 ignored
(`bgs_42c43693460e93b103fd`), including rejection of unaccounted calls and
workspace links. This establishes the intended workspace-side join in source
only; it does not assert provider, relay, or global writer settlement. The
hosted launch refusal remains. No runtime, provider or acceptance evidence is
claimed.

## Current runnable-candidate blocker: selected provider custody

The logical Host gate now binds only after the checked FD0 write, to the
exact independently observed session, operation, task digest, frame digest
and byte count, and release deadline. It checks the digest-expanded context
and agent messages for the selected task, the pinned request model, and the
logical request/grant order. The existing Host journal still owns durable
model/budget reservations. Physical attempts require the exact previously
written grant, a fresh attempt index, and the admitted route/payer pair.
Historical controller, replacement, tool, and Docker fallbacks do not grant
one-init provider effects. The serial locked/offline Host library suite passed
357 tests with 15 ignored (`bgs_bc0cc8d77675480f22b2`). This includes negative
fixtures for crossed Held/session, task/context/model, grant, payer, attempt
order, and terminal frame identity; it is not runtime or provider evidence.

The selected route requires a different entry cut from the legacy blocking
HTTPS transport: connect and each nonblocking upstream write must enter the
live direct/Campaign fence independently, without holding revocation locks
across DNS, blocking TLS, or streaming. The one-init Host refuses the old
transport shape rather than treating an FD3 grant as authority for it. The
source call sites for fenced connect and send are joined; no usable production
transport is installed for this route. A returned reader must not implicitly
write TLS records, and its abort and bounded join are still needed for full
writer retirement.

Board #6250 reserved the final Builder route for the operator; #6280
approved credential-free Responses qualification only and kept live routes
unselected. The later input, workspace, and tool-artifact approvals do not
select a payer. The reviewed A11 inputs and scoped retained candidate records
do not identify an exact approved binding for this attempt. In particular, the direct Host selection pins the hosted job, not a credentials
descriptor, and the legacy Pi Host binary's environment-selected credentials
file is a different embedder boundary. Historical qualification payer maps
are not authority for a new A11 attempt. The missing owner input is a selected
model/route/payer and budget, plus a reference and digest for the nonsecret
owner-controlled credential-source descriptor and the Host principal allowed
to consume it. No credential values are needed for offline composition. No
secret was opened and nothing contacted a provider. Do not dispatch, reuse a
historical payer, substitute a loopback route, or remove the startup refusal
based on this record. Even once the owner binding is supplied, the fenced
transport, final relay/worker drain, all-writer/D7 joins and their downstream
Gate A/export and native-review/Gate B consumers still require completion.

### Depth 2 receiver and offline evidence

After the operator approved the exact 21-file Depth 2 patch, its preimages
and postimages matched and the adoption tests passed. The selected hosted OCI
entry now uses Pi Agent Core with the pinned Codex adapter, not legacy Pi
Coding Agent. The separate [subscription binding proposal](milestone-a-a11-depth2-subscription-binding-proposal.md)
is not an approval or admission input. Production hosted launch and direct
export remain closed.

The receiver package replayed byte-exactly and passed full offline readback:
SquashFS `41864b7028a01dacb7e51446bbf21ba9d258a1a6abeecb13bc97e0a1063a1a11`,
startup inventory `8522c4eeec15f0ce779565b396507cdb3b89c763adfe5bb9e21a130d73dd4976`,
and packaging receipt `dd281355aa4b39821f3d6cffdb6f9e0a43c7e18c4a2f87ba2e463004940a309c`
(`bgs_b0bfa2664ef80c34780a`). The Host's selected-artifact pin test passed
(`bgs_6d20b38ff4f6f7020a75`); the inert image pins were unchanged.

Two pinned Core/Codex opt-in tests passed, including the actual receiver and
Host with a synthetic task over FD0, separate FD3 tool/result and terminal
frames, and two synthetic loopback TLS exchanges. The workspace actuator in
that fixture is synthetic. The locked offline Host run passed 361 library
unit tests (17 ignored) and all enabled integration targets
(`bgs_5e8bd3427560459324a7`). These results do not establish a selected live
provider, mounted direct-runc containment, all-writer retirement, D7, or
candidate acceptance.

The one-init Host now retains exact provider reader-thread handles through
stream end or abort. Terminal accounting closes further relay effects, aborts
an open stream, reconciles pending reservations and boundedly joins those
handles. A timeout retains unresolved custody; a panic cannot become a later
clean result. Natural retirement still needs independent runtime, tool, and
mount settlement. The focused locked offline run passed 11 tests plus both
pinned synthetic Core/Codex opt-ins (`bgs_b05058db400902629ff6`).

The independent workspace seal now observes and binds path, executable mode,
size and content digests in addition to the Host's byte manifest. After the
receiver exits, the observer copies the exact candidate via retained directory
FDs into a private pending member, reads it back and checks the writer frontier
again before publishing it. The locked offline fixture verified the same Git
projection after removing the original backing, and refused a mode-only change
or a failed publication cut. The same focused run also rejected an apparent
mount retirement if a mount ID or same-device alias remained
(`bgs_244c00c04989b108f2aa`, seven passed). No mounts were created in these
checks. These checks did not run Gate A or authorize export.

Before any one-init network edge, the acting Host now syncs a create-only,
redacted reservation witness outside the volatile journal. It means the edge
may have occurred; it does not establish that bytes were sent or billing
occurred. Successful terminal accounting requires joined readers, settled
charges and one witness per attempt. The independent observer joins the Host's
redacted ledger to the exact FD0 release/frame/session, pipe-observed count of
logical requests, settled tool-call set, and frozen workspace seal. This is
not independent billing evidence or an all-writer retirement. The tests
(`bgs_07b25a8b1568fedb2965`) passed 11 focused checks including four synthetic
loopback egress cuts, a one-to-one reservation/readback test, both pinned
Core/Codex opt-ins, and the nonfeatured production compile check. No live
provider, credential source, protected task, or mounted path was exercised.

The offline retirement wiring now retains independent identities of the three
volatile mount roots from before Armed to the terminal cut. After the observer
accepts receiver exit, account/FD0/tool joins and candidate freeze, the actor
uses the separate cleanup grant for ordinary receiver and tool-root disposal,
drops the joined Host, then removes the spool, Host state and workspace mounts.
The observer rechecks exact runtime cleanup, the tool slot/root/loop, volatile
mount and device absence, and the protected candidate digests before writing
`hosted-retirement.json`. Abort does not use this positive path. The locked
offline Host suite passed 366 tests (17 ignored), both pinned synthetic opt-ins
passed, and the nonfeatured production check passed (`bgs_e62007e7b92869bebc18`).
These are compile and unprivileged fixture checks, not a mounted retirement.

Campaign now consumes the distinct hosted retirement proof in the offline
implementation. It routes solely by the digest of the immutable Host selection:
only schema 5 with the job and tool root pinned can qualify the hosted archive.
The verifier joins the six-stage Campaign history, the exact raw Created and
Running observations (including Core argv, distinct FD3 and the bound Ready
marker), same-use FD0/turn correlation, exit/reap/cleanup, released volumes and
selected tool root, frozen candidate identity, and redacted tool/Host accounting.
It neither reads raw task or transcript data nor reinterprets the Host's
accounting as independent billing evidence. The inert schemas still use their
own verifier. The locked offline Campaign direct-runc tests (5), Host suite
(366 passed, 17 ignored), both pinned Core/Codex opt-ins, and the nonfeatured
compile check passed (`bgs_af760608bd370e4719be`). The hosted verifier test
refuses every missing member and digest-consistent crossed accounting, cleanup
and seal inputs. The hosted launcher remains disabled. This is not mounted D7
or a Gate A result; direct export still refuses pending the downstream joins.

The protected Campaign can now reserve one Gate A execution against the exact
hosted retirement and hand the Host a retained read-only frozen directory FD.
The Host copies only the bounded, link-free selected projection into fresh
private Gate A custody, then matches the baseline-verified Git tree against the
observer's path/mode/byte/size digest. The canonical export reader independently
checks the raw blob SHA-256 and size, not only the Git object identity. The
frozen-source projection test (including repetition and changed mode), five
canonical-export tests, serial Host suite (367 passed, 17 ignored) and the
no-default-feature Host compile passed offline (`bgs_bf7bcf9fbc7cc3e38207`).
This exercised fixtures, not the privileged Gate A runner or a real export.

Hosted D7 now consumes the exact observer executable pin and raw effective
Running cut, already joined to FD0 and retirement, rather than treating the
retirement or Gate A result as D7. The Campaign reader checks actual actors,
root/resources, namespaces and FD identities, capability and AppArmor state,
cgroup policy, effective BPF and per-thread seccomp. Export requires both this
D7 result and the independently frozen and checked Gate A source. The hosted
publication reader uses originating custody, not a caller-supplied D7 summary;
Gate B and review remain separate. Locked offline Campaign (107 passed, 1
ignored), Host (367 passed, 17 ignored), both pinned Core/Codex opt-ins and
nonfeatured compile succeeded (`bgs_b5d19275911442cac543`). A digest-consistent
but crossed scope or observer fails the hosted D7 comparator. This is fixture
verification, not mounted D7 or a publication verdict.

Hosted startup now has a cold, content-pinned preflight for the proposed
one-route Codex subscription attachment. It joins the selected Host job to its
provider, model, exact route-table and catalog digests, request ceiling and local
proxy budget; accepts one numeric IPv4 target with the fixed TLS name and port;
and verifies the bounded, root-owned nonsecret descriptor. It refuses alternate
payers, fallbacks, retries, special-scope addresses and overlap with public or
protected task inputs. The IPv4 field checks shape and scope only, not source
provenance or TLS trust. The source leaf is neither statted nor read by the
preflight. The observer does not open the descriptor. Even a positive preflight
still refuses before placement, volatile mounts, credentials or dispatch. The
exact [binding proposal](milestone-a-a11-depth2-subscription-binding-proposal.md)
remains unapproved; no address or descriptor was installed or contacted.
The three binding fixtures, locked offline Host (370 passed, 17 ignored), both
pinned Core/Codex opt-ins and nonfeatured compile succeeded
(`bgs_6a2d390a34996ad696f6`).

The default-off direct-runc binary now exposes separate protected
`run-hosted-gate-a` and `select-hosted-export` entries, neither taking a
resource or profile argument. The originating Campaign's protected
`export_source.hosted_gate_a` document selects schema 1 `policy`, `runtime`,
`baseline_bundle` and `baseline_bundle_sha256`; the policy must match the
separately selected `export_source.cargo_policy_sha256`. The Host checks the
runner and opens the bounded, root-owned baseline descriptor before the
single Campaign reservation; baseline bytes and admitted commit/tree must
verify before Cargo. Export separately reopens the originating owner and
requires the selected Gate A receipt, independently checked D7 and the
frozen projection. A Gate A result neither selects an export nor releases
Gate B/native review. No document was installed or admin entry invoked.
The parser fixture, locked offline Campaign (107 passed, 1 ignored), Host
(371 passed, 17 ignored), both pinned Core/Codex opt-ins, featured launcher
and no-default Host compile passed (`bgs_1c47f36670330a9ac024`).
