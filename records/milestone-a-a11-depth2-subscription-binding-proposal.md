# A11 Depth 2 ChatGPT Codex binding — proposed for owner approval only

This proposal selects one logical provider binding for the governed A11 Builder attempt against compact task SHA-256 `90303c97192b9827a4be3942653f3aac5fce173d3d3963728bf2d50219e92de6`. It does not authorize provisioning, credential retrieval, network activity, spending, release or launch. OpenRouter was declined; there is no alternative payer or provider.

| Field | Exact proposal |
| --- | --- |
| Provider / selected and transmitted model | `openai-codex` / `gpt-6-luna`; Pi AI 1.5.2 `openai-codex-responses`, explicit SSE, zero adapter retries |
| Route / payer | `primary`, `https:chatgpt-codex`, payer `chatgpt-subscription`; sole origin `POST https://chatgpt.com/backend-api/codex/responses` |
| Route-table SHA-256 | `c628c2d698a73a887a9c557a13d2eb5d1fd8f5df2a5f99d5b6632fcf9e07a69b` (one route, one physical attempt per logical request; no fallback) |
| Local admission boundary | One turn, no reset, at most 12 logical requests and one attempt each, capped at 700,000 µUSD of Host catalog proxy reservation and settlement. The Host requires a full 164,001 µUSD reservation before a new attempt; a missing or uncertain settlement does not free it. The request cap is an upper bound, not guaranteed capacity. |
| External quota boundary | Only the operator's ChatGPT Codex subscription quota. No API-key payer, API-credit fallback, or purchases. Remaining quota, account availability and current model entitlement were not queried. The Host proxy is not measured subscription quota or an upstream billing ceiling. |
| Nonsecret descriptor | Proposed protected reference `/var/lib/work-engine/direct-runc/a11-chatgpt-codex-owner/hosted-credentials.json`, SHA-256 `8fc791447cdf6dba36133374a6f6c41821a328fecf7598228b3ff90d5c2788d3`, 186 bytes, no trailing LF; not staged |
| Credential source and sole consumer | Source kind `chatgpt-pi-auth`, proposed owner-provisioned `/var/lib/work-engine/direct-runc/a11-chatgpt-codex-owner/auth.json`; the selected direct-runc Host supervisor on `dev-laptop` (initial Host namespace, real/effective UID and GID `0:0`) is the only authorized inference consumer. Proposed descriptor and source are regular `root:root` `0600` files under a protected `root:root` `0700` directory. Neither Pi, the workspace tools, keeper nor observer gets access. |

Exact nonsecret descriptor bytes (without newline):

```json
{"payers":{"chatgpt-subscription":{"kind":"chatgpt-pi-auth","path":"/var/lib/work-engine/direct-runc/a11-chatgpt-codex-owner/auth.json"}},"schema":"work-engine.pi-hosted-credentials.v1"}
```

The [historical hosted coding run](dev-vertical-hosted-qualification-20261117/README.md#live-qualification-phase-6) demonstrated this model, payer and OAuth source kind with four settled requests on subscription, not the proposed protected source or availability now. Its API-key fallback is explicitly omitted. The proposed Host cap uses the historical local-live proxy ceiling. The retained public Pi 1.5.2 Codex catalog SHA-256 is `dd30453068f310317abf35d9adc6d841339a1351f0c6925a6aff45d975e0257c`; the model row reserves 272,000 input tokens at up to 0.25 µUSD/token and 128,000 output at up to 0.75 µUSD/token, rounded upward by one µUSD.

The payer owner must confirm the ability to supply valid access for that same subscription to the protected Host attachment without inheriting the historical user-owned auth-store path or legacy environment locator. Inference must fail closed on missing or near-expiry access; no refresh or renewal in the inference path. Renewal and protected installation require separate authority. The final launch input must independently pin a bounded trusted address/TLS selection for the stated origin (TLS name `chatgpt.com`, port 443), with no ambient attempt-time DNS, redirects or alternative origin. No addresses were resolved or selected for live use here. Approval of this record would select the logical route, payer, limits and descriptor for offline composition, not provision or authorize the live instance.
