//! Connect the room actor and client session through encoded LMP envelopes.

use std::error::Error;
use std::sync::mpsc::SyncSender;
use std::time::Duration;

use lmp_client::session::{DriftMeasurement, Session};
use lmp_core::codec::{decode, encode};
use lmp_core::message::{
    ClientEnvelope, ClientId, ClientMessage, Content, Envelope, Intent, PlayAction, PlaybackState,
    RoomId, ServerEnvelope, ServerMessage, SetReady, Suggest,
};
use lmp_core::time::{HostTime, PosMs, Rate};
use lmp_core::timeline::position_at;
use lmp_server::room::{Room, RoomConfig, RoomInput};

const MS: u64 = 1_000_000;
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

struct Driver {
    input: SyncSender<RoomInput>,
    room: Room,
}

impl Driver {
    fn new(id: RoomId) -> Self {
        Self::with_config(id, RoomConfig::default())
    }

    fn with_config(id: RoomId, config: RoomConfig) -> Self {
        let (input, room) = Room::new(id, config);
        Self { input, room }
    }

    fn send(&mut self, from: ClientId, envelope: &ClientEnvelope, room_ms: u64) -> TestResult {
        let bytes = encode(envelope)?;
        self.input.try_send(RoomInput::Message {
            from,
            envelope: decode(&bytes)?,
            now: HostTime(room_ms * MS),
        })?;
        assert!(self.room.process_next()?);
        Ok(())
    }

    fn receive(&mut self, peer: &mut Peer, room_ms: u64) -> TestResult<ServerEnvelope> {
        let bytes = self.room.pop_for(peer.id).ok_or("missing room message")?;
        peer.session.receive(&bytes, peer.local_at(room_ms))?;
        Ok(decode(&bytes)?)
    }

    fn drain(&mut self, peer: &mut Peer, room_ms: u64) -> TestResult<Vec<ServerEnvelope>> {
        let mut received = Vec::new();
        while let Some(bytes) = self.room.pop_for(peer.id) {
            peer.session.receive(&bytes, peer.local_at(room_ms))?;
            received.push(decode(&bytes)?);
        }
        Ok(received)
    }

    fn tick(&mut self, room_ms: u64) -> TestResult {
        self.input.try_send(RoomInput::Tick {
            now: HostTime(room_ms * MS),
        })?;
        assert!(self.room.process_next()?);
        Ok(())
    }

    fn join(&mut self, peer: &mut Peer, room_ms: u64) -> TestResult<ServerEnvelope> {
        assert!(peer.session.position(peer.local_at(room_ms)).is_none());
        self.send(peer.id, &peer.session.hello(), room_ms)?;
        let response = self.receive(peer, room_ms)?;
        assert!(matches!(response.body, ServerMessage::Welcome(_)));
        Ok(response)
    }

    fn sync_clock(&mut self, peer: &mut Peer, start_ms: u64) -> TestResult {
        let one_way_ms = 7;
        for sent_ms in (start_ms..start_ms + 300).step_by(100) {
            let local_ns = peer.local_at(sent_ms);
            let probe = peer.session.poll_probe(local_ns).ok_or("missing probe")?;
            self.send(peer.id, &probe, sent_ms + one_way_ms)?;
            let response = self.receive(peer, sent_ms + 2 * one_way_ms)?;
            assert!(matches!(response.body, ServerMessage::ProbeReply(_)));
        }
        Ok(())
    }

    fn send_body(&mut self, peer: &Peer, body: ClientMessage, room_ms: u64) -> TestResult {
        let (epoch, rev) = peer.session.version().ok_or("peer has not joined")?;
        self.send(peer.id, &Envelope::new(epoch, rev, body), room_ms)
    }
}

struct Peer {
    id: ClientId,
    offset_ms: u64,
    session: Session,
}

impl Peer {
    fn new(room: &RoomId, id: u8, offset_ms: u64) -> Self {
        let id = ClientId([id; 16]);
        Self {
            id,
            offset_ms,
            session: Session::new(room.clone(), id),
        }
    }

    fn local_at(&self, room_ms: u64) -> u64 {
        (room_ms + self.offset_ms) * MS
    }

