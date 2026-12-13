use super::{
    super::{
        Cleanup, Cuts, custody, publish, run,
        tests::{generation, private_sink, read},
    },
    *,
};
use crate::direct_runc::{
    HandoffSchedule,
    wait::prove_wait_rights,
};
use std::{
    cell::{Cell, RefCell},
    io::Read,
    os::{fd::AsRawFd, unix::net::UnixStream},
    time::Duration,
};

fn horizon() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloseCase {
    Nonzero,
    ChangedGrant,
    WallExpiry,
    MonotonicExpiry,
    AdmittedNoReap,
    SignalFailure,
    AdmittedReap,
}

struct ChildProbe {
    case: CloseCase,
    retirement_poll: Option<io::Result<Option<ExitStatus>>>,
    polls: usize,
    signals: usize,
    wires_closed: usize,
    trace: RefCell<Vec<&'static str>>,
}

impl ChildProbe {
    fn new(case: CloseCase) -> Self {
        Self {
            case,
            retirement_poll: None,
            polls: 0,
            signals: 0,
            wires_closed: 0,
            trace: RefCell::new(vec![]),
        }
    }

    fn close(&mut self) -> DiagnosticClose {
        self.close_by(horizon())
    }

    fn close_by(&mut self, by: Instant) -> DiagnosticClose {
        let case = self.case;
        let initially_expired = Instant::now() >= by;
        let grant_reads = Cell::new(0);
        let expires = Cell::new(false);
        let schedule = HandoffSchedule {
            start_at_ms: 1,
            launch_until_ms: 30,
            max_run_ms: 10,
            cleanup_until_ms: 60,
        };
        let close = diagnostic_close(
            self,
            by,
            Some(|signal_by| {
                custody::checked_cleanup(
                    || {
                        custody::cleanup_clock(
                            schedule,
                            || {
                                let elapsed = expires.get() && case == CloseCase::MonotonicExpiry;
                                crate::direct_runc::within(if elapsed {
                                    Instant::now()
                                } else {
                                    signal_by
                                })
                            },
                            || {
                                Ok(if expires.get() && case == CloseCase::WallExpiry {
                                    60
                                } else {
                                    4
                                })
                            },
                        )
                    },
                    &crate::digest(b"selected grant"),
                    || {
                        grant_reads.set(grant_reads.get() + 1);
                        Ok(if case == CloseCase::ChangedGrant {
                            b"changed grant".to_vec()
                        } else {
                            b"selected grant".to_vec()
                        })
                    },
                    |raw| {
                        assert_eq!(raw, b"selected grant");
                        // Authority was present at entry, but not at the effect edge.
                        expires.set(true);
                        Ok(())
                    },
                )
            }),
        );
        assert_eq!(
            grant_reads.get(),
            usize::from(case != CloseCase::Nonzero && !initially_expired)
        );
        close
    }
}

impl DiagnosticChild for ChildProbe {
    fn close_wire(&mut self) {
        self.wires_closed += 1;
        self.trace.borrow_mut().push("close-wire");
    }

    fn poll_exit(&mut self) -> io::Result<Option<ExitStatus>> {
        self.trace.borrow_mut().push("poll");
        if let Some(result) = self.retirement_poll.take() {
            return result;
        }
        self.polls += 1;
        match (self.case, self.polls) {
            (CloseCase::Nonzero, 1) => Ok(Some(ExitStatus::from_raw(7 << 8))),
            (_, 1) => Err(invalid("injected initial passive poll failure")),
            (_, 2) => Ok(None),
            (CloseCase::AdmittedReap, 3) => Ok(Some(ExitStatus::from_raw(libc::SIGKILL))),
            (CloseCase::AdmittedNoReap | CloseCase::SignalFailure, 3) => {
                Err(invalid("injected final reap failure"))
            }
            _ => panic!("unexpected repeated poll"),
        }
    }

    fn signal(&mut self) -> io::Result<()> {
        assert_eq!(self.polls, 2, "force targets the same still-unreaped child");
        self.trace.borrow_mut().push("signal");
        self.signals += 1;
        if self.case == CloseCase::SignalFailure {
            Err(invalid("signal returned refusal"))
        } else {
            Ok(())
        }
    }
}

