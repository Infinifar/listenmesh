//! Binary WebSocket handshake, recovery, control gating and clock tests.

use std::error::Error;

use lmp_client::web::{WebError, WebSession};
use lmp_core::codec::{decode, encode};
use lmp_core::message::{
    ClientId, ClientMessage, Content, Envelope, Extension, HostMode, Intent, Member, PlayAction,
    PlaybackState, ProbeReply, ProbeTransport, Profile, RESYNC_REQUEST_EXTENSION, Resync, RoomId,
    ServerMessage, ServerRestarting, Snapshot, Suggest, Timeline, Welcome,
};
use lmp_core::time::{Epoch, HostTime, PosMs, Rate, Rev};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;
const ROOM: &str = "β/room";
const ID: ClientId = ClientId([7; 16]);
const EPOCH: Epoch = Epoch(3);
const REV: Rev = Rev(8);

fn session() -> Result<WebSession, WebError> {
    WebSession::new(RoomId(ROOM.into()), ID, Some(vec![71; 32]))
}

fn state() -> Snapshot {
    Snapshot {
        room: RoomId(ROOM.into()),
        profile: Profile::ControlOnly,
        host_mode: HostMode::SingleHost,
        host: Some(ID),
        state: PlaybackState::Paused,
        timeline: Timeline {
            base_host_time: HostTime(0),
            base_pos_ms: PosMs(0),
            rate: Rate::ZERO,
            rev: REV,
        },
        queue: Vec::new(),
        queue_rev: REV,
        members: vec![Member {
            client_id: ID,
            ready: false,
            buffered_until: None,
        }],
    }
}

fn frame(rev: Rev, message: ServerMessage) -> TestResult<Vec<u8>> {
    Ok(encode(&Envelope::new(EPOCH, rev, message))?)
}

fn welcome(rev: Rev) -> TestResult<Vec<u8>> {
    frame(
        rev,
        ServerMessage::Welcome(Welcome {
            epoch: EPOCH,
            snapshot: state(),
        }),
    )
}

fn credential(rev: Rev, payload: Vec<u8>) -> TestResult<Vec<u8>> {
    frame(
        rev,
        ServerMessage::Extension(Extension {
            name: "x.lmp.web-membership".into(),
            payload,
        }),
    )
}

fn open(web: &mut WebSession) -> TestResult {
    web.start()?;
    assert!(web.receive(&welcome(REV)?, 0)?);
    assert!(web.receive(&credential(REV, vec![72; 32])?, 0)?);
    Ok(())
}

fn play() -> ClientMessage {
    ClientMessage::Intent(Intent {
        action: PlayAction::Play,
        at_host_time: None,
    })
}

#[test]
fn validates_configuration_and_proves_membership_in_wire_order() -> TestResult {
    for name in [String::new(), "β".repeat(257)] {
        assert!(matches!(
            WebSession::new(RoomId(name), ID, None),
            Err(WebError::InvalidRoom)
        ));
    }
    assert!(matches!(
        WebSession::new(RoomId(ROOM.into()), ID, Some(vec![0; 31])),
        Err(WebError::InvalidToken)
    ));
    let mut web = session()?;
    assert_eq!(web.path(), "/rooms/ceb22f726f6f6d");
    let frames = web.start()?;
    assert_eq!(frames.len(), 2);
    let hello = decode::<ClientMessage>(&frames[0])?;
    let proof = decode::<ClientMessage>(&frames[1])?;
    assert_eq!((hello.epoch, hello.rev), (proof.epoch, proof.rev));
    let ClientMessage::Hello(hello) = hello.body else {
        return Err("missing hello".into());
    };
    assert_eq!(hello.client_id, ID);
    assert_eq!(hello.clock_req.transport, ProbeTransport::Stream);
    for capability in [
        "x.lmp.clock.stream",
        "x.lmp.web-membership",
        "x.lmp.membership",
    ] {
        assert!(hello.caps.extensions.iter().any(|name| name == capability));
    }
    let ClientMessage::Extension(proof) = proof.body else {
        return Err("missing proof".into());
    };
    assert_eq!(proof.name, "x.lmp.membership");
    assert_eq!(proof.payload, [vec![2], vec![71; 32]].concat());
    assert!(web.receive(&welcome(REV)?, 0)?);
    assert!(!web.joined() && web.session().snapshot().is_none());
    assert!(web.poll(0)?.is_empty());
    assert!(matches!(web.send(play()), Err(WebError::NotCurrent)));
    web.receive(&credential(REV, vec![72; 32])?, 1)?;
    assert!(web.current());
    assert!(!format!("{web:?}").contains("71, 71"));
    assert!(!format!("{web:?}").contains("72, 72"));
    let intent = decode::<ClientMessage>(&web.send(play())?)?;
    assert_eq!(
        (intent.epoch, intent.rev, intent.body),
        (EPOCH, REV, play())
    );
    Ok(())
}

