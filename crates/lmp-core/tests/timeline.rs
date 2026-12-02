//! Playback position across scheduled starts, rates and numeric limits.

use lmp_core::message::Timeline;
use lmp_core::time::{HostTime, PosMs, Rate, Rev};
use lmp_core::timeline::position_at;
use proptest::prelude::*;
use proptest::test_runner::RngSeed;

#[test]
fn starts_at_the_anchor_and_scales_before_rounding() {
    let timeline = Timeline {
        base_host_time: HostTime(30_000_000),
        base_pos_ms: PosMs(42),
        rate: Rate(1_500_000),
        rev: Rev(7),
    };
    let cases = [
        (29_999_999, 42),
        (30_000_000, 42),
        (30_666_666, 42),
        (30_666_667, 43),
        (34_000_000, 48),
    ];
    for (room_now, expected_ms) in cases {
        assert_eq!(
            position_at(&timeline, HostTime(room_now)),
            PosMs(expected_ms),
            "room time {room_now} ns at 1.5×",
        );
    }
}

#[test]
fn retains_precision_and_saturates_at_the_position_limit() {
    let mut timeline = Timeline {
        base_host_time: HostTime(0),
        base_pos_ms: PosMs(0),
        rate: Rate::NORMAL,
        rev: Rev(0),
    };
    assert_eq!(
        position_at(&timeline, HostTime(u64::MAX)),
        PosMs(18_446_744_073_709),
    );

    timeline.base_pos_ms = PosMs(u64::MAX - 1);
    assert_eq!(position_at(&timeline, HostTime(2_000_000)), PosMs(u64::MAX));
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 512,
        rng_seed: RngSeed::Fixed(0x4c4d_5004),
        ..ProptestConfig::default()
    })]

    #[test]
    fn position_never_moves_backwards(
        base_time: u64,
        base_pos: u64,
        rate in 1..=u32::MAX,
        first_time: u64,
        later_ns: u64,
    ) {
        let timeline = Timeline {
            base_host_time: HostTime(base_time),
            base_pos_ms: PosMs(base_pos),
            rate: Rate(rate),
            rev: Rev(0),
        };
        let first = position_at(&timeline, HostTime(first_time));
        let later = position_at(&timeline, HostTime(first_time.saturating_add(later_ns)));
        prop_assert!(later >= first && first >= timeline.base_pos_ms);
    }

    #[test]
    fn paused_position_is_constant(base_time: u64, base_pos: u64, room_now: u64) {
        let timeline = Timeline {
            base_host_time: HostTime(base_time),
            base_pos_ms: PosMs(base_pos),
            rate: Rate::ZERO,
            rev: Rev(0),
        };
        prop_assert_eq!(position_at(&timeline, HostTime(room_now)), PosMs(base_pos));
    }
}
