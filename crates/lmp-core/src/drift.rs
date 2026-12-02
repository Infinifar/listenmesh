//! Correct playback drift against a position derived from the room timeline.

use crate::message::PlaybackState;
use crate::time::PosMs;

const MAX_RATE_DELTA_MICROS: u16 = 5_000;
const SEEK_STRIKES: u8 = 3;

/// Position error thresholds that separate proportional slew, full slew, and seek.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DriftThresholds {
    slew_ms: u32,
    seek_ms: u32,
}

impl DriftThresholds {
    /// Audio defaults: full slew from 12 ms and immediate seek from 220 ms.
    pub const AUDIO: Self = Self {
        slew_ms: 12,
        seek_ms: 220,
    };

    /// Video defaults: full slew from 40 ms and immediate seek from 300 ms.
    pub const VIDEO: Self = Self {
        slew_ms: 40,
        seek_ms: 300,
    };

    /// Sets the inclusive lower bounds for the full-slew and immediate-seek bands.
    ///
    /// Returns `None` unless `0 < slew_ms < seek_ms`.
    #[must_use]
    pub const fn new(slew_ms: u32, seek_ms: u32) -> Option<Self> {
        if slew_ms == 0 || seek_ms <= slew_ms {
            None
        } else {
            Some(Self { slew_ms, seek_ms })
        }
    }
}

/// A local corrective action for the media backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Correction {
    /// No adjustment to the nominal playback rate or position.
    None,
    /// Adjust the nominal playback rate to reduce drift.
    Slew {
        /// Signed adjustment in millionths of normal speed, within ±5,000.
        rate_delta_micros: i32,
    },
    /// Seek toward the expected position.
    Seek {
        /// Expected position at measurement time, before seek latency.
        expected_pos: PosMs,
    },
}

#[derive(Debug)]
enum State {
    Tracking { strikes: u8 },
    Settling,
}

/// Applies the drift correction ladder to successive playback measurements.
///
/// Use one controller for the current playback context. The caller supplies
/// simultaneous rendered and expected positions and manages media operations.
#[derive(Debug)]
pub struct DriftController {
    thresholds: DriftThresholds,
    state: State,
}

impl DriftController {
    /// Starts tracking with no prior strikes.
    #[must_use]
    pub const fn new(thresholds: DriftThresholds) -> Self {
        Self {
            thresholds,
            state: State::Tracking { strikes: 0 },
        }
    }

    /// Computes the correction for one measurement.
    ///
    /// Paused or suspended playback clears strikes without applying a correction.
    /// After a seek is requested, corrections are suspended until
    /// [`finish_seek`](Self::finish_seek) is called.
    pub fn update(
        &mut self,
        playback: PlaybackState,
        rendered_pos: PosMs,
        expected_pos: PosMs,
    ) -> Correction {
        let State::Tracking { strikes } = &mut self.state else {
            return Correction::None;
        };
        if playback != PlaybackState::Playing {
            *strikes = 0;
            return Correction::None;
        }

        let error_ms = rendered_pos.0.abs_diff(expected_pos.0);
        let slew_ms = u64::from(self.thresholds.slew_ms);
        if error_ms < slew_ms {
            *strikes = 0;
        } else {
            *strikes += 1;
        }
        if error_ms >= u64::from(self.thresholds.seek_ms) || *strikes == SEEK_STRIKES {
            self.state = State::Settling;
            return Correction::Seek { expected_pos };
        }
        let delta = error_ms.min(slew_ms) * u64::from(MAX_RATE_DELTA_MICROS) / slew_ms;
        if delta == 0 {
            return Correction::None;
        }
        let delta = i32::from(u16::try_from(delta).unwrap_or(MAX_RATE_DELTA_MICROS));
        Correction::Slew {
            rate_delta_micros: if rendered_pos > expected_pos {
                -delta
            } else {
                delta
            },
        }
    }

    /// Resumes tracking after a requested seek has settled or been cancelled.
    pub fn finish_seek(&mut self) {
        if matches!(self.state, State::Settling) {
            self.state = State::Tracking { strikes: 0 };
        }
    }
}
