//! Translate room time into player operations. No media URLs or credentials cross this boundary.

use lmp_client::session::Session;
use lmp_client::timeline::{PlaybackPoint, PlaybackSchedule};
use lmp_core::drift::{Correction, DriftController, DriftThresholds};
use lmp_core::message::{PlaybackState, QueueEntry, SetReady};
use lmp_core::time::{Epoch, PosMs, Rev};

/// The complete desired state of the local player for this instant.
#[derive(Clone, Debug, uniffi::Record)]
pub struct PlaybackTarget {
    /// Return this value with every sample, including asynchronous completions.
    pub generation: u64,
    /// Resolve this entry with the signed-in local music library.
    pub current: QueueEntry,
    /// Optional preload hint, never permission to start the next entry.
    pub next: Option<QueueEntry>,
    /// Suspended and paused targets must both be silent.
    pub state: PlaybackState,
    /// Projected media position in milliseconds.
    pub position_ms: u64,
    /// The uncorrected room rate for players unable to apply continuous speed changes.
    pub nominal_rate: u32,
    /// Desired rate in millionths, including drift correction. Zero means stop.
    pub rate: u32,
    /// Align once on this update, even for a repeated track or short seek.
    pub seek: bool,
}

/// A nonblocking reading from the player bound to this client.
#[derive(Clone, Copy, Debug, uniffi::Record)]
pub struct PlayerSample {
    /// Generation captured when the decoder operation was issued.
    pub generation: u64,
    /// Rendered position in milliseconds, preferably compensated for output latency.
    pub position_ms: u64,
    /// False until preparation, buffering and any requested seek have settled.
    pub ready: bool,
    /// End position of continuous buffered media, in milliseconds if known.
    pub buffered_until: Option<u64>,
    /// Actual end of this entry reported by its decoder.
    pub ended: bool,
}

/// Implement on the player's serial executor. Callbacks must not block or throw.
#[uniffi::export(callback_interface)]
pub trait PlayerAdapter: Send + Sync {
    /// Return the latest measurement, or None while no decoder is attached.
    fn sample(&self) -> Option<PlayerSample>;
    /// Apply a target idempotently. None cancels outstanding work and stops playback.
    fn apply(&self, target: Option<PlaybackTarget>);
}

// Only these two entries and the accepted mapping can survive an offline tick.
// Never use the old estimate to schedule a command on the replacement socket.
struct Offline {
    epoch: Epoch,
    current: QueueEntry,
    next: Option<QueueEntry>,
    schedule: PlaybackSchedule,
}

struct Active {
    epoch: Epoch,
    entry: QueueEntry,
    revision: Rev,
}

fn same_entry(a: &QueueEntry, b: &QueueEntry) -> bool {
    a.entry_id == b.entry_id
        && a.content.provider == b.content.provider
        && a.content.id == b.content.id
}

pub(super) struct Renderer {
    adapter: Box<dyn PlayerAdapter>,
    active: Option<Active>,
    offline: Option<Offline>,
    generation: u64,
    drift: DriftController,
    last_ready: Option<(SetReady, u64)>,
    advanced: bool,
}

impl Renderer {
    pub(super) fn new(adapter: Box<dyn PlayerAdapter>) -> Self {
        Self {
            adapter,
            active: None,
            offline: None,
            generation: 0,
            drift: DriftController::new(DriftThresholds::AUDIO),
            last_ready: None,
            advanced: false,
        }
    }

    pub(super) fn stop(&mut self) {
        self.offline = None;
        if self.active.take().is_some() {
            self.adapter.apply(None);
        }
    }

    pub(super) fn preserve(&mut self, room: &Session, now: u64) {
        // A failed replacement socket may have no snapshot yet. Keep the
        // previous schedule unless an accepted queue invalidates its head.
        let Some(snapshot) = room.snapshot() else {
            return;
        };
        let Some(entry) = snapshot.queue.first() else {
            self.stop();
            return;
        };
        if self
            .active
            .as_ref()
            .is_some_and(|a| !same_entry(&a.entry, entry))
            || self
                .offline
                .as_ref()
                .is_some_and(|o| !same_entry(&o.current, entry))
        {
            self.stop();
        }
        if let Some(held) = &mut self.offline {
            held.schedule = held.schedule.retain_announced(snapshot.timeline, now);
        }
        if let (Some((epoch, _)), Some(mut schedule)) = (room.version(), room.playback_schedule()) {
            if let Some(held) = &self.offline {
                schedule = schedule.with_fallback(held.schedule, now);
            }
            self.offline = Some(Offline {
                epoch,
                current: entry.clone(),
                next: snapshot.queue.get(1).cloned(),
                schedule,
            });
        }
    }

