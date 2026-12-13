use super::*;
use crate::direct_runc::observer::{Reply, Request, issue_cut};

const SECOND: u64 = 1_000_000_000;
fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

#[test]
fn actual_transport_deadline_is_not_translated_even_under_asymmetric_samples() {
    let base = Instant::now();
    let limit = SupervisorCut::new(base + ms(3000), u64::MAX);
    let ns = 10 * SECOND;
    let mut actual = None;
    let reply = issue_cut(
        limit,
        |limit| CutDeadline::encode_at(limit.reply_by(), ns, base + ms(800)),
        |cut| Request::Ready { cut },
        |request, io_deadline| {
            let Request::Ready { cut } = request else {
                panic!("wrong request")
            };
            actual = Some(io_deadline);
            assert_eq!(cut.0, ns + 2_200_000_000);
            // Independent sender and receiver gaps (each larger than reserve).
            let peer = cut
                .budget_at(base + ms(850), ns + 1_650_000_000, base + ms(4000))
                .unwrap();
            assert_eq!(peer.reply, base + ms(1400));
            assert_eq!(peer.collect, base + ms(900));
            assert!(peer.collect < io_deadline - CUT_RESERVE);
            // V3 translated the transport deadline independently and could
            // extend the child's admission past that actual parent wait.
            let old_wire = CutDeadline(ns + 3 * SECOND);
            let old_io = old_wire
                .budget_at(base, ns + 800_000_000, base + ms(4000))
                .unwrap()
                .reply;
            let old_peer = old_wire
                .budget_at(base, ns, base + ms(4000))
                .unwrap()
                .collect;
            assert!(old_peer > old_io);
            Ok(Reply::Pending)
        },
    )
    .unwrap();
    assert!(matches!(reply, Reply::Pending));
    assert_eq!(actual, Some(base + ms(3000)));
}

#[test]
fn short_cap_expiry_insufficient_reserve_and_overflow_never_mint_time() {
    let base = Instant::now();
    let ns = 10 * SECOND;
    let limit = SupervisorCut::new(base + ms(1000), u64::MAX);
    assert_eq!(limit.reply_by(), base + ms(1000));
    let refused = issue_cut(
        limit,
        |limit| CutDeadline::encode_at(limit.reply_by(), ns, base + ms(500)),
        |_| panic!("unusable bound encoded"),
        |_, _| panic!("unusable bound dispatched"),
    );
    assert!(refused.is_err());
    assert!(CutDeadline::encode_at(base, ns, base).is_err());
    assert!(CutDeadline::encode_at(base + ms(1000), u64::MAX, base).is_err());
    let wire = CutDeadline::encode_at(limit.reply_by(), ns, base).unwrap();
    assert!(
        wire.budget_at(base + ms(500), ns + 500_000_000, base + ms(3000))
            .is_err()
    );
    assert!(
        wire.budget_at(base + ms(1000), ns + SECOND, base + ms(3000))
            .is_err()
    );
    assert!(
        wire.budget_at(base + ms(1001), ns + SECOND + 1, base + ms(3000))
            .is_err()
    );
    assert!(
        wire.budget_at(base, ns - 3 * SECOND, base + ms(3000))
            .is_err()
    );
    assert!(wire.budget_at(base, ns, base + ms(500)).is_err());
    let capped = wire.budget_at(base, ns, base + ms(900)).unwrap();
    assert_eq!(capped.collect, base + ms(400));
    // A valid Instant horizon does not extend wall authorization on resume.
    assert!(
        cut_clock(0, base + ms(2000))
            .unwrap_err()
            .to_string()
            .contains("wall deadline")
    );
    assert!(cut_clock(u64::MAX, base).is_err());
}

#[test]
fn arm_refuses_crossed_peer_or_domain_and_wrong_procfs() {
    let domain = Domain {
        device: 4,
        inode: 8,
    };
    let own = ClockReading {
        pid: 100,
        tid: 102,
        domain,
    };
    let peer = ClockReading {
        pid: 104,
        tid: 105,
        domain,
    };
    own.join(100, peer, 104).unwrap();
    assert!(own.join(100, peer, 105).is_err());
    assert!(own.join(104, peer, 104).is_err());
    let substituted = ClockReading {
        domain: Domain {
            device: 5,
            ..domain
        },
        ..peer
    };
    assert!(own.join(100, substituted, 104).is_err());
    let other = ClockReading {
        domain: Domain { inode: 9, ..domain },
        ..peer
    };
    assert!(own.join(100, other, 104).is_err());
    assert!(own.join(100, ClockReading { tid: 0, ..peer }, 104).is_err());
    let dir = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink("100/task/102", dir.path().join("thread-self")).unwrap();
    assert!(
        ClockPin::on_proc(&File::open(dir.path()).unwrap(), 100, 102)
            .err()
            .unwrap()
            .to_string()
            .contains("not procfs")
    );
}

#[test]
fn final_readback_cannot_consume_a_positive_value_after_the_actual_bound() {
    let base = Instant::now();
    let limit = SupervisorCut::new(base + ms(350), u64::MAX);
    let (_pending, wait) = std::sync::mpsc::channel::<()>();
    let mut verified = false;
    let result = limit.verify(|| {
        assert_eq!(
            wait.recv_timeout(ms(425)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        );
        verified = true;
        Ok("otherwise matching protected readback")
    });
    assert!(verified);
    assert!(result.is_err());
}
