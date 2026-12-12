//! Connection boundaries and scheduled playback across snapshot replacement.

use std::error::Error;

use lmp_client::session::{Session, SessionError};
use lmp_core::codec::encode;
use lmp_core::message::{
    ClientId, ClientMessage, Content, Envelope, Extension, HostChangeReason, HostChanged, HostMode,
    Member, PlaybackState, ProbeReply, Profile, QueueChanged, QueueEntry, Resync, RoomId,
    ServerMessage, ServerRestarting, Snapshot, Timeline, Welcome,
};
use lmp_core::time::{Epoch, HostTime, PosMs, Rate, Rev};

const MS: u64 = 1_000_000;
const CLIENT: ClientId = ClientId([7; 16]);
const EPOCH: Epoch = Epoch(2);
type TestResult = Result<(), Box<dyn Error>>;

fn snapshot() -> Snapshot {
    Snapshot {
        room: RoomId("room".into()),
        profile: Profile::ControlOnly,
        host_mode: HostMode::SingleHost,
        host: Some(CLIENT),
        state: PlaybackState::Playing,
        timeline: Timeline {
            base_host_time: HostTime(1_000 * MS),
            base_pos_ms: PosMs(200),
            rate: Rate::NORMAL,
            rev: Rev(3),
        },
        queue: vec![QueueEntry {
            entry_id: 1,
            content: Content {
                provider: "local".into(),
                id: "track.wav".into(),
                duration_hint: None,
                fingerprint: None,
            },
            added_by: Some(CLIENT),
        }],
        queue_rev: Rev(2),
        members: vec![Member {
            client_id: CLIENT,
            ready: false,
            buffered_until: None,
        }],
    }
}

fn welcome(
    session: &mut Session,
    epoch: Epoch,
    rev: Rev,
    state: Snapshot,
    at_ms: u64,
) -> TestResult {
    let body = ServerMessage::Welcome(Welcome {
        epoch,
        snapshot: state,
    });
    session.receive(&encode(&Envelope::new(epoch, rev, body))?, at_ms * MS)?;
    Ok(())
}

fn clock_reply(session: &mut Session, epoch: Epoch) -> TestResult {
    let probe = session
        .poll_probe(3_500 * MS)
        .ok_or("missing clock probe")?;
    let ClientMessage::Probe(probe) = probe.body else {
        return Err("expected a clock probe".into());
    };
    let body = ServerMessage::ProbeReply(ProbeReply {
        seq: probe.seq,
        t0: probe.t0,
        t1: HostTime(1_510 * MS),
        t2: HostTime(1_510 * MS),
    });
    let wire = encode(&Envelope::new(epoch, Rev(99), body))?;
    session.receive(&wire, 3_520 * MS)?;
    Ok(())
}

#[test]
fn applies_member_join_at_the_next_revision_and_requests_resync_on_a_gap() -> TestResult {
    let mut expected = snapshot();
    let mut session = Session::new(expected.room.clone(), CLIENT);
    welcome(&mut session, EPOCH, Rev(3), expected.clone(), 1_000)?;
    let id = ClientId([6; 16]);
    let join = |rev, client: ClientId| {
        encode(&Envelope::new(
            EPOCH,
            Rev(rev),
            ServerMessage::Extension(Extension {
                name: "x.lmp.member-joined".into(),
                payload: client.0.to_vec(),
            }),
        ))
    };
    let update = join(4, id)?;
    session.receive(&update, 1_010 * MS)?;
    session.receive(&update, 1_011 * MS)?;
    expected.members.insert(
        0,
        Member {
            client_id: id,
            ready: false,
            buffered_until: None,
        },
    );
    assert_eq!(session.snapshot(), Some(&expected));
    assert_eq!(session.version(), Some((EPOCH, Rev(4))));
    assert!(session.take_resync_request().is_none());
    session.receive(&join(6, ClientId([9; 16]))?, 1_012 * MS)?;
    assert_eq!(session.snapshot(), Some(&expected));
    assert_eq!(session.version(), Some((EPOCH, Rev(4))));
    assert!(
        matches!(session.take_resync_request().map(|envelope| envelope.body),
        Some(ClientMessage::Extension(extension)) if extension.name == "x.lmp.resync")
    );
    Ok(())
}

