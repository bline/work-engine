# A11 OpenRouter Builder binding — proposed, not authorized for use

Scope: the one governed A11 Builder attempt for compact task SHA-256
`90303c97192b9827a4be3942653f3aac5fce173d3d3963728bf2d50219e92de6`.
The operator accepted the pinned offline workspace-tool package as a development
artifact; this proposal does not mount it or alter its pins.

| Field | Proposed binding |
| --- | --- |
| Host provider and wire | `openrouter`, `openai-completions` |
| Exact Pi catalog model | `~deepseek/deepseek-v4-flash-latest`, effort `high` |
| Exact model sent to OpenRouter | `~deepseek/deepseek-v4-flash-latest:floor` |
| Route and endpoint | `primary`, `https:openrouter`, `POST https://openrouter.ai/api/v1/chat/completions` |
| Existing payer | `openrouter` from the demonstrated Run-3 route; no alternate payer or provider route |
| Proposed Host inference cap | **1,000,000 µUSD ($1.00)** for this one turn; at most 12 logical requests, one physical attempt per request, no route fallback or reset |
| Descriptor reference (existing bytes) | `/home/bline/code/work-engine/records/openrouter-lane-live-20261120/run-3/private/hosted-credentials.json` |
| Descriptor SHA-256 | `6374bcf2aaf74a5064c893ff68ebd19e1a2eeeb8e0eb5b240b532478a388232f` (140 bytes) |
| Proposed protected runtime reference | `/var/lib/work-engine/direct-runc/a11-openrouter-hosted-credentials.json`, byte-identical to the reference, regular file, root:root `0600` under the protected existing base; not staged |
| Sole proposed credential consumer | The selected Work Engine direct-runc **supervisor process** on `dev-laptop`, x86_64, real and effective UID/GID `0:0` with the initial Host namespace checks at admission; not the owner of the historical file (`1000:1000`), receiver, tool, keeper, or observer |

Reuse the existing `work-engine.pi-hosted-credentials.v1` descriptor and
`HttpsTransport` access loader. The descriptor maps payer `openrouter` to the
existing `openrouter-api-key-env` source (historical serialized alias
`open-router-api-key-env`), variable name `OPENROUTER_API_KEY`; it contains no key.
The supervisor may use only the digest-bound protected reference, not the
legacy `WORK_ENGINE_HOSTED_CREDENTIALS` locator, a user-owned descriptor, or a
receiver/tool environment. Before any separately authorized run, the payer
owner must confirm that the same payer's existing source can be made available
to that exact supervisor alone. No access to the variable's value, source
provisioning, current credit/spend verification, or privilege was attempted.

## Evidence and limits

- Retained qualification `openrouter-lane-live-20261120-run3`, job SHA-256
  `0f3b47b7dd81652062f94b29d357363cf55632d6ab7d29e071f91fbf30c8c512`;
  `live-check.json` SHA-256
  `f69b35eecca8416d10dce3f34bae6beb70fa38ab310de6440447fefcd49381ae`.
  All four provider attempts completed on this route and payer, with a real
  workspace tool round trip. `deepseek/deepseek-v4-flash-0731` was the observed
  backend checkpoint then, not a claim about future floor routing. This is
  demonstrated transport and tool continuity, not a live A11 or E1a Builder
  battery qualification. The retained Host journal records the same descriptor
  digest and source kind independently of this proposal.
- Existing route-table digest
  `4edf1089b37efd275fa907e5b81764b4beec1bc1a6529727c41a68db14a1b2b9`.
  The historical public catalog bytes were rehashed offline and match the job's
  pin `ea1220ec52009a91d78b8e5ffae261ece94bafa4a03e8d75f1fd98e2b9351322`.
  The exact row produces a conservative Host per-attempt reservation of
  **344,983 µUSD** with the existing full-catalog formula. The proposed $1.00
  is one quarter of the previous $4.00 lane ceiling and permits a full
  reservation while allowing sequential work against settled charges. The
  ledger requires room for a full new reservation before each request; 12 is
  an upper bound, not a promise of 12 requests. This is a Host admission cap,
  not a claim of upstream balance, an upstream billing cap, or spend permission.

Approval would select the binding for offline composition using the existing
HTTPS implementation, not authorize spending, secret loading, protected task
release, privileged staging, or dispatch. The launch refusal remains until
fenced transport and final settlement/acceptance are composed and separately
authorized.
