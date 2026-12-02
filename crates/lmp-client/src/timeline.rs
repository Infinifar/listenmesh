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
    estimate: Estimate,
    current: Option<Playback>,
    pending: Option<Playback>,
}

impl PlaybackSchedule {
    pub(crate) fn starting(timeline: Timeline, state: PlaybackState, estimate: Estimate) -> Self {
        Self {
            estimate,
            current: None,
            pending: Some(Playback { timeline, state }),
        }
    }

    /// Returns the pending transition's deadline in local monotonic nanoseconds.
    #[must_use]
    pub fn transition_at(&self) -> Option<u64> {
        self.pending
            .map(|next| self.estimate.room_to_local(next.timeline.base_host_time))
    }

    /// Projects playback at a local time, such as the start of an output frame.
    /// Returns `None` before the initial timeline takes effect.
    #[must_use]
    pub fn at(&self, local_ns: u64) -> Option<PlaybackPoint> {
        let playback = if self.transition_at().is_some_and(|at| at <= local_ns) {
            self.pending
        } else {
            self.current
        }?;
        Some(PlaybackPoint {
            timeline: playback.timeline,
            state: playback.state,
            position: position_at(&playback.timeline, self.estimate.local_to_room(local_ns)),
        })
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
            estimate,
            current: Some(self.current),
            pending: self.pending,
        }
    }
}
