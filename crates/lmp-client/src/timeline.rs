//! Activate playback timelines at their scheduled point on the local clock.

use lmp_core::clock::Estimate;
use lmp_core::message::{PlaybackState, Timeline};

#[derive(Debug)]
struct Playback {
    timeline: Timeline,
    state: PlaybackState,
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
}
