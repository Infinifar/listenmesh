use std::sync::Mutex;

use lmp_core::drift::{Correction, DriftController, DriftThresholds};
use lmp_core::message::{PlaybackState, Timeline};
use lmp_core::time::{HostTime, PosMs};
use lmp_core::timeline;

use crate::LmpError;

/// Project a playback timeline onto a room-clock instant.
/// The result is a media position in milliseconds.
#[uniffi::export]
#[must_use]
pub fn position_at(timeline: Timeline, room_ns: HostTime) -> PosMs {
    timeline::position_at(&timeline, room_ns)
}

/// Stateful rate and seek correction for the current playback context.
#[derive(Debug, uniffi::Object)]
pub struct PlaybackDriftController {
    controller: Mutex<DriftController>,
}

impl PlaybackDriftController {
    fn with_thresholds(thresholds: DriftThresholds) -> Self {
        Self {
            controller: Mutex::new(DriftController::new(thresholds)),
        }
    }
}

#[uniffi::export]
impl PlaybackDriftController {
    /// Create a controller with custom thresholds in milliseconds.
    /// # Errors
    /// Requires `0 < slew_ms < seek_ms`.
    #[uniffi::constructor]
    pub fn new(slew_ms: u32, seek_ms: u32) -> Result<Self, LmpError> {
        let thresholds =
            DriftThresholds::new(slew_ms, seek_ms).ok_or(LmpError::InvalidDriftThresholds)?;
        Ok(Self::with_thresholds(thresholds))
    }

    /// Create a controller using the audio thresholds.
    #[uniffi::constructor]
    #[must_use]
    pub fn audio() -> Self {
        Self::with_thresholds(DriftThresholds::AUDIO)
    }

    /// Create a controller using the video thresholds.
    #[uniffi::constructor]
    #[must_use]
    pub fn video() -> Self {
        Self::with_thresholds(DriftThresholds::VIDEO)
    }

    /// Compare rendered and expected positions in milliseconds at the same instant.
    /// # Errors
    /// Returns an error if state cannot be accessed.
    pub fn update(
        &self,
        state: PlaybackState,
        rendered_ms: PosMs,
        expected_ms: PosMs,
    ) -> Result<Correction, LmpError> {
        Ok(self
            .controller
            .lock()
            .map_err(|_| LmpError::StateUnavailable)?
            .update(state, rendered_ms, expected_ms))
    }

    /// Resume drift tracking after a corrective seek has settled or been cancelled.
    /// # Errors
    /// Returns an error if state cannot be accessed.
    pub fn finish_seek(&self) -> Result<(), LmpError> {
        self.controller
            .lock()
            .map_err(|_| LmpError::StateUnavailable)?
            .finish_seek();
        Ok(())
    }
}
