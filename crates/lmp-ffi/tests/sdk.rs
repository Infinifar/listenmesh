//! Check the operations exported to Swift and Kotlin.

use lmp_core::drift::Correction;
use lmp_core::message::{ClientMessage, PlaybackState, ProbeReply, ProbeTransport, Timeline};
use lmp_core::time::{HostTime, PosMs, Rate, Rev};
use lmp_ffi::{
    LmpError, PlaybackDriftController, RoomClockEstimator, client_id_from_bytes,
    decode_client_envelope, encode_client_envelope, position_at,
};

#[test]
fn canonical_probe_crosses_the_typed_boundary() -> Result<(), LmpError> {
    let bytes = vec![0, 3, 5, 2, 1, 0x87, 0x94, 0xeb, 0xdc, 3];
    let envelope = decode_client_envelope(bytes.clone())?;
    assert_eq!(envelope.epoch.0, 3);
    assert!(matches!(&envelope.body, ClientMessage::Probe(probe) if probe.t0 == 1_000_000_007));
    assert_eq!(encode_client_envelope(envelope)?, bytes);
    assert!(matches!(
        decode_client_envelope(vec![1]),
        Err(LmpError::UnsupportedVersion {
            got: 1,
            supported: 0
        })
    ));
    Ok(())
}

#[test]
fn room_clock_maps_a_matched_probe_and_resets() -> Result<(), LmpError> {
    let estimator = RoomClockEstimator::new();
    assert_eq!(estimator.local_to_room(5)?, None);
    let reply = ProbeReply {
        seq: 1,
        t0: 1_000_000_000,
        t1: HostTime(8_004_000_000),
        t2: HostTime(8_005_000_000),
    };
    let estimate = estimator.add_probe_reply(reply, 1_009_000_000, ProbeTransport::Datagram)?;
    assert_eq!(estimate.min_rtt_ns, 8_000_000);
    assert_eq!(
        estimator.local_to_room(2_000_000_000)?,
        Some(HostTime(9_000_000_000))
    );
    assert_eq!(
        estimator.room_to_local(HostTime(10_000_000_000))?,
        Some(3_000_000_000)
    );
    assert!(matches!(
        estimator.add_probe_reply(reply, 0, ProbeTransport::Stream),
        Err(LmpError::ClockSampleRejected { .. })
    ));
    assert_eq!(estimator.estimate()?, Some(estimate));
    estimator.clear()?;
    assert_eq!(estimator.estimate()?, None);
    Ok(())
}

#[test]
fn timeline_and_drift_preserve_core_playback_rules() -> Result<(), LmpError> {
    let timeline = Timeline {
        base_host_time: HostTime(3_000_000_000),
        base_pos_ms: PosMs(2_000),
        rate: Rate(1_250_000),
        rev: Rev(3),
    };
    assert_eq!(position_at(timeline, HostTime(5_000_000_000)), PosMs(4_500));
    let controller = PlaybackDriftController::audio();
    assert_eq!(
        controller.update(PlaybackState::Playing, PosMs(2_006), PosMs(2_000))?,
        Correction::Slew {
            rate_delta_micros: -2_500
        }
    );
    assert_eq!(
        controller.update(PlaybackState::Playing, PosMs(2_221), PosMs(2_000))?,
        Correction::Seek {
            expected_pos: PosMs(2_000)
        }
    );
    assert_eq!(
        controller.update(PlaybackState::Playing, PosMs(2_006), PosMs(2_000))?,
        Correction::None
    );
    controller.finish_seek()?;
    assert_eq!(
        controller.update(PlaybackState::Playing, PosMs(2_006), PosMs(2_000))?,
        Correction::Slew {
            rate_delta_micros: -2_500
        }
    );
    assert!(matches!(
        PlaybackDriftController::new(12, 12),
        Err(LmpError::InvalidDriftThresholds)
    ));
    assert!(matches!(
        client_id_from_bytes(vec![0; 15]),
        Err(LmpError::InvalidClientId)
    ));
    Ok(())
}
