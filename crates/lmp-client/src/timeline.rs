//! Activate playback timelines at their scheduled point on the local clock.

use lmp_core::clock::Estimate;
use lmp_core::message::{PlaybackState, Timeline};
use lmp_core::time::PosMs;
use lmp_core::timeline::position_at;

#[derive(Clone, Copy, Debug)]
struct Playback {
    timeline: Timeline,
    state: PlaybackState,
}

#[derive(Clone, Copy, Debug)]
struct Projection {
    playback: Playback,
    estimate: Estimate,
}

impl Projection {
    fn deadline(self) -> u64 {
        self.estimate
            .room_to_local(self.playback.timeline.base_host_time)
    }
}

/// The media position and playback state projected at a local time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaybackPoint {
    /// Authoritative timeline used for the projection.
    pub timeline: Timeline,
    /// State when the projected position is due.
    pub state: PlaybackState,
    /// Expected source position at the requested time.
    pub position: PosMs,
}

/// A clock estimate and its playback timelines for device scheduling.
///
/// Refresh this view as control updates and clock samples arrive. Querying a
/// future presentation time never activates a transition in the room session.
#[derive(Clone, Copy, Debug)]
pub struct PlaybackSchedule {
    current: Option<Projection>,
    pending: Option<Projection>,
}

impl PlaybackSchedule {
    pub(crate) fn starting(timeline: Timeline, state: PlaybackState, estimate: Estimate) -> Self {
        Self {
            current: None,
            pending: Some(Projection {
                playback: Playback { timeline, state },
                estimate,
            }),
        }
    }

    /// Discard a still-pending transition superseded by the rejoin snapshot.
    /// Only reuse a schedule for the same queue entry on the same local clock.
    #[must_use]
    pub fn retain_announced(mut self, timeline: Timeline, local_ns: u64) -> Self {
        self.pending = self
            .pending
            .filter(|next| next.deadline() <= local_ns || next.playback.timeline == timeline);
        self
    }

    /// Continue the previous playhead until this schedule starts. The new
    /// clock estimate determines the transition deadline.
    #[must_use]
    pub fn with_fallback(mut self, fallback: Self, now: u64) -> Self {
        self.current = self.current.or_else(|| fallback.project_at(now));
        self
    }

    /// Returns the pending transition's deadline in local monotonic nanoseconds.
    #[must_use]
    pub fn transition_at(&self) -> Option<u64> {
        self.pending.map(Projection::deadline)
    }

    /// Projects playback at a local time, such as the start of an output frame.
    /// Returns `None` before the initial timeline takes effect.
    #[must_use]
    pub fn at(&self, local_ns: u64) -> Option<PlaybackPoint> {
        let Projection { playback, estimate } = self.project_at(local_ns)?;
        Some(PlaybackPoint {
            timeline: playback.timeline,
            state: playback.state,
            position: position_at(&playback.timeline, estimate.local_to_room(local_ns)),
        })
    }

    fn project_at(&self, local_ns: u64) -> Option<Projection> {
        self.pending
            .filter(|next| next.deadline() <= local_ns)
            .or(self.current)
    }
}

pub(crate) fn state_from_rate(timeline: Timeline) -> PlaybackState {
    if timeline.rate.is_stopped() {
        PlaybackState::Paused
    } else {
        PlaybackState::Playing
    }
}

/// The active playback timeline and at most one pending transition.
///
/// The caller validates room authority and revisions before scheduling an update
/// and initializes a fresh instance from the snapshot on each new connection.
#[derive(Debug)]
pub struct PlaybackTimeline {
    current: Playback,
    pending: Option<Playback>,
}

impl PlaybackTimeline {
    /// Starts from a timeline that is already active.
    #[must_use]
    pub fn new(current: Timeline) -> Self {
        Self::with_state(current, state_from_rate(current))
    }

    pub(crate) fn with_state(timeline: Timeline, state: PlaybackState) -> Self {
        Self {
            current: Playback { timeline, state },
            pending: None,
        }
    }

    /// Schedules an accepted authoritative timeline, superseding any pending one.
    pub fn schedule(&mut self, timeline: Timeline) {
        self.schedule_state(timeline, state_from_rate(timeline));
    }

    pub(crate) fn schedule_state(&mut self, timeline: Timeline, state: PlaybackState) {
        self.pending = Some(Playback { timeline, state });
    }

    /// Returns the pending transition's deadline in local monotonic nanoseconds.
    ///
    /// Recheck the deadline when the clock estimate changes.
    #[must_use]
    pub fn next_transition_at(&self, estimate: &Estimate) -> Option<u64> {
        self.pending
            .as_ref()
            .map(|next| estimate.room_to_local(next.timeline.base_host_time))
    }

    /// Activates the pending timeline if its deadline has been reached.
    ///
    /// Returns whether a transition took effect.
    pub fn activate_due(&mut self, local_now_ns: u64, estimate: &Estimate) -> bool {
        if let Some(next) = self
            .pending
            .take_if(|next| local_now_ns >= estimate.room_to_local(next.timeline.base_host_time))
        {
            self.current = next;
            true
        } else {
            false
        }
    }

    /// Returns the active timeline.
    #[must_use]
    pub fn current(&self) -> &Timeline {
        &self.current.timeline
    }

    pub(crate) fn state(&self) -> PlaybackState {
        self.current.state
    }

    pub(crate) fn schedule_for_media(&self, estimate: Estimate) -> PlaybackSchedule {
        PlaybackSchedule {
            current: Some(Projection {
                playback: self.current,
                estimate,
            }),
            pending: self
                .pending
                .map(|playback| Projection { playback, estimate }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lmp_core::time::{HostTime, Rate, Rev};

    fn estimate(offset_ns: f64) -> Estimate {
        Estimate {
            reference_local: 0,
            offset_ns,
            skew_ppm: 0.0,
            skew_estimated: false,
            samples_used: 1,
            min_rtt_ns: 0,
            residual_rms_ns: 0.0,
        }
    }

    #[test]
    fn rejoin_discards_superseded_pending_playback_and_uses_the_new_device_deadline() {
        let mut old = PlaybackTimeline::new(Timeline {
            base_host_time: HostTime(0),
            base_pos_ms: PosMs(0),
            rate: Rate::NORMAL,
            rev: Rev(1),
        });
        old.schedule(Timeline {
            base_host_time: HostTime(1_000_000_000),
            base_pos_ms: PosMs(1000),
            rate: Rate::ZERO,
            rev: Rev(2),
        });
        let announced = Timeline {
            base_host_time: HostTime(2_500_000_000),
            base_pos_ms: PosMs(1750),
            rate: Rate::NORMAL,
            rev: Rev(3),
        };
        let held = old
            .schedule_for_media(estimate(0.0))
            .retain_announced(announced, 600_000_000);
        assert_eq!(
            held.at(1_200_000_000).map(|point| point.position),
            Some(PosMs(1200))
        );
        let schedule =
            PlaybackSchedule::starting(announced, PlaybackState::Playing, estimate(500_000_000.0))
                .with_fallback(held, 700_000_000);
        assert_eq!(schedule.transition_at(), Some(2_000_000_000));
        assert_eq!(
            schedule.at(1_999_000_000).map(|point| point.position),
            Some(PosMs(1999))
        );
        assert_eq!(
            schedule.at(2_000_000_000).map(|point| point.position),
            Some(PosMs(1750))
        );
    }
}
