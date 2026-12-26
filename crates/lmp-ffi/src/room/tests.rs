//! Synthetic monotonic time. No sleeps, real sockets or media devices.
use std::sync::Arc;

use lmp_core::codec::{decode, encode};
use lmp_core::message::{
    Envelope, Extension, HostMode, Member, PlaybackState, ProbeReply, Profile, QueueChanged,
    QueueEntry, Resync, ServerMessage, ServerRestarting, Timeline, Welcome,
};
use lmp_core::time::{Epoch, HostTime, Rev};

use super::*;

const ID: ClientId = ClientId([12; 16]);
const EPOCH: Epoch = Epoch(2);

#[derive(Default)]
struct Trace {
    sample: Option<PlayerSample>,
    target: Option<PlaybackTarget>,
    messages: Vec<ClientMessage>,
    reject: bool,
    closes: Vec<(u64, bool)>,
}

#[derive(Clone, Default)]
struct Ports(Arc<Mutex<Trace>>);

impl Ports {
    fn trace(&self) -> MutexGuard<'_, Trace> {
        self.0.lock().unwrap()
    }
    fn target(&self) -> PlaybackTarget {
        self.trace().target.clone().unwrap()
    }
    fn feedback(&self) -> PlayerSample {
        let target = self.target();
        PlayerSample {
            generation: target.generation,
            position_ms: target.position_ms,
            ready: true,
            buffered_until: None,
            ended: false,
        }
    }
    fn commands(&self) -> Vec<PlayAction> {
        self.trace()
            .messages
            .iter()
            .filter_map(|m| match m {
                ClientMessage::Intent(i) => Some(i.action),
                _ => None,
            })
            .collect()
    }
    fn readiness(&self) -> Vec<bool> {
        self.trace()
            .messages
            .iter()
            .filter_map(|m| match m {
                ClientMessage::SetReady(r) => Some(r.ready),
                _ => None,
            })
            .collect()
    }
}

impl PlayerAdapter for Ports {
    fn sample(&self) -> Option<PlayerSample> {
        self.trace().sample
    }
    fn apply(&self, target: Option<PlaybackTarget>) {
        self.trace().target = target;
    }
}

impl RoomTransport for Ports {
    fn connect(&self, _: u64, path: String) {
        assert_eq!(path, "/rooms/72");
    }
    fn send(&self, _: u64, frame: Vec<u8>) -> bool {
        let mut trace = self.trace();
        if trace.reject {
            return false;
        }
        trace
            .messages
            .push(decode::<ClientMessage>(&frame).unwrap().body);
        true
    }
    fn close(&self, connection: u64, leave: bool) {
        self.trace().closes.push((connection, leave));
    }
}

fn frame(rev: u64, body: ServerMessage) -> Vec<u8> {
    encode(&Envelope::new(EPOCH, Rev(rev), body)).unwrap()
}

fn room() -> Snapshot {
    let track = Content {
        provider: "opensubsonic:friends".into(),
        id: "song".into(),
        duration_hint: None,
        fingerprint: None,
    };
    Snapshot {
        room: RoomId("r".into()),
        profile: Profile::ControlOnly,
        host_mode: HostMode::SingleHost,
        host: Some(ID),
        state: PlaybackState::Playing,
        timeline: Timeline {
            base_host_time: HostTime(0),
            base_pos_ms: PosMs(0),
            rate: Rate::NORMAL,
            rev: Rev(1),
        },
        queue: (1..=2)
            .map(|entry_id| QueueEntry {
                entry_id,
                content: track.clone(),
                added_by: None,
            })
            .collect(),
        queue_rev: Rev(1),
        members: vec![Member {
            client_id: ID,
            ready: false,
            buffered_until: None,
        }],
    }
}

