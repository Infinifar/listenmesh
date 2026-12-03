//! Probe timing and reply handling on an injected monotonic clock.

use lmp_client::probe::{ProbePhase, ProbeScheduler};
use lmp_core::clock::SampleError;
use lmp_core::message::{Probe, ProbeReply};
use lmp_core::time::HostTime;

const MS: u64 = 1_000_000;
const ROOM_OFFSET: u64 = 20 * MS;

fn reply(probe: Probe, forward_ms: u64) -> ProbeReply {
    let room_receipt = HostTime(probe.t0 + ROOM_OFFSET + forward_ms * MS);
    ProbeReply {
        seq: probe.seq,
        t0: probe.t0,
        t1: room_receipt,
        t2: room_receipt,
    }
}

fn complete(scheduler: &mut ProbeScheduler, probe: Probe, forward_ms: u64, return_ms: u64) {
    let receive_ns = probe.t0 + (forward_ms + return_ms) * MS;
    assert!(
        matches!(
            scheduler.receive_reply(&reply(probe, forward_ms), receive_ns),
            Ok(Some(_))
        ),
        "expected the matching reply for probe {} to update the estimate",
        probe.seq
    );
}

fn finish_burst(scheduler: &mut ProbeScheduler, each_way_ms: u64) {
    for count in 0..10 {
        let send_ns = count * 100 * MS;
        assert_eq!(scheduler.next_probe_at(), Some(send_ns));
        if count > 0 {
            assert_eq!(scheduler.poll_probe(send_ns - 1), None);
        }
        let Some(probe) = scheduler.poll_probe(send_ns) else {
            panic!("expected a cold-start probe at {send_ns} ns");
        };
        assert_eq!(probe.t0, send_ns);
        complete(scheduler, probe, each_way_ms, each_way_ms);
    }
    assert_eq!(scheduler.phase(), ProbePhase::Steady);
}

#[test]
fn cold_start_converges_then_stays_at_one_hertz_without_catch_up() {
    let mut scheduler = ProbeScheduler::new();
    finish_burst(&mut scheduler, 2);
    let estimate = scheduler.estimate().unwrap();
    let local_ns = 1_000 * MS;
    assert!(
        estimate
            .local_to_room(local_ns)
            .as_nanos()
            .abs_diff(local_ns + ROOM_OFFSET)
            < 2 * MS
    );

    let mut next_send_ns = 1_900 * MS;
    for _ in 0..3 {
        assert_eq!(scheduler.next_probe_at(), Some(next_send_ns));
        assert_eq!(scheduler.poll_probe(next_send_ns - 1), None);
        let probe = scheduler.poll_probe(next_send_ns).unwrap();
        complete(&mut scheduler, probe, 2, 2);
        next_send_ns += 1_000 * MS;
    }

    let late_ns = next_send_ns + 4_000 * MS;
    let probe = scheduler.poll_probe(late_ns).unwrap();
    assert_eq!(probe.t0, late_ns);
    assert_eq!(scheduler.poll_probe(late_ns), None);
    assert_eq!(scheduler.next_probe_at(), Some(late_ns + 1_000 * MS));
}

#[test]
fn three_losses_ignore_reply_reordering_and_recover_after_quiet_hold() {
    let mut scheduler = ProbeScheduler::new();
    finish_burst(&mut scheduler, 2);
    let previous_estimate = scheduler.estimate().unwrap();

    // Three consecutive sends are lost. The following probe receives a
    // reply before the third missing probe comes due for expiry.
    for send_ms in [1_900, 2_900, 3_900] {
        assert!(scheduler.poll_probe(send_ms * MS).is_some());
    }
    assert_eq!(scheduler.estimate(), Some(previous_estimate));
    let later_probe = scheduler.poll_probe(4_900 * MS).unwrap();
    complete(&mut scheduler, later_probe, 2, 2);
    assert_eq!(scheduler.phase(), ProbePhase::Steady);

    let jitter_at_ms = 5_900;
    for tick in 0..=4 {
        let send_ns = (jitter_at_ms + tick * 500) * MS;
        let probe = scheduler.poll_probe(send_ns).unwrap();
        assert_eq!(scheduler.phase(), ProbePhase::Agitated);
        assert_eq!(scheduler.poll_probe(send_ns + 1), None);
        assert_eq!(scheduler.next_probe_at(), Some(send_ns + 500 * MS));
        complete(&mut scheduler, probe, 2, 2);
        if tick < 4 {
            assert_eq!(scheduler.phase(), ProbePhase::Agitated);
        }
    }
    assert_eq!(scheduler.phase(), ProbePhase::Steady);
    assert_eq!(scheduler.next_probe_at(), Some(8_900 * MS));
}

