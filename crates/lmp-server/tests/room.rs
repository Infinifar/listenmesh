//! Room inbox, fanout, and snapshot limits at the transport boundary.

use std::sync::Arc;
use std::sync::mpsc::{SyncSender, TrySendError};

use lmp_core::codec::{MAX_MESSAGE_SIZE, decode, encode};
use lmp_core::message::{
    Caps, ClientId, ClientMessage, ClockRequest, Content, Envelope, Hello, HostChangeReason,
    HostMode, Intent, PROTOCOL_VERSION, PlayAction, Probe, ProbeTransport, Profile, RoomId,
    ServerEnvelope, ServerMessage, SetReady, Suggest, VersionRange,
};
use lmp_core::time::{Epoch, HostTime, PosMs, Rate, Rev};
use lmp_server::room::{Room, RoomConfig, RoomInput};

const HOST: ClientId = ClientId([1; 16]);
const GUEST: ClientId = ClientId([2; 16]);
const NEWCOMER: ClientId = ClientId([3; 16]);

fn message(from: ClientId, epoch: Epoch, rev: Rev, body: ClientMessage, now_ns: u64) -> RoomInput {
    let envelope = Envelope::new(epoch, rev, body);
    let result = encode(&envelope).and_then(|bytes| decode::<ClientMessage>(&bytes));
    let Ok(envelope) = result else {
        panic!("client message fixture must round-trip: {result:?}");
    };
    RoomInput::Message {
        from,
        envelope,
        now: HostTime(now_ns),
    }
}

fn hello(from: ClientId, now_ns: u64) -> RoomInput {
    hello_with_extensions(from, now_ns, &[])
}

fn hello_with_extensions(from: ClientId, now_ns: u64, extensions: &[&str]) -> RoomInput {
    message(
        from,
        Epoch(0),
        Rev(0),
        ClientMessage::Hello(Hello {
            client_id: from,
            caps: Caps {
                versions: VersionRange {
                    min: PROTOCOL_VERSION,
                    max: PROTOCOL_VERSION,
                },
                profiles: vec![Profile::ControlOnly],
                host_modes: vec![HostMode::SingleHost],
                extensions: extensions.iter().map(|name| (*name).into()).collect(),
            },
            clock_req: ClockRequest {
                transport: ProbeTransport::Datagram,
                max_probe_hz: 10,
            },
        }),
        now_ns,
    )
}

fn suggest(from: ClientId, rev: Rev, track_id: String, sequence: u32) -> RoomInput {
    message(
        from,
        Epoch(0),
        rev,
        ClientMessage::Suggest(Suggest {
            track: Content {
                provider: "local".into(),
                id: track_id,
                duration_hint: None,
                fingerprint: None,
            },
            client_seq: sequence,
        }),
        1_000 + u64::from(sequence),
    )
}

fn host_action(action: PlayAction, rev: Rev, now: u64, at: u64) -> RoomInput {
    let intent = Intent {
        action,
        at_host_time: Some(HostTime(at)),
    };
    message(HOST, Epoch(0), rev, ClientMessage::Intent(intent), now)
}

fn submit(inbox: &SyncSender<RoomInput>, room: &mut Room, input: RoomInput) {
    let sent = inbox.try_send(input);
    assert!(sent.is_ok(), "test input failed to enqueue: {sent:?}");
    let processed = room.process_next();
    assert!(matches!(processed, Ok(true)), "room failed: {processed:?}");
}

fn take(room: &mut Room, client: ClientId) -> Arc<[u8]> {
    let Some(output) = room.pop_for(client) else {
        panic!("missing outbound envelope for {client:?}");
    };
    output
}

fn read(bytes: &[u8]) -> ServerEnvelope {
    let decoded = decode::<ServerMessage>(bytes);
    let Ok(envelope) = decoded else {
        panic!("invalid server envelope: {decoded:?}");
    };
    envelope
}

