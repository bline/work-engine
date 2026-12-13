use super::*;
use std::{cell::Cell, os::unix::fs::PermissionsExt};

const PRINCIPAL: ReceiverPrincipal = ReceiverPrincipal { uid: 412, gid: 413 };
const STATUS: &str = "Uid: 412 412 412 412\nGid: 413 413 413 413\nGroups:\nCapInh: 0000000000000000\nCapPrm: 0000000000000000\nCapEff: 0000000000000000\nCapBnd: 0000000000000000\nCapAmb: 0000000000000000\nNoNewPrivs: 1\nSeccomp: 2\nSeccomp_filters: 1\nUmask: 0077\n";
const FILTER: &[u8] = &[0xff, 0, 0, 0, 0, 0, 0, 0];
const BAD_ROOT: &str = "23 22 7:42 / / ro,nosuid - squashfs /dev/loop42 ro\n";

struct Fixture {
    tmp: tempfile::TempDir,
    sink: File,
    init: InitGeneration,
    observer: InitGeneration,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let sink = File::open(tmp.path()).unwrap();
        let init = InitGeneration {
            runtime_id: "d".repeat(64),
            boot_id: "fixture".into(),
            pid: 41,
            start_ticks: 23,
        };
        let observer = InitGeneration {
            pid: 22,
            ..init.clone()
        };
        Self {
            tmp,
            sink,
            init,
            observer,
        }
    }

    fn cut(&self, running: bool) -> Cut<'_> {
        let pipe = InputIdentity {
            device: 1,
            inode: 1,
        };
        Cut {
            sink: &self.sink,
            init: &self.init,
            observer: &self.observer,
            pipes: StdioIdentity {
                input: pipe,
                stdout: pipe,
                stderr: pipe,
                relay: None,
            },
            running,
            deadline: Instant::now() + Duration::from_secs(10),
            wall_until_ms: u64::MAX,
        }
    }

    fn observed(&self, cut: &str) -> Value {
        serde_json::from_slice(
            &fs::read(self.tmp.path().join(format!("observed-{cut}.json"))).unwrap(),
        )
        .unwrap()
    }
}

fn policy() -> PolicyPin {
    PolicyPin {
        seccomp_conversion_sha256: "0".repeat(64),
        device_ebpf_sha256: "1".repeat(64),
        seccomp: seccomp::Reference {
            i386_max: 10,
            amd64_max: 10,
            x32_max: 0x4000000a,
            suffix_instructions: 1,
            suffix_sha256: "2".repeat(64),
        },
    }
}

#[test]
fn expired_cut_never_admits_a_scripted_seize() {
    let f = Fixture::new();
    let mut cut = f.cut(false);
    assert_eq!(cut.admit_seize(|| Ok(11)).unwrap(), 11);
    cut.wall_until_ms = 0;
    assert!(
        cut.admit_seize::<()>(|| panic!("past wall authority"))
            .is_err()
    );
    cut.wall_until_ms = u64::MAX;
    cut.deadline = Instant::now();
    assert!(
        cut.admit_seize::<()>(|| panic!("at or past admission cutoff"))
            .is_err()
    );
}

// Holds the independently observed root drift constant across non-entry,
// terminal scan safety and sampled outcomes. There are no target operations.
fn collect_with_bad_root<'a>(
    f: &'a Fixture,
    cut: &Cut<'_>,
    ev: &mut Evidence,
    executable: io::Result<Identity>,
    inventory: io::Result<Threads>,
    measure: impl FnMut(Identity, u32, &mut Evidence) -> io::Result<ThreadRead>,
) -> CutReadback<'a> {
    let mountinfo = ev.sample("mountinfo.scripted", Ok(BAD_ROOT.to_owned()));
    let namespace = ev.sample(
        "namespace.mnt.target",
        Err(io::Error::from_raw_os_error(libc::EIO)),
    );
    let devices = ev.sample("device.policy", Ok(json!({"id":25})));
    let leaf = LeafIdentity {
        device: 1,
        inode: 2,
        mount_id: 3,
    };
    let root = DirectoryRead {
        fd: f.sink.try_clone().unwrap(),
        inode: ev.sample("directory.root.inode", Ok((1, 2))),
        mount: ev.sample("directory.root.mount", Ok(leaf.clone())),
        flags: ev.sample(
            "directory.root.vfsFlags",
            Err(io::Error::from_raw_os_error(libc::EIO)),
        ),
    };
    let inventory = ev.guard("threads.initial", inventory);
    let executable = ev.guard("executable.bound", executable);
    // Root inode matched above. Executable refusal still bars target-root
    // traversal and argument reads even in the synthetic readback.
    let rooted = executable.is_ok();
    let traversed = |value| {
        if rooted {
            Ok(value)
        } else {
            Err(invalid("exact executable or root identity unavailable"))
        }
    };
    if !rooted {
        ev.skipped(
            "root.children",
            "exact executable or root identity not established; no target-root traversal",
        );
        ev.skipped(
            "arguments",
            "exact executable or root identity not established; no target data copied",
        );
    }
    let scan = route_thread_scan(cut, executable, inventory, ev, measure);
    let end_inventory = ev.guard("threads.final", Ok(BTreeSet::from([41, 42])));
    CutReadback {
        leaf: leaf.clone(),
        mountinfo,
        status: Ok(STATUS.into()),
        label: Ok("unconfined\n".into()),
        namespace,
        live: Ok(json!({})),
        devices,
        loaded: Err(invalid("other scripted refusal")),
        pipe_samples: vec![Ok(()), Ok(()), Ok(())],
        root: Ok(root),
        root_pin: Ok((1, 2)),
        nodes: rooted.then(MountNodes::new),
        export: traversed((1, 5)).map(|_| ()),
        cwd: traversed((1, 5)),
        workspace: traversed((1, 5)),
        args: traversed((1, 5)).map(|_| ()),
        scan,
        end_scope: Ok(leaf),
        end_inventory,
        end_live: Ok(json!({})),
        end_exe: Ok((1, 4)),
    }
}