    fn position(&mut self, room_ms: u64) -> Option<PosMs> {
        self.session.position(self.local_at(room_ms))
    }

    fn playback_state(&mut self, room_ms: u64) -> Option<PlaybackState> {
        self.session.playback_state(self.local_at(room_ms))
    }
}

fn suggest(id: &str) -> ClientMessage {
    ClientMessage::Suggest(Suggest {
        track: Content {
            provider: "local".into(),
            id: id.into(),
            duration_hint: Some(100),
            fingerprint: None,
        },
        client_seq: 0,
    })
}

fn intent(action: PlayAction, at_ms: u64) -> ClientMessage {
    ClientMessage::Intent(Intent {
        action,
        at_host_time: Some(HostTime(at_ms * MS)),
    })
}

#[test]
fn canary_uses_the_opted_in_clients_active_media_timeline() -> TestResult {
    let id = RoomId("canary".into());
    let mut driver = Driver::new(id.clone());
    let mut host = Peer::new(&id, 1, 123);
    let mut guest = Peer::new(&id, 2, 6_000);
    guest.session = guest.session.with_drift_canary();
    driver.join(&mut host, 1_000)?;
    driver.join(&mut guest, 1_100)?;
    driver.sync_clock(&mut guest, 1_200)?;
    driver.send_body(&host, suggest("room.wav"), 1_500)?;
    driver.send_body(&host, intent(PlayAction::Play, 2_000), 1_600)?;
    driver.drain(&mut host, 1_700)?;
    driver.drain(&mut guest, 1_700)?;
    driver.tick(2_000)?;
    driver.sync_clock(&mut host, 20_000)?;
    driver.tick(31_999)?;
    assert!(driver.room.pop_for(guest.id).is_none());
    driver.tick(32_000)?;
    assert!(driver.room.pop_for(host.id).is_none());
    let challenge = driver.receive(&mut guest, 32_007)?;
    let ServerMessage::Extension(extension) = challenge.body else {
        return Err("expected a canary request".into());
    };
    let request = guest.session.take_drift_canary().ok_or("missing canary")?;
    let local = guest.local_at(32_008);
    let sample = DriftMeasurement {
        rendered: PosMs(30_002),
        expected: PosMs(30_008),
        playback_at_ns: local,
        timeline_rev: challenge.rev,
    };
    let stale = DriftMeasurement {
        playback_at_ns: local - 1_001 * MS,
        ..sample
    };
    assert!(
        guest
            .session
            .drift_canary_reply(request, stale, local)
            .is_none()
    );
    let reply = guest
        .session
        .drift_canary_reply(request, sample, local)
        .ok_or("missing reply")?;
    assert!(matches!(reply.body, ClientMessage::ReportDrift(report)
        if Some(report.seq) == extension.drift_canary_seq()
            && report.local_pos_ms == sample.rendered
            && report.expected_pos_ms == sample.expected));
    assert!(
        guest
            .session
            .drift_canary_reply(request, sample, local)
            .is_none()
    );
    let previous = driver.room.snapshot();
    driver.send(guest.id, &reply, 32_015)?;
    assert_eq!(driver.room.snapshot(), previous);
    assert!(driver.room.pop_for(guest.id).is_none());
    Ok(())
}