fn admit(client: &RoomClient, connection: u64, state: Snapshot) {
    client.opened(connection).unwrap();
    let rev = state.timeline.rev.0;
    client
        .receive(
            connection,
            frame(
                rev,
                ServerMessage::Welcome(Welcome {
                    epoch: EPOCH,
                    snapshot: state,
                }),
            ),
        )
        .unwrap();
    client
        .receive(
            connection,
            frame(
                rev,
                ServerMessage::Extension(Extension {
                    name: "x.lmp.web-membership".into(),
                    payload: vec![9; 32],
                }),
            ),
        )
        .unwrap();
    assert!(!client.can_control().unwrap());
    let mut d = client.driver().unwrap();
    let ClientMessage::Probe(p) = decode::<ClientMessage>(&d.web.poll(0).unwrap()[0])
        .unwrap()
        .body
    else {
        panic!("missing probe")
    };
    d.last_rx = 0;
    d.web
        .receive(
            &frame(
                rev,
                ServerMessage::ProbeReply(ProbeReply {
                    seq: p.seq,
                    t0: p.t0,
                    t1: HostTime(0),
                    t2: HostTime(0),
                }),
            ),
            0,
        )
        .unwrap();
    d.tick(0).unwrap();
}

fn join(state: Snapshot) -> (RoomClient, Ports) {
    let ports = Ports::default();
    let client = RoomClient::new(
        "r".into(),
        ID,
        None,
        Box::new(ports.clone()),
        Box::new(ports.clone()),
    )
    .unwrap();
    client.start().unwrap();
    admit(&client, 1, state);
    (client, ports)
}

#[test]
fn repeated_song_waits_for_the_matching_timeline_and_rejects_an_old_end() {
    let (client, ports) = join(room());
    let mut sample = ports.feedback();
    assert_eq!(ports.target().next.unwrap().entry_id, 2);
    sample.ended = true;
    ports.trace().sample = Some(sample);
    let mut d = client.driver().unwrap();
    d.tick(1).unwrap();
    d.tick(2).unwrap();
    assert_eq!(ports.commands(), [PlayAction::SkipNext]);
    d.web
        .receive(
            &frame(
                2,
                ServerMessage::QueueChanged(QueueChanged {
                    tracks: room().queue[1..].to_vec(),
                    rev: Rev(2),
                }),
            ),
            3,
        )
        .unwrap();
    d.tick(3).unwrap();
    assert!(ports.trace().target.is_none());
    d.web
        .receive(
            &frame(
                2,
                ServerMessage::Timeline(Timeline {
                    rev: Rev(2),
                    ..room().timeline
                }),
            ),
            4,
        )
        .unwrap();
    d.tick(4).unwrap();
    d.tick(5).unwrap();
    assert_eq!(ports.target().current.entry_id, 2);
    assert_ne!(ports.target().generation, sample.generation);
    assert_eq!(ports.commands(), [PlayAction::SkipNext]);
}

#[test]
fn future_seek_waits_for_a_new_sample_and_ignores_replaced_operations() {
    let (client, ports) = join(room());
    let mut sample = ports.feedback();
    ports.trace().sample = Some(sample);
    let mut d = client.driver().unwrap();
    d.tick(1).unwrap();
    assert_eq!(ports.readiness(), [false, true]);
    let mut snapshot = room();
    snapshot.timeline = Timeline {
        base_host_time: HostTime(SECOND),
        base_pos_ms: PosMs(7_000),
        rate: Rate::ZERO,
        rev: Rev(2),
    };
    snapshot.state = PlaybackState::Suspending;
    d.web
        .receive(&frame(2, ServerMessage::Resync(Resync { snapshot })), 2)
        .unwrap();
    sample.ended = true;
    ports.trace().sample = Some(sample);
    d.tick(SECOND - 1).unwrap();
    assert_eq!(ports.target().state, PlaybackState::Playing);
    assert_eq!(ports.readiness(), [false, true]);
    d.tick(SECOND).unwrap();
    assert!(ports.target().seek);
    assert_eq!(ports.target().position_ms, 7_000);
    d.tick(SECOND + 1).unwrap();
    assert!(!ports.target().seek);
    let mut ready = ports.feedback();
    ready.buffered_until = Some(6_999);
    ports.trace().sample = Some(ready);
    d.tick(SECOND + 2).unwrap();
    assert_eq!(ports.readiness(), [false, true, false]);
    ready.buffered_until = Some(7_000);
    ports.trace().sample = Some(ready);
    d.tick(SECOND + 3).unwrap();
    ready.buffered_until = Some(7_100);
    ports.trace().sample = Some(ready);
    d.tick(SECOND + 4).unwrap();
    ports.trace().sample = None;
    d.tick(SECOND + 5).unwrap();
    assert_eq!(ports.readiness(), [false, true, false, true, false]);
    assert!(ports.commands().is_empty());
}