#[test]
fn held_root_refusal_is_after_competing_source_and_thread_capture() {
    let f = Fixture::new();
    let cut = f.cut(false);
    let sampled = Cell::new(false);
    let r = attest_cut(
        &cut,
        || Ok(f.init.clone()),
        |_, exact| {
            assert!(exact);
            Ok(())
        },
        |ev| {
            Ok(collect_with_bad_root(
                &f,
                &cut,
                ev,
                Ok((1, 4)),
                Ok(BTreeSet::from([41, 42])),
                |exe, tid, ev| {
                    assert_eq!(exe, (1, 4));
                    if tid == 41 {
                        let controlled =
                            (libc::PTRACE_EVENT_STOP << 16) | (libc::SIGTRAP << 8) | 0x7f;
                        let read = filter_readback(
                            tid,
                            cut.deadline,
                            ev,
                            || cut.admit_seize(|| Ok(0)),
                            || Ok((tid as i32, controlled)),
                            |_| Ok(()),
                            || cut.check(),
                            || Ok(1),
                            |raw| {
                                raw[0] = u64::from_ne_bytes(FILTER.try_into().unwrap());
                                Ok(1)
                            },
                            || Ok(0),
                        )?;
                        assert_eq!(read.0.as_ref().unwrap(), FILTER);
                        sampled.set(true);
                        Ok(ThreadRead {
                            status: Some(Ok(STATUS.into())),
                            raw: Some(read.0),
                        })
                    } else {
                        Ok(ThreadRead {
                            status: None,
                            raw: None,
                        })
                    }
                },
            ))
        },
        |sample| {
            assert!(sampled.get());
            sample.evaluate(PRINCIPAL, &policy(), Payload::Receiver, &cut)
        },
    );
    assert!(
        r.unwrap_err()
            .to_string()
            .contains("applied mount differs: /")
    );
    let held = f.observed("held");
    assert_eq!(held["sources"]["mountinfo.scripted"], BAD_ROOT);
    assert_eq!(held["sources"]["device.policy"]["id"], 25);
    assert_eq!(held["sources"]["directory.root.inode"], json!([1, 2]));
    assert_eq!(
        held["control"]["directory.root.vfsFlags"]["errno"],
        libc::EIO
    );
    assert_eq!(held["control"]["namespace.mnt.target"]["errno"], libc::EIO);
    assert_eq!(held["control"]["seccomp.41.detach"], true);
    assert!(held["hexBySha256"].get(crate::digest(FILTER)).is_some());
    assert!(held["control"]["seccomp.42"]["notObserved"].is_string());
    assert!(!f.tmp.path().join("applied-created.json").exists());
}

const OLD_RAW: &[u8] = b"existing protected member";

