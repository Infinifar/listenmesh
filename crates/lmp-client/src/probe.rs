//! Adaptive clock probes for one client connection (protocol §4.4).

use std::collections::VecDeque;

use lmp_core::clock::{ClockEstimator, ClockSample, Estimate, SampleError};
use lmp_core::message::{Probe, ProbeReply, ProbeTransport};

const BURST_PROBES: u8 = 10;
const COLD_START_INTERVAL_NS: u64 = 100_000_000;
const AGITATED_INTERVAL_NS: u64 = 500_000_000;
const STEADY_INTERVAL_NS: u64 = 1_000_000_000;
const REPLY_TIMEOUT_NS: u64 = 2_000_000_000;
// A probe expires before the next send at the two-second boundary.
const MAX_PENDING_PROBES: usize = 20;
const LOSS_THRESHOLD: u8 = 3;
const QUIET_PERIOD_NS: u64 = 2_000_000_000;

const RTT_ENTER_CHANGE_NS: u64 = 8_000_000;
const RTT_QUIET_CHANGE_NS: u64 = 4_000_000;
const MIN_JITTER_RMS_NS: f64 = 2_000_000.0;
const RMS_ENTER_GROWTH_NS: f64 = 1_000_000.0;
const RMS_QUIET_GROWTH_NS: f64 = 500_000.0;

/// Probe scheduling phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbePhase {
    /// Cold start, a burst of 10 probes at up to 10 Hz.
    ColdStart {
        /// Probes sent so far.
        sent: u8,
    },
    /// Quiet network, one probe per second.
    Steady,
    /// The network has recent jitter or repeated losses, up to two probes per second.
    Agitated,
}

#[derive(Clone, Copy, Debug)]
struct Timing {
    rtt_ns: u64,
    residual_rms_ns: f64,
}

#[derive(Debug)]
struct PendingProbe {
    request: Probe,
    timing: Option<Timing>,
}

/// Schedules probes and estimates the room clock for one connection.
///
/// Provide timestamps from the same local monotonic clock in nondecreasing
/// order. Start polling after `Welcome`; when a probe is due, transmit it
/// immediately and pass incoming replies back with their receive times.
#[derive(Debug)]
pub struct ProbeScheduler {
    pub(crate) transport: ProbeTransport,
    phase: ProbePhase,
    estimator: ClockEstimator,
    pending: VecDeque<PendingProbe>,
    next_seq: u32,
    last_send_ns: Option<u64>,
    loss_streak: u8,
    last_timing: Option<Timing>,
    quiet_since_ns: Option<u64>,
}

impl ProbeScheduler {
    /// Starts a new scheduler in the cold-start phase.
    #[must_use]
    pub fn new() -> Self {
        Self::for_transport(ProbeTransport::Datagram)
    }

    pub(crate) fn for_transport(transport: ProbeTransport) -> Self {
        Self {
            transport,
            phase: ProbePhase::ColdStart { sent: 0 },
            estimator: ClockEstimator::new(Default::default()),
            pending: VecDeque::with_capacity(MAX_PENDING_PROBES),
            next_seq: 0,
            last_send_ns: None,
            loss_streak: 0,
            last_timing: None,
            quiet_since_ns: None,
        }
    }

    /// Returns the current phase.
    #[must_use]
    pub fn phase(&self) -> ProbePhase {
        self.phase
    }

    /// Returns the latest room-clock estimate, if a reply has been accepted.
    #[must_use]
    pub fn estimate(&self) -> Option<Estimate> {
        self.estimator.estimate()
    }

    pub(crate) fn skew_limited(&self) -> bool {
        self.estimator.skew_limited()
    }

    /// Returns the next send deadline in local nanoseconds.
    ///
    /// A deadline of zero means the first probe is ready immediately. A
    /// reply can change the deadline. Returns `None` if the next deadline
    /// would be outside the representable time range.
    #[must_use]
    pub fn next_probe_at(&self) -> Option<u64> {
        let Some(last_send_ns) = self.last_send_ns else {
            return Some(0);
        };
        let interval = match self.phase {
            ProbePhase::Steady => STEADY_INTERVAL_NS,
            ProbePhase::ColdStart { .. } => COLD_START_INTERVAL_NS,
            // Delay and loss often come from a shared queue. Limit the extra
            // traffic while established clients gather fresh samples.
            ProbePhase::Agitated => AGITATED_INTERVAL_NS,
        };
        last_send_ns.checked_add(interval)
    }

