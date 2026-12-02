//! Exercise scheduling from probe replies through playback transitions.

use lmp_client::probe::ProbeScheduler;
use lmp_client::timeline::PlaybackTimeline;
use lmp_core::message::{ProbeReply, Timeline};
use lmp_core::time::{HostTime, PosMs, Rate, Rev};
use lmp_core::timeline::position_at;

const MS: u64 = 1_000_000;
const SECOND: u64 = 1_000 * MS;
const TICK_NS: usize = 100_000;
const PLAY_AT: HostTime = HostTime(24 * SECOND);
const PAUSE_AT: HostTime = HostTime(26 * SECOND);

struct SimulatedClient {
    // These parameters define the true clock, independently of the estimate.
    offset_ns: u64,
    skew_ppm: i64,
    path_delay_ms: u64,
    control_delay_ms: u64,
}

impl SimulatedClient {
    fn local_at(&self, room_ns: u64) -> u64 {
        let local = i128::from(room_ns) * i128::from(1_000_000 + self.skew_ppm) / 1_000_000
            + i128::from(self.offset_ns);
        let Ok(local) = u64::try_from(local) else {
            panic!("simulated local time {local} ns is out of range");
        };
        local
    }

    fn playback_events(&self, initial: Timeline, play: Timeline, pause: Timeline) -> Vec<u64> {
        let mut scheduler = ProbeScheduler::new();
        let mut player = PlaybackTimeline::new(initial);
        let mut pending_reply: Option<(u64, ProbeReply)> = None;
        let mut events = Vec::new();

        // The room sends each update 500 ms before it takes effect.
        let play_arrives = play.base_host_time.0 - 500 * MS + self.control_delay_ms * MS;
        let pause_arrives = pause.base_host_time.0 - 500 * MS + self.control_delay_ms * MS;

        for room_ns in (0..=PAUSE_AT.0 + SECOND).step_by(TICK_NS) {
            let local_ns = self.local_at(room_ns);
            if let Some((_, reply)) = pending_reply.take_if(|(arrival, _)| *arrival <= room_ns) {
                let result = scheduler.receive_reply(&reply, local_ns);
                assert!(
                    matches!(result, Ok(Some(_))),
                    "probe {}: {result:?}",
                    reply.seq
                );
            }
            // Lose one packet in the startup burst, and vary the symmetric delay.
            if let Some(probe) = scheduler.poll_probe(local_ns)
                && probe.seq != 2
            {
                let delay_ns = self.path_delay_ms * MS + u64::from(probe.seq % 5) * (MS / 2);
                let server_receive = room_ns + delay_ns;
                assert!(
                    pending_reply.is_none(),
                    "the previous probe is still in flight"
                );
                pending_reply = Some((
                    server_receive + delay_ns,
                    ProbeReply {
                        seq: probe.seq,
                        t0: probe.t0,
                        t1: HostTime(server_receive),
                        t2: HostTime(server_receive),
                    },
                ));
            }

            if room_ns == 2_900 * MS {
                let Some(estimate) = scheduler.estimate() else {
                    panic!("no estimate within 3 s");
                };
                let error = estimate.local_to_room(local_ns).0.abs_diff(room_ns);
                assert!(error < 2 * MS, "startup offset error: {error} ns");
            }

            if room_ns == play_arrives {
                assert_eq!(player.current(), &initial);
                assert!(
                    scheduler
                        .estimate()
                        .is_some_and(|estimate| estimate.skew_estimated)
                );
                player.schedule(play);
                assert_eq!(player.current(), &initial);
            }
            if room_ns == pause_arrives {
                assert_eq!(player.current(), &play);
                player.schedule(pause);
                assert_eq!(player.current(), &play);
            }

            if let Some(estimate) = scheduler.estimate() {
                if player.activate_due(local_ns, &estimate) {
                    events.push(room_ns);
                    let expected = if events.len() == 1 { play } else { pause };
                    assert_eq!(player.current(), &expected);
                }
                if room_ns == PLAY_AT.0 + SECOND {
                    let position = position_at(player.current(), estimate.local_to_room(local_ns));
                    assert!(position.0.abs_diff(initial.base_pos_ms.0 + 1_000) <= 1);
                }
            }
        }

        assert_eq!(player.current(), &pause);
        assert_eq!(
            position_at(player.current(), HostTime(PAUSE_AT.0 + SECOND)),
            PosMs(2_425)
        );
        events
    }
}

#[test]
fn two_clients_play_and_pause_at_the_same_room_times() {
    let initial = Timeline {
        base_host_time: HostTime(0),
        base_pos_ms: PosMs(425),
        rate: Rate::ZERO,
        rev: Rev(0),
    };
    let play = Timeline {
        base_host_time: PLAY_AT,
        base_pos_ms: position_at(&initial, PLAY_AT),
        rate: Rate::NORMAL,
        rev: Rev(1),
    };
    let pause = Timeline {
        base_host_time: PAUSE_AT,
        base_pos_ms: position_at(&play, PAUSE_AT),
        rate: Rate::ZERO,
        rev: Rev(2),
    };

    let first = SimulatedClient {
        offset_ns: 123 * MS,
        skew_ppm: -70,
        path_delay_ms: 4,
        control_delay_ms: 35,
    };
    let second = SimulatedClient {
        offset_ns: 6 * SECOND,
        skew_ppm: 85,
        path_delay_ms: 16,
        control_delay_ms: 110,
    };
    let first_events = first.playback_events(initial, play, pause);
    let second_events = second.playback_events(initial, play, pause);
    assert_eq!(first_events.len(), 2);
    assert_eq!(second_events.len(), 2);

    for ((a, b), target) in first_events
        .into_iter()
        .zip(second_events)
        .zip([PLAY_AT, PAUSE_AT])
    {
        assert!(
            a.abs_diff(target.0) < MS,
            "first client: {a} ns vs {target:?}"
        );
        assert!(
            b.abs_diff(target.0) < MS,
            "second client: {b} ns vs {target:?}"
        );
        assert!(
            a.abs_diff(b) < MS,
            "clients transitioned at {a} ns and {b} ns"
        );
    }
}