#[test]
fn skipped_scan_keeps_the_actual_prerequisite_through_evaluation_and_raw_write_collision() {
    for running in [false, true] {
        for (exe_errno, inventory_errno, leader_missing, source, omission) in [
            (
                Some(libc::EACCES),
                None,
                false,
                "initial executable binding unavailable",
                "initial executable not bound",
            ),
            (
                None,
                Some(libc::EIO),
                false,
                "initial thread inventory unavailable",
                "initial thread inventory unreadable",
            ),
            (
                None,
                None,
                true,
                "initial thread inventory lacks bound leader 41",
                "initial thread inventory lacks bound leader",
            ),
            (
                Some(libc::EACCES),
                Some(libc::EIO),
                false,
                "initial executable binding unavailable",
                "initial executable not bound",
            ),
        ] {
            for collision in [false, true] {
                let f = Fixture::new();
                let cut = f.cut(running);
                let phase = if running { "running" } else { "held" };
                let raw_path = f.tmp.path().join(format!("observed-{phase}.json"));
                if collision {
                    fs::write(&raw_path, OLD_RAW).unwrap();
                }
                let evaluated = Cell::new(0);
                let result = attest_cut(
                    &cut,
                    || Ok(f.init.clone()),
                    |_, exact| {
                        assert!(exact);
                        Ok(())
                    },
                    |ev| {
                        let executable =
                            exe_errno.map_or(Ok((1, 4)), |e| Err(io::Error::from_raw_os_error(e)));
                        let set = if leader_missing {
                            BTreeSet::from([42])
                        } else {
                            BTreeSet::from([41, 42])
                        };
                        let inventory = inventory_errno
                            .map_or(Ok(set), |e| Err(io::Error::from_raw_os_error(e)));
                        Ok(collect_with_bad_root(
                            &f,
                            &cut,
                            ev,
                            executable,
                            inventory,
                            |_, _, _| {
                                panic!("a skipped scan cannot measure or trace even one thread")
                            },
                        ))
                    },
                    |readback| {
                        evaluated.set(evaluated.get() + 1);
                        readback.evaluate(PRINCIPAL, &policy(), Payload::Receiver, &cut)
                    },
                );
                assert_eq!(evaluated.get(), 1);
                let error = result.unwrap_err().to_string();
                assert!(
                    error.contains(source) && !error.contains("applied mount differs"),
                    "{error}"
                );
                if let Some(errno) = exe_errno.or(inventory_errno) {
                    assert!(
                        error.contains(&io::Error::from_raw_os_error(errno).to_string()),
                        "{error}"
                    );
                }
                assert!(!f.tmp.path().join("applied-created.json").exists());
                assert!(!f.tmp.path().join("applied-ready.json").exists());
                if collision {
                    assert!(
                        error.contains(&format!("{phase} observation archive failed"))
                            && error.contains("File exists"),
                        "{error}"
                    );
                    assert_eq!(fs::read(&raw_path).unwrap(), OLD_RAW);
                    continue;
                }
                let raw = f.observed(phase);
                let control = &raw["control"];
                assert_eq!(raw["init"], json!(f.init));
                assert_eq!(raw["observer"], json!(f.observer));
                assert_eq!(raw["generationStable"], true);
                assert_eq!(raw["captureOverflow"], false);
                assert_eq!(raw["sources"]["mountinfo.scripted"], BAD_ROOT);
                assert_eq!(raw["sources"]["device.policy"]["id"], 25);
                assert_eq!(raw["predicateRefusal"], raw["refusal"]);
                assert!(raw["refusal"]["error"].as_str().unwrap().contains(source));
                assert_eq!(control["seccomp.thread-filters"]["notObserved"], omission);
                assert_eq!(control["threads.final"], json!([41, 42]));
                if let Some(errno) = exe_errno {
                    assert_eq!(control["executable.bound"]["errno"], errno);
                    assert!(control["root.children"]["notObserved"].is_string());
                    assert!(control["arguments"]["notObserved"].is_string());
                } else {
                    assert_eq!(control["executable.bound"], json!([1, 4]));
                }
                if let Some(errno) = inventory_errno {
                    assert_eq!(control["threads.initial"]["errno"], errno);
                } else {
                    assert_eq!(
                        control["threads.initial"],
                        if leader_missing {
                            json!([42])
                        } else {
                            json!([41, 42])
                        }
                    );
                }
                assert!(
                    control
                        .as_object()
                        .unwrap()
                        .keys()
                        .all(|key| !key.starts_with("seccomp.") || key == "seccomp.thread-filters")
                );
                assert!(raw["hexBySha256"].as_object().unwrap().is_empty());
            }
        }
    }
}