fn established_pair(outbox_capacity: usize) -> (SyncSender<RoomInput>, Room, Rev) {
    let (inbox, mut room) = Room::new(
        RoomId("test-room".into()),
        RoomConfig {
            outbox_capacity,
            ..RoomConfig::default()
        },
    );
    submit(&inbox, &mut room, hello(HOST, 0));
    assert!(matches!(
        read(&take(&mut room, HOST)).body,
        ServerMessage::Welcome(_)
    ));
    submit(&inbox, &mut room, hello(GUEST, 1));
    let guest_welcome = read(&take(&mut room, GUEST));
    assert!(matches!(guest_welcome.body, ServerMessage::Welcome(_)));
    let host_update = read(&take(&mut room, HOST));
    assert!(matches!(host_update.body, ServerMessage::Resync(_)));
    assert_eq!(host_update.rev, guest_welcome.rev);
    (inbox, room, host_update.rev)
}

#[test]
fn sends_a_member_join_update_only_to_established_clients_that_advertised_it() {
    let (inbox, mut room) = Room::new(RoomId("test-room".into()), RoomConfig::default());
    let name = "x.lmp.member-joined";
    submit(&inbox, &mut room, hello_with_extensions(HOST, 0, &[name]));
    assert!(matches!(
        read(&take(&mut room, HOST)).body,
        ServerMessage::Welcome(_)
    ));

    submit(&inbox, &mut room, hello(GUEST, 1));
    let welcome = read(&take(&mut room, GUEST));
    assert!(
        matches!(welcome.body, ServerMessage::Welcome(ref welcome) if welcome.snapshot == room.snapshot())
    );
    let update = read(&take(&mut room, HOST));
    assert!(
        matches!(update.body, ServerMessage::Extension(update) if update.name == name && update.payload == GUEST.0)
    );
    assert_eq!((update.epoch, update.rev), (welcome.epoch, welcome.rev));

    submit(
        &inbox,
        &mut room,
        hello_with_extensions(NEWCOMER, 2, &[name]),
    );
    let welcome = read(&take(&mut room, NEWCOMER));
    let legacy = read(&take(&mut room, GUEST));
    let update = read(&take(&mut room, HOST));
    assert!(
        matches!(welcome.body, ServerMessage::Welcome(ref welcome) if welcome.snapshot == room.snapshot())
    );
    assert!(
        matches!(legacy.body, ServerMessage::Resync(ref resync) if resync.snapshot == room.snapshot())
    );
    assert!(
        matches!(update.body, ServerMessage::Extension(update) if update.name == name && update.payload == NEWCOMER.0)
    );
    assert_eq!(update.rev, welcome.rev);
    assert_eq!(legacy.rev, welcome.rev);
}

#[test]
fn sends_a_guest_departure_delta_and_supplies_snapshots_to_other_peers() {
    let (inbox, mut room) = Room::new(RoomId("test-room".into()), RoomConfig::default());
    let name = "x.lmp.member-left";
    submit(&inbox, &mut room, hello_with_extensions(HOST, 0, &[name]));
    take(&mut room, HOST);
    submit(&inbox, &mut room, hello(GUEST, 1));
    take(&mut room, GUEST);
    take(&mut room, HOST);
    submit(&inbox, &mut room, hello(NEWCOMER, 2));
    for id in [HOST, GUEST, NEWCOMER] {
        take(&mut room, id);
    }
    let pending = ClientId([4; 16]);
    submit(
        &inbox,
        &mut room,
        hello_with_extensions(pending, 3, &[name]),
    );
    take(&mut room, HOST);
    take(&mut room, GUEST);

    submit(
        &inbox,
        &mut room,
        RoomInput::Disconnected {
            client_id: NEWCOMER,
        },
    );
    let update = read(&take(&mut room, HOST));
    let legacy = read(&take(&mut room, GUEST));
    let welcome = read(&take(&mut room, pending));
    assert_eq!(update.rev, Rev(5));
    assert_eq!((legacy.epoch, legacy.rev), (update.epoch, update.rev));
    assert_eq!((welcome.epoch, welcome.rev), (update.epoch, update.rev));
    assert!(matches!(
        update.body,
        ServerMessage::Extension(update) if update.name == name && update.payload == NEWCOMER.0
    ));
    assert!(
        matches!(legacy.body, ServerMessage::Resync(resync) if resync.snapshot == room.snapshot())
    );
    assert!(
        matches!(welcome.body, ServerMessage::Welcome(welcome) if welcome.snapshot == room.snapshot())
    );
    assert!(room.pop_for(NEWCOMER).is_none());
    assert_eq!(room.snapshot().host, Some(HOST));
}

