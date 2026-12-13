# A11h / LIVE-01 v3 source checkpoint — 2026-12-13

**Status: local preservation, not integration or release approval.** Base: `a18fc7ff21e39741967a1a5f98a90c2c83e0558e`. The four ordinary source cuts below were verified separately by reading their committed Git blobs and executable bits. The v3 commit, not the subsequent receipt commit, is the exact normalized source used for the issued driver.

| Source cut | Git commit | Paths changed from parent | Source projection SHA-256 |
|---|---|---:|---|
| Detached exact-loop source | `d7bba42c41df00f58ced88431bbb6bc59c2d4bea` | 150 | `26e31b86f956aea643421f579184c3743c39f89a1ea1db334b513ede77092e72` |
| Frozen runtime-closure runner | `5c54361db25cc701ccb7e19eda03176a0f6e0581` | 2 | `d0e2ff50d6852b676caf8a88a2aac45c6b0b92e446ee85b3754ff48c27cf259e` |
| v2 Git seal and verifier | `44dacf0aae6506891d92d0cc3c8ced6ba41a7348` | 2 | `11368642c1c60e37649887dbb4021a27951c8d29db7896d29c3d00c83d8bbee7` |
| v3 batched Git seal and tests | `1deaee2e62398998718d44bbde1d2f34eb7578a7` | 2 | `0f2246787d1e8051206da44cd51ead8af9bc704f91232a68295b40b3b46a6016` |

Each projection covers 27,233 regular files. It is the SHA-256 of a sorted path-to-`[sha256, byte_count, executable]` JSON object, serialized with Python `json.dumps(rows, indent=2, sort_keys=True)` plus a final newline. There were no source-only empty directories. Git does not encode the engineering copies' owner, timestamps or read-only file permissions. The detached source matched the original exact-loop custody manifest `df619bcc3ab26f3eef6b7b464edce3ed01a64b37db2740b11b97574003dc55d9`. Its 150 changes were 66 modified and 84 previously untracked files. They include small public policy-comparison inputs and synthetic loopback TLS test fixtures; no operator credential, VM image or built driver was imported. The later frozen runner differs in `cargo_gate_a/linux.rs` and `cargo_gate_a/linux/tests.rs`. Four whitespace diagnostics in the original evaluator-terminal.patch are the single-space prefixes of blank unified-diff context lines; they were preserved byte-for-byte. Both v2 and v3 then change only `cargo_gate_a.rs` and `cargo_gate_a/linux/tests.rs` under `rust/crates/work-engine-manual-host/src/pi_coding_validation/`. The original host-bound engineering test paths are retained, not made portable by this checkpoint.

## Evidence for the original v3 binary

- Ordinary library-test driver, 174,460,432 bytes: `e67da737fb517661a1325637469e77f27e68cbee24929a933a513c2098ae6fc0`. Verified v2-to-v3 source patch: `ae5cd77245ec90ef20c0d565bb9472c743650933c5a780a51ebf5d627b2fe3c7`.
- Issued read-only media handoff manifest: `fab44181a62b2cb17bf6601c8d3b759023d8e315e558cbc933854259ca59c1f8`. Offline release evidence manifest: `705f8d21d4d9ed5792f5cc4c5e53835d8d3d077b8227733bd5fdd80606f1e730`.
- Operator-reported LIVE-01 guest and host returns (board 7394 and 7396) agree on visit `32fd2948`. The cold test finished in **69.25 s** under the **900 s** bound: 121 passed, 0 failed, 3 ignored, 2 filtered. All 167 host samples were complete, their UTC span contained the guest interval, and QEMU exited 0. This is the v3 ordinary run, not a corrected result for a prior timeout.

This checkpoint verifies source identity. It did not rebuild or rerun the driver, merge with the rescue branch, start a protected run or establish production readiness. Earlier guest results retain their original subjects. VM media, executables, screenshots, private logs and release scratch remain outside this source checkpoint.