#[test]
fn late_joiner_derives_the_playhead_from_welcome_and_its_room_clock() -> TestResult {
    let id = RoomId("listening".into());
    let mut driver = Driver::new(id.clone());
    let mut host = Peer::new(&id, 1, 123);
    let mut guest = Peer::new(&id, 2, 6_000);
    driver.join(&mut host, 1_000)?;
    driver.sync_clock(&mut host, 1_100)?;
    driver.send_body(&host, suggest("room.wav"), 1_400)?;
    driver.receive(&mut host, 1_410)?;
    driver.send_body(&host, intent(PlayAction::Play, 2_000), 1_500)?;
    driver.receive(&mut host, 1_520)?;
    assert_eq!(host.position(1_999), Some(PosMs(0)));
    assert_eq!(host.position(3_000), Some(PosMs(1_000)));

    let welcome = driver.join(&mut guest, 4_000)?;
    let ServerMessage::Welcome(welcome) = welcome.body else {
        return Err("expected a join snapshot".into());
    };
    assert_eq!(welcome.snapshot.host, Some(host.id));
    assert_eq!(welcome.snapshot.queue[0].content.id, "room.wav");
    assert_eq!(welcome.snapshot.members.len(), 2);
    assert_eq!(
        position_at(&welcome.snapshot.timeline, HostTime(4_000 * MS)),
        PosMs(2_000)
    );
    assert!(
        driver.room.pop_for(guest.id).is_none(),
        "no playback state replay"
    );
    assert_eq!(
        guest.position(4_000),
        None,
        "the guest has yet to estimate room time"
    );

    driver.receive(&mut host, 4_000)?;
    driver.sync_clock(&mut guest, 4_100)?;
    assert!(driver.room.pop_for(guest.id).is_none());
    assert_eq!(host.position(4_400), Some(PosMs(2_400)));
    assert_eq!(guest.position(4_400), host.position(4_400));

    driver.send_body(&guest, intent(PlayAction::Pause, 5_000), 4_450)?;
    assert!(
        driver.room.pop_for(host.id).is_none(),
        "guest cannot schedule a pause"
    );
    assert!(driver.room.pop_for(guest.id).is_none());

    driver.send_body(&host, intent(PlayAction::Pause, 5_000), 4_500)?;
    driver.receive(&mut host, 4_510)?;
    driver.receive(&mut guest, 4_520)?;
    assert_eq!(host.position(4_800), Some(PosMs(2_800)));
    assert_eq!(guest.position(4_800), host.position(4_800));
    assert_eq!(host.position(5_100), Some(PosMs(3_000)));
    assert_eq!(guest.position(5_100), host.position(5_100));
    Ok(())
}

#[test]
fn a_revision_gap_and_decode_error_recover_over_the_protocol() -> TestResult {
    let id = RoomId("listening".into());
    let mut driver = Driver::new(id.clone());
    let mut peer = Peer::new(&id, 1, 123);
    driver.join(&mut peer, 1_000)?;
    driver.sync_clock(&mut peer, 1_100)?;

    driver.send_body(&peer, suggest("first.wav"), 1_400)?;
    assert!(
        driver.room.pop_for(peer.id).is_some(),
        "simulate a missed state update"
    );
    driver.send_body(&peer, suggest("second.wav"), 1_420)?;
    let bytes = driver
        .room
        .pop_for(peer.id)
        .ok_or("missing later state update")?;
    let _gap = peer.session.receive(&bytes, peer.local_at(1_430));
    assert!(
        peer.session
            .snapshot()
            .ok_or("missing join snapshot")?
            .queue
            .is_empty()
    );
    let request = peer
        .session
        .take_resync_request()
        .ok_or("gap must request resync")?;
    assert!(peer.session.take_resync_request().is_none());
    driver.send(peer.id, &request, 1_440)?;
    let response = driver.receive(&mut peer, 1_450)?;
    assert!(matches!(response.body, ServerMessage::Resync(_)));
    assert_eq!(peer.session.snapshot(), Some(&driver.room.snapshot()));
    assert_eq!(
        peer.position(1_450),
        Some(PosMs(0)),
        "Resync keeps the room clock estimate"
    );

    assert!(peer.session.receive(&[], peer.local_at(1_460)).is_err());
    let request = peer
        .session
        .take_resync_request()
        .ok_or("decode error must request resync")?;
    driver.send(peer.id, &request, 1_470)?;
    let response = driver.receive(&mut peer, 1_480)?;
    assert!(matches!(response.body, ServerMessage::Resync(_)));
    assert_eq!(peer.session.snapshot(), Some(&driver.room.snapshot()));
    Ok(())
}