#[test]
fn failed_handshakes_do_not_replace_the_credential_or_advance_the_version_floor() -> TestResult {
    let mut web = session()?;
    open(&mut web)?;
    for bad in [
        credential(Rev(9), vec![99; 31])?,
        credential(REV, vec![99; 32])?,
        welcome(Rev(9))?,
    ] {
        web.start()?;
        web.receive(&welcome(Rev(9))?, 1)?;
        assert!(matches!(web.receive(&bad, 2), Err(WebError::Handshake)));
        assert!(!web.joined() && web.session().version().is_none());
        assert!(web.receive(&credential(Rev(9), vec![99; 32])?, 3).is_err());
        let proof = decode::<ClientMessage>(&web.start()?[1])?;
        assert_eq!((proof.epoch, proof.rev), (EPOCH, REV));
        assert!(matches!(proof.body, ClientMessage::Extension(e)
            if e.payload == [vec![3], vec![72; 32], vec![71; 32]].concat()));
    }
    web.forget_membership();
    let proof = decode::<ClientMessage>(&web.start()?[1])?;
    assert!(matches!(proof.body, ClientMessage::Extension(e)
        if e.payload == [vec![2], vec![71; 32]].concat()));
    Ok(())
}

#[test]
fn reconnect_resets_clock_and_rejects_old_probe_replies() -> TestResult {
    let mut web = session()?;
    open(&mut web)?;
    let ClientMessage::Probe(probe) = decode::<ClientMessage>(&web.poll(100)?[0])?.body else {
        return Err("missing probe".into());
    };
    let reply = frame(
        Rev(15),
        ServerMessage::ProbeReply(ProbeReply {
            seq: probe.seq,
            t0: probe.t0,
            t1: HostTime(210),
            t2: HostTime(210),
        }),
    )?;
    assert!(web.receive(&reply, 120)?);
    assert!(!web.receive(&reply, 121)?);
    assert_eq!(web.session().room_time(120), Some(HostTime(220)));
    assert_eq!(web.session().version(), Some((EPOCH, REV)));
    open(&mut web)?;
    web.poll(100)?;
    assert!(!web.receive(&reply, 120)?);
    assert_eq!(web.session().room_time(120), None);
    Ok(())
}

#[test]
fn gap_suppresses_control_until_resync_and_guests_can_suggest() -> TestResult {
    let mut web = session()?;
    open(&mut web)?;
    let rev = Rev(10);
    let mut snapshot = state();
    snapshot.timeline.rev = rev;
    assert!(!web.receive(&frame(rev, ServerMessage::Timeline(snapshot.timeline))?, 5)?);
    assert!(!web.current());
    assert!(matches!(web.send(play()), Err(WebError::NotCurrent)));
    let messages = web.poll(6)?;
    assert_eq!(messages.len(), 2);
    assert!(matches!(decode::<ClientMessage>(&messages[0])?.body,
        ClientMessage::Extension(e) if e.name == RESYNC_REQUEST_EXTENSION));
    assert!(web.poll(7)?.is_empty());
    snapshot.host = None;
    assert!(web.receive(&frame(rev, ServerMessage::Resync(Resync { snapshot }))?, 8)?);
    assert!(web.current());
    assert!(matches!(web.send(play()), Err(WebError::NotHost)));
    let suggestion = ClientMessage::Suggest(Suggest {
        track: Content {
            provider: "opensubsonic:home".into(),
            id: "1".into(),
            duration_hint: None,
            fingerprint: None,
        },
        client_seq: 1,
    });
    let message = decode::<ClientMessage>(&web.send(suggestion.clone())?)?;
    assert_eq!((message.rev, message.body), (rev, suggestion));
    assert!(matches!(
        web.send(web.session().hello().body),
        Err(WebError::ReservedMessage)
    ));
    Ok(())
}

#[test]
fn expired_probe_and_ignored_frames_do_not_extend_liveness() -> TestResult {
    let mut web = session()?;
    open(&mut web)?;
    let ClientMessage::Probe(probe) = decode::<ClientMessage>(&web.poll(0)?[0])?.body else {
        return Err("missing probe".into());
    };
    let reply = frame(
        REV,
        ServerMessage::ProbeReply(ProbeReply {
            seq: probe.seq,
            t0: probe.t0,
            t1: HostTime(10),
            t2: HostTime(10),
        }),
    )?;
    assert!(!web.receive(&reply, 2_000_000_000)?);
    assert_eq!(web.session().room_time(2_000_000_000), None);

    let now = 2_100_000_000;
    let snapshot = ServerMessage::Resync(Resync { snapshot: state() });
    assert!(!web.receive(
        &encode(&Envelope::new(Epoch(2), Rev(9), snapshot.clone()))?,
        now
    )?);
    assert!(web.receive(&frame(REV, snapshot.clone())?, now)?);
    let timeline = Timeline {
        rev: Rev(9),
        ..state().timeline
    };
    let control = frame(timeline.rev, ServerMessage::Timeline(timeline))?;
    assert!(web.receive(&control, now)?);
    assert!(!web.receive(&control, now)?);
    assert!(!web.receive(&frame(REV, snapshot)?, now)?);
    let restart = ServerMessage::ServerRestarting(ServerRestarting { retry_after_ms: 10 });
    assert!(!web.receive(&frame(REV, restart.clone())?, now)?);
    assert!(web.current());
    assert!(web.receive(&frame(timeline.rev, restart)?, now)?);
    assert!(!web.current());
    Ok(())
}