#[test]
fn arm_refusal_and_containment_gate_the_retained_child_at_the_force_edge() {
    for case in [
        CloseCase::Nonzero,
        CloseCase::ChangedGrant,
        CloseCase::WallExpiry,
        CloseCase::MonotonicExpiry,
        CloseCase::AdmittedNoReap,
        CloseCase::SignalFailure,
        CloseCase::AdmittedReap,
    ] {
        let (force, reaped, signals, detail) = match case {
            CloseCase::Nonzero => ("not-needed", true, 0, "exit status: 7"),
            CloseCase::ChangedGrant => (
                "refused-before-issue",
                false,
                0,
                "no exact separate cleanup grant",
            ),
            CloseCase::WallExpiry => ("refused-before-issue", false, 0, "cleanup window closed"),
            CloseCase::MonotonicExpiry => ("refused-before-issue", false, 0, "deadline"),
            CloseCase::AdmittedNoReap => ("attempted", false, 1, "injected final reap failure"),
            CloseCase::SignalFailure => ("attempted", false, 1, "signal returned refusal"),
            CloseCase::AdmittedReap => ("attempted", true, 1, "SIGKILL"),
        };
        let assert_close = |child: &ChildProbe, close: DiagnosticClose| {
            assert_eq!(child.wires_closed, 1);
            assert_eq!(child.signals, signals, "{case:?}");
            let report = json!(close);
            assert_eq!(report["force"]["status"], force);
            assert!(report.to_string().contains(detail), "{report}");
            assert_eq!(close.reaped, reaped);
            assert!(
                !close.zero_exit,
                "passive nonzero or forced reap is not natural"
            );
        };

        let mut child = ChildProbe::new(case);
        let mut setup_close = None;
        let e = arm_or_close(
            Err(invalid("injected Arm rejection")),
            &mut setup_close,
            || child.close(),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("Arm rejection") && e.contains(detail), "{e}");
        assert_close(&child, setup_close.unwrap());

        let mut child = ChildProbe::new(case);
        let mut observed = None;
        let result = contain_scope(
            &mut child,
            |child| {
                let result = child.close();
                let reaped = result.reaped;
                observed = Some(result);
                reaped
            },
            |child| {
                child.trace.borrow_mut().push("independent-cutoff");
                Ok(())
            },
            |child| {
                child.trace.borrow_mut().push("finish");
                Ok(())
            },
        );
        assert_eq!(result.is_ok(), reaped);
        let trace = child.trace.borrow();
        assert_eq!(
            trace
                .iter()
                .filter(|&&call| call == "independent-cutoff")
                .count(),
            1
        );
        assert_eq!(
            trace.iter().filter(|&&call| call == "finish").count(),
            usize::from(reaped)
        );
        drop(trace);
        assert_close(&child, observed.unwrap());
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TransferCase {
    WaitFailed,
    LateSettlement,
    MissingInit,
    CrossedInit,
    NoWaitRights,
    ZeroCollision,
    NonzeroCollision,
    Adopted,
}

fn still_owned(peer: &UnixStream) {
    assert_eq!(
        (&*peer).read(&mut [0]).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

struct Transfer<'a> {
    case: TransferCase,
    sink: &'a File,
    waiter: DiagnosticWaitOwner,
    original: Option<OwnedFd>,
    peer: &'a UnixStream,
    bound: Option<InitGeneration>,
    record: CreateAccounting,
    calls: &'a RefCell<Vec<&'static str>>,
}

impl Transfer<'_> {
    fn read_init(case: TransferCase) -> io::Result<InitGeneration> {
        match case {
            TransferCase::MissingInit => Err(invalid("protected init record missing")),
            _ => Ok(generation(12)),
        }
    }

    fn prove(
        case: TransferCase,
        wanted: i32,
        calls: &RefCell<Vec<&'static str>>,
        waiter: &mut DiagnosticWaitOwner,
        init: InitGeneration,
    ) -> io::Result<()> {
        waiter.bind_received_with(init, |init, original| {
            calls.borrow_mut().push("borrow");
            assert_eq!(
                original.as_raw_fd(),
                wanted,
                "not a replacement or duplicate"
            );
            prove_wait_rights(
                init,
                original,
                || Ok(Some(init.pid)),
                || {
                    let mut current = init.clone();
                    if case == TransferCase::CrossedInit {
                        current.start_ticks += 1;
                    }
                    Ok(current)
                },
                |fd, pid| {
                    assert_eq!((fd.as_raw_fd(), pid), (wanted, init.pid));
                    calls.borrow_mut().push("retain-wait");
                    if case == TransferCase::NoWaitRights {
                        Err(io::Error::from_raw_os_error(libc::ECHILD))
                    } else {
                        Ok(())
                    }
                },
            )
        })
    }
}

impl Fixture for Transfer<'_> {
    fn preflight(&mut self) -> io::Result<InitGeneration> {
        Ok(generation(11))
    }

    fn create(&mut self) -> io::Result<InitGeneration> {
        self.calls.borrow_mut().push("create");
        let original = self.original.take().unwrap();
        let wanted = original.as_raw_fd();
        let case = self.case;
        self.record.post_accept(
            &mut self.waiter,
            &mut self.bound,
            original,
            self.sink,
            || {
                self.calls.borrow_mut().push("cli-wait");
                still_owned(self.peer);
                match case {
                    TransferCase::WaitFailed | TransferCase::LateSettlement => {
                        Err(invalid("CLI wait clock refused"))
                    }
                    TransferCase::NonzeroCollision => Ok(ExitStatus::from_raw(9 << 8)),
                    _ => Ok(ExitStatus::from_raw(0)),
                }
            },
            || {
                self.calls.borrow_mut().push("cli-group");
                Ok(true)
            },
            || Self::read_init(case),
            |w, init| Self::prove(case, wanted, self.calls, w, init),
        )
    }

    fn observe(
        &mut self,
        phase: Phase,
        _: &InitGeneration,
        _: SupervisorCut,
    ) -> io::Result<String> {
        assert_eq!(
            self.case,
            TransferCase::Adopted,
            "no Held after any Create refusal"
        );
        assert_eq!(phase, Phase::Held);
        self.calls.borrow_mut().push("held");
        Err(invalid(
            "stop inert fixture at Held; other controls exercise protected readback and Start",
        ))
    }

    fn read_member(&self, _: &str) -> io::Result<Vec<u8>> {
        panic!("no member readback from refused Held")
    }

    fn start(&mut self, _: &InitGeneration) -> io::Result<()> {
        panic!("no Start after Create or Held refusal")
    }

    fn dispose(&mut self, mode: Disposal) -> Disposition {
        assert_eq!(mode, Disposal::Contain);
        self.calls.borrow_mut().push("dispose");
        still_owned(self.peer);
        if self.case == TransferCase::LateSettlement {
            let wanted = self.waiter.inert_pending_fd().unwrap();
            self.record.at_cutoff_settlement(
                ExitStatus::from_raw(libc::SIGKILL),
                &mut self.waiter,
                &mut self.bound,
                || Self::read_init(self.case),
                |w, init| Self::prove(self.case, wanted, self.calls, w, init),
            );
        }
        // Calling the actual owner while unbound must refuse before waitid.
        if self.bound.is_none() {
            assert!(
                self.waiter
                    .collect_ready()
                    .unwrap_err()
                    .to_string()
                    .contains("no exact init wait rights")
            );
        } else {
            assert_eq!(self.bound, Some(generation(12)));
            assert!(self.waiter.inert_pending_fd().is_none());
        }
        Disposition {
            cleanup: Cleanup::Unresolved("inert fixture retains scratch, no synthetic reap".into()),
            create_accounting: Some(std::mem::take(&mut self.record)),
            contained: true,
            ..Disposition::default()
        }
    }
}

impl Drop for Transfer<'_> {
    fn drop(&mut self) {
        still_owned(self.peer);
        assert!(!archive::absent(self.sink, "diagnostic-abort.json").unwrap());
        assert!(!archive::absent(self.sink, "diagnostic-outcome.json").unwrap());
        self.calls.borrow_mut().push("terminal-drop");
    }
}

