use super::*;
use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt, time::Duration};

pub(super) fn private_sink() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    Preflight,
    Create,
    CrossInit,
    HeldReply,
    HeldRawRefusal,
    HeldMissingRaw,
    Start,
    RunningCrossed,
}

struct Script<'a> {
    calls: &'a mut Vec<&'static str>,
    sink: &'a File,
    fault: Fault,
    fail_disposal: bool,
    members: BTreeMap<String, Vec<u8>>,
}

pub(super) fn generation(pid: u32) -> InitGeneration {
    InitGeneration {
        runtime_id: "offline-scratch".into(),
        pid,
        boot_id: "scripted-boot".into(),
        start_ticks: pid.into(),
    }
}

impl Fixture for Script<'_> {
    fn preflight(&mut self) -> io::Result<InitGeneration> {
        self.calls.push("preflight");
        if self.fault == Fault::Preflight {
            return Err(invalid("release policy reference missing"));
        }
        Ok(generation(11))
    }

    fn create(&mut self) -> io::Result<InitGeneration> {
        self.calls.push("create");
        if self.fault == Fault::Create {
            return Err(invalid("possible Create; no verified adoption"));
        }
        let mut init = generation(12);
        if self.fault == Fault::CrossInit {
            init.runtime_id = "other-scope".into();
        }
        Ok(init)
    }

    fn observe(
        &mut self,
        phase: Phase,
        init: &InitGeneration,
        _: SupervisorCut,
    ) -> io::Result<String> {
        let (name, applied) = phase.members();
        self.calls.push(name);
        if phase == Phase::Held && self.fault == Fault::HeldReply {
            return Err(invalid("scripted Held transport refusal"));
        }
        let mut raw = json!({"schema":2,"phase":name,"init":init,"observer":generation(11),
            "generationStable":true,"captureOverflow":false,"refusal":null});
        if phase == Phase::Held && self.fault == Fault::HeldRawRefusal {
            raw["refusal"] = json!("scripted confinement refusal");
        }
        if phase == Phase::Running && self.fault == Fault::RunningCrossed {
            raw["init"]["start_ticks"] = json!(900);
        }
        let raw = serde_json::to_vec(&raw)?;
        let applied_bytes = serde_json::to_vec(&json!({
            "observer":generation(11),"applied":{"init":init,"running":phase == Phase::Running},
            "rawObservation":{"sha256":crate::digest(&raw),"length":raw.len()}
        }))?;
        let digest = crate::digest(&applied_bytes);
        self.members.insert(applied.into(), applied_bytes);
        if !(phase == Phase::Held && self.fault == Fault::HeldMissingRaw) {
            self.members.insert(format!("observed-{name}.json"), raw);
        }
        Ok(digest)
    }

    fn read_member(&self, name: &str) -> io::Result<Vec<u8>> {
        self.members.get(name).cloned().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("missing scripted member {name}"),
            )
        })
    }

    fn start(&mut self, init: &InitGeneration) -> io::Result<()> {
        self.calls.push("start");
        assert_eq!(*init, generation(12));
        let path = super::super::resources::fd_path(self.sink).join("diagnostic-start-intent.json");
        let intent: serde_json::Value = serde_json::from_slice(&fs::read(path)?)?;
        assert_eq!(intent["init"], json!(init));
        assert_eq!(
            intent["heldAppliedSha256"],
            crate::digest(&self.members["applied-created.json"])
        );
        if self.fault == Fault::Start {
            return Err(invalid("possible Start; reply lost"));
        }
        Ok(())
    }

    fn dispose(&mut self, mode: Disposal) -> Disposition {
        self.calls.push(match mode {
            Disposal::Retire => "retire",
            Disposal::Contain => "contain",
        });
        Disposition {
            retirement: if mode == Disposal::Retire {
                Retirement::Passed
            } else {
                Retirement::NotAttempted
            },
            cleanup: if self.fail_disposal {
                Cleanup::Unresolved("scripted retirement not proved".into())
            } else {
                Cleanup::Confirmed
            },
            contained: mode == Disposal::Contain,
            ..Disposition::default()
        }
    }
}

fn script(
    sink: &File,
    fault: Fault,
    fail_disposal: bool,
    wall_expired: bool,
) -> (Vec<&'static str>, io::Result<()>) {
    let mut calls = vec![];
    let result = run(
        Script {
            calls: &mut calls,
            sink,
            fault,
            fail_disposal,
            members: BTreeMap::new(),
        },
        sink,
        Instant::now() + Duration::from_secs(10),
        if wall_expired {
            1
        } else {
            selection::wall().unwrap() + 10_000
        },
        Readback::Scripted,
    );
    (calls, result)
}

pub(super) fn read(dir: &tempfile::TempDir, name: &str) -> serde_json::Value {
    serde_json::from_slice(&fs::read(dir.path().join(name)).unwrap()).unwrap()
}

#[test]
fn scripted_cuts_gate_one_start_then_retire() {
    let dir = private_sink();
    let sink = File::open(dir.path()).unwrap();
    let (calls, result) = script(&sink, Fault::None, false, false);
    result.unwrap();
    assert_eq!(
        calls,
        ["preflight", "create", "held", "start", "running", "retire"]
    );
    let summary = read(&dir, "diagnostic-outcome.json");
    assert_eq!(summary["mode"], "offline-scripted");
    assert_eq!(summary["scopedDisposal"], "confirmed");
    assert_eq!(summary["cutDigests"].as_array().unwrap().len(), 2);
    assert!(!dir.path().join("applied-ready.json").exists()); // no live publication
}