#[test]
fn member_join_limits_roster_growth() -> TestResult {
    let mut state = snapshot();
    state.members = (0..199u8)
        .map(|id| Member {
            client_id: ClientId([id; 16]),
            ready: false,
            buffered_until: None,
        })
        .collect();
    let mut session = Session::new(state.room.clone(), CLIENT);
    welcome(&mut session, EPOCH, Rev(3), state, 1_000)?;
    let initial = &session.snapshot().ok_or("missing initial roster")?.members;
    assert_eq!(initial.len(), initial.capacity());
    let join = ServerMessage::Extension(Extension::member_joined(ClientId([199; 16])));
    session.receive(&encode(&Envelope::new(EPOCH, Rev(4), join))?, 1_010 * MS)?;

    let members = &session.snapshot().ok_or("missing joined roster")?.members;
    assert!(
        members
            .iter()
            .map(|member| member.client_id)
            .eq((0..200u8).map(|id| ClientId([id; 16])))
    );
    assert!(
        members.capacity() <= 300,
        "allocated {} member slots",
        members.capacity()
    );
    assert_eq!(session.version(), Some((EPOCH, Rev(4))));
    Ok(())
}

#[test]
fn rejects_invalid_join_payload_and_a_second_join_for_a_known_member() -> TestResult {
    for payload in [vec![0; 15], CLIENT.0.to_vec()] {
        let expected = snapshot();
        let mut session = Session::new(expected.room.clone(), CLIENT);
        welcome(&mut session, EPOCH, Rev(3), expected.clone(), 1_000)?;
        let body = ServerMessage::Extension(Extension {
            name: "x.lmp.member-joined".into(),
            payload,
        });
        let invalid = encode(&Envelope::new(EPOCH, Rev(4), body))?;
        assert!(matches!(
            session.receive(&invalid, 1_010 * MS),
            Err(SessionError::InvalidMessage(_))
        ));
        assert_eq!(session.snapshot(), Some(&expected));
        assert_eq!(session.version(), Some((EPOCH, Rev(3))));
        assert!(session.take_resync_request().is_some());
    }
    Ok(())
}

#[test]
fn applies_a_departure_at_the_next_revision_and_requests_resync_on_a_gap() -> TestResult {
    let leaving = ClientId([2; 16]);
    let second = ClientId([3; 16]);
    let mut expected = snapshot();
    expected
        .members
        .extend([leaving, second].into_iter().map(|client_id| Member {
            client_id,
            ready: false,
            buffered_until: None,
        }));
    let mut session = Session::new(expected.room.clone(), CLIENT);
    assert!(matches!(
        session.hello().body,
        ClientMessage::Hello(hello)
            if hello.caps.extensions.iter().any(|name| name == "x.lmp.member-left")
    ));
    welcome(&mut session, EPOCH, Rev(3), expected.clone(), 3_450)?;
    clock_reply(&mut session, EPOCH)?;
    assert_eq!(session.position(3_600 * MS), Some(PosMs(800)));
    let departure = |rev, id: ClientId| {
        encode(&Envelope::new(
            EPOCH,
            Rev(rev),
            ServerMessage::Extension(Extension {
                name: "x.lmp.member-left".into(),
                payload: id.0.to_vec(),
            }),
        ))
    };
    let update = departure(4, leaving)?;
    session.receive(&update, 3_550 * MS)?;
    session.receive(&update, 3_551 * MS)?;
    expected
        .members
        .retain(|member| member.client_id != leaving);
    assert_eq!(session.snapshot(), Some(&expected));
    assert_eq!(session.version(), Some((EPOCH, Rev(4))));
    assert_eq!(session.position(3_600 * MS), Some(PosMs(800)));
    assert!(session.take_resync_request().is_none());

    session.receive(&departure(6, second)?, 3_552 * MS)?;
    assert_eq!(session.snapshot(), Some(&expected));
    assert_eq!(session.version(), Some((EPOCH, Rev(4))));
    assert!(matches!(
        session.take_resync_request().map(|request| request.body),
        Some(ClientMessage::Extension(extension)) if extension.name == "x.lmp.resync"
    ));
    Ok(())
}

#[test]
fn rejects_invalid_departure_payloads_and_member_ids() -> TestResult {
    let host = ClientId([2; 16]);
    let mut state = snapshot();
    state.host = Some(host);
    state.members.push(Member {
        client_id: host,
        ready: false,
        buffered_until: None,
    });
    for payload in [
        vec![0; 15],
        [9; 16].to_vec(),
        host.0.to_vec(),
        CLIENT.0.to_vec(),
    ] {
        let mut session = Session::new(state.room.clone(), CLIENT);
        welcome(&mut session, EPOCH, Rev(3), state.clone(), 1_000)?;
        let message = ServerMessage::Extension(Extension {
            name: "x.lmp.member-left".into(),
            payload,
        });
        let frame = encode(&Envelope::new(EPOCH, Rev(4), message))?;
        assert!(matches!(
            session.receive(&frame, 1_010 * MS),
            Err(SessionError::InvalidMessage(_))
        ));
        assert_eq!(session.snapshot(), Some(&state));
        assert_eq!(session.version(), Some((EPOCH, Rev(3))));
        assert!(session.take_resync_request().is_some());
    }
    Ok(())
}