#[test]
fn a_full_outbox_supersedes_a_pending_member_left_update_with_a_complete_snapshot() {
    let (inbox, mut room) = Room::new(
        RoomId("test-room".into()),
        RoomConfig {
            outbox_capacity: 1,
            ..RoomConfig::default()
        },
    );
    submit(
        &inbox,
        &mut room,
        hello_with_extensions(HOST, 0, &["x.lmp.member-left"]),
    );
    take(&mut room, HOST);
    submit(&inbox, &mut room, hello(GUEST, 1));
    take(&mut room, HOST);
    take(&mut room, GUEST);
    submit(&inbox, &mut room, hello(NEWCOMER, 2));
    for id in [HOST, GUEST, NEWCOMER] {
        take(&mut room, id);
    }

    submit(
        &inbox,
        &mut room,
        RoomInput::Disconnected { client_id: GUEST },
    );
    submit(
        &inbox,
        &mut room,
        RoomInput::Disconnected {
            client_id: NEWCOMER,
        },
    );
    let update = read(&take(&mut room, HOST));
    assert_eq!(update.rev, Rev(5));
    assert!(
        matches!(update.body, ServerMessage::Resync(resync) if resync.snapshot == room.snapshot())
    );
    assert!(room.pop_for(HOST).is_none());
}

#[test]
fn a_full_outbox_supersedes_a_pending_member_join_update_with_a_complete_snapshot() {
    let (inbox, mut room) = Room::new(
        RoomId("test-room".into()),
        RoomConfig {
            outbox_capacity: 1,
            ..RoomConfig::default()
        },
    );
    submit(
        &inbox,
        &mut room,
        hello_with_extensions(HOST, 0, &["x.lmp.member-joined"]),
    );
    take(&mut room, HOST);
    submit(&inbox, &mut room, hello(GUEST, 1));
    submit(&inbox, &mut room, hello(NEWCOMER, 2));
    let produced = read(&take(&mut room, HOST));
    assert!(
        matches!(produced.body, ServerMessage::Resync(ref resync) if resync.snapshot == room.snapshot())
    );
    assert_eq!(produced.rev, Rev(3));
    assert!(room.pop_for(HOST).is_none());
}

#[test]
fn host_silence_is_measured_from_the_last_probe_and_requires_a_buffered_deputy() {
    let (inbox, mut room, rev) = established_pair(16);
    submit(&inbox, &mut room, hello(NEWCOMER, 2));
    take(&mut room, NEWCOMER);
    submit(&inbox, &mut room, suggest(HOST, rev, "track".into(), 0));
    let queue_rev = room.snapshot().queue_rev;
    let play = ClientMessage::Intent(Intent {
        action: PlayAction::Play,
        at_host_time: Some(HostTime(1_000_000_000)),
    });
    submit(
        &inbox,
        &mut room,
        message(HOST, Epoch(0), queue_rev, play, 2_000),
    );

    for (id, until) in [(GUEST, 28_000), (NEWCOMER, 120_000)] {
        let report = ClientMessage::SetReady(SetReady {
            ready: true,
            buffered_until: Some(PosMs(until)),
        });
        let input = message(
            id,
            Epoch(0),
            room.snapshot().timeline.rev,
            report,
            2_000_000_000,
        );
        submit(&inbox, &mut room, input);
    }
    let timeline = room.snapshot().timeline;
    let probe = ClientMessage::Probe(Probe { seq: 1, t0: 0 });
    submit(
        &inbox,
        &mut room,
        message(HOST, Epoch(0), timeline.rev, probe, 5_000_000_000),
    );
    let mut host_responded = false;
    while let Some(frame) = room.pop_for(HOST) {
        host_responded |= matches!(read(&frame).body, ServerMessage::ProbeReply(_));
    }
    assert!(host_responded);
    while room.pop_for(NEWCOMER).is_some() {}

    let deadline = 35_000_000_000;
    submit(
        &inbox,
        &mut room,
        RoomInput::Tick {
            now: HostTime(deadline - 1),
        },
    );
    assert_eq!(room.snapshot().host, Some(HOST));
    submit(
        &inbox,
        &mut room,
        RoomInput::Tick {
            now: HostTime(deadline),
        },
    );
    assert_eq!(room.snapshot().host, Some(NEWCOMER));
    assert_eq!(room.snapshot().timeline, timeline);
    let change = read(&take(&mut room, NEWCOMER));
    assert!(matches!(
        change.body,
        ServerMessage::HostChanged(event)
            if event.epoch == Epoch(1) && event.new_host == NEWCOMER
                && event.reason == HostChangeReason::HostSilent
    ));
    assert!(matches!(
        read(&take(&mut room, NEWCOMER)).body,
        ServerMessage::Resync(_)
    ));

    let pause = ClientMessage::Intent(Intent {
        action: PlayAction::Pause,
        at_host_time: Some(HostTime(deadline)),
    });
    for (id, epoch) in [(NEWCOMER, Epoch(0)), (HOST, Epoch(1))] {
        submit(
            &inbox,
            &mut room,
            message(id, epoch, change.rev, pause.clone(), deadline),
        );
        assert_eq!(room.snapshot().timeline, timeline);
    }
    submit(
        &inbox,
        &mut room,
        message(NEWCOMER, Epoch(1), change.rev, pause, deadline),
    );
    assert!(room.snapshot().timeline.rate.is_stopped());
}