#[test]
fn group_seek_waits_for_three_buffers_and_schedules_one_resume() -> TestResult {
    let id = RoomId("seek".into());
    let mut driver = Driver::new(id.clone());
    let mut host = Peer::new(&id, 1, 123);
    let mut guest = Peer::new(&id, 2, 6_000);
    let mut third = Peer::new(&id, 3, 403);
    driver.join(&mut host, 1_000)?;
    driver.sync_clock(&mut host, 1_100)?;
    driver.join(&mut guest, 1_400)?;
    driver.sync_clock(&mut guest, 1_450)?;
    driver.join(&mut third, 1_700)?;
    driver.sync_clock(&mut third, 1_750)?;
    driver.send_body(&host, suggest("room.wav"), 2_000)?;
    driver.send_body(&host, intent(PlayAction::Play, 2_300), 2_100)?;
    for peer in [&mut host, &mut guest, &mut third] {
        driver.drain(peer, 2_200)?;
    }

    let target = PosMs(15_000);
    driver.send_body(
        &host,
        intent(PlayAction::Seek { pos_ms: target }, 3_000),
        2_600,
    )?;
    for (peer, received_at) in [&mut host, &mut guest, &mut third]
        .into_iter()
        .zip([2_610, 2_640, 2_680])
    {
        let frames = driver.drain(peer, received_at)?;
        assert!(
            matches!(frames.as_slice(), [Envelope { body: ServerMessage::Resync(resync), .. }]
            if resync.snapshot.state == PlaybackState::Suspending && resync.snapshot.timeline.rate == Rate::ZERO)
        );
        assert_eq!(peer.playback_state(2_999), Some(PlaybackState::Playing));
        assert_eq!(peer.position(2_999), Some(PosMs(699)));
        assert!(
            peer.session
                .active_group_seek(peer.local_at(2_999))
                .is_none()
        );
        assert_eq!(peer.playback_state(3_000), Some(PlaybackState::Suspending));
        assert_eq!(peer.position(3_000), Some(target));
    }

    let ready = SetReady {
        ready: true,
        buffered_until: Some(PosMs(16_000)),
    };
    for (peer, ack_at) in [&mut host, &mut guest, &mut third]
        .into_iter()
        .zip([3_010, 3_030, 3_100])
    {
        assert_eq!(driver.room.snapshot().state, PlaybackState::Suspending);
        let local = peer.local_at(ack_at);
        let seek = peer
            .session
            .active_group_seek(local)
            .ok_or("seek not active")?;
        assert_eq!(seek.target, target);
        let report = peer
            .session
            .group_seek_readiness(seek, ready, local)
            .ok_or("report not built")?;
        driver.send(peer.id, &report, ack_at)?;
    }

    for (peer, received_at) in [&mut host, &mut guest, &mut third]
        .into_iter()
        .zip([3_105, 3_110, 3_140])
    {
        let frames = driver.drain(peer, received_at)?;
        let resumes: Vec<_> = frames
            .into_iter()
            .filter_map(|frame| match frame.body {
                ServerMessage::Timeline(timeline) => Some(timeline),
                _ => None,
            })
            .collect();
        assert!(matches!(resumes.as_slice(), [timeline]
            if timeline.base_pos_ms == target
                && timeline.base_host_time == HostTime(3_150 * MS)
                && timeline.rate == Rate::NORMAL));
        let schedule = peer
            .session
            .playback_schedule()
            .ok_or("missing media schedule")?;
        assert_eq!(schedule.transition_at(), Some(peer.local_at(3_150)));
        let future = schedule
            .at(peer.local_at(3_400))
            .ok_or("missing future point")?;
        assert_eq!(future.state, PlaybackState::Playing);
        assert_eq!(future.position, PosMs(15_250));
        assert_eq!(peer.playback_state(3_149), Some(PlaybackState::Suspending));
        assert_eq!(peer.position(3_149), Some(target));
        assert_eq!(peer.playback_state(3_150), Some(PlaybackState::Playing));
        assert_eq!(peer.position(3_400), Some(PosMs(15_250)));
    }
    Ok(())
}