#[test]
fn future_welcome_waits_for_the_room_anchor() -> TestResult {
    let mut state = snapshot();
    state.timeline.base_host_time = HostTime(2_000 * MS);
    let mut session = Session::new(state.room.clone(), CLIENT);
    assert!(session.poll_probe(3_400 * MS).is_none());
    welcome(&mut session, EPOCH, Rev(4), state, 3_450)?;
    clock_reply(&mut session, EPOCH)?;
    assert_eq!(session.version(), Some((EPOCH, Rev(4))));
    assert_eq!(session.position(3_999 * MS), None);
    assert_eq!(session.position(4_000 * MS), Some(PosMs(200)));
    assert_eq!(session.position(4_100 * MS), Some(PosMs(300)));
    Ok(())
}

#[test]
fn restart_hint_keeps_playback_and_ignores_the_previous_epoch() -> TestResult {
    let state = snapshot();
    let mut session = Session::new(state.room.clone(), CLIENT);
    welcome(&mut session, EPOCH, Rev(4), state, 3_450)?;
    clock_reply(&mut session, EPOCH)?;
    let notice = ServerMessage::ServerRestarting(ServerRestarting {
        retry_after_ms: 1_500,
    });
    session.receive(
        &encode(&Envelope::new(Epoch(EPOCH.0 - 1), Rev(4), notice.clone()))?,
        3_600 * MS,
    )?;
    assert_eq!(session.restart_not_before_ns(), None);
    session.receive(&encode(&Envelope::new(EPOCH, Rev(4), notice))?, 3_700 * MS)?;

    assert_eq!(session.restart_not_before_ns(), Some(5_200 * MS));
    assert_eq!(session.version(), Some((EPOCH, Rev(4))));
    assert_eq!(session.position(6_000 * MS), Some(PosMs(3_200)));
    Ok(())
}

#[test]
fn an_out_of_range_timeline_preserves_the_last_accepted_playback() -> TestResult {
    let state = snapshot();
    let mut session = Session::new(state.room.clone(), CLIENT);
    welcome(&mut session, EPOCH, Rev(4), state.clone(), 3_450)?;
    let unsafe_timeline = Timeline {
        rate: Rate(4_000_001),
        rev: Rev(5),
        ..state.timeline
    };
    let frame = encode(&Envelope::new(
        EPOCH,
        Rev(5),
        ServerMessage::Timeline(unsafe_timeline),
    ))?;
    assert!(session.receive(&frame, 3_550 * MS).is_err());
    assert!(session.diagnostics().rate_rejected);
    assert_eq!(session.version(), Some((EPOCH, Rev(4))));
    assert_eq!(
        session.snapshot().map(|snapshot| snapshot.timeline),
        Some(state.timeline)
    );
    assert!(session.take_resync_request().is_some());
    Ok(())
}

#[test]
fn rejects_an_out_of_range_rate_in_welcome() {
    let mut state = snapshot();
    state.timeline.rate = Rate(249_999);
    let mut session = Session::new(state.room.clone(), CLIENT);
    assert!(welcome(&mut session, EPOCH, Rev(4), state, 3_450).is_err());
    assert!(session.snapshot().is_none());
    assert!(session.diagnostics().rate_rejected);
}