#[test]
fn host_departure_without_a_deputy_produces_a_hostless_snapshot() {
    let (inbox, mut room, _) = established_pair(4);
    let timeline = room.snapshot().timeline;
    submit(
        &inbox,
        &mut room,
        RoomInput::Disconnected { client_id: HOST },
    );
    let update = read(&take(&mut room, GUEST));
    assert_eq!(update.epoch, Epoch(1));
    assert!(matches!(
        update.body,
        ServerMessage::Resync(resync)
            if resync.snapshot.host.is_none() && resync.snapshot.timeline == timeline
    ));
}

#[test]
fn bounded_inbox_returns_the_input_when_it_is_full() {
    let (inbox, mut room) = Room::new(
        RoomId("test-room".into()),
        RoomConfig {
            inbox_capacity: 1,
            ..RoomConfig::default()
        },
    );
    inbox.try_send(hello(HOST, 0)).unwrap();
    let TrySendError::Full(guest_join) = inbox.try_send(hello(GUEST, 1)).unwrap_err() else {
        panic!("expected backpressure from a full room inbox");
    };

    assert!(room.process_next().unwrap());
    let host_welcome = read(&take(&mut room, HOST));
    assert!(matches!(host_welcome.body, ServerMessage::Welcome(_)));
    assert!(!room.process_next().unwrap());

    inbox.try_send(guest_join).unwrap();
    assert!(room.process_next().unwrap());
    let guest_welcome = read(&take(&mut room, GUEST));
    let ServerMessage::Welcome(welcome) = guest_welcome.body else {
        panic!("retried guest must receive a Welcome: {guest_welcome:?}");
    };
    assert_eq!(welcome.snapshot.members.len(), 2);
}

#[test]
fn skip_next_survives_tail_appends_but_not_a_new_head_or_seek() {
    let (inbox, mut room, rev) = established_pair(8);
    submit(&inbox, &mut room, suggest(HOST, rev, "first".into(), 0));
    let first = room.snapshot().queue_rev;
    submit(&inbox, &mut room, suggest(HOST, first, "second".into(), 1));
    let skip = host_action(PlayAction::SkipNext, first, 2_000, 3_000);
    submit(&inbox, &mut room, skip);

    // Processing the duplicate also fires the first request's timer.
    let duplicate = host_action(PlayAction::SkipNext, first, 3_000, 3_000);
    submit(&inbox, &mut room, duplicate);
    let second = room.snapshot();
    assert_eq!(second.queue.len(), 1);
    assert_eq!(second.queue[0].content.id, "second");

    let seek = PlayAction::Seek { pos_ms: PosMs(500) };
    let request = host_action(seek, second.queue_rev, 4_000, 4_000);
    submit(&inbox, &mut room, request);
    let seeking = room.snapshot();
    let stale = host_action(PlayAction::SkipNext, second.queue_rev, 5_000, 5_000);
    submit(&inbox, &mut room, stale);
    assert_eq!(room.snapshot(), seeking);
    let current = host_action(PlayAction::SkipNext, seeking.timeline.rev, 6_000, 6_000);
    submit(&inbox, &mut room, current);
    assert!(room.snapshot().queue.is_empty());
}

