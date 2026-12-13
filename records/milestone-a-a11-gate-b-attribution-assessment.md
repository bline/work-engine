# A11 Gate B: attribution boundary (offline assessment)

This records a source/design result, not a Gate B verdict or a request to run.
Inputs: original selection #6276/#6279/#6280/#6282/#6283 and its
`A11-DOWNSTREAM-GATE-FORM.md`, `A11-ACCEPTANCE-HARNESS-DRAFT.md` and
`A11-GATE-ORDER-ADDENDUM.md`; later shared-stdout refusal #6959; the retained
external evaluator `STOCK-CONTAINERD-AND-A11-EVIDENCE/evaluator` and Campaign's
`publication/controlled_a11/{gate_b_cases,owner_readers}.rs`. Historical inputs
and the refusal remain unchanged.

## What the gate owns

The owner supplies the evaluator and expected values independently of the
Builder. The evaluator has to call the real APIs on the exact, checked,
read-only export. The keeper has to attribute the actual completed cases to
that evaluator, bind them to the exact export, and report missing, crossed or
unknown evidence as such. Testing a returned value does not trust the
candidate's judgment about its correctness. The selected original form
explicitly allowed a Rust integration executable with `research-register`
linked into its process; it disallowed builder-authored verdicts, not that
linkage. The retained form deliberately cannot infer origin from shared stdout.
Gate B and native review remain siblings, not prerequisites of one another.

## Smallest defensible mechanism under that threat model

Use the same external pinned package, fixture generator, case matrix and
keeper. Change the verdict source from textual messages to the owner's actual
post-return comparison in the evaluator. Run each expected case through a
named owner-controlled entry with an explicit completion record emitted *after*
its branch has handled and compared the real typed result. Let the keeper
receive those records on a path not shared with stdout/stderr or build output.
The keeper starts and reaps the exact frozen evaluator, binds the emitted
record to its expected case and fixture identity, requires exactly one known
terminal record per case plus normal expected exit and cleanup, and performs
the existing independent oracle join. Do not turn panic, exception, missing
record, early `exit(0)`, duplicate, wrong case or leftover writer into a
negative-case pass. Treat stdout as diagnostics only. A random challenge,
private file or extra FD alone is not evidence of which code in a shared
address space wrote it.

This design needs a bounded **execution-integrity** check of the exact linked
closure, independent of whether the A11 algorithm is correct. Pin the Host
selected compiler/linker, lock/dependencies, executable and run configuration;
exclude candidate-controlled build/link scripts or hooks outside the selected
closure, native/unsafe calls that could reach the observation mechanism,
and changes to reachable code that could publish a completion, tamper with the
harness or escape its control. Check safe-Rust process/exit/IO routes too;
`forbid(unsafe_code)` alone is insufficient. Reuse pinned baseline closure
where verified unchanged; inspect the actual export delta and any newly
reachable dependencies for interference, not for the correctness of the
comparison. Existing fixture Git access must remain exact and confined; it is
not a general subprocess grant. If this check cannot be closed for the exact
export, do not attribute a pass. Prove the keeper refuses output lookalikes,
clean early exit, mismatched values, absent/crossed/duplicated terminal records
and incomplete cleanup before relying on it. This assessment selects no live
execution or additional canary.

## Actual owner decision frontier

The original selected threat model does not require accepting a verdict against
an arbitrary actively hostile native object that can emit or alter the
harness's observations from inside its process. Refusing an uninspected linked
closure is consistent with the original gate; no relaxation of the behavior
requirement is needed. If the owner instead requires attribution despite such
code *and without an execution-integrity check*, retain the hold and decide
whether the product may expose a separate externally observable A11 interface
whose behavior an independent evaluator can check, or whether a new verified
execution boundary must establish the exact internal typed returns. A pipe to
an untrusted same-process adapter does not satisfy the second option. Either
stronger scope is different from the originally selected linked-harness route;
no change to that scope or to Campaign's fail-closed reader is made here.

## Evaluator source replay (offline)