#[test]
fn drift_recovery_invalidates_pre_seek_samples() {
    let (client, ports) = join(room());
    let mut sample = ports.feedback();
    sample.position_ms = 40;
    ports.trace().sample = Some(sample);
    let mut d = client.driver().unwrap();
    d.tick(1).unwrap();
    assert_eq!(ports.target().rate, 995_000);
    d.tick(2).unwrap();
    assert!(!ports.target().seek);
    assert_eq!(ports.target().nominal_rate, Rate::NORMAL.0);
    assert_ne!(ports.target().rate, ports.target().nominal_rate);
    d.tick(3).unwrap();
    let target = ports.target();
    assert!(target.seek);
    assert_ne!(target.generation, sample.generation);
    d.tick(4).unwrap();
    assert!(!ports.target().seek);
    assert!(!ports.readiness().last().unwrap());
}

#[test]
fn rejoin_keeps_playing_until_the_replacement_deadline() {
    let (client, ports) = join(room());
    let generation = ports.target().generation;
    let pause = Timeline {
        base_host_time: HostTime(SECOND),
        base_pos_ms: PosMs(1_000),
        rate: Rate::ZERO,
        rev: Rev(2),
    };
    client
        .receive(1, frame(2, ServerMessage::Timeline(pause)))
        .unwrap();
    client.disconnected(1, 1006).unwrap();
    {
        let mut d = client.driver().unwrap();
        let retry_at = d.retry_at;
        d.tick(retry_at).unwrap();
    }

    // The new Welcome supersedes the old pause. The first clock probe
    // succeeds before either deadline. Neither should stop playback early.
    let mut state = room();
    state.timeline = Timeline {
        base_host_time: HostTime(2 * SECOND),
        base_pos_ms: PosMs(2_000),
        rev: Rev(3),
        ..pause
    };
    state.state = PlaybackState::Paused;
    let initial_reports = ports.readiness();
    admit(&client, 2, state);
    let mut d = client.driver().unwrap();
    for now in [SECOND / 2, SECOND, 2 * SECOND - 1] {
        d.tick(now).unwrap();
        let target = ports.target();
        assert_eq!(target.generation, generation);
        assert_eq!(target.state, PlaybackState::Playing);
        assert_eq!(target.position_ms, now / 1_000_000);
        assert!(!target.seek);
        assert_eq!(ports.readiness(), initial_reports);
    }
    d.tick(2 * SECOND).unwrap();
    let target = ports.target();
    assert_ne!(target.generation, generation);
    assert_eq!(target.state, PlaybackState::Paused);
    assert_eq!(target.position_ms, 2_000);
    assert!(target.seek);
}

#[test]
fn rejoin_never_uses_the_previous_schedule_for_a_repeated_song() {
    let (client, ports) = join(room());
    client.disconnected(1, 1006).unwrap();
    {
        let mut d = client.driver().unwrap();
        let retry_at = d.retry_at;
        d.tick(retry_at).unwrap();
    }
    let mut state = room();
    state.queue.remove(0);
    state.queue_rev = Rev(2);
    state.timeline.base_host_time = HostTime(SECOND);
    state.timeline.rev = Rev(2);
    admit(&client, 2, state);
    assert!(ports.trace().target.is_none());
    let mut d = client.driver().unwrap();
    d.tick(SECOND - 1).unwrap();
    assert!(ports.trace().target.is_none());
    d.tick(SECOND).unwrap();
    assert_eq!(ports.target().current.entry_id, 2);
    assert!(ports.target().seek);
}