#[test]
fn authenticated_transfer_survives_create_wait_binding_and_reporting_failures() {
    for case in [
        TransferCase::WaitFailed,
        TransferCase::LateSettlement,
        TransferCase::MissingInit,
        TransferCase::CrossedInit,
        TransferCase::NoWaitRights,
        TransferCase::ZeroCollision,
        TransferCase::NonzeroCollision,
        TransferCase::Adopted,
    ] {
        let tmp = private_sink();
        let sink = File::open(tmp.path()).unwrap();
        let cli_record = tmp.path().join("diagnostic-create-cli.json");
        let collision = matches!(
            case,
            TransferCase::ZeroCollision | TransferCase::NonzeroCollision
        );
        if collision {
            archive::save(&sink, "diagnostic-create-cli.json", b"collision sentinel").unwrap();
        }
        let calls = RefCell::new(vec![]);
        let (original, peer) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        let err = run(
            Transfer {
                case,
                sink: &sink,
                waiter: DiagnosticWaitOwner::inert(generation(11), sink.try_clone().unwrap()),
                original: Some(original.into()),
                peer: &peer,
                bound: None,
                record: CreateAccounting::default(),
                calls: &calls,
            },
            &sink,
            horizon(),
            u64::MAX,
            Readback::Protected,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            (&peer).read(&mut [0]).unwrap(),
            0,
            "drop at terminal return"
        );
        let events = calls.into_inner();
        let count = |op| events.iter().filter(|&&call| call == op).count();
        assert_eq!(
            (
                count("create"),
                count("cli-wait"),
                count("dispose"),
                count("terminal-drop")
            ),
            (1, 1, 1, 1)
        );
        assert_eq!(events.last(), Some(&"terminal-drop"));
        assert_eq!(count("held"), usize::from(case == TransferCase::Adopted));
        let abort = read(&tmp, "diagnostic-abort.json");
        assert_eq!(abort, read(&tmp, "diagnostic-outcome.json"));
        assert!(!tmp.path().join("diagnostic-start-intent.json").exists());
        assert!(!tmp.path().join("exit.json").exists());
        assert!(!tmp.path().join("reap.json").exists());
        let record = &abort["createAccounting"];
        let validated = matches!(
            case,
            TransferCase::LateSettlement
                | TransferCase::ZeroCollision
                | TransferCase::NonzeroCollision
                | TransferCase::Adopted
        );
        assert_eq!(
            record["bind"]["status"],
            if validated { "validated" } else { "pending" }
        );
        assert_eq!(
            count("borrow"),
            usize::from(!matches!(
                case,
                TransferCase::WaitFailed | TransferCase::MissingInit
            ))
        );
        assert_eq!(
            count("retain-wait"),
            usize::from(validated || case == TransferCase::NoWaitRights)
        );
        if collision {
            assert_eq!(std::fs::read(cli_record).unwrap(), b"collision sentinel");
            assert!(
                err.contains("diagnostic-create-cli.json archive failed"),
                "{err}"
            );
            assert_eq!(
                record["normalStatus"]["code"],
                if case == TransferCase::ZeroCollision {
                    0
                } else {
                    9
                }
            );
            if case == TransferCase::NonzeroCollision {
                assert!(err.contains("status not successful"), "{err}");
            }
        }
        if matches!(
            case,
            TransferCase::WaitFailed | TransferCase::LateSettlement
        ) {
            assert!(!tmp.path().join("diagnostic-create-cli.json").exists());
            assert!(record["normalStatus"].is_null());
            assert!(err.contains("CLI wait clock refused"), "{err}");
            if case == TransferCase::LateSettlement {
                assert_eq!(record["scopedCutoffStatus"]["signal"], libc::SIGKILL);
            }
        }
    }
}

