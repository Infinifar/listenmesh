//! Derive the media position from a timeline and the room clock.

use crate::message::Timeline;
use crate::time::{HostTime, PosMs, Rate};

const NANOS_PER_MILLISECOND: u128 = 1_000_000;

/// Returns the media position in whole milliseconds at room time `room_now`.
///
/// At and before `base_host_time`, or at any time when the rate is zero, the
/// result is `base_pos_ms`. Playback advance is rounded down to whole
/// milliseconds. The result saturates at `u64::MAX` without consulting the
/// media duration (see protocol §6.4).
#[must_use]
pub fn position_at(timeline: &Timeline, room_now: HostTime) -> PosMs {
    let elapsed_ns = room_now
        .as_nanos()
        .saturating_sub(timeline.base_host_time.as_nanos());
    let advance_ms = u128::from(elapsed_ns) * u128::from(timeline.rate.as_micros())
        / (NANOS_PER_MILLISECOND * u128::from(Rate::SCALE));
    let position_ms = u128::from(timeline.base_pos_ms.0) + advance_ms;
    PosMs(u64::try_from(position_ms).unwrap_or(u64::MAX))
}