#[test]
fn restart_preserves_scheduled_pause_and_realigns_after_reconnect() {
    let (client, ports) = join(room());
    let pause = Timeline {
        base_host_time: HostTime(SECOND),
        base_pos_ms: PosMs(1000),
        rate: Rate::ZERO,
        rev: Rev(2),
    };
    client
        .receive(1, frame(2, ServerMessage::Timeline(pause)))
        .unwrap();
    client
        .receive(
            1,
            frame(
                2,
                ServerMessage::ServerRestarting(ServerRestarting {
                    retry_after_ms: 2000,
                }),
            ),
        )
        .unwrap();
    assert_eq!(client.status().unwrap(), RoomStatus::Reconnecting);
    assert!(matches!(client.play(), Err(RoomError::NotReady)));
    {
        let mut d = client.driver().unwrap();
        let retry_at = d.retry_at;
        assert!(retry_at > 2 * SECOND);
        d.tick(SECOND).unwrap();
        assert_eq!(ports.target().state, PlaybackState::Paused);
        d.tick(retry_at).unwrap();
    }
    let mut state = room();
    state.timeline = Timeline {
        base_pos_ms: PosMs(42),
        base_host_time: HostTime(0),
        ..pause
    };
    state.state = PlaybackState::Paused;
    admit(&client, 2, state);
    assert!(ports.target().seek);
    assert_eq!(ports.target().position_ms, 42);
    client.disconnected(1, 4010).unwrap();
    client.receive(1, vec![255]).unwrap();
    assert_eq!(client.status().unwrap(), RoomStatus::Joined);
    client.disconnected(2, 4010).unwrap();
    assert_eq!(client.status().unwrap(), RoomStatus::Closed);
    client.leave().unwrap();
    assert!(ports.trace().target.is_none());
    assert_eq!(ports.trace().closes, [(1, false)]);
}

#[test]
fn guest_can_suggest_but_cannot_control_and_failed_writes_do_not_replay() {
    let mut state = room();
    state.host = None;
    let (client, ports) = join(state);
    assert!(matches!(client.pause(), Err(RoomError::NotHost)));
    assert!(matches!(client.set_rate(0), Err(RoomError::Invalid { .. })));
    let content = room().queue[0].content.clone();
    client.suggest(content.clone()).unwrap();
    ports.trace().reject = true;
    assert!(matches!(
        client.suggest(content),
        Err(RoomError::SendFailed)
    ));
    assert_eq!(client.status().unwrap(), RoomStatus::Reconnecting);
    let retry = client.driver().unwrap().retry_at;
    client.driver().unwrap().tick(retry).unwrap();
    ports.trace().reject = false;
    admit(&client, 2, room());
    assert_eq!(
        ports
            .trace()
            .messages
            .iter()
            .filter(|m| matches!(m, ClientMessage::Suggest(_)))
            .count(),
        1
    );
    assert!(client.can_control().unwrap());
    client.play().unwrap();
    client.seek(12_345).unwrap();
    client.set_rate(1_250_000).unwrap();
    client.skip_next().unwrap();
    assert_eq!(
        ports.commands(),
        [
            PlayAction::Play,
            PlayAction::Seek {
                pos_ms: PosMs(12_345)
            },
            PlayAction::SetRate {
                rate: Rate(1_250_000)
            },
            PlayAction::SkipNext
        ]
    );
}

#[test]
fn routing_failures_wait_for_the_app_without_losing_membership() {
    for (code, issue) in [
        (4014, RoomRouteIssue::WrongNode),
        (4015, RoomRouteIssue::RoomUnavailable),
    ] {
        let (client, ports) = join(room());
        assert!(matches!(client.retry_route(), Err(RoomError::NotReady)));
        client.disconnected(1, code).unwrap();
        client.disconnected(1, 4011).unwrap();
        assert_eq!(client.route_issue().unwrap(), Some(issue));
        let later = 60 * SECOND;
        client.driver().unwrap().tick(later).unwrap();
        assert_eq!(client.status().unwrap(), RoomStatus::Reconnecting);
        client.retry_route().unwrap();
        assert_eq!(client.route_issue().unwrap(), None);
        assert!(matches!(client.retry_route(), Err(RoomError::NotReady)));
        client.driver().unwrap().tick(later).unwrap();
        assert_eq!(client.status().unwrap(), RoomStatus::Connecting);
        client.disconnected(1, code).unwrap();
        assert_eq!(client.route_issue().unwrap(), None);
        admit(&client, 2, room());
        assert!(ports.trace().messages.iter().any(|message| matches!(
            message,
            ClientMessage::Extension(x) if x.name == "x.lmp.membership"
                && x.payload == [&[1][..], &[9; 32]].concat()
        )));
        client.disconnected(2, code).unwrap();
        client.leave().unwrap();
        assert_eq!(client.route_issue().unwrap(), None);
        assert!(matches!(client.retry_route(), Err(RoomError::NotReady)));
        client.driver().unwrap().tick(u64::MAX).unwrap();
        assert_eq!(client.status().unwrap(), RoomStatus::Closed);
    }
}