#[test]
fn entered_scan_keeps_both_causes_with_root_drift_even_on_generation_bound_or_write_failure() {
    use super::super::observer::{DeliveryFault, exercise_cut_refusal};
    for (crossed, overflow, delivery) in [
        (false, false, None),
        (true, false, None),
        (false, true, None),
        (true, false, Some(DeliveryFault::None)),
        (true, false, Some(DeliveryFault::Broken)),
        (true, false, Some(DeliveryFault::Late)),
    ] {
        for collision in [false, true] {
            if delivery.is_some() && !collision {
                continue;
            }
            let f = Fixture::new();
            let cut = f.cut(true);
            let raw_path = f.tmp.path().join("observed-running.json");
            if collision {
                fs::write(&raw_path, OLD_RAW).unwrap();
            }
            let generations = Cell::new(0);
            let evaluated = Cell::new(0);
            let trace = std::cell::RefCell::new(Vec::new());
            let mut capture = Evidence::new();
            capture.diagnostic = delivery.is_some();
            let result = attest_cut_with_capture(
                capture,
                &cut,
                || {
                    generations.set(generations.get() + 1);
                    let mut current = f.init.clone();
                    if crossed && generations.get() == 2 {
                        current.start_ticks += 1;
                    }
                    Ok(current)
                },
                |_, exact| {
                    assert!(exact);
                    Ok(())
                },
                |ev| {
                    let readback = collect_with_bad_root(
                        &f,
                        &cut,
                        ev,
                        Ok((1, 4)),
                        Ok(BTreeSet::from([41, 42])),
                        |exe, tid, ev| {
                            assert_eq!(exe, (1, 4));
                            trace.borrow_mut().push((tid, "measure"));
                            let first = Cell::new(true);
                            let controlled =
                                (libc::PTRACE_EVENT_STOP << 16) | (libc::SIGTRAP << 8) | 0x7f;
                            let observed = filter_readback(
                                tid,
                                cut.deadline,
                                ev,
                                || {
                                    cut.admit_seize(|| {
                                        trace.borrow_mut().push((tid, "seize"));
                                        Ok(0)
                                    })
                                },
                                || Ok((tid as i32, controlled)),
                                |_| Ok(()),
                                || {
                                    if first.replace(false) {
                                        trace.borrow_mut().push((tid, "admit-size"));
                                        cut.check()
                                    } else {
                                        trace.borrow_mut().push((tid, "refuse-data"));
                                        Cut {
                                            wall_until_ms: 0,
                                            ..cut
                                        }
                                        .check()
                                        .map_err(|e| {
                                            if delivery.is_some() {
                                                invalid(format!(
                                                    "{e}; {}",
                                                    "\u{0001}\\\"🛑".repeat(3000)
                                                ))
                                            } else {
                                                e
                                            }
                                        })
                                    }
                                },
                                || {
                                    trace.borrow_mut().push((tid, "size"));
                                    Ok(1)
                                },
                                |_| panic!("no data request after refusal"),
                                || {
                                    trace.borrow_mut().push((tid, "detach"));
                                    Err(io::Error::from_raw_os_error(libc::EPERM))
                                },
                            )?;
                            Ok(ThreadRead {
                                status: Some(Ok(STATUS.into())),
                                raw: Some(observed.0),
                            })
                        },
                    );
                    if overflow {
                        // Exercise the aggregate source budget, not a per-read cap.
                        ev.value("oversize.fixture", json!("x".repeat(900 * 1024)));
                    }
                    Ok(readback)
                },
                |readback| {
                    evaluated.set(evaluated.get() + 1);
                    readback.evaluate(PRINCIPAL, &policy(), Payload::Receiver, &cut)
                },
            );
            assert_eq!(evaluated.get(), 1);
            assert_eq!(generations.get(), 2);
            assert_eq!(
                *trace.borrow(),
                [
                    (41, "measure"),
                    (41, "seize"),
                    (41, "admit-size"),
                    (41, "size"),
                    (41, "refuse-data"),
                    (41, "detach")
                ]
            );
            let refusal = result.unwrap_err();
            if let Some(delivery) = delivery {
                exercise_cut_refusal(&cut, &f.tmp, &refusal, delivery);
            }
            let error = refusal.to_string();
            assert!(
                error.contains("wall deadline exceeded") && error.contains("detach failed"),
                "{error}"
            );
            assert!(!error.contains("applied mount differs"), "{error}");
            assert_eq!(
                error.contains("crossed generation or bound"),
                crossed || overflow,
                "{error}"
            );
            assert!(!f.tmp.path().join("applied-ready.json").exists());
            if collision {
                assert!(
                    error.contains("running observation archive failed")
                        && error.contains("File exists"),
                    "{error}"
                );
                assert_eq!(fs::read(&raw_path).unwrap(), OLD_RAW);
                continue;
            }
            let raw = f.observed("running");
            let control = &raw["control"];
            assert_eq!(raw["generationStable"], !crossed);
            assert_eq!(raw["captureOverflow"], overflow);
            assert_eq!(raw["sources"]["mountinfo.scripted"], BAD_ROOT);
            assert_eq!(raw["sources"]["device.policy"]["id"], 25);
            assert!(raw["sources"].get("oversize.fixture").is_none());
            assert_eq!(control["seccomp.41.announcedInstructions"], 1);
            assert_eq!(
                control["seccomp.41.dataRequest"]["notObserved"],
                "data admission refused"
            );
            assert!(control.get("seccomp.41.returnedInstructions").is_none());
            assert_eq!(control["seccomp.41.detach"]["errno"], libc::EPERM);
            assert!(control["thread.42"]["notObserved"].is_string());
            assert_eq!(control["threads.final"], json!([41, 42]));
            let predicate = raw["predicateRefusal"]["error"].as_str().unwrap();
            assert!(
                predicate.contains("wall deadline exceeded") && predicate.contains("detach failed")
            );
            assert!(!predicate.contains("crossed generation or bound"));
            assert_eq!(raw["refusal"]["error"], error);
        }
    }
}

