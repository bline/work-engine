//! Joins the fixed protected observer's archive to the durable execution
//! chain. This authenticates the joins, not the Host's kernel measurements.
use super::{
    ControlledAttemptKey, ONE_INIT_RETIREMENT_SCHEMA, RETIREMENT, Result, Retirement, Stage, Step,
    conflict,
};
use crate::codec::raw_sha256;
use serde_json::{Value, json};

pub(super) mod hosted;

fn crossed() -> crate::CampaignError {
    conflict("direct retirement evidence crosses the durable marked attempt, receiver or cleanup")
}

/// Reconstruct the hosted all-writer settlement from the same fixed redacted
/// archive selected at retirement. A Retired row alone, including one from
/// the inert route, conveys no source identity to Gate A.
pub(super) fn check_export_settlement(
    key: &ControlledAttemptKey,
    selection: &hosted::HostedSelection,
    key_digest: &str,
    steps: &[Step],
    read: impl FnMut(&str) -> Result<Vec<u8>>,
) -> Result<hosted::CheckedRetirement> {
    let Some((retired, prefix)) = steps.split_last() else {
        return Err(crossed());
    };
    let Some(held) = prefix.last() else {
        return Err(crossed());
    };
    if retired.stage != Stage::Retired || held.stage != Stage::Held {
        return Err(crossed());
    }
    let checked = hosted::check(key, &held.sha256, prefix, selection, read)?;
    let expected = Step::new(key_digest, Stage::Retired, &held.sha256, &checked.digest)?;
    if retired.previous_sha256 != expected.previous_sha256
        || retired.witness_sha256 != expected.witness_sha256
        || retired.sha256 != expected.sha256
    {
        return Err(crossed());
    }
    Ok(checked)
}

fn decode(raw: &[u8]) -> Result<Value> {
    serde_json::from_slice(raw).map_err(|e| conflict(e.to_string()))
}

// Read back the observer's exact raw measure alongside the applied summary.
// These checks authenticate the evidence join; they do not promote an inert
// receiver's kernel cut to D7 evidence for a real Builder.
fn check_raw_cut(phase: &str, applied: &Value, raw: &[u8]) -> Result<Value> {
    let observed = decode(raw)?;
    if applied["rawObservation"]["length"] != raw.len()
        || applied["rawObservation"]["sha256"] != raw_sha256(raw)
        || observed["schema"] != 2
        || observed["phase"] != phase
        || observed["observer"] != applied["observer"]
        || observed["init"] != applied["applied"]["init"]
        || observed["generationStable"] != true
        || observed["captureOverflow"] != false
        || observed.get("refusal") != Some(&Value::Null)
    {
        return Err(conflict(
            "direct applied state lacks its exact raw observation",
        ));
    }
    Ok(observed)
}

fn is_sha(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn pinned(
    read: &mut impl FnMut(&str) -> Result<Vec<u8>>,
    name: &str,
    sha: &str,
) -> Result<Vec<u8>> {
    let raw = read(name)?;
    if raw_sha256(&raw) != sha {
        return Err(crossed());
    }
    Ok(raw)
}

pub(super) fn check(
    key: &ControlledAttemptKey,
    release: &str,
    history: &[Step],
    unmounted_root: &Value,
    expected_schema: u32,
    mut read: impl FnMut(&str) -> Result<Vec<u8>>,
) -> Result<String> {
    let raw = read(RETIREMENT)?;
    let proof: Retirement = serde_json::from_slice(&raw).map_err(|e| conflict(e.to_string()))?;
    if proof.schema != expected_schema || !matches!(expected_schema, 1 | ONE_INIT_RETIREMENT_SCHEMA)
    {
        return Err(crossed());
    }
    let Common { ready, receipt, .. } = check_common(
        key,
        release,
        history,
        unmounted_root,
        (&proof).into(),
        &mut read,
    )?;
    let receiver = &receipt["proof"];
    let digest = |name: &str| receiver[name].as_str().ok_or_else(crossed);
    let stdout = pinned(&mut read, "receiver-stdout.ndjson", digest("outputSha256")?)?;
    let branch = decode(&pinned(
        &mut read,
        "receiver-branch.json",
        digest("branchSha256")?,
    )?)?;
    let final_doc = decode(&pinned(
        &mut read,
        "receiver-final.json",
        digest("finalSha256")?,
    )?)?;
    let held_line = stdout
        .split_inclusive(|b| *b == b'\n')
        .next()
        .ok_or_else(crossed)?;
    let sid = &ready["sessionId"];
    if ready["stdoutHeldSha256"] != raw_sha256(held_line)
        || !held_line.ends_with(b"\n")
        || &branch["sessionId"] != sid
        || branch["invocationId"] != key.operation_id
        || &final_doc["sessionId"] != sid
        || !branch["branch"].is_array()
        || final_doc["entries"] != branch["branch"]
    {
        return Err(crossed());
    }
    Ok(raw_sha256(&raw))
}

struct Common {
    first: Value,
    ready: Value,
    receipt: Value,
    supervisor: Value,
    raw_cuts: Option<(Value, Value)>,
}

struct CommonProof<'a> {
    one_init: bool,
    attempt: &'a ControlledAttemptKey,
    release: &'a str,
    receiver: &'a str,
    exit: &'a str,
    containment: &'a str,
    cleanup: &'a str,
}