    pub(super) fn offline_tick(&mut self, now: u64) {
        if let Some(previous) = self.offline.take() {
            if let Some(point) = previous.schedule.at(now) {
                self.render(
                    previous.epoch,
                    &previous.current,
                    previous.next.as_ref(),
                    point,
                    false,
                );
            }
            self.offline = Some(previous);
        }
    }

    pub(super) fn update(
        &mut self,
        room: &Session,
        now: u64,
        host: bool,
    ) -> (Option<SetReady>, bool) {
        let Some((epoch, _)) = room.version() else {
            return (None, false);
        };
        let Some(snapshot) = room.snapshot() else {
            return (None, false);
        };
        let Some(entry) = snapshot.queue.first() else {
            self.stop();
            return (None, false);
        };
        let Some(point) = room.playback_schedule().and_then(|s| s.at(now)) else {
            // A new clock estimate can arrive before the Welcome timeline
            // starts. Keep rendering the same head until its new deadline,
            // without acknowledging the pending transition or sending skips.
            if self.offline.is_some() {
                self.preserve(room, now);
                self.offline_tick(now);
            } else {
                self.stop();
            }
            return (None, false);
        };
        let reconnect = self.offline.take().is_some();
        let (ready, ended) = self.render(epoch, entry, snapshot.queue.get(1), point, reconnect);
        // Never acknowledge a seek with the previous decoder's readiness or
        // emit an automatic skip while a more recent timeline is pending.
        if snapshot.timeline.rev != point.timeline.rev {
            return (None, false);
        }
        let advance = host && ended && !self.advanced;
        self.advanced |= advance;
        // A moving buffer horizon must not consume the room's control budget.
        let changed = self.last_ready.is_none_or(|(old, at)| {
            old.ready != ready.ready || (old != ready && now.saturating_sub(at) >= super::SECOND)
        });
        if changed {
            self.last_ready = Some((ready, now));
        }
        (changed.then_some(ready), advance)
    }

    fn render(
        &mut self,
        epoch: Epoch,
        entry: &QueueEntry,
        next: Option<&QueueEntry>,
        point: PlaybackPoint,
        reconnect: bool,
    ) -> (SetReady, bool) {
        let replaced = self
            .active
            .as_ref()
            .is_none_or(|a| !same_entry(&a.entry, entry));
        let changed = reconnect
            || replaced
            || self
                .active
                .as_ref()
                .is_some_and(|a| a.epoch != epoch || a.revision != point.timeline.rev);
        if changed {
            self.generation = self.generation.wrapping_add(1);
            self.last_ready = None;
            self.advanced = false;
            self.drift = DriftController::new(DriftThresholds::AUDIO);
            self.active = Some(Active {
                epoch,
                entry: entry.clone(),
                revision: point.timeline.rev,
            });
        }
        let sample = self
            .adapter
            .sample()
            .filter(|s| !changed && s.generation == self.generation);
        let playing = point.state == PlaybackState::Playing;
        let mut rate = point.timeline.rate.0;
        let mut seek = reconnect || replaced || (changed && !playing);
        let mut report = SetReady {
            ready: false,
            buffered_until: None,
        };
        if let Some(s) = sample {
            report.buffered_until = s.buffered_until.map(PosMs);
            report.ready = s.ready
                && !s.ended
                && s.buffered_until
                    .is_none_or(|until| until >= point.position.0);
            // A running decoder can measure drift even when its buffer falls
            // short of the room position. It may need a seek to catch up.
            if playing && s.ready && !s.ended {
                self.drift.finish_seek();
                match self
                    .drift
                    .update(point.state, PosMs(s.position_ms), point.position)
                {
                    Correction::Slew { rate_delta_micros } => {
                        rate = rate.saturating_add_signed(rate_delta_micros)
                    }
                    Correction::Seek { .. } => {
                        self.generation = self.generation.wrapping_add(1);
                        seek = true;
                        report.ready = false;
                    }
                    Correction::None => {}
                }
            }
        }
        self.adapter.apply(Some(PlaybackTarget {
            generation: self.generation,
            current: entry.clone(),
            next: next.cloned(),
            state: point.state,
            position_ms: point.position.0,
            nominal_rate: point.timeline.rate.0,
            rate,
            seek,
        }));
        (report, playing && sample.is_some_and(|s| s.ended))
    }
}