Replayed the exact `experiments/a11-governed-gate-b/evaluator-terminal.patch`
(`dcf16975972b2270980da0217b8b2585200b815a244cf8fd72826e583b5f4451`) onto an
isolated copy of the eight retained evaluator files in
`/home/bline/cbm-work/a11-gate-b-terminal-source.fBiUAI/evaluator`. Measured
`base.sha256` (`8e9466e7c41bb4d0b02bc32b0cae0dbb1d05064a435fc1b56947a26838f476ba`)
and `patched.sha256`
(`b27b190ce5fc69e660af0ff317b0521f0dff1dd6be3a0bf8caa457089681ba19`),
then rechecked all eight historical source bytes unchanged. This is a source
replay for inspection, not the owner-approved freeze, a build/link receipt,
a terminal observation, or a verdict. In particular the retained historical
Cargo command is not an execution plan for the patched target: the keeper
must attach FD3 to the exact feature executable, not pass an evidence writer
to Cargo, compilation, a shell, fixture Git subprocesses or the candidate.
Compile and run therefore need distinct identities and effect boundaries.

## Inner keeper capture (offline implementation)

`rust/crates/work-engine-manual-host/src/bin/work-engine-a11-gate-b-capture.rs`
is a feature-gated, argumentless inner worker, not a launcher. It refuses
outside a non-root, no-new-privileges PID 1 and expects the outer keeper to
mount the exact separately linked executable and trusted runtime read-only.
It starts the fixed feature entry directly, with an anonymous writer at FD3
and closed-on-exec extras; evaluator stdin and diagnostics cannot reach its
stdout. It will emit raw terminal bytes only after bounded read, EOF, exact
ordinary zero exit and reap, and a kernel `ECHILD` check across its complete
remaining child scope. A signal, timeout, oversized or empty terminal,
nonzero exit, or remaining child produces no successful capture. The actual
typed case and oracle check remains in Campaign. PID 1 guards alone say
nothing about which outer sandbox was selected or whether a foreign process
could receive a descriptor; outer isolation and linked-closure integrity
remain independently required. Worker stdout must not be accepted outside
that selected composition.

The targeted locked offline binary tests passed (3; actual unprivileged Rust
fixtures, no namespaces) and the featured binary check passed. They check
FD3 capture, stdout-only lookalike refusal, nonzero/missing/oversized/timeout
refusal and a live child blocking scope settlement. Evidence: `bgs_502e205ed35845552a38`
revision 1, collected and acknowledged. This did not build the external
feature target, start the namespace entry, read an actual export, select the
keeper or produce a verdict.

The outer boundary still needs separate protected events: (1) authorize and
stage the checked export and exact pre-build inputs, with no terminal writer
present in the build scope; retain the exact linked output without selecting
it for execution; (2) independently check the realized link closure and pin
its executable, the export/Gate A identities, frozen harness/cases, the inner
worker, launcher, effective sandbox/UID and runtime; (3) run no substitute on
failure, and publish the archive only after the selected isolated worker's
exact exit and bounded capture are observed. The outer keeper's own stdout
must not be wired to the evaluator. A failed, interrupted, or ambiguous
attempt cannot be turned into a v3 known result by reconstructing booleans.
The exact execution-root projection and outer supervision remain unfinished.

## Separate build worker (offline implementation)

`rust/crates/work-engine-manual-host/src/bin/work-engine-a11-gate-b-build.rs`
is a second argumentless, feature-gated inner worker, not a launcher. Its
fixed direct Cargo command uses `--frozen --no-run --test validated_bundle`,
the isolated evaluator path, and a selected runtime's offline vendor tree.
It neither runs the evaluator nor creates a case terminal channel. Its Cargo
child sees null stdin/stdout, diagnostic stderr, and no inherited extra
FDs. The worker reads only one bounded, singly linked executable ELF from
fresh namespace-local output after the exact Cargo child returns ordinary
zero and the complete child scope is absent. A selected outer keeper may
retain those bytes as **unselected** build output. Neither the output name,
ELF marker, zero exit nor an artifact hash proves actual linked-closure
integrity, compatibility with the selected runtime, or a Gate B outcome.