#[test]
fn running_collects_later_thread_after_separate_policy_mismatch_but_never_after_unsafe_detach() {
    for detach_failed in [false, true] {
        let f = Fixture::new();
        let cut = f.cut(true);
        let second = Cell::new(false);
        let r = attest_cut(
            &cut,
            || Ok(f.init.clone()),
            |_, _| Ok(()),
            |ev| {
                capture_threads(&BTreeSet::from([41, 42]), true, 41, ev, |id, ev| {
                    if id == 41 && detach_failed {
                        let e = io::Error::from_raw_os_error(libc::EPERM);
                        ev.error("seccomp.41.detach", &e);
                        return Err(e);
                    }
                    ev.critical(&format!("seccomp.{id}.detach"), json!(true));
                    if id == 42 {
                        second.set(true);
                    }
                    let status = if id == 41 {
                        STATUS.replace("NoNewPrivs: 1", "NoNewPrivs: 0")
                    } else {
                        STATUS.into()
                    };
                    ev.value(format!("thread.{id}.status.scripted"), json!(status));
                    Ok(ThreadRead {
                        status: Some(Ok(status)),
                        raw: Some(Ok(FILTER.to_vec())),
                    })
                })
            },
            |data| evaluate_threads(data, PRINCIPAL, &policy().seccomp),
        );
        let err = r.unwrap_err();
        let raw = f.observed("running");
        assert_eq!(second.get(), !detach_failed);
        if detach_failed {
            assert_eq!(err.raw_os_error(), Some(libc::EPERM));
            assert!(raw["control"]["thread.42"]["notObserved"].is_string());
        } else {
            assert!(err.to_string().contains("applied credentials"));
            assert_eq!(raw["control"]["seccomp.42.detach"], true);
            assert_eq!(raw["sources"]["thread.42.status.scripted"], STATUS);
        }
    }
}

#[test]
fn diagnostic_standalone_detach_retains_errno_in_source_and_predicate_archive() {
    let f = Fixture::new();
    let cut = f.cut(true);
    let mut capture = Evidence::new();
    capture.diagnostic = true;
    let controlled = (libc::PTRACE_EVENT_STOP << 16) | (libc::SIGTRAP << 8) | 0x7f;
    let measured = filter_readback(
        41,
        cut.deadline,
        &mut capture,
        || cut.admit_seize(|| Ok(0)),
        || Ok((41, controlled)),
        |_| Ok(()),
        || cut.check(),
        || Ok(1),
        |raw| {
            raw[0] = u64::from_ne_bytes(FILTER.try_into().unwrap());
            Ok(1)
        },
        || Err(io::Error::from_raw_os_error(libc::EPERM)),
    );
    let Err(refusal) = capture.finish(&f.sink, &f.init, &f.observer, true, true, measured) else {
        panic!("failed detach must refuse the cut");
    };
    assert_eq!(
        diagnostic_causes(&refusal),
        vec![(
            "detach",
            io::Error::from_raw_os_error(libc::EPERM).to_string()
        )]
    );
    let raw = f.observed("running");
    assert_eq!(raw["control"]["seccomp.41.detach"]["errno"], libc::EPERM);
    assert_eq!(raw["predicateRefusal"]["errno"], libc::EPERM);
    assert_eq!(raw["refusal"], raw["predicateRefusal"]);
}

