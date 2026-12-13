# Fresh job review admission

This additive source API separates reusable installed delegation from exact
per-job admission. Historical fixed deployment acceptance remains supported.
This change does not install policy or activate a provider.

`JobReviewPolicy::open_installed()` opens only the fixed protected path
`/etc/work-engine/review-host/job-policy.json`, using existing root-owned file
and ancestry checks. Version-1 policy fixes delegated UID, repository, private
jobs parent, run/plan/slice/obligation, accepted objective boundary, required claim
contracts, Claude profile/program/guard/model/catalog, credential metadata, prompt
template, resource policy and horizon. Required `startupAuthority` fixes the exact
claims source and configuration byte hashes plus the completion consumer. Those
bytes bind source identity, claims root, production/completion grants and their
decision scopes; private descriptors cannot select substitute bootstrap authority.
Its `executionTemplate` uses the existing
exact acceptance schema. Subject/session/attempt and candidate/index/profile
digests vary per job. Current active unexpired policy is required at admission,
reopen and entry checks. Policy replacement, removal, expiry or revocation fences
subsequent checks; it does not establish cancellation of already entered work.

`JobReviewRequest` has no approval, authority path, model, program, policy choice
or output directory. `directory_name()` derives one location from complete
campaign attempt identity. The delegated owner creates that private directory
under the policy jobs parent. Its `campaign` child is the only permitted campaign
root. A new caller label cannot relocate a spent dispatch.

`policy.admit(request)` exclusively publishes `review-admission.json` and returns
Committed, Replayed or OutcomeUnknown. Pending staging is retained as custody,
not an execution/retry token. Uncertain publication reconciles only by exact
final `policy.reopen(request)` readback. Reopen reads current policy and derives
the entire admission again: presence, plausible hash or same UID grants nothing.

The returned `InstalledAcceptancePin` feeds
`TrustedConfig::qualified_initial_v4` and
`Campaign::install_qualified_initial_authority`. Consumers check exact paths and
current derivation. Installation and entry compare the complete admitted
CandidateRef with the selected campaign and dispatched request, including receipt
and physical-profile artifact hashes. Existing campaign prepare/dispatch owns one-shot
`FreshInitialEntry`; recovery cannot recreate it.
`QualifiedWriter::execute_applied_initial` revalidates admission before consuming
entry and checks its actual store root against the admitted evidence child.
This execution-owner check also applies to public composition without workflow
startup. Credential, isolation, custody, response and claims contracts retain their
existing owners. Admission permits an attempt; it does not imply provider success,
independent-review establishment, review acceptance or publication.

`TrustedStartup::load_for_job(path, pin)` composes a canonical read-only private
descriptor with the independently obtained admission and otherwise preserves
qualified startup checks. Workflow revalidation reopens the same admission.
Wire commands cannot choose this constructor or provide policy paths/pins.
Historical `TrustedStartup::load` still requires deployment-owned qualified
startup. Policy pins execution/profile/prompt; a descriptor cannot widen them.

With `test-support`, `open_fixture(path)` supplies explicit fixture authority.
Admissions carry `standing: fixture`. Qualified provider execution refuses it.
`QualifiedWriter::check_fixture_job_entry` consumes its entry through the same
exact binding comparison against an offline fixture scope, without launching a
process, reading tokens or publishing execution evidence. Same-UID fixtures do
not establish production operator/agent isolation. Existing OfflineInitialEntry
cannot become installed authority.

Production use still needs independently authorized protected policy installation,
operator/agent boundary qualification, exact fresh job inputs, actual review and
checked restart/recovery. This source/fixture deliverable establishes none of
those operational results.

The installed `reviewSelectionTemplate` fixes claim propositions, covered state,
acceptance and realization/capability requirements. The selection owner derives
fresh subject/episode/consumer claim IDs with its existing codec, then validates
the complete selection. Job requests cannot supply a weaker selection or choose
claim IDs. This avoids re-installing policy merely because a candidate changed.

Job startup and all writable owner roots are confined to exact children of the
admitted attempt directory: startup.json, workspace, campaign, episode, claims
and evidence. A private descriptor cannot redirect writes into another job.

### Controlled export policy ordering

Controlled-export admission and initial dispatch additionally require the permanent
empty root-owned mode-0644 `job-policy.lock` beside `job-policy.json`. The
protected policy directory must retain the same lock inode for the deployment's
lifetime. The deployment owner must hold an exclusive `flock` on that inode from
before the visible policy publication, replacement, inactive-policy publication
or removal through durable readback. Do not lock the replaceable JSON inode or
replace/unlink the lock file. Controlled admission and issuance fail closed if
shared acquisition fails; they hold the lock through commitment and order it
before the originating export and review job owner cuts. This requirement does
not apply to the historical review profile. Direct policy changes that bypass
the deployment owner's lock are not a supported controlled mutation route.
The controlled job admission and initial dispatch both reread the exact
frozen RP0 manifest and store while the originating export and policy cuts
are held. They then recheck the physical checkout and the retained export
before binding or issuing. A successful standalone RP0 check is not authority
for either effect.

The protected Server can select an exact read-only native startup descriptor
and reopen it against its own retained Campaign export owner. Neither the
position of a descriptor under a private job directory nor successful startup
readback issues a review permit. Ordinary service startup does not run that
review. The separate local `controlled-native-initial` entry uses only the
protected descriptor and its already admitted job, opens no listener, and
derives the operation and obligation from that descriptor. It initializes the
bound review Campaign using the existing initialization and asks the existing
workflow to execute its initial operation. Initial dispatch still commits
through the existing review ledger; an ambiguous result cannot mint a fresh
permit on retry. Reconcile the original owner operation instead.
