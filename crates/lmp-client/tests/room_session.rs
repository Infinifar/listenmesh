//! Connect the room actor and client session through encoded LMP envelopes.

use std::error::Error;
use std::sync::mpsc::SyncSender;

use lmp_client::session::Session;
use lmp_core::codec::{decode, encode};
use lmp_core::message::{
    ClientEnvelope, ClientId, ClientMessage, Content, Envelope, Intent, PlayAction, RoomId,
    ServerEnvelope, ServerMessage, Suggest,
};
use lmp_core::time::{HostTime, PosMs};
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
        let (input, room) = Room::new(id, RoomConfig::default());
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