#[test]
fn actual_filter_classifier_only_continues_after_verified_stop_and_detach() {
    let controlled = (libc::PTRACE_EVENT_STOP << 16) | (libc::SIGTRAP << 8) | 0x7f;
    let unexpected = (libc::SIGSTOP << 8) | 0x7f;
    for (first_status, can_continue) in [
        (Some(unexpected), false),
        (None, false),
        (Some(controlled), true),
    ] {
        let f = Fixture::new();
        let cut = f.cut(true);
        let seizes = std::cell::RefCell::new(Vec::new());
        let read_at = std::cell::RefCell::new(Vec::new());
        let detached = std::cell::RefCell::new(Vec::new());
        let r = attest_cut(
            &cut,
            || Ok(f.init.clone()),
            |_, _| Ok(()),
            |ev| {
                capture_threads(&BTreeSet::from([41, 42]), true, 41, ev, |tid, ev| {
                    let raw = filter_readback(
                        tid,
                        cut.deadline,
                        ev,
                        || {
                            seizes.borrow_mut().push(tid);
                            Ok(0)
                        },
                        || {
                            (if tid == 41 {
                                first_status
                            } else {
                                Some(controlled)
                            })
                            .map(|status| (tid as i32, status))
                            .ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))
                        },
                        |_| {
                            assert!(tid == 42 || can_continue);
                            Ok(())
                        },
                        || cut.check(),
                        || {
                            read_at.borrow_mut().push(tid);
                            if tid == 41 {
                                Err(invalid("scripted filter size request failure"))
                            } else {
                                Ok(1)
                            }
                        },
                        |raw| {
                            raw[0] = u64::from_ne_bytes(FILTER.try_into().unwrap());
                            Ok(1)
                        },
                        || {
                            detached.borrow_mut().push(tid);
                            Ok(0)
                        },
                    )?;
                    Ok(ThreadRead {
                        status: Some(Ok(STATUS.into())),
                        raw: Some(raw.0),
                    })
                })
            },
            |data| evaluate_threads(data, PRINCIPAL, &policy().seccomp),
        );
        assert!(r.is_err());
        let recorded = f.observed("running");
        let control = &recorded["control"];
        assert_eq!(
            *seizes.borrow(),
            if can_continue { vec![41, 42] } else { vec![41] }
        );
        assert_eq!(*seizes.borrow(), *detached.borrow());
        assert_eq!(read_at.borrow().len(), if can_continue { 2 } else { 0 });
        assert_eq!(control["seccomp.41.detach"], true);
        assert_eq!(control["seccomp.41.waitStatus"], json!(first_status));
        if can_continue {
            assert!(control["seccomp.41"]["error"].is_string());
            assert_eq!(control["seccomp.42.detach"], true);
        } else {
            assert!(control["seccomp.41.stop"]["error"].is_string());
            assert!(control["thread.42"]["notObserved"].is_string());
        }
        assert!(!f.tmp.path().join("applied-ready.json").exists());
    }
}

