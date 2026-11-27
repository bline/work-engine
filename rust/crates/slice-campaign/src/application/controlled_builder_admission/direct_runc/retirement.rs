//! Joins the fixed protected observer's archive to the durable execution
//! chain. This authenticates the joins, not the Host's kernel measurements.
use super::{ControlledAttemptKey, RETIREMENT, Result, Retirement, Stage, Step, conflict};
use crate::codec::raw_sha256;
use serde_json::{Value, json};

fn decode(raw: &[u8]) -> Result<Value> {
    serde_json::from_slice(raw).map_err(|e| conflict(e.to_string()))
}

pub(super) fn check(
    key: &ControlledAttemptKey,
    release: &str,
    history: &[Step],
    unmounted_root: &Value,
    mut read: impl FnMut(&str) -> Result<Vec<u8>>,
) -> Result<String> {
    let raw = read(RETIREMENT)?;
    let proof: Retirement = serde_json::from_slice(&raw).map_err(|e| conflict(e.to_string()))?;
    let wrong = || {
        conflict(
            "direct retirement evidence crosses the durable marked attempt, receiver or cleanup",
        )
    };
    let [_, _, created, _, running, held] = history else {
        return Err(wrong());
    };
    if proof.schema != 1
        || &proof.attempt != key
        || proof.release_step_sha256 != release
        || created.stage != Stage::Created
        || running.stage != Stage::Running
        || held.stage != Stage::Held
        || held.sha256 != release
        || held.previous_sha256 != running.sha256
        || !unmounted_root.is_object()
    {
        return Err(wrong());
    }
    let mut pinned = |name, sha: &str| {
        let raw = read(name)?;
        if raw_sha256(&raw) != sha {
            return Err(wrong());
        }
        Ok(raw)
    };
    let created_join = decode(&pinned("created-join.json", &created.witness_sha256)?)?;
    let first = decode(&pinned(
        "applied-created.json",
        created_join["appliedSha256"].as_str().ok_or_else(wrong)?,
    )?)?;
    let ready = decode(&pinned("applied-ready.json", &running.witness_sha256)?)?;
    let plan = decode(&pinned("release-intent.json", &held.witness_sha256)?)?;
    let receipt = decode(&pinned("receiver.json", &proof.receiver_sha256)?)?;
    let exit = decode(&pinned("exit.json", &proof.exit_sha256)?)?;
    let frontier = decode(&pinned("containment.json", &proof.containment_sha256)?)?;
    let cleanup = decode(&pinned("cleanup.json", &proof.cleanup_sha256)?)?;
    let reap = decode(&pinned(
        "reap.json",
        frontier["reapSha256"].as_str().ok_or_else(wrong)?,
    )?)?;
    let frame_sha = plan["frameSha256"].as_str().ok_or_else(wrong)?;
    let frame_bytes = pinned("receiver-frame.ndjson", frame_sha)?;
    let frame = decode(&frame_bytes)?;
    let receiver = &receipt["proof"];
    let stdout = pinned(
        "receiver-stdout.ndjson",
        receiver["outputSha256"].as_str().ok_or_else(wrong)?,
    )?;
    let branch = decode(&pinned(
        "receiver-branch.json",
        receiver["branchSha256"].as_str().ok_or_else(wrong)?,
    )?)?;
    let final_doc = decode(&pinned(
        "receiver-final.json",
        receiver["finalSha256"].as_str().ok_or_else(wrong)?,
    )?)?;
    let held_line = stdout
        .split_inclusive(|b| *b == b'\n')
        .next()
        .ok_or_else(wrong)?;
    let mark = decode(&read("release-mark.json")?)?;
    let written = decode(&read("release-written.json")?)?;
    let waiter = decode(&read("wait-owner.json")?)?;
    let attempt = json!(key);
    let (init, observer, supervisor) = (&exit["init"], &ready["observer"], &exit["supervisor"]);
    let selected_generation = |v: &Value| {
        v["runtime_id"] == key.attempt_id
            && v["boot_id"].as_str().is_some_and(|s| !s.is_empty())
            && v["pid"].as_u64().is_some_and(|n| n > 1)
            && v["start_ticks"].as_u64().is_some_and(|n| n > 0)
    };
    let bound_input = &ready["applied"]["stdio"]["input"];
    let bound_leaf = &ready["applied"]["containment"]["leaf"];
    let sid = ready["sessionId"].as_str().ok_or_else(wrong)?;
    if sid.is_empty() || [init, observer, supervisor].iter().any(|v| !selected_generation(v))
        || init["boot_id"] != observer["boot_id"] || init["boot_id"] != supervisor["boot_id"]
        || init["pid"] == observer["pid"] || init["pid"] == supervisor["pid"] || observer["pid"] == supervisor["pid"]
        || [&first, &ready, &receipt, &frontier, &cleanup].iter().any(|v| v["attempt"] != attempt || &v["observer"] != observer)
        || [&exit, &waiter].iter().any(|v| v["attempt"] != attempt || &v["supervisor"] != supervisor)
        || waiter["schema"] != "work-engine.direct-runc.wait-owner.v1"
        || [&created_join, &receipt, &frontier].iter().any(|v| &v["init"] != init)
        || [&first, &ready].iter().any(|v| &v["applied"]["init"] != init)
        || first["applied"]["running"] != false || ready["applied"]["running"] != true
        || !bound_input.is_object() || &first["applied"]["stdio"]["input"] != bound_input
        || !bound_leaf.is_object() || &first["applied"]["containment"]["leaf"] != bound_leaf || &frontier["end"]["leaf"] != bound_leaf
        || created_join["createStepSha256"] != history[1].sha256
        || plan["attemptId"] != key.attempt_id || plan["readySha256"] != running.witness_sha256 || &plan["directStdin"] != bound_input
        || mark["attemptId"] != key.attempt_id || mark["stepSha256"] != release || mark["intentSha256"] != held.witness_sha256
        || mark["readySha256"] != running.witness_sha256 || mark["frameSha256"] != frame_sha
        || written["stepSha256"] != release || written["frameSha256"] != frame_sha || written["bytes"] != frame_bytes.len()
        || receipt["releaseStepSha256"] != release || receiver["frameSha256"] != frame_sha || receiver["sessionId"] != sid
        || ready["stdoutHeldSha256"] != raw_sha256(held_line) || !held_line.ends_with(b"\n")
        || frame["sessionId"] != sid || frame["invocationId"] != key.operation_id
        || frame["prompt"].as_str().is_none_or(|t| raw_sha256(t.as_bytes()) != key.task_sha256)
        || branch["sessionId"] != sid || branch["invocationId"] != key.operation_id || final_doc["sessionId"] != sid
        || !branch["branch"].is_array() || final_doc["entries"] != branch["branch"]
        || exit["schema"] != "work-engine.direct-runc.init-exit.v1" || exit["si_code"] != 1 // Linux CLD_EXITED
        || exit["si_status"] != 0 || exit["cause"] != json!({"kind":"exited", "code":0})
        || frontier["exitSha256"] != proof.exit_sha256 || reap["schema"] != "work-engine.direct-runc.init-reap.v1"
        || reap["exact_exit_sha256"] != proof.exit_sha256 || frontier["end"]["procs"] != ""
        || !frontier["end"]["events"].as_str().is_some_and(|s| s.lines().filter(|l| l.starts_with("populated ")).eq(["populated 0"]))
        || ["cliEmpty", "pipesEof", "stderrEmpty"].iter().any(|k| frontier[*k] != true)
        || ["workloadAbsent", "cliAbsent", "inputClosed", "outputRevoked", "loopInactive", "retainedSourceAndEvidence"].iter().any(|k| cleanup[*k] != true)
        || cleanup["remainingRuntimeWork"] != false || &cleanup["rootUnmounted"] != unmounted_root
    {
        return Err(wrong());
    }
    Ok(raw_sha256(&raw))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::controlled_builder_admission::tests::direct_runc_fixture_key;
    use std::collections::BTreeMap;

    #[test]
    fn retirement_requires_the_complete_same_mark_observer_and_cleanup_archive() {
        let mut key = direct_runc_fixture_key();
        key.task_sha256 = raw_sha256(b"fixed test task");
        let generation = |pid: u32| json!({"runtime_id":key.attempt_id,"boot_id":"fixture-boot","pid":pid,"start_ticks":pid * 10});
        let (init, supervisor, observer) = (generation(9), generation(8), generation(10));
        let sid = "one-session";
        let input = json!({"device":2,"inode":3});
        let leaf = json!({"device":4,"inode":5,"mount_id":6});
        let unmounted = json!({"device":7,"inode":8,"mount_id":9});
        let mut archive = BTreeMap::new();
        let (steps, release) = {
            let mut put = |name: &'static str, val: Value| {
                let bytes = serde_json::to_vec(&val).unwrap();
                let sha = raw_sha256(&bytes);
                assert!(archive.insert(name, bytes).is_none());
                sha
            };
            let h = raw_sha256(b"fixture key");
            let mut steps: Vec<Step> = Vec::new();
            let mut record = |stage, witness: &str| {
                let previous = steps.last().map_or(h.as_str(), |step| step.sha256.as_str());
                let step = Step::new(&h, stage, previous, witness).unwrap();
                let sha = step.sha256.clone();
                steps.push(step);
                sha
            };
            let stdout =
                b"{\"type\":\"ready\"}\n{\"type\":\"coding_history\"}\n{\"type\":\"complete\"}\n";
            let output = raw_sha256(stdout);
            let stdout_held = raw_sha256(stdout.split_inclusive(|b| *b == b'\n').next().unwrap());
            record(Stage::Spent, &key.host_selection_sha256);
            let made = record(Stage::CreateMarked, &raw_sha256(b"policy"));
            let applied = |running| json!({"init":init,"running":running,"stdio":{"input":input},"containment":{"leaf":leaf}});
            let first = put(
                "applied-created.json",
                json!({"attempt":key,"observer":observer,"applied":applied(false)}),
            );
            let joined = put(
                "created-join.json",
                json!({"createStepSha256":made,"appliedSha256":first,"init":init}),
            );
            record(Stage::Created, &joined);
            record(Stage::StartMarked, &joined);
            let ready = put(
                "applied-ready.json",
                json!({"attempt":key,"observer":observer,"applied":applied(true),"sessionId":sid,"stdoutHeldSha256":stdout_held}),
            );
            record(Stage::Running, &ready);
            let frame =
                json!({"sessionId":sid,"invocationId":key.operation_id,"prompt":"fixed test task"});
            let frame_len = serde_json::to_vec(&frame).unwrap().len();
            let frame = put("receiver-frame.ndjson", frame);
            let intent = put(
                "release-intent.json",
                json!({"attemptId":key.attempt_id,"readySha256":ready,"frameSha256":frame,"directStdin":input}),
            );
            let release = record(Stage::Held, &intent);
            put(
                "release-mark.json",
                json!({"attemptId":key.attempt_id,"stepSha256":release,"intentSha256":intent,"readySha256":ready,"frameSha256":frame}),
            );
            put(
                "release-written.json",
                json!({"stepSha256":release,"frameSha256":frame,"bytes":frame_len}),
            );
            let branch = put(
                "receiver-branch.json",
                json!({"sessionId":sid,"invocationId":key.operation_id,"branch":[1]}),
            );
            let final_doc = put(
                "receiver-final.json",
                json!({"sessionId":sid,"entries":[1]}),
            );
            let receiver = put(
                "receiver.json",
                json!({"attempt":key,"observer":observer,"init":init,"releaseStepSha256":release,
                "proof":{"sessionId":sid,"frameSha256":frame,"outputSha256":output,"branchSha256":branch,"finalSha256":final_doc}}),
            );
            put(
                "wait-owner.json",
                json!({"schema":"work-engine.direct-runc.wait-owner.v1","attempt":key,"supervisor":supervisor}),
            );
            let exit = put(
                "exit.json",
                json!({"schema":"work-engine.direct-runc.init-exit.v1","attempt":key,"supervisor":supervisor,
                "init":init,"si_code":1,"si_status":0,"cause":{"kind":"exited","code":0}}),
            );
            let reap = put(
                "reap.json",
                json!({"schema":"work-engine.direct-runc.init-reap.v1","exact_exit_sha256":exit}),
            );
            let containment = put(
                "containment.json",
                json!({"attempt":key,"observer":observer,"init":init,
                "end":{"leaf":leaf,"events":"populated 0\nfrozen 0\n","procs":""},"exitSha256":exit,"reapSha256":reap,
                "cliEmpty":true,"pipesEof":true,"stderrEmpty":true}),
            );
            let cleanup = put(
                "cleanup.json",
                json!({"attempt":key,"observer":observer,"remainingRuntimeWork":false,"workloadAbsent":true,
                "cliAbsent":true,"inputClosed":true,"outputRevoked":true,"loopInactive":true,"retainedSourceAndEvidence":true,"rootUnmounted":unmounted}),
            );
            put(
                RETIREMENT,
                json!(Retirement {
                    schema: 1,
                    attempt: key.clone(),
                    release_step_sha256: release.clone(),
                    receiver_sha256: receiver,
                    exit_sha256: exit,
                    containment_sha256: containment,
                    cleanup_sha256: cleanup
                }),
            );
            archive.insert("receiver-stdout.ndjson", stdout.to_vec());
            (steps, release)
        };
        let read = |name: &str| {
            archive
                .get(name)
                .cloned()
                .ok_or_else(|| conflict("missing fixture input"))
        };
        assert_eq!(
            check(&key, &release, &steps, &unmounted, read).unwrap(),
            raw_sha256(&archive[RETIREMENT])
        );
        assert!(
            check(
                &key,
                &raw_sha256(b"other release"),
                &steps,
                &unmounted,
                read
            )
            .is_err()
        );
        assert!(check(&key, &release, &steps, &leaf, read).is_err());
        for crossed in archive.keys() {
            assert!(
                check(&key, &release, &steps, &unmounted, |name| {
                    if name == *crossed {
                        Ok(b"{}".to_vec())
                    } else {
                        read(name)
                    }
                })
                .is_err(),
                "{crossed}"
            );
        }
    }
}