#[test]
fn protected_mode_does_not_consume_a_matching_scripted_ack_without_archive() {
    let dir = private_sink();
    let sink = File::open(dir.path()).unwrap();
    let mut calls = vec![];
    let result = run(
        Script {
            calls: &mut calls,
            sink: &sink,
            fault: Fault::None,
            fail_disposal: false,
            members: BTreeMap::new(),
        },
        &sink,
        Instant::now() + Duration::from_secs(10),
        selection::wall().unwrap() + 10_000,
        Readback::Protected,
    );
    assert!(result.is_err());
    assert_eq!(calls, ["preflight", "create", "held", "contain"]);
    assert!(
        dir.path()
            .join("held-observation-unavailable.json")
            .is_file()
    );
    assert!(!dir.path().join("diagnostic-start-intent.json").exists());
    assert!(read(&dir, "diagnostic-outcome.json")["cutDigests"].is_null());
}

#[test]
fn held_reply_or_unusable_raw_prevents_start_and_archives_unavailability() {
    for fault in [
        Fault::HeldReply,
        Fault::HeldRawRefusal,
        Fault::HeldMissingRaw,
    ] {
        let dir = private_sink();
        let sink = File::open(dir.path()).unwrap();
        let (calls, result) = script(&sink, fault, false, false);
        let reason = result.unwrap_err().to_string();
        assert_eq!(calls, ["preflight", "create", "held", "contain"]);
        let unavailable = read(&dir, "held-observation-unavailable.json");
        assert_eq!(unavailable["init"], json!(generation(12)));
        assert_eq!(unavailable["observer"], json!(generation(11)));
        assert_eq!(unavailable["detach"], "not-inferred");
        assert_eq!(unavailable["positiveCutConsumed"], false);
        assert!(reason.starts_with(unavailable["reason"]["error"].as_str().unwrap()));
        assert!(!dir.path().join("diagnostic-start-intent.json").exists());
    }
}

#[test]
fn crossed_running_or_ambiguous_start_never_retries_or_reports_success() {
    for (fault, tail) in [
        (Fault::Start, vec!["contain"]),
        (Fault::RunningCrossed, vec!["running", "contain"]),
    ] {
        let dir = private_sink();
        let sink = File::open(dir.path()).unwrap();
        let (calls, result) = script(&sink, fault, false, false);
        assert!(result.is_err());
        assert_eq!(calls[..4], ["preflight", "create", "held", "start"]);
        assert_eq!(calls[4..], tail);
        assert!(read(&dir, "diagnostic-outcome.json")["cutDigests"].is_null());
        assert_eq!(
            dir.path()
                .join("running-observation-unavailable.json")
                .exists(),
            fault == Fault::RunningCrossed
        );
    }
}

#[test]
fn preflight_clock_and_create_fail_closed_at_their_own_boundary() {
    for (fault, expired, expected) in [
        (Fault::Preflight, false, vec!["preflight"]),
        (Fault::None, true, vec!["preflight", "contain"]),
        (Fault::Create, false, vec!["preflight", "create", "contain"]),
        (
            Fault::CrossInit,
            false,
            vec!["preflight", "create", "contain"],
        ),
    ] {
        let dir = private_sink();
        let sink = File::open(dir.path()).unwrap();
        let (calls, result) = script(&sink, fault, false, expired);
        assert!(result.is_err());
        assert_eq!(calls, expected);
        assert!(!dir.path().join("diagnostic-start-intent.json").exists());
    }
}

#[test]
fn archive_collisions_preserve_the_original_refusal_and_unresolved_disposal() {
    let dir = private_sink();
    let sink = File::open(dir.path()).unwrap();
    let occupied = [
        ".held-observation-unavailable.json.pending",
        ".diagnostic-outcome.json.pending",
    ];
    for name in occupied {
        fs::write(dir.path().join(name), b"retain").unwrap();
    }
    let (calls, result) = script(&sink, Fault::HeldReply, true, false);
    assert_eq!(calls, ["preflight", "create", "held", "contain"]);
    let reason = result.unwrap_err().to_string();
    for expected in [
        "scripted Held transport refusal",
        "held supervisor unavailability archive failed",
        "scripted retirement not proved",
        "diagnostic-outcome.json archive failed",
    ] {
        assert!(reason.contains(expected), "{reason}");
    }
    for name in occupied {
        assert_eq!(fs::read(dir.path().join(name)).unwrap(), b"retain");
    }
}

#[test]
fn start_intent_collision_is_a_no_start_boundary() {
    let dir = private_sink();
    let sink = File::open(dir.path()).unwrap();
    fs::write(dir.path().join("diagnostic-start-intent.json"), b"retain").unwrap();
    let (calls, result) = script(&sink, Fault::None, false, false);
    assert!(result.is_err());
    assert_eq!(calls, ["preflight", "create", "held", "contain"]);
    assert_eq!(
        fs::read(dir.path().join("diagnostic-start-intent.json")).unwrap(),
        b"retain"
    );
}