#[test]
fn staged_filter_admission_is_cut_wide_but_attempted_read_failure_is_not() {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum First {
        SizeRefused,
        DataRefused,
        AdmissionAndDetachRefused,
        CompoundWithCrossedGenerationAndArchiveCollision,
        DataReadFailed,
        ReadSucceededDetachRefused,
        IdentityRefused,
    }
    for first in [
        First::SizeRefused,
        First::DataRefused,
        First::AdmissionAndDetachRefused,
        First::CompoundWithCrossedGenerationAndArchiveCollision,
        First::DataReadFailed,
        First::ReadSucceededDetachRefused,
        First::IdentityRefused,
    ] {
        let f = Fixture::new();
        let cut = f.cut(true);
        let controlled = (libc::PTRACE_EVENT_STOP << 16) | (libc::SIGTRAP << 8) | 0x7f;
        let trace = std::cell::RefCell::new(Vec::new());
        let entries = Cell::new(0);
        let evaluated = Cell::new(false);
        let detach_fails = matches!(
            first,
            First::AdmissionAndDetachRefused
                | First::CompoundWithCrossedGenerationAndArchiveCollision
                | First::ReadSucceededDetachRefused
        );
        let collision = first == First::CompoundWithCrossedGenerationAndArchiveCollision;
        let target = f.tmp.path().join("observed-running.json");
        if collision {
            fs::write(&target, b"existing protected member").unwrap();
        }
        let result = attest_cut(
            &cut,
            || {
                entries.set(entries.get() + 1);
                let mut current = f.init.clone();
                if collision && entries.get() == 2 {
                    current.start_ticks += 1;
                }
                Ok(current)
            },
            |_, _| Ok(()),
            |ev| {
                ev.value("mountinfo.scripted", json!(BAD_ROOT));
                ev.value("device.policy.scripted", json!({"id":25}));
                capture_threads(&BTreeSet::from([41, 42]), true, 41, ev, |tid, ev| {
                    trace.borrow_mut().push((tid, "measure"));
                    let gates = Cell::new(0);
                    let raw = filter_readback(
                        tid,
                        cut.deadline,
                        ev,
                        || {
                            cut.admit_seize(|| {
                                trace.borrow_mut().push((tid, "seize"));
                                Ok(0)
                            })
                        },
                        || Ok((tid as i32, controlled)),
                        |_| {
                            trace.borrow_mut().push((tid, "identity"));
                            if tid == 41 && first == First::IdentityRefused {
                                Err(invalid("scripted exact thread identity changed"))
                            } else {
                                Ok(())
                            }
                        },
                        || {
                            let gate = gates.get();
                            gates.set(gate + 1);
                            trace.borrow_mut().push((
                                tid,
                                if gate == 0 {
                                    "admit-size"
                                } else {
                                    "admit-data"
                                },
                            ));
                            let refuse = tid == 41
                                && match first {
                                    First::SizeRefused => gate == 0,
                                    First::DataRefused
                                    | First::AdmissionAndDetachRefused
                                    | First::CompoundWithCrossedGenerationAndArchiveCollision => {
                                        gate == 1
                                    }
                                    _ => false,
                                };
                            // Simulate an observed wall expiry once, with
                            // monotonic headroom and any later sample passing.
                            Cut {
                                wall_until_ms: if refuse { 0 } else { u64::MAX },
                                ..cut
                            }
                            .check()
                        },
                        || {
                            trace.borrow_mut().push((tid, "size"));
                            Ok(1)
                        },
                        |raw| {
                            trace.borrow_mut().push((tid, "data"));
                            if tid == 41 && first == First::DataReadFailed {
                                Err(io::Error::from_raw_os_error(libc::EIO))
                            } else {
                                raw[0] = u64::from_ne_bytes(FILTER.try_into().unwrap());
                                Ok(1)
                            }
                        },
                        || {
                            trace.borrow_mut().push((tid, "detach"));
                            if tid == 41 && detach_fails {
                                Err(io::Error::from_raw_os_error(libc::EPERM))
                            } else {
                                Ok(0)
                            }
                        },
                    )?;
                    Ok(ThreadRead {
                        status: Some(Ok(STATUS.into())),
                        raw: Some(raw.0),
                    })
                })
            },
            |data| {
                evaluated.set(true);
                evaluate_threads(data, PRINCIPAL, &policy().seccomp)
            },
        );
        let refusal = result.unwrap_err();
        let second = first == First::DataReadFailed;
        let mut expected = vec![(41, "measure"), (41, "seize"), (41, "identity")];
        if first != First::IdentityRefused {
            expected.push((41, "admit-size"));
        }
        if !matches!(first, First::IdentityRefused | First::SizeRefused) {
            expected.extend([(41, "size"), (41, "admit-data")]);
        }
        if matches!(
            first,
            First::DataReadFailed | First::ReadSucceededDetachRefused
        ) {
            expected.push((41, "data"));
        }
        expected.push((41, "detach"));
        if second {
            expected.extend([
                (42, "measure"),
                (42, "seize"),
                (42, "identity"),
                (42, "admit-size"),
                (42, "size"),
                (42, "admit-data"),
                (42, "data"),
                (42, "detach"),
            ]);
            assert_eq!(refusal.raw_os_error(), Some(libc::EIO));
        }
        assert_eq!(*trace.borrow(), expected, "{first:?}");
        assert_eq!(evaluated.get(), second);
        assert_eq!(entries.get(), 2);
        assert!(
            cut.check().is_ok(),
            "refused acquisition must not resume after recovery"
        );
        if detach_fails && first != First::ReadSucceededDetachRefused {
            let text = refusal.to_string();
            assert!(
                text.contains("wall deadline exceeded") && text.contains("detach failed"),
                "{text}"
            );
        }
        if collision {
            let text = refusal.to_string();
            assert!(
                text.contains("archive failed") && text.contains("crossed generation"),
                "{text}"
            );
            assert_eq!(fs::read(&target).unwrap(), b"existing protected member");
            continue;
        }
        let raw = f.observed("running");
        let control = &raw["control"];
        assert_eq!(raw["init"], json!(f.init));
        assert_eq!(raw["observer"], json!(f.observer));
        assert_eq!(raw["generationStable"], true);
        assert_eq!(raw["sources"]["mountinfo.scripted"], BAD_ROOT);
        assert_eq!(raw["sources"]["device.policy.scripted"]["id"], 25);
        assert!(raw["refusal"]["error"].is_string());
        assert_eq!(control["thread.42"]["notObserved"].is_string(), !second);
        if detach_fails {
            assert_eq!(control["seccomp.41.detach"]["errno"], libc::EPERM);
        } else {
            assert_eq!(control["seccomp.41.detach"], true);
        }
        match first {
            First::SizeRefused => {
                assert!(control["seccomp.41.sizeAdmission"]["error"].is_string());
                assert!(control["seccomp.41.sizeRequest"]["notObserved"].is_string());
                assert!(control.get("seccomp.41.announcedInstructions").is_none());
            }
            First::DataRefused | First::AdmissionAndDetachRefused => {
                assert_eq!(control["seccomp.41.announcedInstructions"], 1);
                assert!(control["seccomp.41.dataAdmission"]["error"].is_string());
                assert!(control["seccomp.41.dataRequest"]["notObserved"].is_string());
                assert!(control.get("seccomp.41.returnedInstructions").is_none());
            }
            First::DataReadFailed => {
                assert_eq!(
                    control["seccomp.41.returnedInstructions"]["errno"],
                    libc::EIO
                );
                assert_eq!(control["seccomp.42.detach"], true);
            }
            First::ReadSucceededDetachRefused => {
                assert_eq!(control["seccomp.41.returnedInstructions"], 1);
                assert_eq!(
                    raw["sources"]["seccomp.41"]["sha256"],
                    crate::digest(FILTER)
                );
            }
            First::IdentityRefused => assert!(control["seccomp.41.safety"]["error"].is_string()),
            First::CompoundWithCrossedGenerationAndArchiveCollision => unreachable!(),
        }
    }
}