The final targeted locked offline test command passed all 7 build/capture
binary tests (`bgs_39fd083f40a47e58440b`, terminal revision 1); it included a
real synthetic child with deliberately installed inheritable FD3 and FD180
and a check that the child could not see the artifact stdout. It also
checked the exact no-run argv and refusal of ambiguous, linked or symlinked
build output. No runtime sandbox or external evaluator was built or run.

For outer composition, stage the export using Campaign's checked export
port and bind it read-only at `/gate-b/candidate`. The build namespace also
gets the separately frozen evaluator at `/gate-b/evaluator` and fresh
`/target` and `/tmp` tmpfs volumes. The run namespace gets neither evaluator
source nor `/target`; it gets the exact independently cleared executable at
`/gate-b/validated_bundle`, the same selected read-only export, and fresh
fixture scratch at `/scratch`. Use distinct pinned PID 1 workers and the
measured Gate A-style launcher/runtime; the outer keeper must not inherit or
forward FD3. It must keep bounded diagnostics separate and observe the exact
outer wait and EOF before accepting worker output. This is the intended outer
composition, not a claim that the namespaces or linked artifact are qualified.

## Outer profile and observation (offline implementation)

`rust/crates/work-engine-manual-host/src/pi_coding_validation/gate_b_sandbox.rs`
now defines the two fixed plans as private, unselected Host mechanics. Its
inputs must be disjoint, with root-protected measured launcher, worker and
runtime files; the export stage is private keeper custody. The build plan
has only the frozen evaluator, vendor-backed toolchain and fresh bounded
`/tmp` and `/target`; the run plan uses a separate measured runtime with Git
and no build tree, the selected executable and fresh bounded `/scratch`.
Both carry the same shape of read-only candidate mount, explicit non-root
UID/GID, required isolated namespace flags, `--as-pid-1`, no-new-privileges
and close-on-exec for all non-stdio descriptors. The outer observer separates
bounded stdout from stderr and produces usable streams only after EOF on both
and an exact ordinary-zero launcher wait. Failure cleanup never becomes an
observation of namespace or case settlement.

The locked offline Host library filter `cargo_gate_a::linux` passed 10 tests
(4 new Gate B profile/observation tests, 6 existing regressions); the existing
disposable Gate A namespace test remained ignored. Evidence:
`bgs_6137a140abdf2efa774a` revision 1, collected and acknowledged. No sandbox
was launched. The remaining composition must distinguish a historical checked
export from a **current** effect grant. Verify protected inputs before entering
the Campaign owner cut; then rejoin the current export, persist the phase's
no-replace intent, and start only the selected launcher inside the cut.
Bounded waiting belongs outside the Campaign administration cut. In particular,
a stage produced by historical export readback or a retained build stream is
not permission to start any process. The run phase still requires an independent
link-integrity disposition before the executable is selected, and only settled
actual observations may feed the existing Campaign v3 reader.

## Current export effect cut (offline implementation)

Campaign now distinguishes the hosted Gate B effect from historical export
readback. The protected, unchanged direct-runc selection carries the optional
opaque `export_source.hosted_gate_b` plan. Under the direct administration
lock and originating Campaign owner gate, the effect port rejoins the exact
current attempt, Held/all-writer settlement, D7, Gate A record and canonical
export, then rechecks the private stage against the exact tree's paths, modes
and bytes. No export custody directory can double as the stage. For the
chosen build or run phase, it writes and syncs a no-replace intent binding the
attempt, export, Gate A, stage identity, plan and already-verified phase
integrity fingerprint. A partial intent or a failed launch cannot be retried
from that name. The Host composes preparation before the cut, spawn under it
and bounded observation outside it. The effect port is not a general command
runner or an endorsement of a caller-supplied digest.

Locked offline checks: Campaign admission 26 passed/1 ignored, Host sandbox
and Gate A 10 passed/1 ignored (`bgs_b5987651714c1a141986`, terminal revision 1,
collected and acknowledged). Cases covered historical-versus-current mode,
byte/mode/untracked stage drift, duplicate, partial and symlinked intent, and
existing exact child/EOF regressions. The first compilation refused a private
module access; the green retry uses the narrower Campaign checked-stage port.
No installed authority, actual export, namespace, build or run was exercised.