#[test]
fn passive_retirement_reports_only_observed_exit_then_publishes_actual_containment() {
    for (passive, by, before, passive_error, after, signals, reaped) in [
        (
            Some(Err(invalid("injected retirement poll failure"))),
            horizon(),
            "not-requested",
            Some("injected retirement poll failure"),
            "attempted",
            1,
            true,
        ),
        (
            Some(Ok(None)),
            Instant::now(),
            "not-requested",
            Some("deadline"),
            "refused-before-issue",
            0,
            false,
        ),
        (None, horizon(), "not-needed", None, "not-needed", 0, true),
    ] {
        let mut child = ChildProbe::new(if passive.is_some() {
            CloseCase::AdmittedReap
        } else {
            CloseCase::Nonzero
        });
        child.retirement_poll = passive;
        let mut state = (child, None);
        let mut d = retire_or_contain(
            &mut state,
            Disposal::Retire,
            |(child, observed)| {
                let result = verify_observer_retirement(child, by, observed);
                assert_eq!(child.signals, 0, "passive verification must not signal");
                assert_eq!(observed.as_ref().unwrap().reaped, before == "not-needed");
                result
            },
            |state| {
                contain_scope(
                    state,
                    |(child, observed)| {
                        close_observer_for_containment(observed, || child.close_by(by))
                    },
                    |(child, _)| {
                        child.trace.borrow_mut().push("cutoff");
                        Ok(())
                    },
                    |(child, _)| {
                        child.trace.borrow_mut().push("exact-finish");
                        Ok(())
                    },
                )
            },
            |_| panic!("passive verification did not succeed"),
        );
        d.observer_close = state.1;
        let tmp = private_sink();
        let sink = File::open(tmp.path()).unwrap();
        let returned = publish(&sink, Readback::Protected, None, &Cuts::default(), None, d)
            .unwrap_err()
            .to_string();
        assert!(returned.contains("natural retirement refused"));
        assert!(returned.contains(&format!(r#""status":"{before}""#)));
        assert!(returned.contains(&format!(r#""status":"{after}""#)));
        assert_eq!(state.0.signals, signals);
        for member in ["diagnostic-abort.json", "diagnostic-outcome.json"] {
            let record = read(&tmp, member);
            assert_eq!(record["retirementVerification"]["status"], "refused");
            let reason = record["retirementVerification"]["reason"].as_str().unwrap();
            let initial: serde_json::Value = serde_json::from_str(
                reason
                    .strip_prefix("observer did not exit naturally: ")
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(initial["force"]["status"], before);
            assert_eq!(initial["reaped"], before == "not-needed");
            assert!(!initial["zeroExit"].as_bool().unwrap());
            if let Some(detail) = passive_error {
                assert!(initial["passiveError"].as_str().unwrap().contains(detail));
            } else {
                assert!(initial["passiveError"].is_null());
            }
            assert_eq!(record["observerClosure"]["force"]["status"], after);
            assert_eq!(record["observerClosure"]["reaped"], reaped);
            assert_eq!(record["cleanupConfirmed"], reaped);
        }
        let trace = state.0.trace.borrow();
        let expected: &[&str] = match after {
            "attempted" => &[
                "close-wire",
                "poll",
                "close-wire",
                "poll",
                "poll",
                "signal",
                "poll",
                "cutoff",
                "exact-finish",
            ],
            "refused-before-issue" => &["close-wire", "poll", "close-wire", "poll", "poll", "cutoff"],
            "not-needed" => &["close-wire", "poll", "cutoff", "exact-finish"],
            _ => unreachable!(),
        };
        assert_eq!(trace.as_slice(), expected);
    }
}

#[test]
fn retirement_refusal_exact_finish_and_both_write_boundaries_are_independent() {
    for finish_ok in [true, false] {
        for (abort_collision, final_collision) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let tmp = private_sink();
            let sink = File::open(tmp.path()).unwrap();
            let abort = "diagnostic-abort.json";
            let outcome = "diagnostic-outcome.json";
            for (name, collision) in [(abort, abort_collision), (outcome, final_collision)] {
                if collision {
                    archive::save(&sink, name, b"collision sentinel").unwrap();
                }
            }
            let mut trace = vec![];
            let disposition = retire_or_contain(
                &mut trace,
                Disposal::Retire,
                |s| {
                    s.push("terminal-verification");
                    Err(invalid("terminal verification refused"))
                },
                |s| {
                    contain_scope(
                        s,
                        |s| {
                            s.push("observer-reaped");
                            true
                        },
                        |s| {
                            s.push("cutoff");
                            Ok(())
                        },
                        |s| {
                            s.push("exact-finish");
                            if finish_ok {
                                Ok(())
                            } else {
                                Err(invalid("exact finish postcheck refused"))
                            }
                        },
                    )
                },
                |_| panic!("do not finish twice"),
            );
            assert_eq!(
                trace,
                [
                    "terminal-verification",
                    "observer-reaped",
                    "cutoff",
                    "exact-finish"
                ]
            );
            let returned = publish(
                &sink,
                Readback::Protected,
                Some(&generation(11)),
                &Cuts {
                    held: Some("held".into()),
                    running: Some("running".into()),
                },
                None,
                disposition,
            )
            .unwrap_err()
            .to_string();
            assert!(
                returned.contains("terminal verification refused"),
                "{returned}"
            );
            assert_eq!(
                returned.contains("postcheck refused"),
                !finish_ok,
                "{returned}"
            );
            let cleanup = if finish_ok { "confirmed" } else { "unresolved" };
            assert!(
                returned.contains(&format!("scoped disposal {cleanup}")),
                "{returned}"
            );
            for (name, collision) in [(abort, abort_collision), (outcome, final_collision)] {
                assert_eq!(
                    returned.contains(&format!("{name} archive failed")),
                    collision,
                    "{returned}"
                );
                if collision {
                    assert_eq!(
                        std::fs::read(tmp.path().join(name)).unwrap(),
                        b"collision sentinel"
                    );
                } else {
                    let record = read(&tmp, name);
                    assert_eq!(record["retirementVerification"]["status"], "refused");
                    assert_eq!(
                        record["retirementVerification"]["reason"],
                        "terminal verification refused"
                    );
                    assert_eq!(record["scopedDisposal"], cleanup);
                    assert_eq!(record["cleanupConfirmed"], finish_ok);
                    assert_eq!(record["heldAppliedSha256"], "held");
                    assert_eq!(record["runningAppliedSha256"], "running");
                    assert_eq!(record["detachInferred"], false);
                    if name == outcome && abort_collision {
                        assert_eq!(record["failedWrites"][0]["member"], abort);
                    }
                }
            }
            assert_eq!(
                trace.len(),
                4,
                "write failures cannot cause an effect replay"
            );
        }
    }
}
