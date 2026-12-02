use std::sync::Mutex;

use lmp_core::clock::{ClockEstimator, Estimate, EstimatorConfig, MonotonicClock};
use lmp_core::message::{ProbeReply, ProbeTransport};
use lmp_core::time::HostTime;

use crate::LmpError;

/// A local monotonic clock for timestamping both ends of a probe exchange.
#[derive(Debug, Default, uniffi::Object)]
pub struct LocalClock {
    clock: MonotonicClock,
}

#[uniffi::export]
impl LocalClock {
    /// Start a local clock with its own origin.
    #[uniffi::constructor]
    #[must_use]
    pub fn new() -> Self {
        Self {
            clock: MonotonicClock::new(),
        }
    }

    /// Read nanoseconds elapsed since this clock was created.
    #[must_use]
    pub fn now_ns(&self) -> u64 {
        self.clock.now_ns()
    }
}

/// The current clock fit and its quality indicators.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct ClockEstimate {
    /// Local time at which the offset applies, in nanoseconds.
    pub reference_local_ns: u64,
    /// Room time minus local time at the reference, in nanoseconds.
    pub offset_ns: f64,
    /// Relative room-clock frequency in parts per million.
    pub skew_ppm: f64,
    /// Indicates whether the estimator has enough samples and span for skew.
    pub skew_estimated: bool,
    /// Indicates that the estimated skew reached the configured limit.
    pub skew_limited: bool,
    /// Number of samples retained by the minimum-RTT filter.
    pub samples_used: u64,
    /// Lowest round-trip time among retained samples, in nanoseconds.
    pub min_rtt_ns: u64,
    /// RMS of the retained sample residuals, in nanoseconds.
    pub residual_rms_ns: f64,
}

impl ClockEstimate {
    fn from_core(estimate: Estimate, skew_limited: bool) -> Self {
        Self {
            reference_local_ns: estimate.reference_local,
            offset_ns: estimate.offset_ns,
            skew_ppm: estimate.skew_ppm,
            skew_estimated: estimate.skew_estimated,
            skew_limited,
            samples_used: u64::try_from(estimate.samples_used).unwrap_or(u64::MAX),
            min_rtt_ns: estimate.min_rtt_ns,
            residual_rms_ns: estimate.residual_rms_ns,
        }
    }
}

/// An estimator for one active room connection.
#[derive(Debug, uniffi::Object)]
pub struct RoomClockEstimator {
    estimator: Mutex<ClockEstimator>,
}

impl Default for RoomClockEstimator {
    fn default() -> Self {
        Self {
            estimator: Mutex::new(ClockEstimator::new(EstimatorConfig::default())),
        }
    }
}

#[uniffi::export]
impl RoomClockEstimator {
    /// Initialize an empty estimator with the protocol defaults.
    #[uniffi::constructor]
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Ingest a matched reply and its local monotonic receive time in nanoseconds.
    /// Use the same local clock as the one used for `reply.t0`.
    /// # Errors
    /// Returns an error if the clock sample is invalid or state cannot be accessed.
    pub fn add_probe_reply(
        &self,
        reply: ProbeReply,
        received_at_ns: u64,
        transport: ProbeTransport,
    ) -> Result<ClockEstimate, LmpError> {
        let mut estimator = self
            .estimator
            .lock()
            .map_err(|_| LmpError::StateUnavailable)?;
        let estimate = estimator
            .add_reply_from(&reply, received_at_ns, transport)
            .map_err(|error| LmpError::ClockSampleRejected {
                reason: error.to_string(),
            })?;
        Ok(ClockEstimate::from_core(estimate, estimator.skew_limited()))
    }

    /// Inspect the most recent clock fit, when one is available.
    /// # Errors
    /// Returns an error if state cannot be accessed.
    pub fn estimate(&self) -> Result<Option<ClockEstimate>, LmpError> {
        let estimator = self
            .estimator
            .lock()
            .map_err(|_| LmpError::StateUnavailable)?;
        Ok(estimator
            .estimate()
            .map(|estimate| ClockEstimate::from_core(estimate, estimator.skew_limited())))
    }

    /// Map local monotonic nanoseconds to room-clock nanoseconds.
    /// An empty estimator returns no value.
    /// # Errors
    /// Returns an error if state cannot be accessed.
    pub fn local_to_room(&self, local_ns: u64) -> Result<Option<HostTime>, LmpError> {
        let estimator = self
            .estimator
            .lock()
            .map_err(|_| LmpError::StateUnavailable)?;
        Ok(estimator
            .estimate()
            .map(|estimate| estimate.local_to_room(local_ns)))
    }

    /// Map room-clock nanoseconds to local monotonic nanoseconds.
    /// An empty estimator returns no value.
    /// # Errors
    /// Returns an error if state cannot be accessed.
    pub fn room_to_local(&self, room_ns: HostTime) -> Result<Option<u64>, LmpError> {
        let estimator = self
            .estimator
            .lock()
            .map_err(|_| LmpError::StateUnavailable)?;
        Ok(estimator
            .estimate()
            .map(|estimate| estimate.room_to_local(room_ns)))
    }

    /// Discard prior samples before attaching to a new room connection.
    /// # Errors
    /// Returns an error if state cannot be accessed.
    pub fn clear(&self) -> Result<(), LmpError> {
        self.estimator
            .lock()
            .map_err(|_| LmpError::StateUnavailable)?
            .clear();
        Ok(())
    }
}