#[test]
fn coalesced_seek_rejects_old_readiness_and_times_out_without_unpausing() -> TestResult {
    let id = RoomId("seek".into());
    let mut driver = Driver::with_config(
        id.clone(),
        RoomConfig {
            seek_timeout: Duration::from_millis(250),
            ..RoomConfig::default()
        },
    );
    let mut host = Peer::new(&id, 1, 123);
    let mut guest = Peer::new(&id, 2, 6_000);
    driver.join(&mut host, 1_000)?;
    driver.sync_clock(&mut host, 1_100)?;
    driver.join(&mut guest, 1_400)?;
    driver.sync_clock(&mut guest, 1_450)?;
    driver.send_body(&host, suggest("room.wav"), 1_800)?;
    let ready = SetReady {
        ready: true,
        buffered_until: None,
    };

    let first = PosMs(20_000);
    driver.send_body(
        &host,
        intent(PlayAction::Seek { pos_ms: first }, 2_250),
        2_000,
    )?;
    for peer in [&mut host, &mut guest] {
        driver.drain(peer, 2_200)?;
    }
    let guest_local = guest.local_at(2_251);
    let old = guest
        .session
        .active_group_seek(guest_local)
        .ok_or("first seek not active")?;
    assert_eq!(old.target, first);
    let stale_report = guest
        .session
        .group_seek_readiness(old, ready, guest_local)
        .ok_or("missing old report")?;
    let host_local = host.local_at(2_260);
    let seek = host
        .session
        .active_group_seek(host_local)
        .ok_or("host missing seek")?;
    let report = host
        .session
        .group_seek_readiness(seek, ready, host_local)
        .ok_or("missing host report")?;
    driver.send(host.id, &report, 2_260)?;
    assert!(
        driver
            .room
            .snapshot()
            .members
            .iter()
            .find(|member| member.client_id == host.id)
            .is_some_and(|member| member.ready)
    );

    let later = PosMs(10_000);
    driver.send_body(
        &host,
        intent(PlayAction::Seek { pos_ms: later }, 2_450),
        2_280,
    )?;
    assert!(
        driver
            .room
            .snapshot()
            .members
            .iter()
            .all(|member| !member.ready)
    );
    for peer in [&mut host, &mut guest] {
        driver.drain(peer, 2_290)?;
        assert_eq!(peer.position(2_449), Some(first));
        assert!(
            peer.session
                .active_group_seek(peer.local_at(2_449))
                .is_none()
        );
        assert_eq!(peer.position(2_450), Some(later));
    }

    let guest_local = guest.local_at(2_460);
    assert!(
        guest
            .session
            .group_seek_readiness(old, ready, guest_local)
            .is_none()
    );
    driver.send(guest.id, &stale_report, 2_460)?;
    let host_local = host.local_at(2_470);
    let seek = host
        .session
        .active_group_seek(host_local)
        .ok_or("replacement seek not active")?;
    assert_eq!(seek.target, later);
    let report = host
        .session
        .group_seek_readiness(seek, ready, host_local)
        .ok_or("missing latest report")?;
    driver.send(host.id, &report, 2_470)?;
    assert_eq!(driver.room.snapshot().state, PlaybackState::Suspending);

    let local = guest.local_at(2_480);
    let seek = guest
        .session
        .active_group_seek(local)
        .ok_or("guest missing replacement seek")?;
    let short_buffer = SetReady {
        ready: true,
        buffered_until: Some(PosMs(9_999)),
    };
    let report = guest
        .session
        .group_seek_readiness(seek, short_buffer, local)
        .ok_or("missing short-buffer report")?;
    driver.send(guest.id, &report, 2_480)?;
    driver.tick(2_699)?;
    assert_eq!(driver.room.snapshot().state, PlaybackState::Suspending);
    driver.tick(2_700)?;

    let resume = driver.room.snapshot();
    assert_eq!(resume.state, PlaybackState::Paused);
    assert_eq!(resume.timeline.base_host_time, HostTime(2_750 * MS));
    assert_eq!(resume.timeline.base_pos_ms, later);
    assert_eq!(resume.timeline.rate, Rate::ZERO);
    for peer in [&mut host, &mut guest] {
        driver.drain(peer, 2_730)?;
        assert_eq!(peer.playback_state(2_749), Some(PlaybackState::Suspending));
        assert_eq!(peer.playback_state(2_750), Some(PlaybackState::Paused));
        assert_eq!(peer.position(3_000), Some(later));
    }
    Ok(())
}