#[test]
fn appending_while_a_skip_is_pending_keeps_its_deadline() {
    let (inbox, mut room, rev) = established_pair(8);
    submit(&inbox, &mut room, suggest(HOST, rev, "first".into(), 0));
    let head = room.snapshot().queue_rev;
    let skip = host_action(PlayAction::SkipNext, head, 1_000, 5_000);
    submit(&inbox, &mut room, skip);
    submit(&inbox, &mut room, suggest(HOST, head, "second".into(), 1));
    let appended = room.snapshot();
    assert_eq!(appended.queue.len(), 2);
    submit(
        &inbox,
        &mut room,
        RoomInput::Tick {
            now: HostTime(5_000),
        },
    );
    assert_eq!(room.snapshot().queue, appended.queue[1..]);
    assert_eq!(room.snapshot().timeline.base_host_time, HostTime(5_000));
}

#[test]
fn consecutive_seeks_may_share_the_same_observed_revision() {
    let (inbox, mut room, rev) = established_pair(8);
    submit(&inbox, &mut room, suggest(HOST, rev, "first".into(), 0));
    let observed = room.snapshot().queue_rev;
    let seek = |pos, now| {
        host_action(
            PlayAction::Seek { pos_ms: PosMs(pos) },
            observed,
            now,
            4_000,
        )
    };
    submit(&inbox, &mut room, seek(1_500, 2_000));
    let first = room.snapshot().timeline;
    submit(&inbox, &mut room, seek(500, 3_000));
    let second = room.snapshot().timeline;
    assert_eq!(first.base_pos_ms, PosMs(1_500));
    assert_eq!(second.base_pos_ms, PosMs(500));
    assert!(second.rev > first.rev);
}

#[test]
fn group_seek_cancels_an_already_scheduled_skip_for_the_old_playhead() {
    // The old skip can be due before or after the seek takes effect.
    for skip_at in [3_500, 5_000] {
        let (inbox, mut room, rev) = established_pair(8);
        for (seq, id) in [(0, "first"), (1, "second")] {
            submit(&inbox, &mut room, suggest(HOST, rev, id.into(), seq));
        }
        let head = room.snapshot().queue_rev;
        let skip = host_action(PlayAction::SkipNext, head, 2_000, skip_at);
        submit(&inbox, &mut room, skip);
        let seek = PlayAction::Seek { pos_ms: PosMs(500) };
        submit(&inbox, &mut room, host_action(seek, head, 3_000, 4_000));
        let seeking = room.snapshot();
        assert_eq!(seeking.timeline.base_pos_ms, PosMs(500));
        let tick = |at| RoomInput::Tick { now: HostTime(at) };
        submit(&inbox, &mut room, tick(skip_at));
        assert_eq!(room.snapshot(), seeking);

        // A new timer based on the seek must fire exactly at its own deadline.
        let skip = host_action(PlayAction::SkipNext, seeking.timeline.rev, 6_000, 7_000);
        submit(&inbox, &mut room, skip);
        submit(&inbox, &mut room, tick(6_999));
        assert_eq!(room.snapshot(), seeking);
        submit(&inbox, &mut room, tick(7_000));
        assert_eq!(room.snapshot().queue, seeking.queue[1..]);
    }
}