#[test]
fn timeout_retries_with_a_proof_and_expiry_retries_without_it() {
    let (client, ports) = join(room());
    // An unsolicited reply must not hide a silent server.
    client
        .receive(
            1,
            frame(
                1,
                ServerMessage::ProbeReply(ProbeReply {
                    seq: 999,
                    t0: 0,
                    t1: HostTime(0),
                    t2: HostTime(0),
                }),
            ),
        )
        .unwrap();
    {
        let mut driver = client.driver().unwrap();
        assert_eq!(driver.last_rx, 0);
        driver.tick(SILENCE_NS).unwrap();
        assert_eq!(driver.status, RoomStatus::Reconnecting);
        let retry = driver.retry_at;
        driver.tick(retry).unwrap();
    }
    assert_eq!(ports.trace().closes, [(1, false)]);
    client.opened(2).unwrap();
    client.disconnected(2, 4011).unwrap();
    let retry = client.driver().unwrap().retry_at;
    client.driver().unwrap().tick(retry).unwrap();
    client.opened(3).unwrap();
    let proofs: Vec<_> = ports
        .trace()
        .messages
        .iter()
        .filter_map(|message| match message {
            ClientMessage::Extension(x) if x.name == "x.lmp.membership" => Some(x.payload.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(proofs, [vec![0], [&[1][..], &[9; 32]].concat(), vec![0]]);
    client.disconnected(3, 1002).unwrap();
    client.driver().unwrap().tick(u64::MAX).unwrap();
    assert_eq!(client.status().unwrap(), RoomStatus::Closed);
    assert!(ports.trace().target.is_none());
}

#[test]
fn reentry_fails_fast_and_an_invalid_join_never_publishes_a_snapshot() {
    let ports = Ports::default();
    let client = RoomClient::new(
        "r".into(),
        ID,
        None,
        Box::new(ports.clone()),
        Box::new(ports.clone()),
    )
    .unwrap();
    client.start().unwrap();
    {
        let _inside_callback = client.driver().unwrap();
        assert!(matches!(client.tick(), Err(RoomError::Busy)));
    }
    client.opened(1).unwrap();
    client
        .receive(
            1,
            frame(
                1,
                ServerMessage::Welcome(Welcome {
                    epoch: EPOCH,
                    snapshot: room(),
                }),
            ),
        )
        .unwrap();
    assert!(client.snapshot().unwrap().is_none());
    assert!(matches!(
        client.receive(1, vec![255]),
        Err(RoomError::Invalid { .. })
    ));
    assert_eq!(client.status().unwrap(), RoomStatus::Closed);
    assert!(client.snapshot().unwrap().is_none());
    assert_eq!(ports.trace().closes, [(1, false)]);
}

#[test]
fn a_short_buffer_behind_room_time_still_gets_a_corrective_seek() {
    let mut state = room();
    state.timeline.base_pos_ms = PosMs(18_000);
    let (client, ports) = join(state);
    let sample = PlayerSample {
        position_ms: 10_000,
        buffered_until: Some(12_000),
        ..ports.feedback()
    };
    ports.trace().sample = Some(sample);
    client.driver().unwrap().tick(1).unwrap();
    let target = ports.target();
    assert!(target.seek);
    assert_eq!(target.position_ms, 18_000);
    assert_ne!(target.generation, sample.generation);
    assert_eq!(ports.readiness(), [false]);
}

#[test]
fn disconnect_between_queue_replacement_and_timeline_stops_the_removed_head() {
    for tracks in [vec![], room().queue[1..].to_vec()] {
        let (client, ports) = join(room());
        assert_eq!(ports.target().current.entry_id, 1);
        client
            .receive(
                1,
                frame(
                    2,
                    ServerMessage::QueueChanged(QueueChanged {
                        tracks,
                        rev: Rev(2),
                    }),
                ),
            )
            .unwrap();
        // No tick has run since the queue update.
        client.disconnected(1, 1006).unwrap();
        assert!(ports.trace().target.is_none());
        client.tick().unwrap();
        assert!(ports.trace().target.is_none());
    }
}