The private Host call is not wired to an entrypoint. It still needs the
protected plan parser and independently selected per-attempt disposition
reader. The originating direct-runc config must remain exact across these
phases, so a plan can select the independent archive owner/root ahead of time;
it cannot embed a future export, decision digest or linked executable. The
pre-build decision has to match the checked export and selected frozen
build closure before Cargo starts. Afterward, retained build output remains
unselected: the run decision has to bind that exact realized link closure and
executable under independent custody, using the same link-integrity contract
Campaign's v3 reader enforces. Only the selected run's settled observation
and independently checked case rows can be published to that reader.

## Protected plan and independent phase dispositions (offline implementation)

The Host's closed schema 1 plan now fixes separate build/run runtime trees and
workers, one launcher, producer, keeper root, evaluator tree, complete freeze
manifest and oracle bytes/case order. It pins an integrity archive by absolute
path, UID, device and inode, not by the yet-unknown decision digest. The
Campaign checks the archive's ancestry and the exact attempt directory without
following links. Its owner cannot be either the executing keeper or the
independently observed D7 Builder identity. Mounted runtimes and the evaluator
are measured before the effect; evaluator file bytes, lengths and modes must
match the pinned custody freeze. This requires a protected successor freeze of
the terminal-enabled evaluator, not reuse of the historical #6579 digest or
the isolated unapproved patch replay.

The build authorization reads `gate-b-build-integrity.json` and the exact
`gate-b-build-closure` member. The decision must explicitly clear interference
in the selected pre-build inputs and bind the exact attempt, export, Gate A,
freeze and raw plan digest. The run authorization reads
`gate-b-link-integrity.json` and `gate-b-link-closure` through the same v3
link validator the downstream reader uses, and must also match the measured
executable. The Campaign effect cut accepts only a typed readback bound to its
plan, phase and exact export, not a supplied SHA. This does not select a
keeper or make a candidate-produced executable runnable: the private keeper
still needs separate build retention and run-dispatch custody, including the
join to the exact earlier ordinary build settlement, and settled v3 result
publication.

Locked offline Campaign library tests passed (112 passed, 1 ignored;
`bg_f9tk_mx331265_156`), as did the scoped Host tests (13 passed, 1 ignored;
`bg_f9tk_mx33127p_157`). Both terminal logs were collected. New tests checked
exact pre-build decision joins, refusal of missing/linked member files, closed
split plans and canonical complete freeze inventories. The two earlier test
retries failed on fixture assumptions (group-writable temporary directory,
then an intended crossed commit equal to the fixture commit); neither failure
relaxed the protected read. No installed authority, evaluator build, namespace
launch or Gate B observation was exercised.

## Retained build and independent run join (offline implementation)

The private keeper mechanics now create an exact-attempt archive under a
plan-pinned keeper directory (device and inode). Only an ordinary collected
build, with both outer streams bounded and the exact launcher waited, can
retain the executable and separate diagnostics. The synced, no-replace
settlement record is written last. It binds the checked export and Gate A,
raw plan, Campaign build intent, independent pre-build decision and closure,
and exact executable and diagnostic digests. Partial records, substituted
bytes, linked evidence and crossed export or Gate A refuse on readback.

Run reads that settlement and the exact executable; it does not adopt an
artifact or digest from ingress. The hosted v2 independent link disposition
must name both the retained settlement and the executable. Historical v1
link evidence remains readable for its original route but cannot authorize
this run. Inside the current effect cut, Campaign also joins the original
build intent and consumes a distinct no-replace run intent. The keeper
returns terminal bytes only after the isolated run launcher has settled. It
does not infer a Gate B outcome from a build or publish a run result yet.

**Installation prerequisite:** the current Campaign `open_export_owner`
requires the protected root owner and reads a root-private configuration;
the Gate B launcher mechanics require an ordinary non-root keeper. These
entry paths cannot be wired together in one identity. Keep the Campaign
administration and private source custody unchanged; do not make them
readable or writable to the launch user. Before selecting the route, compose
a narrow, phase-bound handoff from that owner to an independently owned
unprivileged keeper, or use an explicitly accepted equivalent that preserves
the same independence and passes no Campaign/database/control descriptor to
the evaluator. The link-integrity owner must also receive the exact settled
build evidence through its own bounded custody path before it can issue a
run disposition. No such host handoff or phase was exercised here.