#[test]
fn collection_cutoff_is_checked_at_the_seize_boundary() {
    let f = Fixture::new();
    let cut = f.cut(true);
    let result = attest_cut(
        &cut,
        || Ok(f.init.clone()),
        |_, _| Ok(()),
        |ev| {
            filter_readback(
                41,
                Instant::now() - Duration::from_secs(1),
                ev,
                || panic!("expired collection must not seize"),
                || panic!("must not interrupt"),
                |_| panic!("not stopped"),
                || panic!("must not admit a filter request"),
                || panic!("must not read the filter size"),
                |_| panic!("must not read filter data"),
                || panic!("nothing to detach"),
            )
        },
        |_| Ok(()),
    );
    assert!(result.is_err());
    let seen = f.observed("running");
    assert!(seen["control"]["seccomp.41.seize"]["error"].is_string());
    assert!(seen["control"].get("seccomp.41.detach").is_none());
}

#[test]
fn early_refusal_is_bound_and_never_calls_collection() {
    let f = Fixture::new();
    let cut = f.cut(true);
    let samples = Cell::new(0);
    let r = attest_cut(
        &cut,
        || {
            let mut g = f.init.clone();
            g.start_ticks += samples.get();
            samples.set(samples.get() + 1);
            Ok(g)
        },
        |ev, exact| {
            assert!(exact);
            ev.critical("entry.running.stream", json!({"bytes":17,"eof":true}));
            ev.guard(
                "entry.running.marker",
                Err(invalid("scripted malformed marker")),
            )
        },
        |_| -> io::Result<()> { panic!("must not sample a refused entry") },
        |_| Ok(()),
    );
    assert!(r.unwrap_err().to_string().contains("crossed generation"));
    let raw = f.observed("running");
    assert_eq!(raw["generationStable"], false);
    assert!(raw["control"]["applied"]["notObserved"].is_string());
    assert_eq!(raw["control"]["entry.running.stream"]["eof"], true);
    assert_eq!(
        raw["predicateRefusal"]["error"],
        "scripted malformed marker"
    );
}

#[test]
fn rooted_argument_capture_redacts_unknown_values_and_directory_open_refuses_fifo() {
    let f = Fixture::new();
    let dir = f.tmp.path();
    fs::write(dir.join("cmdline"), b"unknown\0private-arg\0").unwrap();
    fs::write(dir.join("environ"), b"PASSWORD=private-secret\0").unwrap();
    let fifo = dir.join("export");
    let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let error = path_directory(&fifo, false).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ENOTDIR));
    let cut = f.cut(true);
    let r = attest_cut(
        &cut,
        || Ok(f.init.clone()),
        |_, _| Ok(()),
        |ev| checked_arguments(dir, ev, super::super::oci::Payload::Receiver),
        |_| Ok(()),
    );
    assert!(r.is_err());
    let raw = f.observed("running");
    assert_eq!(raw["sources"]["environ"]["redacted"], true);
    assert_eq!(raw["sources"]["cmdline"]["redacted"], true);
    let text = raw.to_string();
    assert!(!text.contains("private-secret"));
    assert!(!text.contains("private-arg"));
}

#[test]
fn root_fd_and_mount_row_must_agree_as_well_as_all_three_flags() {
    let raw = "23 22 7:42 / / ro,nosuid,nodev - squashfs /dev/loop42 ro\n";
    let root = LeafIdentity {
        device: libc::makedev(7, 42),
        inode: 1,
        mount_id: 23,
    };
    let flags = libc::ST_RDONLY | libc::ST_NOSUID | libc::ST_NODEV;
    assert!(root_readback(raw, &root, flags).is_ok());
    assert!(root_readback(raw, &root, flags & !libc::ST_NODEV).is_err());
    assert!(root_readback(&raw.replace("7:42", "7:13"), &root, flags).is_err());
    assert!(root_readback(&raw.replace("23 22", "24 22"), &root, flags).is_err());
}