impl<'a> From<&'a Retirement> for CommonProof<'a> {
    fn from(proof: &'a Retirement) -> Self {
        Self {
            one_init: proof.schema == ONE_INIT_RETIREMENT_SCHEMA,
            attempt: &proof.attempt,
            release: &proof.release_step_sha256,
            receiver: &proof.receiver_sha256,
            exit: &proof.exit_sha256,
            containment: &proof.containment_sha256,
            cleanup: &proof.cleanup_sha256,
        }
    }
}

fn check_common(
    key: &ControlledAttemptKey,
    release: &str,
    history: &[Step],
    unmounted_root: &Value,
    proof: CommonProof<'_>,
    mut read: impl FnMut(&str) -> Result<Vec<u8>>,
) -> Result<Common> {
    let wrong = crossed;
    let [spent, create, created, _, running, held] = history else {
        return Err(wrong());
    };
    if proof.attempt != key
        || proof.release != release
        || spent.witness_sha256 != key.host_selection_sha256
        || history.iter().map(|step| step.stage).ne([
            Stage::Spent,
            Stage::CreateMarked,
            Stage::Created,
            Stage::StartMarked,
            Stage::Running,
            Stage::Held,
        ])
        || history
            .windows(2)
            .any(|pair| pair[1].previous_sha256 != pair[0].sha256)
        || held.sha256 != release
        || !unmounted_root.is_object()
    {
        return Err(wrong());
    }
    let mut pinned = |name, sha: &str| pinned(&mut read, name, sha);
    let created_join = decode(&pinned("created-join.json", &created.witness_sha256)?)?;
    let first = decode(&pinned(
        "applied-created.json",
        created_join["appliedSha256"].as_str().ok_or_else(wrong)?,
    )?)?;
    let ready = decode(&pinned("applied-ready.json", &running.witness_sha256)?)?;
    let plan = decode(&pinned("release-intent.json", &held.witness_sha256)?)?;
    let receipt = decode(&pinned("receiver.json", proof.receiver)?)?;
    let exit = decode(&pinned("exit.json", proof.exit)?)?;
    let frontier = decode(&pinned("containment.json", proof.containment)?)?;
    let cleanup = decode(&pinned("cleanup.json", proof.cleanup)?)?;
    let reap = decode(&pinned(
        "reap.json",
        frontier["reapSha256"].as_str().ok_or_else(wrong)?,
    )?)?;
    let receiver = &receipt["proof"];
    let one_init = proof.one_init;
    let (frame_sha, frame_len) = if one_init {
        let sha = receiver["frameSha256"].as_str().ok_or_else(wrong)?;
        let len = receiver["frameBytes"].as_u64().ok_or_else(wrong)?;
        if !is_sha(sha)
            || !(1..=4096).contains(&len)
            || plan["taskSha256"] != key.task_sha256
            || plan["taskByteBound"] != key.task_byte_bound
            || plan["frameSha256"] != Value::Null
            || !plan["deadlineMs"]
                .as_u64()
                .is_some_and(|n| (1..(1 << 53)).contains(&n))
            || receiver["taskSha256"] != key.task_sha256
            || receiver["invocationId"] != key.operation_id
            || receiver["deadlineMs"] != plan["deadlineMs"]
        {
            return Err(wrong());
        }
        (sha, len)
    } else {
        // Historical fixed-inert archive format. Never pass it for the
        // explicit one-init certificate or read a raw frame in that variant.
        let sha = plan["frameSha256"].as_str().ok_or_else(wrong)?;
        let bytes = pinned("receiver-frame.ndjson", sha)?;
        let frame = decode(&bytes)?;
        if frame["sessionId"] != ready["sessionId"]
            || frame["invocationId"] != key.operation_id
            || frame["prompt"]
                .as_str()
                .is_none_or(|t| raw_sha256(t.as_bytes()) != key.task_sha256)
        {
            return Err(wrong());
        }
        (sha, bytes.len() as u64)
    };
    let mark = decode(&read("release-mark.json")?)?;
    let written = decode(&read("release-written.json")?)?;
    let waiter = decode(&read("wait-owner.json")?)?;
    let raw_cuts = if one_init {
        Some((
            check_raw_cut("held", &first, &read("observed-held.json")?)?,
            check_raw_cut("running", &ready, &read("observed-running.json")?)?,
        ))
    } else {
        None
    };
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
    if one_init {
        let binding = json!({"kind":"one_init","init":init,"session_id":sid,
            "stdin":bound_input,"ready_sha256":running.witness_sha256});
        if plan["binding"] != binding || receipt["binding"] != binding {
            return Err(wrong());
        }
    }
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
        || created_join["createStepSha256"] != create.sha256
        || plan["attemptId"] != key.attempt_id || plan["readySha256"] != running.witness_sha256 || &plan["directStdin"] != bound_input
        || mark["attemptId"] != key.attempt_id || mark["stepSha256"] != release || mark["intentSha256"] != held.witness_sha256
        || mark["readySha256"] != running.witness_sha256 || mark["frameSha256"] != frame_sha
        || written["stepSha256"] != release || written["frameSha256"] != frame_sha || written["bytes"] != frame_len
        || receipt["releaseStepSha256"] != release || receiver["frameSha256"] != frame_sha || receiver["sessionId"] != sid
        || exit["schema"] != "work-engine.direct-runc.init-exit.v1" || exit["si_code"] != 1 // Linux CLD_EXITED
        || exit["si_status"] != 0 || exit["cause"] != json!({"kind":"exited", "code":0})
        || frontier["exitSha256"] != proof.exit || reap["schema"] != "work-engine.direct-runc.init-reap.v1"
        || reap["exact_exit_sha256"] != proof.exit || frontier["end"]["procs"] != ""
        || !frontier["end"]["events"].as_str().is_some_and(|s| s.lines().filter(|l| l.starts_with("populated ")).eq(["populated 0"]))
        || ["cliEmpty", "pipesEof", "stderrEmpty"].iter().any(|k| frontier[*k] != true)
        || ["workloadAbsent", "cliAbsent", "inputClosed", "outputRevoked", "loopInactive", "retainedSourceAndEvidence"].iter().any(|k| cleanup[*k] != true)
        || cleanup["remainingRuntimeWork"] != false || &cleanup["rootUnmounted"] != unmounted_root
    {
        return Err(wrong());
    }
    Ok(Common {
        first,
        ready,
        receipt,
        supervisor: supervisor.clone(),
        raw_cuts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{DeploymentScope, Execution, ScopedExecution};
    use crate::application::controlled_builder_admission::{
        attempt_digest,
        tests::{direct_runc_fixture_key, with_direct_runc_retirement_fixture},
    };
    use std::collections::BTreeMap;

    #[test]
    fn retirement_requires_the_complete_same_mark_observer_and_cleanup_archive() {
        exercise_archive(1);
        exercise_archive(ONE_INIT_RETIREMENT_SCHEMA);
    }

    type Archive = BTreeMap<&'static str, Vec<u8>>;

    fn write(archive: &mut Archive, name: &'static str, val: &Value) -> String {
        let bytes = serde_json::to_vec(val).unwrap();
        let sha = raw_sha256(&bytes);
        archive.insert(name, bytes);
        sha
    }

    fn base_archive(
        mut key: ControlledAttemptKey,
        schema: u32,
        hosted_selection: Option<&Value>,
    ) -> (ControlledAttemptKey, Archive, Vec<Step>, String, Value) {
        if let Some(selection) = hosted_selection {
            key.host_selection_sha256 = raw_sha256(&serde_json::to_vec(selection).unwrap());
        }
        let hosted = hosted_selection.is_some();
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
            let h = attempt_digest(&key).unwrap();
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
            let mut stdio = json!({"input":input});
            if hosted {
                stdio["stdout"] = json!({"device":2,"inode":4});
                stdio["stderr"] = json!({"device":2,"inode":5});
                stdio["relay"] = json!({"device":2,"inode":6});
            }
            let applied = |running| {
                let mut doc = json!({"init":init,"running":running,"stdio":stdio,"containment":{"leaf":leaf}});
                if let Some(selection) = hosted_selection {
                    if running && selection["schema"] == 6 {
                        let (_, ready, _) = hosted::test_fixture(&init, &leaf, Some(49));
                        let stdio_and_generation = doc.as_object().unwrap();
                        let mut actual = ready["applied"].as_object().unwrap().clone();
                        for (k, v) in stdio_and_generation {
                            // The D7 cut has the same leaf plus the live process readback.
                            actual.entry(k.clone()).or_insert_with(|| v.clone());
                        }
                        doc = Value::Object(actual);
                    }
                    doc["seccompConversionSha256"] =
                        selection["policy"]["seccomp_conversion_sha256"].clone();
                }
                doc
            };
            let cut = |phase| {
                let mut raw = json!({"schema":2,"phase":phase,"observer":observer,"init":init,
                "generationStable":true,"captureOverflow":false,"refusal":null});
                if hosted {
                    let argv = "/usr/bin/node\0/receiver/pi-one-init-core.mjs\0";
                    raw["sources"] = json!({
                        "stdio.3.expected":{"identity":stdio["relay"],"kind":"fifo","access":0},
                        "stdio.3.metadata":[2,6,0o010000,0,0],
                        "directory.profile.expected":{"device":51,"inode":67,"mount_id":71},
                        "directory.config.expected":{"device":51,"inode":68,"mount_id":71},
                        "directory.spool.expected":{"device":52,"inode":61,"mount_id":72},
                    });
                    raw["control"] = json!({"stdio.relaySelection":null});
                    if phase == "running" {
                        raw["sources"]["cmdline"] =
                            json!({"text":argv,"sha256":raw_sha256(argv.as_bytes())});
                        raw["sources"]["cmdline.check"] = Value::Null;
                        raw["sources"]["environ.check"] = Value::Null;
                        raw["control"]["entry.running.marker"] = json!(sid);
                        raw["control"]["entry.running.poll"] = Value::Null;
                        raw["control"]["entry.running.stream"] =
                            json!({"sha256":stdout_held,"length":18,"count":false,"eof":false});
                        if hosted_selection.is_some_and(|selection| selection["schema"] == 6) {
                            let (_, _, d7) = hosted::test_fixture(&init, &leaf, Some(49));
                            for k in ["sources", "control"] {
                                raw[k].as_object_mut().unwrap().extend(
                                    d7[k].as_object().unwrap().clone(),
                                );
                            }
                            raw["predicateRefusal"] = d7["predicateRefusal"].clone();
                            raw["hexBySha256"] = d7["hexBySha256"].clone();
                        }
                    } else {
                        raw["control"]["entry.held.pipeEndpoints"] = json!({"requested":stdio,"retained":{"stdout":stdio["stdout"],"stderr":stdio["stderr"]}});
                        for k in [
                            "entry.held.pipes",
                            "entry.held.seal",
                            "entry.held.preparation",
                        ] {
                            raw["control"][k] = Value::Null;
                        }
                    }
                }
                raw
            };
            let mut first = json!({"attempt":key,"observer":observer,"applied":applied(false)});
            if schema == ONE_INIT_RETIREMENT_SCHEMA {
                let raw = cut("held");
                first["rawObservation"] = json!({"length":serde_json::to_vec(&raw).unwrap().len(),
                    "sha256":put("observed-held.json", raw)});
            }
            let first = put("applied-created.json", first);
            let joined = put(
                "created-join.json",
                json!({"createStepSha256":made,"appliedSha256":first,"init":init}),
            );
            record(Stage::Created, &joined);
            record(Stage::StartMarked, &joined);
            let mut ready = json!({"attempt":key,"observer":observer,"applied":applied(true),
                "sessionId":sid,"stdoutHeldSha256":stdout_held});
            if schema == ONE_INIT_RETIREMENT_SCHEMA {
                let raw = cut("running");
                ready["rawObservation"] = json!({"length":serde_json::to_vec(&raw).unwrap().len(),
                    "sha256":put("observed-running.json", raw)});
            }
            let ready = put("applied-ready.json", ready);
            record(Stage::Running, &ready);
            let frame =
                json!({"sessionId":sid,"invocationId":key.operation_id,"prompt":"fixed test task"});
            let frame_bytes = serde_json::to_vec(&frame).unwrap();
            let frame_len = frame_bytes.len();
            let frame = if schema == ONE_INIT_RETIREMENT_SCHEMA {
                raw_sha256(&frame_bytes)
            } else {
                put("receiver-frame.ndjson", frame)
            };
            let binding = json!({"kind":"one_init","init":init,"session_id":sid,
                "stdin":input,"ready_sha256":ready});
            let mut intent =
                json!({"attemptId":key.attempt_id,"readySha256":ready,"directStdin":input});
            if schema == ONE_INIT_RETIREMENT_SCHEMA {
                intent["binding"] = binding.clone();
                intent["taskSha256"] = json!(key.task_sha256);
                intent["taskByteBound"] = json!(key.task_byte_bound);
                intent["deadlineMs"] = json!(100);
            } else {
                intent["frameSha256"] = json!(frame);
            }
            let intent = put("release-intent.json", intent);
            let release = record(Stage::Held, &intent);
            put(
                "release-mark.json",
                json!({"attemptId":key.attempt_id,"stepSha256":release,"intentSha256":intent,"readySha256":ready,"frameSha256":frame}),
            );
            put(
                "release-written.json",
                json!({"stepSha256":release,"frameSha256":frame,"bytes":frame_len}),
            );
            let (branch, final_doc) = if hosted {
                (raw_sha256(b"no raw branch"), raw_sha256(b"no raw final"))
            } else {
                (
                    put(
                        "receiver-branch.json",
                        json!({"sessionId":sid,"invocationId":key.operation_id,"branch":[1]}),
                    ),
                    put(
                        "receiver-final.json",
                        json!({"sessionId":sid,"entries":[1]}),
                    ),
                )
            };
            let mut receiver = json!({"attempt":key,"observer":observer,"init":init,"releaseStepSha256":release,
                "proof":{"sessionId":sid,"frameSha256":frame,"outputSha256":output,"branchSha256":branch,"finalSha256":final_doc}});
            if schema == ONE_INIT_RETIREMENT_SCHEMA {
                receiver["binding"] = binding;
                receiver["proof"]["taskSha256"] = json!(key.task_sha256);
                receiver["proof"]["frameBytes"] = json!(frame_len);
                receiver["proof"]["invocationId"] = json!(key.operation_id);
                receiver["proof"]["deadlineMs"] = json!(100);
            }
            if hosted {
                let correlation = json!([
                    "work-engine.direct-runc.turn.v1",
                    key.attempt_id,
                    key.operation_id,
                    sid
                ]);
                receiver["proof"]["turnCorrelation"] =
                    json!(raw_sha256(&serde_json::to_vec(&correlation).unwrap()));
                receiver["proof"]["providerRequests"] = json!(3);
                receiver["proof"]["requestUsage"] = json!((1..=3).map(|request| json!({
                    "request":request,"attempt":1,"usage":{"input":60,"cacheRead":30,
                    "cacheWrite":10,"output":20,"totalTokens":120},
                })).collect::<Vec<_>>());
                receiver["proof"]
                    .as_object_mut()
                    .unwrap()
                    .remove("outputSha256");
            }
            let receiver = put("receiver.json", receiver);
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
                    schema,
                    attempt: key.clone(),
                    release_step_sha256: release.clone(),
                    receiver_sha256: receiver,
                    exit_sha256: exit,
                    containment_sha256: containment,
                    cleanup_sha256: cleanup
                }),
            );
            if !hosted {
                archive.insert("receiver-stdout.ndjson", stdout.to_vec());
            }
            (steps, release)
        };
        (key, archive, steps, release, unmounted)
    }

    fn hosted_selection_document(schema: u32, attempt_id: &str) -> Value {
        let (mut selected, _, _) =
            hosted::test_fixture(&Value::Null, &Value::Null, (schema == 6).then_some(49));
        selected["schema"] = json!(schema);
        // In the complete fixture pid 11 is a receiver thread, not a holder.
        selected["placement"] = json!({"mount_keeper":{"pid":12,"start_ticks":111,
            "boot_id":"fixture-boot","runtime_id":attempt_id},
            "mount_namespace":{"device":4,"inode":102}});
        selected["workspace_tool_root"] = json!({"image_sha256":raw_sha256(b"tool image")});
        selected["unmounted_root"] = json!({"device":7,"inode":8,"mount_id":9});
        if schema == 6 {
            selected["hosted_provider_binding_sha256"] = json!(raw_sha256(b"selected scoped binding"));
            let tool = &mut selected["workspace_tool_root"];
            tool["loop_number"] = json!(50);
            tool["loop_rdev"] = json!(rustix::fs::makedev(7, 50));
            tool["root"]["device"] = tool["loop_rdev"].clone();
        }
        selected
    }

    fn record_held(scope: &mut ScopedExecution, history: &[Step]) {
        let witness = |index: usize| history[index].witness_sha256.as_str();
        let confirmed = [
            scope.spend().unwrap(),
            scope.mark_create(witness(1)).unwrap(),
            scope.confirm_created(witness(2)).unwrap(),
            scope.mark_start(witness(3)).unwrap(),
            scope.confirm_running(witness(4)).unwrap(),
            scope.confirm_held(witness(5)).unwrap(),
        ];
        assert!(confirmed.iter().zip(history).all(|(sha, step)| sha == &step.sha256));
    }

    #[test]
    fn hosted_retirement_joins_actual_cuts_accounting_and_all_writer_cleanup_without_raw_task() {
        exercise_hosted_retirement(DeploymentScope::Legacy, 5);
    }

    #[test]
    fn a11h_hosted_archive_journals_retired_and_reopens_d7() {
        exercise_hosted_retirement(DeploymentScope::A11h, 6);
    }

    #[test]
    fn hosted_retirement_refuses_crossed_scope_and_missing_or_malformed_binding_before_archive_reads() {
        for (scope, schema, binding) in [
            (DeploymentScope::Legacy, 6, Some(json!(raw_sha256(b"binding")))),
            (DeploymentScope::A11h, 5, None),
            (DeploymentScope::A11h, 6, None),
            (DeploymentScope::A11h, 6, Some(json!("not a sha256"))),
        ] {
            with_direct_runc_retirement_fixture(
                |id| {
                    let mut doc = hosted_selection_document(schema, id);
                    if let Some(pin) = binding {
                        doc["hosted_provider_binding_sha256"] = pin;
                    } else {
                        doc.as_object_mut().unwrap().remove("hosted_provider_binding_sha256");
                    }
                    doc
                },
                |execution, doc, raw| {
                    let (key, _, steps, _, _) = base_archive(
                        execution.key().clone(), ONE_INIT_RETIREMENT_SCHEMA, Some(doc),
                    );
                    assert_eq!(&key, execution.key());
                    record_held(execution, &steps);
                    let result = Execution { scope: execution, deployment: scope,
                        config_sha256: None, host_document: raw, relay_live: None }
                        .retire_one_init_with(|_| panic!("crossed Host selection read the archive"));
                    assert!(result.is_err());
                    let stored = execution.owner.lock().unwrap().store
                        .controlled_builder_steps(&key, execution.key_sha256()).unwrap();
                    assert_eq!(stored, steps);
                },
            );
        }
    }

    #[test]
    fn a11h_retirement_rejects_wrong_loop_pins_before_reading_any_archive() {
        for (field, value) in [
            ("/resources/root/device", json!(rustix::fs::makedev(7, 3))),
            ("/resources/root/device", json!(rustix::fs::makedev(7, 50))),
            ("/workspace_tool_root/loop_number", json!(49)),
            ("/workspace_tool_root/loop_rdev", json!(rustix::fs::makedev(8, 50))),
            ("/workspace_tool_root/root/device", json!(rustix::fs::makedev(7, 49))),
            ("/workspace_tool_root/root/device", Value::Null),
        ] {
            with_direct_runc_retirement_fixture(
                |id| {
                    let mut doc = hosted_selection_document(6, id);
                    *doc.pointer_mut(field).unwrap() = value;
                    doc
                },
                |execution, doc, raw| {
                    let (key, _, steps, _, _) = base_archive(
                        execution.key().clone(), ONE_INIT_RETIREMENT_SCHEMA, Some(doc),
                    );
                    record_held(execution, &steps);
                    let result = Execution {
                        scope: execution, deployment: DeploymentScope::A11h,
                        config_sha256: None, host_document: raw, relay_live: None,
                    }
                    .retire_one_init_with(|_| panic!("wrong loop read an archive"));
                    assert!(result.is_err(), "{field}");
                    let stored = execution.owner.lock().unwrap().store
                        .controlled_builder_steps(&key, execution.key_sha256()).unwrap();
                    assert_eq!(stored, steps);
                },
            );
        }
    }

    fn exercise_hosted_retirement(deployment: DeploymentScope, schema: u32) {
        // Approval identity, Held history, archive readback and the Retired
        // transaction all use the same fixture Campaign owner. Only the
        // archive file reader is substituted; no fixed host path is opened.
        with_direct_runc_retirement_fixture(
            |id| hosted_selection_document(schema, id),
            |execution, selected, exact| check_hosted_fixture(execution, deployment, selected, exact),
        );
    }

    fn check_hosted_fixture(
        execution: &mut ScopedExecution,
        deployment: DeploymentScope,
        selected: &Value,
        exact: &[u8],
    ) {
        let (key, mut archive, steps, release, _) =
            base_archive(execution.key().clone(), ONE_INIT_RETIREMENT_SCHEMA, Some(selected));
        assert_eq!(&key, execution.key());
        let hosted::Selection::Hosted(hosted) = hosted::selection(deployment, &key, exact).unwrap() else {
            panic!("expected hosted selection");
        };
        let inert = decode(&archive.remove(RETIREMENT).unwrap()).unwrap();
        let receipt = decode(&archive["receiver.json"]).unwrap();
        let exit = decode(&archive["exit.json"]).unwrap();
        let holders = json!({"method":"keeper-private-tmpfs-superblock-ro.v1",
            "keeper":selected["placement"]["mount_keeper"],"keeperNamespace":selected["placement"]["mount_namespace"],
            "supervisor":exit["supervisor"]});
        let provider = &receipt["proof"];
        let volumes = json!({"workspace":{"device":50,"inode":61,"mount_id":70},
            "state":{"device":51,"inode":61,"mount_id":71},"spool":{"device":52,"inode":61,"mount_id":72}});
        let mut seal = json!({"schema":"work-engine.direct-runc.workspace-sealed.v2",
            "attempt":key,"observer":receipt["observer"],"receiver":receipt["init"],"workspace":volumes["workspace"],
            "manifestSha256":raw_sha256(b"manifest"),"settlementsSha256":raw_sha256(b"tool calls"),
            "candidateProjectionSha256":raw_sha256(b"content and modes"),"settledCalls":2,
            "writerBoundary":holders,"workspaceSuperblockReadOnly":true,
            "toolSlotIdle":true,"cliEmpty":true,"soleReceiverLeaf":true});
        let mut frozen = json!({"schema":"work-engine.direct-runc.workspace-frozen.v2",
            "attempt":key,"observer":receipt["observer"],"workspace":volumes["workspace"],
            "writerBoundary":holders,"workspaceSuperblockReadOnly":true,
            "manifestSha256":seal["manifestSha256"],"candidateProjectionSha256":seal["candidateProjectionSha256"],
            "sourceMember":"workspace-frozen-source","receiverExited":true,"independentManifestReadback":true});
        let charges = provider["requestUsage"].as_array().unwrap().iter().map(|seen| {
            json!({"request":seen["request"],"attempt":seen["attempt"],"usage":seen["usage"],
                "disposition":"completed","reservedMicrousd":50,"settledMicrousd":10})
        }).collect::<Vec<_>>();
        let mut account = json!({"schema":"work-engine.direct-runc.hosted-accounting.v2","releaseSha256":release,
            "frameSha256":provider["frameSha256"],"frameBytes":provider["frameBytes"],
            "ledger":{"attemptId":key.attempt_id,"operationId":key.operation_id,"sessionId":provider["sessionId"],
                "turnCorrelation":provider["turnCorrelation"],"requestCount":3,"routesSha256":raw_sha256(b"routes"),
                "manifestSha256":seal["manifestSha256"],"settlementsSha256":seal["settlementsSha256"],
                "charges":charges,"chargedMicrousd":30,"budgetMicrousd":150}});
        let mut join = json!({"schema":"work-engine.direct-runc.hosted-terminal-join.v1",
            "attempt":key,"observer":receipt["observer"],"releaseStepSha256":release,
            "receiverSha256":inert["receiver_sha256"],"containmentSha256":inert["containment_sha256"]});
        let mut retired = json!({"schema":"work-engine.direct-runc.hosted-retirement.v2",
            "attempt":key,"observer":receipt["observer"],"releaseStepSha256":release,"writerBoundary":holders,
            "hostedJobSha256":selected["hosted_job_sha256"],"releasedToolRoot":selected["workspace_tool_root"],
            "releasedVolumes":volumes,"receiverSha256":inert["receiver_sha256"],"containmentSha256":inert["containment_sha256"],
            "exitSha256":inert["exit_sha256"],"cleanupSha256":inert["cleanup_sha256"]});
        fn repin(archive: &mut Archive, docs: [&mut Value; 5]) -> String {
            let [seal, frozen, account, join, retired] = docs;
            frozen["workspaceSealSha256"] = json!(write(archive, "workspace-sealed.json", seal));
            let frozen_sha = json!(write(archive, "workspace-frozen.json", frozen));
            join["frozenWorkspaceSha256"] = frozen_sha.clone();
            join["hostAccountingSha256"] = json!(write(archive, "hosted-accounting.json", account));
            retired["terminalJoinSha256"] =
                json!(write(archive, "hosted-terminal-join.json", join));
            retired["frozenWorkspaceSha256"] = frozen_sha;
            write(archive, hosted::ARCHIVE, retired)
        }
        let sha = repin(
            &mut archive,
            [
                &mut seal,
                &mut frozen,
                &mut account,
                &mut join,
                &mut retired,
            ],
        );
        let check = |archive: &Archive, missing: Option<&str>| {
            hosted::check(&key, &release, &steps, &hosted, |name| {
                assert!(!matches!(
                    name,
                    RETIREMENT
                        | "receiver-frame.ndjson"
                        | "receiver-stdout.ndjson"
                        | "receiver-branch.json"
                        | "receiver-final.json"
                        | "workspace-frozen-source"
                ));
                archive
                    .get(name)
                    .filter(|_| Some(name) != missing)
                    .cloned()
                    .ok_or_else(crossed)
            })
        };
        let checked = check(&archive, None).unwrap();
        assert_eq!(checked.digest, sha);
        if deployment == DeploymentScope::Legacy {
            assert!(checked.confinement.is_err(), "retirement alone does not qualify D7");
        } else {
            assert!(checked.confinement.is_ok(), "the complete scoped archive qualifies D7");
        }
        assert_eq!(
            checked.candidate_projection,
            seal["candidateProjectionSha256"]
        );
        for name in archive.keys() {
            assert!(check(&archive, Some(name)).is_err(), "missing {name}");
        }
        // Contradict only one receiver usage row. All usage arithmetic, counts,
        // request/attempt/turn IDs and exact Host account bytes still agree
        // internally. Re-pin every downstream digest so a broken byte pin
        // cannot stand in for checking the usage join itself.
        let mut usage_only = archive.clone();
        let mut differing_receiver = receipt.clone();
        differing_receiver["proof"]["requestUsage"][0]["usage"]["input"] = json!(59);
        differing_receiver["proof"]["requestUsage"][0]["usage"]["cacheRead"] = json!(31);
        let receipt_sha = write(&mut usage_only, "receiver.json", &differing_receiver);
        let (mut s, mut f, mut a, mut j, mut r) = (seal.clone(), frozen.clone(), account.clone(), join.clone(), retired.clone());
        j["receiverSha256"] = json!(receipt_sha);
        r["receiverSha256"] = json!(receipt_sha);
        repin(&mut usage_only, [&mut s, &mut f, &mut a, &mut j, &mut r]);
        assert_eq!(usage_only["hosted-accounting.json"], archive["hosted-accounting.json"]);
        assert!(check(&usage_only, None).is_err(), "cache-only receiver usage contradiction");
        for (name, path, replacement) in [
            (0, "/toolSlotIdle", json!(false)),
            (0, "/schema", json!("work-engine.direct-runc.workspace-sealed.v1")),
            (0, "/workspaceSuperblockReadOnly", json!(false)),
            (1, "/writerBoundary/keeperNamespace/inode", json!(105)),
            (4, "/writerBoundary/supervisor/start_ticks", json!(1000)),
            (
                1,
                "/candidateProjectionSha256",
                json!(raw_sha256(b"other modes")),
            ),
            (2, "/frameSha256", json!(raw_sha256(b"other task frame"))),
            (
                2,
                "/ledger/settlementsSha256",
                json!(raw_sha256(b"other tool calls")),
            ),
            (2, "/ledger/sessionId", json!("other session")),
            (3, "/releaseStepSha256", json!(raw_sha256(b"other grant"))),
            (4, "/releasedToolRoot", json!({})),
            (4, "/releasedVolumes/workspace/mount_id", json!(71)),
            (4, "/hostedJobSha256", json!(raw_sha256(b"other job"))),
        ] {
            let mut bad = archive.clone();
            let (mut s, mut f, mut a, mut j, mut r) = (
                seal.clone(),
                frozen.clone(),
                account.clone(),
                join.clone(),
                retired.clone(),
            );
            let docs = [&mut s, &mut f, &mut a, &mut j, &mut r];
            *docs
                .into_iter()
                .nth(name)
                .unwrap()
                .pointer_mut(path)
                .unwrap() = replacement;
            repin(&mut bad, [&mut s, &mut f, &mut a, &mut j, &mut r]);
            assert!(check(&bad, None).is_err(), "crossed {path}");
        }
        let key_digest = execution.key_sha256().to_owned();
        let export_source = |history: &[Step], docs: &Archive| {
            check_export_settlement(&key, &hosted, &key_digest, history, |name| {
                docs.get(name).cloned().ok_or_else(crossed)
            })
        };
        record_held(execution, &steps);
        assert!(export_source(&steps, &archive).is_err());
        let retired = Execution { scope: execution, deployment,
            config_sha256: None, host_document: exact, relay_live: None }
            .retire_one_init_with(|name| archive.get(name).cloned().ok_or_else(crossed))
            .unwrap();
        let mut retired_steps = execution.owner.lock().unwrap().store
            .controlled_builder_steps(&key, &key_digest).unwrap();
        assert_eq!(retired_steps[..steps.len()], steps);
        assert_eq!(retired_steps.last().unwrap(), &Step::new(&key_digest, Stage::Retired, &release, &sha).unwrap());
        assert_eq!(retired_steps.last().unwrap().sha256, retired);
        let settlement = export_source(&retired_steps, &archive).unwrap();
        assert_eq!(settlement.candidate_projection, checked.candidate_projection);
        if deployment == DeploymentScope::A11h {
            let d7 = settlement.confinement.unwrap();
            assert_eq!(d7.readback_sha256, retired_steps[4].witness_sha256);
            assert_eq!(d7.builder_uid, 47600);
            assert_eq!(d7.builder_gid, 47601);
        }
        let mut malformed = archive.clone();
        malformed.remove("workspace-frozen.json");
        assert!(export_source(&retired_steps, &malformed).is_err());
        *retired_steps.last_mut().unwrap() = Step::new(
            &key_digest,
            Stage::Retired,
            &release,
            &raw_sha256(b"other retirement"),
        )
        .unwrap();
        assert!(export_source(&retired_steps, &archive).is_err());
        let mut changed = selected.clone();
        changed["schema"] = json!(4);
        let changed = serde_json::to_vec(&changed).unwrap();
        assert!(hosted::selection(deployment, &key, &changed).is_err());
        let mut changed_key = key.clone();
        changed_key.host_selection_sha256 = raw_sha256(&changed);
        assert!(hosted::selection(deployment, &changed_key, &changed).is_err());
    }

    fn exercise_archive(schema: u32) {
        let (key, archive, steps, release, unmounted) =
            base_archive(direct_runc_fixture_key(), schema, None);
        let leaf = json!({"device":4,"inode":5,"mount_id":6});
        let read = |name: &str| {
            archive
                .get(name)
                .cloned()
                .ok_or_else(|| conflict("missing fixture input"))
        };
        assert_eq!(
            check(&key, &release, &steps, &unmounted, schema, read).unwrap(),
            raw_sha256(&archive[RETIREMENT])
        );
        assert!(
            check(
                &key,
                &raw_sha256(b"other release"),
                &steps,
                &unmounted,
                schema,
                read
            )
            .is_err()
        );
        let other_schema = if schema == 1 {
            ONE_INIT_RETIREMENT_SCHEMA
        } else {
            1
        };
        assert!(check(&key, &release, &steps, &unmounted, other_schema, read).is_err());
        assert!(check(&key, &release, &steps, &leaf, schema, read).is_err());
        for crossed in archive.keys() {
            assert!(
                check(&key, &release, &steps, &unmounted, schema, |name| {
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
