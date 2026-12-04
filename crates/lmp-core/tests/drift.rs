//! Observable drift corrections at band boundaries and through state changes.

use lmp_core::drift::{Correction, DriftController, DriftThresholds};
use lmp_core::message::PlaybackState::{Paused, Playing, Suspending};
use lmp_core::time::PosMs;

const EXPECTED: PosMs = PosMs(1_000);

const fn slew(rate_delta_micros: i32) -> Correction {
    Correction::Slew { rate_delta_micros }
}

#[test]
fn applies_audio_and_video_band_boundaries_in_both_directions() {
    let seek = Correction::Seek {
        expected_pos: EXPECTED,
    };
    let cases = [
        (DriftThresholds::AUDIO, 1_000, Correction::None),
        (DriftThresholds::AUDIO, 1_001, slew(-416)),
        (DriftThresholds::AUDIO, 989, slew(4_583)),
        (DriftThresholds::AUDIO, 1_012, slew(-5_000)),
        (DriftThresholds::AUDIO, 988, slew(5_000)),
        (DriftThresholds::AUDIO, 1_219, slew(-5_000)),
        (DriftThresholds::AUDIO, 1_220, seek),
        (DriftThresholds::AUDIO, 780, seek),
        (DriftThresholds::VIDEO, 1_012, slew(-1_500)),
        (DriftThresholds::VIDEO, 961, slew(4_875)),
        (DriftThresholds::VIDEO, 1_040, slew(-5_000)),
        (DriftThresholds::VIDEO, 1_299, slew(-5_000)),
        (DriftThresholds::VIDEO, 700, seek),
    ];

    for (thresholds, rendered, correction) in cases {
        let mut controller = DriftController::new(thresholds);
        assert_eq!(
            controller.update(Playing, PosMs(rendered), EXPECTED),
            correction,
            "{thresholds:?} at rendered position {rendered} ms",
        );
    }
}

#[test]
fn only_consecutive_middle_band_samples_count_toward_a_seek() {
    let mut controller = DriftController::new(DriftThresholds::AUDIO);
    let middle = PosMs(1_070);
    for _ in 0..2 {
        assert_eq!(controller.update(Playing, middle, EXPECTED), slew(-5_000));
    }
    assert_eq!(
        controller.update(Playing, PosMs(1_006), EXPECTED),
        slew(-2_500)
    );
    for _ in 0..2 {
        assert_eq!(controller.update(Playing, middle, EXPECTED), slew(-5_000));
    }
    assert_eq!(
        controller.update(Playing, middle, EXPECTED),
        Correction::Seek {
            expected_pos: EXPECTED,
        }
    );
}

#[test]
fn paused_and_suspending_ignore_drift_and_clear_existing_strikes() {
    let middle = PosMs(1_070);
    for state in [Paused, Suspending] {
        let mut controller = DriftController::new(DriftThresholds::AUDIO);
        for _ in 0..2 {
            assert_eq!(controller.update(Playing, middle, EXPECTED), slew(-5_000));
        }
        assert_eq!(
            controller.update(state, PosMs(u64::MAX), EXPECTED),
            Correction::None,
            "{state:?} must suppress even immediate seeks",
        );
        for _ in 0..2 {
            assert_eq!(
                controller.update(Playing, middle, EXPECTED),
                slew(-5_000),
                "{state:?} must clear prior strikes",
            );
        }
    }
}

#[test]
fn seek_waits_for_the_backend_to_finish_settling() {
    let mut controller = DriftController::new(DriftThresholds::AUDIO);
    let far = PosMs(1_220);
    let middle = PosMs(1_070);
    assert_eq!(
        controller.update(Playing, far, EXPECTED),
        Correction::Seek {
            expected_pos: EXPECTED,
        }
    );

    for (state, rendered) in [
        (Playing, far),
        (Playing, middle),
        (Playing, middle),
        (Playing, middle),
        (Paused, far),
        (Playing, far),
        (Suspending, far),
        (Playing, far),
        (Playing, middle),
        (Playing, middle),
    ] {
        assert_eq!(
            controller.update(state, rendered, EXPECTED),
            Correction::None,
            "{state:?} at {rendered:?} while a seek is still settling",
        );
    }

    controller.finish_seek();
    for _ in 0..2 {
        assert_eq!(controller.update(Playing, middle, EXPECTED), slew(-5_000));
    }
    assert_eq!(
        controller.update(Playing, middle, EXPECTED),
        Correction::Seek {
            expected_pos: EXPECTED,
        }
    );
}

#[test]
fn checks_custom_bands_and_handles_the_full_position_range() {
    assert!(DriftThresholds::new(0, 20).is_none());
    assert!(DriftThresholds::new(20, 20).is_none());
    assert!(DriftThresholds::new(20, 10).is_none());

    let thresholds = DriftThresholds::new(u32::MAX - 1, u32::MAX).unwrap();
    let mut controller = DriftController::new(thresholds);
    assert_eq!(
        controller.update(Playing, PosMs(1), PosMs(0)),
        Correction::None,
        "quantized zero correction uses the nominal rate",
    );
    assert_eq!(
        controller.update(Playing, PosMs(u64::from(u32::MAX) - 2), PosMs(0)),
        slew(-4_999),
    );
    assert_eq!(
        controller.update(Playing, PosMs(u64::MAX), PosMs(0)),
        Correction::Seek {
            expected_pos: PosMs(0),
        },
    );
    controller.finish_seek();
    assert_eq!(
        controller.update(Playing, PosMs(0), PosMs(u64::MAX)),
        Correction::Seek {
            expected_pos: PosMs(u64::MAX),
        },
    );
}