#[test]
fn a_large_rtt_jump_or_residual_growth_raises_the_probe_rate() {
    let cases = [
        // Symmetric path with a 16 ms RTT jump, but unchanged offset.
        (2, 10, 10),
        // Lower RTT by 2 ms while adding 7 ms of offset error. Its sample
        // reaches the low-RTT filter and disturbs the fit without an RTT jump.
        (8, 14, 0),
    ];
    for (burst_one_way_ms, forward_ms, return_ms) in cases {
        let mut scheduler = ProbeScheduler::new();
        finish_burst(&mut scheduler, burst_one_way_ms);
        let probe = scheduler.poll_probe(1_900 * MS).unwrap();
        complete(&mut scheduler, probe, forward_ms, return_ms);
        assert_eq!(scheduler.phase(), ProbePhase::Agitated);
        assert_eq!(scheduler.next_probe_at(), Some(2_400 * MS));
        assert_eq!(scheduler.poll_probe(2_399 * MS), None);
    }
}

#[test]
fn accepts_only_fresh_matching_valid_replies_and_clears_on_reset() {
    let mut scheduler = ProbeScheduler::new();
    let first = scheduler.poll_probe(0).unwrap();
    let valid = reply(first, 2);
    for unwanted in [
        ProbeReply {
            seq: valid.seq.wrapping_add(1),
            ..valid
        },
        ProbeReply {
            t0: valid.t0 + 1,
            ..valid
        },
    ] {
        assert_eq!(scheduler.receive_reply(&unwanted, 4 * MS), Ok(None));
    }
    let malformed = ProbeReply {
        t2: HostTime(valid.t1.as_nanos() - 1),
        ..valid
    };
    assert_eq!(
        scheduler.receive_reply(&malformed, 4 * MS),
        Err(SampleError::ServerNonCausal)
    );
    assert_eq!(scheduler.estimate(), None);

    let accepted_estimate = scheduler.receive_reply(&valid, 4 * MS).unwrap().unwrap();
    assert_eq!(scheduler.receive_reply(&valid, 4 * MS), Ok(None));
    assert_eq!(scheduler.estimate(), Some(accepted_estimate));

    let unfinished = scheduler.poll_probe(100 * MS).unwrap();
    scheduler.reset();
    assert_eq!(scheduler.phase(), ProbePhase::ColdStart { sent: 0 });
    assert_eq!(scheduler.estimate(), None);

    let fresh = scheduler.poll_probe(100 * MS).unwrap();
    assert_ne!(unfinished.seq, fresh.seq);
    assert_eq!(
        scheduler.receive_reply(&reply(unfinished, 2), 104 * MS),
        Ok(None)
    );
    complete(&mut scheduler, fresh, 2, 2);

    let expired = scheduler.poll_probe(200 * MS).unwrap();
    let before_expiry = scheduler.estimate();
    assert_eq!(
        scheduler.receive_reply(&reply(expired, 2), 2_200 * MS),
        Ok(None)
    );
    assert_eq!(scheduler.estimate(), before_expiry);
}

#[test]
fn last_representable_deadline_never_allows_repeated_sends() {
    let mut scheduler = ProbeScheduler::new();
    assert!(scheduler.poll_probe(u64::MAX - 100 * MS).is_some());
    assert_eq!(scheduler.next_probe_at(), Some(u64::MAX));
    assert_eq!(scheduler.poll_probe(u64::MAX - 1), None);
    assert!(scheduler.poll_probe(u64::MAX).is_some());
    assert_eq!(scheduler.next_probe_at(), None);
    assert_eq!(scheduler.poll_probe(u64::MAX), None);
}