#[test]
fn a_contiguous_host_change_updates_authority_and_rejects_the_previous_epoch() -> TestResult {
    let mut state = snapshot();
    let deputy = ClientId([8; 16]);
    state.members.push(Member {
        client_id: deputy,
        ready: true,
        buffered_until: None,
    });
    let mut session = Session::new(state.room.clone(), deputy);
    welcome(&mut session, EPOCH, Rev(4), state.clone(), 3_450)?;
    let new_epoch = Epoch(EPOCH.0 + 1);
    let change = ServerMessage::HostChanged(HostChanged {
        epoch: new_epoch,
        new_host: deputy,
        reason: HostChangeReason::HostLeft,
    });
    session.receive(
        &encode(&Envelope::new(new_epoch, Rev(5), change))?,
        3_500 * MS,
    )?;
    assert_eq!(session.version(), Some((new_epoch, Rev(5))));
    assert_eq!(
        session.snapshot().and_then(|snapshot| snapshot.host),
        Some(deputy)
    );
    assert_eq!(
        session.snapshot().map(|snapshot| snapshot.members.len()),
        Some(1)
    );
    assert_eq!(
        session.snapshot().map(|snapshot| snapshot.timeline),
        Some(state.timeline)
    );
    assert!(session.take_resync_request().is_none());

    let mut paused = state.timeline;
    paused.rate = Rate::ZERO;
    paused.rev = Rev(6);
    let body = ServerMessage::Timeline(paused);
    session.receive(
        &encode(&Envelope::new(EPOCH, Rev(6), body.clone()))?,
        3_510 * MS,
    )?;
    assert_eq!(
        session.snapshot().map(|snapshot| snapshot.timeline),
        Some(state.timeline)
    );
    session.receive(
        &encode(&Envelope::new(new_epoch, Rev(6), body))?,
        3_520 * MS,
    )?;
    assert_eq!(
        session.snapshot().map(|snapshot| snapshot.timeline),
        Some(paused)
    );
    Ok(())
}

#[test]
fn a_replaced_queue_head_waits_for_its_own_timeline() -> TestResult {
    let mut state = snapshot();
    let mut session = Session::new(state.room.clone(), CLIENT);
    welcome(&mut session, EPOCH, Rev(3), state.clone(), 3_450)?;
    clock_reply(&mut session, EPOCH)?;
    let mut next = state.queue[0].clone();
    next.entry_id = 2;
    next.content.id = "second".into();
    // Updating advisory metadata while appending a track leaves the head active.
    state.queue[0].content.duration_hint = Some(120_000);
    state.queue.push(next);
    let queue = |rev, tracks| {
        encode(&Envelope::new(
            EPOCH,
            rev,
            ServerMessage::QueueChanged(QueueChanged { rev, tracks }),
        ))
    };
    session.receive(&queue(Rev(4), state.queue.clone())?, 3_550 * MS)?;
    assert_eq!(session.position(3_600 * MS), Some(PosMs(800)));

    state.queue.remove(0);
    session.receive(&queue(Rev(5), state.queue)?, 3_610 * MS)?;
    assert!(session.playback_schedule().is_none());
    assert_eq!(session.position(3_620 * MS), None);
    assert_eq!(session.playback_state(3_630 * MS), None);

    let start = Timeline {
        base_host_time: HostTime(2_000 * MS),
        base_pos_ms: PosMs(0),
        rate: Rate::NORMAL,
        rev: Rev(5),
    };
    let frame = Envelope::new(EPOCH, start.rev, ServerMessage::Timeline(start));
    session.receive(&encode(&frame)?, 3_650 * MS)?;
    let schedule = session.playback_schedule().ok_or("missing track start")?;
    assert!(schedule.at(3_999 * MS).is_none());
    assert_eq!(session.position(3_999 * MS), None);
    assert_eq!(session.position(4_000 * MS), Some(PosMs(0)));
    Ok(())
}

#[test]
fn refilling_a_cleared_queue_does_not_revive_the_old_playhead() -> TestResult {
    let mut state = snapshot();
    let mut session = Session::new(state.room.clone(), CLIENT);
    welcome(&mut session, EPOCH, Rev(3), state.clone(), 3_450)?;
    clock_reply(&mut session, EPOCH)?;
    state.queue[0].entry_id = 2;
    for (rev, tracks) in [(Rev(4), Vec::new()), (Rev(5), state.queue.clone())] {
        let body = ServerMessage::QueueChanged(QueueChanged { rev, tracks });
        session.receive(&encode(&Envelope::new(EPOCH, rev, body))?, 3_600 * MS)?;
        assert!(session.playback_schedule().is_none());
    }
    state.queue_rev = Rev(5);
    state.timeline.rev = Rev(6);
    state.timeline.base_host_time = HostTime(2_000 * MS);
    state.timeline.base_pos_ms = PosMs(0);
    let body = ServerMessage::Resync(Resync { snapshot: state });
    session.receive(&encode(&Envelope::new(EPOCH, Rev(6), body))?, 3_700 * MS)?;
    assert_eq!(session.position(3_999 * MS), None);
    assert_eq!(session.position(4_100 * MS), Some(PosMs(100)));
    Ok(())
}

