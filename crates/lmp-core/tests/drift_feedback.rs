//! Test the drift controller against simulated playback progress.

use lmp_core::drift::{Correction, DriftController, DriftThresholds};
use lmp_core::message::{PlaybackState, Timeline};
use lmp_core::time::{HostTime, PosMs, Rate, Rev};
use lmp_core::timeline::position_at;

#[test]
fn bounded_slew_brings_fast_and_slow_audio_clocks_into_alignment() {
    const NS_PER_MS: i128 = 1_000_000;
    const SAMPLE_NS: u64 = 100_000_000;
    const SAMPLES: u64 = 100;
    const RATE_SCALE: i128 = Rate::SCALE as i128;
    let timeline = Timeline {
        base_host_time: HostTime(0),
        base_pos_ms: PosMs(1_000),
        rate: Rate::NORMAL,
        rev: Rev(0),
    };
    let start_ns = i128::from(timeline.base_pos_ms.0) * NS_PER_MS;

    for (start_error_ms, device_skew_ppm) in [(8, 80), (-8, -80)] {
        let mut controller = DriftController::new(DriftThresholds::AUDIO);
        let mut rendered_ns = start_ns + start_error_ms * NS_PER_MS;

        for sample in 0..SAMPLES {
            let expected = position_at(&timeline, HostTime(sample * SAMPLE_NS));
            let rendered = PosMs(u64::try_from(rendered_ns / NS_PER_MS).unwrap());
            let correction = controller.update(PlaybackState::Playing, rendered, expected);
            let rate_delta = match correction {
                Correction::None => 0,
                Correction::Slew { rate_delta_micros } => rate_delta_micros,
                Correction::Seek { .. } => panic!("small steady drift triggered a seek"),
            };
            assert!(rate_delta.unsigned_abs() <= 5_000);

            let requested_rate = RATE_SCALE + i128::from(rate_delta);
            let device_rate = RATE_SCALE + device_skew_ppm;
            rendered_ns += i128::from(SAMPLE_NS) * requested_rate * device_rate / RATE_SCALE.pow(2);
        }

        let expected_end_ns = start_ns + i128::from(SAMPLES * SAMPLE_NS);
        let final_error_ns = (rendered_ns - expected_end_ns).abs();
        assert!(
            final_error_ns < 2 * NS_PER_MS,
            "initial error {start_error_ms} ms, skew {device_skew_ppm} ppm, final error {final_error_ns} ns",
        );
    }
}
