//! Activate playback timelines at their scheduled point on the local clock.

use lmp_core::clock::Estimate;
use lmp_core::message::Timeline;

/// The active playback timeline and at most one pending transition.
///
/// The caller validates room authority and revisions before scheduling an update
/// and initializes a fresh instance from the snapshot on each new connection.
#[derive(Debug)]
pub struct PlaybackTimeline {
    current: Timeline,
    pending: Option<Timeline>,
}

impl PlaybackTimeline {
    /// Starts from a timeline that is already active.
    #[must_use]
    pub fn new(current: Timeline) -> Self {
        Self {
            current,
            pending: None,
        }
    }

    /// Schedules an accepted authoritative timeline, superseding any pending one.
    pub fn schedule(&mut self, timeline: Timeline) {
        self.pending = Some(timeline);
    }

    /// Returns the pending transition's deadline in local monotonic nanoseconds.
    ///
    /// Recheck the deadline when the clock estimate changes.
    #[must_use]
    pub fn next_transition_at(&self, estimate: &Estimate) -> Option<u64> {
        self.pending
            .as_ref()
            .map(|timeline| estimate.room_to_local(timeline.base_host_time))
    }

    /// Activates the pending timeline if its deadline has been reached.
    ///
    /// Returns whether a transition took effect.
    pub fn activate_due(&mut self, local_now_ns: u64, estimate: &Estimate) -> bool {
        if let Some(timeline) = self
            .pending
            .take_if(|timeline| local_now_ns >= estimate.room_to_local(timeline.base_host_time))
        {
            self.current = timeline;
            true
        } else {
            false
        }
    }

    /// Returns the active timeline.
    #[must_use]
    pub fn current(&self) -> &Timeline {
        &self.current
    }
}