#[test]
fn resync_with_the_same_scheduled_pause_keeps_the_active_playhead() -> TestResult {
    let mut state = snapshot();
    let mut session = Session::new(state.room.clone(), CLIENT);
    welcome(&mut session, EPOCH, Rev(4), state.clone(), 3_450)?;
    clock_reply(&mut session, EPOCH)?;

    let pause = Timeline {
        base_host_time: HostTime(2_000 * MS),
        base_pos_ms: PosMs(1_200),
        rate: Rate::ZERO,
        rev: Rev(5),
    };
    let wire = encode(&Envelope::new(
        EPOCH,
        Rev(5),
        ServerMessage::Timeline(pause),
    ))?;
    session.receive(&wire, 3_600 * MS)?;
    assert_eq!(session.position(3_700 * MS), Some(PosMs(900)));

    state.timeline = pause;
    state.state = PlaybackState::Paused;
    let resync = ServerMessage::Resync(Resync { snapshot: state });
    session.receive(&encode(&Envelope::new(EPOCH, Rev(6), resync))?, 3_800 * MS)?;
    assert_eq!(session.version(), Some((EPOCH, Rev(6))));
    assert_eq!(session.position(3_999 * MS), Some(PosMs(1_199)));
    assert_eq!(session.position(4_000 * MS), Some(PosMs(1_200)));
    assert_eq!(session.position(4_100 * MS), Some(PosMs(1_200)));
    Ok(())
}

#[test]
fn rejoin_clears_clock_and_rejects_wrong_room_and_stale_welcomes() -> TestResult {
    let state = snapshot();
    let mut session = Session::new(state.room.clone(), CLIENT);
    let mut other_room = state.clone();
    other_room.room = RoomId("other".into());
    let wrong = ServerMessage::Welcome(Welcome {
        epoch: EPOCH,
        snapshot: other_room,
    });
    assert!(matches!(
        session.receive(&encode(&Envelope::new(EPOCH, Rev(4), wrong))?, 3_400 * MS),
        Err(SessionError::InvalidMessage(_))
    ));
    assert!(session.snapshot().is_none());
    assert!(session.take_resync_request().is_none());

    welcome(&mut session, EPOCH, Rev(4), state.clone(), 3_450)?;
    clock_reply(&mut session, EPOCH)?;
    assert!(session.position(3_600 * MS).is_some());
    session.rejoin();
    assert!(session.version().is_none());
    assert!(session.position(3_700 * MS).is_none());
    welcome(&mut session, Epoch(1), Rev(5), state.clone(), 3_710)?;
    welcome(&mut session, EPOCH, Rev(3), state.clone(), 3_720)?;
    welcome(&mut session, Epoch(3), Rev(3), state.clone(), 3_730)?;
    assert!(session.snapshot().is_none());

    welcome(&mut session, Epoch(3), Rev(6), state, 3_740)?;
    assert_eq!(session.version(), Some((Epoch(3), Rev(6))));
    assert!(session.position(3_750 * MS).is_none());
    assert!(session.poll_probe(3_750 * MS).is_some());
    Ok(())
}

#[test]
fn only_a_matching_probe_reply_can_request_a_new_epoch_snapshot() -> TestResult {
    let state = snapshot();
    let mut session = Session::new(state.room.clone(), CLIENT);
    welcome(&mut session, EPOCH, Rev(4), state.clone(), 3_450)?;
    let unsolicited = ServerMessage::ProbeReply(ProbeReply {
        seq: 42,
        t0: 3_450 * MS,
        t1: HostTime(1_460 * MS),
        t2: HostTime(1_460 * MS),
    });
    let wire = encode(&Envelope::new(Epoch(99), Rev(98), unsolicited))?;
    session.receive(&wire, 3_470 * MS)?;
    assert!(session.take_resync_request().is_none());

    clock_reply(&mut session, Epoch(3))?;
    assert_eq!(session.version(), Some((EPOCH, Rev(4))));
    let request = session
        .take_resync_request()
        .ok_or("missing resync request")?;
    assert_eq!((request.epoch, request.rev), (Epoch(3), Rev(4)));

    let resync = ServerMessage::Resync(Resync { snapshot: state });
    let wire = encode(&Envelope::new(Epoch(3), Rev(5), resync))?;
    session.receive(&wire, 3_600 * MS)?;
    assert_eq!(session.version(), Some((Epoch(3), Rev(5))));
    assert_eq!(session.position(3_700 * MS), Some(PosMs(900)));
    Ok(())
}
