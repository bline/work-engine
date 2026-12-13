//! Protected Host accounting plus independent joining to the observed turn.
//! A reservation surviving a crash is possibly dispatched until reconciled.
use crate::direct_runc::{
    archive::{get, save_json},
    invalid,
    resources::fd_path,
};
use crate::pi_docker::coding::{
    hosted::{OneInitAccounting, OneInitRequestUsage, OneInitReservation},
    provider::AttemptDisposition, turn_correlation,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io,
};

const PREFIX: &str = "hosted-reservation-";
const ACCOUNT: &str = "hosted-accounting.json";
const SCHEMA: &str = "work-engine.direct-runc.hosted-accounting.v2";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Attributed {
    schema: String,
    release_sha256: String,
    frame_sha256: String,
    frame_bytes: usize,
    ledger: OneInitAccounting,
}

fn hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn leaf(request: u64, attempt: u64) -> String {
    format!("{PREFIX}{request}-{attempt}.json")
}

pub(in crate::direct_runc) fn checkpoint(dir: &File, r: &OneInitReservation) -> io::Result<()> {
    if !hash(&r.attempt_id)
        || !hash(&r.operation_id)
        || !hash(&r.routes_sha256)
        || r.session_id.is_empty()
        || r.session_id.len() > 128
        || !(1..=u64::from(super::MAX_PROVIDER_REQUESTS)).contains(&r.request)
        || r.attempt != 1
    {
        return Err(invalid("invalid one-init reservation witness"));
    }
    save_json(dir, &leaf(r.request, r.attempt), r)?;
    Ok(())
}

pub(super) fn record(
    dir: &File,
    ledger: OneInitAccounting,
    release: &str,
    frame: &str,
    bytes: usize,
) -> io::Result<()> {
    if !hash(release) || !hash(frame) || !(1..=4096).contains(&bytes) {
        return Err(invalid("invalid release in one-init accounting"));
    }
    save_json(
        dir,
        ACCOUNT,
        &Attributed {
            schema: SCHEMA.into(),
            release_sha256: release.into(),
            frame_sha256: frame.into(),
            frame_bytes: bytes,
            ledger,
        },
    )?;
    Ok(())
}

/// Match independently captured receiver/FD0 and observed workspace seal to
/// the *actor-attributed* financial ledger, not an independent billing claim.
/// A supplemental/missing/changed crash witness cannot be cleared by this cut.
pub(in crate::direct_runc) fn verify(
    dir: &File,
    subject: (&str, &str),
    release: &str,
    proof: &Value,
    seal: &Value,
    check: impl Fn() -> io::Result<()>,
) -> io::Result<String> {
    verify_with(dir, subject, release, proof, seal, check, |leaf| {
        get(dir, leaf)
    })
}