    /// Expires unanswered probes and creates one probe if the deadline has arrived.
    ///
    /// When polled late, the scheduler sends only one probe and measures the
    /// following interval from this send time.
    #[must_use]
    pub fn poll_probe(&mut self, now_ns: u64) -> Option<Probe> {
        self.finish_probes(now_ns);
        if now_ns < self.next_probe_at()? {
            return None;
        }
        let probe = Probe {
            seq: self.next_seq,
            t0: now_ns,
        };
        self.next_seq = self.next_seq.wrapping_add(1);
        self.last_send_ns = Some(now_ns);
        self.pending.push_back(PendingProbe {
            request: probe,
            timing: None,
        });

        if let ProbePhase::ColdStart { sent } = self.phase {
            let sent = sent + 1;
            self.phase = if sent == BURST_PROBES {
                ProbePhase::Steady
            } else {
                ProbePhase::ColdStart { sent }
            };
        }

        Some(probe)
    }

    /// Adds a matching reply and returns the updated room-clock estimate.
    ///
    /// Returns `Ok(None)` for unknown, mismatched, duplicate or expired replies.
    ///
    /// # Errors
    ///
    /// Returns the clock sample error if a matching reply contains invalid
    /// timing. The estimator remains unchanged.
    pub fn receive_reply(
        &mut self,
        reply: &ProbeReply,
        now_ns: u64,
    ) -> Result<Option<Estimate>, SampleError> {
        self.finish_probes(now_ns);
        let Some(pending) = self.pending.iter_mut().find(|pending| {
            pending.timing.is_none()
                && pending.request.seq == reply.seq
                && pending.request.t0 == reply.t0
        }) else {
            return Ok(None);
        };

        let sample = ClockSample::from_timestamps(reply.t0, reply.t1, reply.t2, now_ns)?;
        let estimate = self.estimator.add_sample_from(sample, self.transport)?;
        pending.timing = Some(Timing {
            rtt_ns: sample.rtt_ns,
            residual_rms_ns: estimate.residual_rms_ns,
        });
        self.finish_probes(now_ns);
        Ok(Some(estimate))
    }

    /// Clears connection state and rearms the cold-start burst.
    ///
    /// Call on every new connection before polling after `Welcome`.
    /// Sequence numbers continue so a delayed reply cannot match a probe
    /// sent immediately after the reset with the same timestamp.
    pub fn reset(&mut self) {
        self.phase = ProbePhase::ColdStart { sent: 0 };
        self.estimator.clear();
        self.pending.clear();
        self.last_send_ns = None;
        self.loss_streak = 0;
        self.last_timing = None;
        self.quiet_since_ns = None;
    }

    fn finish_probes(&mut self, now_ns: u64) {
        // Retire in send order so an out-of-order success cannot hide or
        // manufacture a streak of consecutive losses.
        while let Some(pending) = self.pending.front() {
            if let Some(timing) = pending.timing {
                self.pending.pop_front();
                self.observe_timing(timing, now_ns);
            } else if now_ns.saturating_sub(pending.request.t0) >= REPLY_TIMEOUT_NS {
                self.pending.pop_front();
                self.observe_loss();
            } else {
                break;
            }
        }
    }

    fn observe_loss(&mut self) {
        self.loss_streak = self.loss_streak.saturating_add(1);
        self.quiet_since_ns = None;
        if self.phase == ProbePhase::Steady && self.loss_streak >= LOSS_THRESHOLD {
            self.phase = ProbePhase::Agitated;
        }
    }

    fn observe_timing(&mut self, timing: Timing, now_ns: u64) {
        self.loss_streak = 0;
        let previous = self.last_timing.replace(timing).unwrap_or(timing);
        let rtt_change_ns = timing.rtt_ns.abs_diff(previous.rtt_ns);
        // Residuals from a long estimator window can stay elevated after a
        // disturbance. Use their growth as a signal so quiet replies can
        // still lower the probe rate.
        let rms_growth_ns = timing.residual_rms_ns - previous.residual_rms_ns;
        match self.phase {
            ProbePhase::ColdStart { .. } => {}
            ProbePhase::Steady => {
                if rtt_change_ns >= RTT_ENTER_CHANGE_NS
                    || (timing.residual_rms_ns >= MIN_JITTER_RMS_NS
                        && rms_growth_ns >= RMS_ENTER_GROWTH_NS)
                {
                    self.phase = ProbePhase::Agitated;
                }
            }
            ProbePhase::Agitated => {
                if rtt_change_ns <= RTT_QUIET_CHANGE_NS && rms_growth_ns <= RMS_QUIET_GROWTH_NS {
                    let quiet_since_ns = *self.quiet_since_ns.get_or_insert(now_ns);
                    if now_ns.saturating_sub(quiet_since_ns) >= QUIET_PERIOD_NS {
                        self.phase = ProbePhase::Steady;
                        self.quiet_since_ns = None;
                    }
                } else {
                    self.quiet_since_ns = None;
                }
            }
        }
    }
}

impl Default for ProbeScheduler {
    fn default() -> Self {
        Self::new()
    }
}