#[test]
fn skip_next_switches_at_the_anchor_and_invalidates_old_readiness() {
    let (inbox, mut room, rev) = established_pair(8);
    for (seq, id) in [(0, "first"), (1, "second")] {
        submit(&inbox, &mut room, suggest(HOST, rev, id.into(), seq));
    }
    let rev = room.snapshot().queue_rev;
    submit(
        &inbox,
        &mut room,
        host_action(PlayAction::Play, rev, 2_000, 2_000),
    );
    let ready = ClientMessage::SetReady(SetReady {
        ready: true,
        buffered_until: Some(PosMs(8_000)),
    });
    let report = message(GUEST, Epoch(0), rev, ready.clone(), 3_000);
    submit(&inbox, &mut room, report);
    let before = room.snapshot();
    let skip = host_action(
        PlayAction::SkipNext,
        before.timeline.rev,
        4_000,
        1_000_000_000,
    );
    submit(&inbox, &mut room, skip);
    submit(
        &inbox,
        &mut room,
        RoomInput::Tick {
            now: HostTime(999_999_999),
        },
    );
    assert_eq!(room.snapshot(), before);
    while room.pop_for(GUEST).is_some() {}

    submit(
        &inbox,
        &mut room,
        RoomInput::Tick {
            now: HostTime(1_200_000_000),
        },
    );
    let next = room.snapshot();
    assert_eq!(next.queue, before.queue[1..]);
    assert_eq!(next.timeline.base_pos_ms, PosMs(0));
    assert_eq!(next.timeline.base_host_time, HostTime(1_000_000_000));
    assert_eq!(next.timeline.rate, Rate::NORMAL);
    assert_eq!(next.timeline.rev, next.queue_rev);
    assert!(
        next.members
            .iter()
            .all(|m| !m.ready && m.buffered_until.is_none())
    );
    let frame = read(&take(&mut room, GUEST));
    assert_eq!(frame.rev, next.queue_rev);
    assert!(matches!(frame.body, ServerMessage::Resync(update) if update.snapshot == next));
    let late_report = message(GUEST, Epoch(0), before.timeline.rev, ready, 1_200_000_001);
    submit(&inbox, &mut room, late_report);
    assert_eq!(room.snapshot(), next);

    let last = host_action(
        PlayAction::SkipNext,
        next.queue_rev,
        1_300_000_000,
        1_300_000_000,
    );
    submit(&inbox, &mut room, last);
    let empty = room.snapshot();
    assert!(empty.queue.is_empty());
    assert_eq!(empty.timeline.rate, Rate::ZERO);
    assert_eq!(empty.timeline.base_pos_ms, PosMs(0));
}

#[test]
fn set_rate_anchors_progress_and_survives_pause_and_play() {
    let (inbox, mut room, rev) = established_pair(8);
    submit(&inbox, &mut room, suggest(HOST, rev, "song".into(), 0));
    let rev = room.snapshot().queue_rev;
    let play = host_action(PlayAction::Play, rev, 1_000_000, 1_000_000);
    submit(&inbox, &mut room, play);
    let playing = room.snapshot();
    for rate in [Rate::ZERO, Rate(249_999), Rate(4_000_001)] {
        let invalid = host_action(
            PlayAction::SetRate { rate },
            playing.timeline.rev,
            2_000_000,
            2_000_000,
        );
        submit(&inbox, &mut room, invalid);
        assert_eq!(room.snapshot(), playing);
    }
    let rate = Rate(1_500_000);
    let change = host_action(
        PlayAction::SetRate { rate },
        playing.timeline.rev,
        2_000_000,
        101_000_000,
    );
    submit(&inbox, &mut room, change);
    let fast = room.snapshot().timeline;
    assert_eq!(fast.rate, rate);
    assert_eq!(fast.base_host_time, HostTime(101_000_000));
    assert_eq!(fast.base_pos_ms, PosMs(100));
    let pause = host_action(PlayAction::Pause, fast.rev, 201_000_000, 201_000_000);
    submit(&inbox, &mut room, pause);
    let paused = room.snapshot().timeline;
    assert_eq!(paused.rate, Rate::ZERO);
    assert_eq!(paused.base_pos_ms, PosMs(250));
    let resume = host_action(PlayAction::Play, paused.rev, 501_000_000, 501_000_000);
    submit(&inbox, &mut room, resume);
    let resumed = room.snapshot().timeline;
    assert_eq!(resumed.rate, rate);
    assert_eq!(resumed.base_pos_ms, paused.base_pos_ms);
}