The final locked offline library retry passed 114 Campaign and 381 Host
tests (one and 17 ignored respectively). The log confirms the actual keeper
fixture module ran, along with independent link and prior intent checks.
Evidence: `bgs_15d8ddf44f9e59e0889c`, revision 1, collected and acknowledged.
An earlier unconstrained run hit `EAGAIN` in an unrelated diagnostic wait
fixture; that fixture passed in the final two-thread run.

## Settled Run publication and readback (offline implementation)

Only the private settled Run object can write the keeper's v3 result. It uses
Campaign's typed case comparison before writing a marker; a complete
mismatch can be read back as failure, while absent, crossed or incomplete
input cannot produce a marker. The oracle, isolated terminal stream, and
hosted execution v2 record are synced before the no-replace result marker.
The execution binds the consumed Run intent, independent hosted link v2
record, and exact earlier Build settlement and executable. The v1 reader
cannot admit this split route. The new readback reopens the same attempt's
bounded Build record and exact executable, checks the independent link
record, and calls back to the Campaign owner to join the phase intents. It
then recomputes the verdict rather than trusting a stored conclusion. At
this stage the codec alone did not establish a downstream readback.

Locked offline library tests passed: Campaign 115 passed/1 ignored and Host
381 passed/17 ignored, including the hosted publication fixture that rejects
stdout lookalikes, crossed build bytes and missing intent evidence and reads a
checked comparison mismatch as failure. Evidence: `bgs_3aefa8f3a7cae68fb9b6`,
revision 1, collected and acknowledged. The pass uses two test threads and
explicit private fixture directories after the earlier run exposed fixture
mode and unrelated concurrent Campaign root contention.

## Originating decision-package readback (offline implementation)

The originating Campaign decision-package reader now chooses the hosted
reader from its selected attempt and kernel D7 observation, never from a Gate
B result or request. An unresolved hosted D7 or Gate B has no legacy fallback.
The protected Gate B plan pins the non-root keeper UID and root device/inode,
and names the independently anchored integrity recorder. The reader reopens
both approvals and the keeper's exact retained Build and terminal Run; it
joins the producer, harness freeze, version, typed oracle and case order to
the plan. Build pre-clearance and its retained closure are checked separately
from the Run link closure. Campaign itself checks both no-replace intent
members under the exact attempt, including phase, export, Gate A, plan,
phase decision and closure, both stage identities and Run's prior Build pair.
The existing committed native-review reader remains a separate sibling input;
this path is a read, not a review dispatch or acceptance.

The final locked offline library run passed Campaign 117/1 ignored and
Host 381/17 ignored. Evidence: `bgs_15725ff646f7c358a0ef`, revision 1,
collected and acknowledged. The new tests refuse crossed phase fields even
with matching file digests, and reject a root or reused archive identity.
The first run caught a positive fixture that minted different attempt keys
for Build and Run; the retry shares the exact key. Neither test used
privileged identities or exercised an installed cross-principal composition.

### Cross-principal effect cut

Do not move Campaign or the private Git object store into keeper custody. The
exact selected export must cross into a bounded, byte-verified staging area;
the root-side verifier must not create files by following a mutable path
controlled by the keeper. The ordinary non-root keeper gets neither the root
configuration nor Campaign/credential/task descriptors. The integrity owner
needs the independently pinned build closure inputs, settlement and exact
linked bytes, but not general access to the keeper archive. The evaluator
needs none of the control or evidence-owner capabilities.

A phase request, ready acknowledgement, or previously consumed intent alone
cannot trigger a launch. A cross-principal handoff has to preserve the live
Campaign/administration effect cut across the irreversible spawn; lost
acknowledgement burns the phase, and must not permit a delayed spawn after the
cut closes. An independently rechecked artifact delivered after settlement is
acceptable for readback, not a substitute for this live cut. No transport,
host principals or grants are installed or selected by this record.