fn verify_with(
    dir: &File,
    (attempt_id, operation_id): (&str, &str),
    release: &str,
    proof: &Value,
    seal: &Value,
    check: impl Fn() -> io::Result<()>,
    read: impl Fn(&str) -> io::Result<Vec<u8>>,
) -> io::Result<String> {
    let crossed =
        || invalid("hosted accounting crossed the observed turn, seal or reservation set");
    check()?;
    let raw = read(ACCOUNT)?;
    let doc: Attributed = serde_json::from_slice(&raw)?;
    let sha = crate::digest(&raw);
    let a = doc.ledger;
    let correlation = turn_correlation(attempt_id, operation_id, &a.session_id)?;
    if doc.schema != SCHEMA
        || doc.release_sha256 != release
        || proof["frameSha256"] != doc.frame_sha256
        || proof["frameBytes"] != doc.frame_bytes
        || a.attempt_id != attempt_id
        || a.operation_id != operation_id
        || proof["invocationId"] != a.operation_id
        || proof["sessionId"] != a.session_id
        || proof["providerRequests"] != a.request_count
        || a.turn_correlation != correlation || proof["turnCorrelation"] != correlation
        || !(1..=u64::from(super::MAX_PROVIDER_REQUESTS)).contains(&a.request_count)
        || a.charges.len() as u64 != a.request_count
        || !hash(&a.routes_sha256)
        || !hash(&a.manifest_sha256)
        || !hash(&a.settlements_sha256)
        || seal["manifestSha256"] != a.manifest_sha256
        || seal["settlementsSha256"] != a.settlements_sha256
    {
        return Err(crossed());
    }
    let observed: Vec<OneInitRequestUsage> = serde_json::from_value(proof["requestUsage"].clone())?;
    if observed.len() != a.charges.len() {
        return Err(crossed());
    }
    let mut expected = BTreeSet::new();
    let mut charged = 0u64;
    for (index, (c, seen)) in a.charges.into_iter().zip(observed).enumerate() {
        check()?;
        if c.request != index as u64 + 1
            || c.attempt != 1 || c.disposition != AttemptDisposition::Completed
            || c.settled_microusd > c.reserved_microusd
            || !c.usage.valid() || c.usage != seen.usage
            || (c.request, c.attempt) != (seen.request, seen.attempt)
        {
            return Err(crossed());
        }
        charged = charged
            .checked_add(c.settled_microusd)
            .ok_or_else(crossed)?;
        let name = leaf(c.request, c.attempt);
        let seen: OneInitReservation = serde_json::from_slice(&read(&name)?)?;
        if seen
            != (OneInitReservation {
                attempt_id: a.attempt_id.clone(),
                operation_id: a.operation_id.clone(),
                session_id: a.session_id.clone(),
                request: c.request,
                attempt: c.attempt,
                routes_sha256: a.routes_sha256.clone(),
                reserved_microusd: c.reserved_microusd,
            })
            || !expected.insert(name)
        {
            return Err(crossed());
        }
    }
    if charged != a.charged_microusd || charged > a.budget_microusd {
        return Err(crossed());
    }
    for (i, entry) in fs::read_dir(fd_path(dir))?.enumerate() {
        check()?;
        if i >= 8192 {
            return Err(crossed());
        }
        let name = entry?.file_name();
        let name = name.to_str().ok_or_else(crossed)?;
        if name.starts_with(&format!(".{PREFIX}"))
            || (name.starts_with(PREFIX) && !expected.remove(name))
        {
            return Err(crossed());
        }
    }
    if !expected.is_empty() {
        return Err(crossed());
    }
    check()?;
    Ok(sha)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pi_docker::coding::hosted::{CodexUsage, OneInitCharge};
    use serde_json::json;

    #[test]
    fn redacted_terminal_join_needs_one_to_one_crash_witnesses_and_observed_turn() {
        let temp = tempfile::tempdir().unwrap();
        fs::set_permissions(
            temp.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let dir = File::open(temp.path()).unwrap();
        let ids = ("a".repeat(64), "b".repeat(64));
        let release = "c".repeat(64);
        let frame = "d".repeat(64);
        let routes = "e".repeat(64);
        let seal = json!({"manifestSha256":"f".repeat(64),"settlementsSha256":"0".repeat(64)});
        let correlation = turn_correlation(&ids.0, &ids.1, "sid").unwrap();
        let usage = CodexUsage { input: 60, cache_read: 30, cache_write: 10, output: 20, total_tokens: 120 };
        let proof = json!({"frameSha256":frame,"frameBytes":50,"sessionId":"sid",
            "providerRequests":1,"invocationId":ids.1,"turnCorrelation":correlation,
            "requestUsage":[{"request":1,"attempt":1,"usage":usage}]});
        let witness = |request, attempt, reserve| OneInitReservation {
            attempt_id: ids.0.clone(),
            operation_id: ids.1.clone(),
            session_id: "sid".into(),
            request,
            attempt,
            routes_sha256: routes.clone(),
            reserved_microusd: reserve,
        };
        let read_fixture = |leaf: &str| fs::read(fd_path(&dir).join(leaf));
        let join = |proof: &Value, seal: &Value| {
            verify_with(
                &dir,
                (&ids.0, &ids.1),
                &release,
                proof,
                seal,
                || Ok(()),
                read_fixture,
            )
        };
        checkpoint(&dir, &witness(1, 1, 50)).unwrap();
        assert!(join(&proof, &seal).is_err()); // durable witness without retirement
        record(
            &dir,
            OneInitAccounting {
                attempt_id: ids.0.clone(),
                operation_id: ids.1.clone(),
                session_id: "sid".into(),
                turn_correlation: correlation,
                request_count: 1,
                routes_sha256: routes.clone(),
                charges: vec![OneInitCharge {
                    request: 1, attempt: 1, reserved_microusd: 50,
                    disposition: AttemptDisposition::Completed, settled_microusd: 10, usage,
                }],
                charged_microusd: 10,
                budget_microusd: 100,
                manifest_sha256: "f".repeat(64),
                settlements_sha256: "0".repeat(64),
            },
            &release,
            &frame,
            50,
        )
        .unwrap();
        join(&proof, &seal).unwrap();
        assert!(checkpoint(&dir, &witness(1, 2, 50)).is_err());
        let mut changed = proof.clone();
        // Only cache attribution changes: same gross and total tokens, same
        // stop, request count and total Host charge. Retirement must refuse.
        changed["requestUsage"][0]["usage"]["input"] = json!(59);
        changed["requestUsage"][0]["usage"]["cacheRead"] = json!(31);
        assert!(join(&changed, &seal).is_err());
        let mut changed = proof.clone();
        changed["requestUsage"][0]["attempt"] = json!(2);
        assert!(join(&changed, &seal).is_err());
        for (field, replacement) in [
            ("providerRequests", json!(2)),
            ("frameBytes", json!(51)),
            ("sessionId", json!("other")),
            ("turnCorrelation", json!("e".repeat(64))),
        ] {
            let mut changed = proof.clone();
            changed[field] = replacement;
            assert!(join(&changed, &seal).is_err());
        }
        let mut changed = seal.clone();
        changed["manifestSha256"] = json!("1".repeat(64));
        assert!(join(&proof, &changed).is_err());
        checkpoint(&dir, &witness(2, 1, 50)).unwrap(); // unmatched possibly-dispatched effect
        assert!(join(&proof, &seal).is_err());
        assert!(checkpoint(&dir, &witness(1, 1, 51)).is_err()); // no overwrite or reentry
        let original: OneInitReservation =
            serde_json::from_slice(&read_fixture(&leaf(1, 1)).unwrap()).unwrap();
        assert_eq!(original.reserved_microusd, 50);
    }
}