#[test]
fn queue_update_is_encoded_once_for_all_established_members() {
    let (inbox, mut room, rev) = established_pair(4);
    submit(&inbox, &mut room, suggest(HOST, rev, "local-wav".into(), 0));
    let host = take(&mut room, HOST);
    let guest = take(&mut room, GUEST);
    assert!(
        Arc::ptr_eq(&host, &guest),
        "broadcast allocated a distinct frame per member"
    );

    let update = read(&host);
    let ServerMessage::QueueChanged(queue) = update.body else {
        panic!("expected a queue update: {update:?}");
    };
    assert_eq!(queue.rev, update.rev);
    assert!(update.rev > rev);
    assert_eq!(queue.tracks.as_slice(), room.snapshot().queue.as_slice());
    assert_eq!(queue.tracks.first().unwrap().content.id, "local-wav");
}

#[test]
fn overflow_coalesces_to_resync_and_keeps_welcome_first() {
    let (inbox, mut room, _) = established_pair(1);
    submit(&inbox, &mut room, hello(NEWCOMER, 2));
    let host_join_update = read(&take(&mut room, HOST));
    assert!(matches!(host_join_update.body, ServerMessage::Resync(_)));
    assert!(matches!(
        read(&take(&mut room, GUEST)).body,
        ServerMessage::Resync(_)
    ));

    let mut rev = host_join_update.rev;
    for (index, id) in [(0, "first"), (1, "second")] {
        submit(&inbox, &mut room, suggest(HOST, rev, id.into(), index));
        let output = read(&take(&mut room, HOST));
        assert!(matches!(output.body, ServerMessage::QueueChanged(_)));
        assert!(output.rev > rev);
        rev = output.rev;
    }

    let snapshot = room.snapshot();
    let track_ids: Vec<_> = snapshot
        .queue
        .iter()
        .map(|entry| entry.content.id.as_str())
        .collect();
    assert_eq!(track_ids, ["first", "second"]);
    let slow = read(&take(&mut room, GUEST));
    let ServerMessage::Resync(resync) = slow.body else {
        panic!("slow established member must get a full Resync: {slow:?}");
    };
    assert_eq!(slow.rev, rev);
    assert_eq!(resync.snapshot, snapshot);
    assert!(room.pop_for(GUEST).is_none());

    let first = read(&take(&mut room, NEWCOMER));
    let ServerMessage::Welcome(welcome) = first.body else {
        panic!("new member must get Welcome before any update: {first:?}");
    };
    assert_eq!(first.rev, rev);
    assert_eq!(welcome.snapshot, snapshot);
    assert!(room.pop_for(NEWCOMER).is_none());
}

#[test]
fn over_budget_queue_suggestion_leaves_the_admitted_snapshot_intact() {
    let (inbox, mut room, rev) = established_pair(4);
    let large_head = "x".repeat(MAX_MESSAGE_SIZE * 3 / 5);
    submit(&inbox, &mut room, suggest(HOST, rev, large_head.clone(), 0));
    let output = read(&take(&mut room, HOST));
    assert!(matches!(output.body, ServerMessage::QueueChanged(_)));
    assert!(matches!(
        read(&take(&mut room, GUEST)).body,
        ServerMessage::QueueChanged(_)
    ));
    let admitted = room.snapshot();
    assert_eq!(admitted.queue.first().unwrap().content.id, large_head);

    // Each Suggest fits alone, but both tracks cannot fit inside one snapshot.
    let over_budget_tail = "y".repeat(MAX_MESSAGE_SIZE * 3 / 5);
    submit(
        &inbox,
        &mut room,
        suggest(HOST, output.rev, over_budget_tail, 1),
    );
    assert_eq!(room.snapshot(), admitted);
    assert!(room.pop_for(HOST).is_none());
    assert!(room.pop_for(GUEST).is_none());

    submit(&inbox, &mut room, hello(NEWCOMER, 2_000));
    let output = take(&mut room, NEWCOMER);
    assert!(output.len() <= MAX_MESSAGE_SIZE);
    let ServerMessage::Welcome(welcome) = read(&output).body else {
        panic!("member joining a near-capacity queue needs a complete Welcome");
    };
    assert_eq!(welcome.snapshot.queue, admitted.queue);
    assert_eq!(welcome.snapshot.queue_rev, admitted.queue_rev);
    assert_eq!(welcome.snapshot.timeline, admitted.timeline);
    assert_eq!(welcome.snapshot.host, admitted.host);
    assert_eq!(welcome.snapshot.members.len(), 3);
}
