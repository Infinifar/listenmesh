//! Exercise room and clock state with two clients over real QUIC sockets.

use std::error::Error;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use lmp_client::quic::{QuicClientError, QuicSession};
use lmp_client::session::Session;
use lmp_core::codec::{decode, encode};
use lmp_core::message::{
    ClientId, ClientMessage, Content, Envelope, Extension, Intent, Member, PlayAction,
    PlaybackState, ProbeReply, QueueEntry, Resync, RoomId, ServerEnvelope, ServerMessage,
    ServerRestarting, SetReady, Snapshot, Suggest, Welcome,
};
use lmp_core::time::{Epoch, HostTime, PosMs, Rate, Rev};
use lmp_quic::{
    MembershipSecret, RESTART_CLOSE_CODE, client_endpoint, decode_probe_datagram, read_frame,
    server_endpoint, write_frame,
};
use lmp_server::quic::{serve, serve_persistent};
use lmp_server::room::{Room, RoomConfig};
use lmp_server::storage::RoomStore;
use quinn::rustls::pki_types::PrivatePkcs8KeyDer;
use tokio::sync::oneshot;
use tokio::time::{interval, sleep, timeout};

#[cfg(any(unix, windows))]
mod support;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;
const NAME: &str = "listenmesh.test";
const BUDGET: Duration = Duration::from_secs(10);

fn loopback() -> SocketAddr {
    (Ipv4Addr::LOCALHOST, 0).into()
}

async fn wait_for(
    client: &mut QuicSession,
    mut condition: impl FnMut(&mut QuicSession) -> bool,
) -> TestResult {
    timeout(BUDGET, async {
        while !condition(client) {
            tokio::select! {
                result = client.drive() => result?,
                _ = sleep(Duration::from_millis(20)) => {},
            }
        }
        Ok::<_, Box<dyn Error>>(())
    })
    .await?
}

async fn open_control(
    endpoint: &quinn::Endpoint,
    target: SocketAddr,
    mut hello: lmp_core::message::ClientEnvelope,
    membership: Option<Vec<u8>>,
) -> TestResult<(quinn::Connection, quinn::SendStream, quinn::RecvStream)> {
    let connection = endpoint.connect(target, NAME)?.await?;
    let (mut send, recv) = connection.open_bi().await?;
    if let (Some(_), ClientMessage::Hello(body)) = (&membership, &mut hello.body) {
        body.caps.extensions.push("x.lmp.membership".into());
    }
    write_frame(&mut send, &encode(&hello)?).await?;
    if let Some(payload) = membership {
        let proof = Envelope::new(
            hello.epoch,
            hello.rev,
            ClientMessage::Extension(Extension {
                name: "x.lmp.membership".into(),
                payload,
            }),
        );
        write_frame(&mut send, &encode(&proof)?).await?;
    }
    Ok((connection, send, recv))
}

async fn receive_control(recv: &mut quinn::RecvStream) -> TestResult<ServerEnvelope> {
    let bytes = timeout(BUDGET, read_frame(recv))
        .await??
        .ok_or("missing control envelope")?;
    Ok(decode(&bytes)?)
}

async fn accept_with_welcome(
    server: &quinn::Endpoint,
    epoch: Epoch,
    rev: Rev,
    snapshot: &Snapshot,
) -> TestResult<(quinn::Connection, quinn::SendStream, quinn::RecvStream)> {
    let connection = server.accept().await.ok_or("no connection")?.await?;
    let (mut send, recv) = connection.accept_bi().await?;
    let welcome = Envelope::new(
        epoch,
        rev,
        ServerMessage::Welcome(Welcome {
            epoch,
            snapshot: snapshot.clone(),
        }),
    );
    write_frame(&mut send, &encode(&welcome)?).await?;
    Ok((connection, send, recv))
}

#[tokio::test]
async fn a_buffered_restart_notice_survives_the_quic_close() -> TestResult {
    timeout(BUDGET, async {
        let room = RoomId("notice".into());
        let member = ClientId([10; 16]);
        let tls = rcgen::generate_simple_self_signed(vec![NAME.into()])?;
        let endpoint = client_endpoint(loopback(), tls.cert.der().clone())?;
        let server = server_endpoint(
            loopback(),
            tls.cert.der().clone(),
            PrivatePkcs8KeyDer::from(tls.key_pair.serialize_der()).into(),
        )?;
        let target = server.local_addr()?;
        let epoch = Epoch(1);
        let rev = Rev(1);
        let (_, state) = Room::new(room.clone(), RoomConfig::default());
        let mut snapshot = state.snapshot();
        snapshot.host = Some(member);
        snapshot.members.push(Member {
            client_id: member,
            ready: false,
            buffered_until: None,
        });
        let (client, peer) = tokio::join!(
            QuicSession::connect(&endpoint, target, NAME, room, member),
            accept_with_welcome(&server, epoch, rev, &snapshot),
        );
        let mut client = client?;
        let (connection, mut send, _recv) = peer?;

        let state = encode(&Envelope::new(
            epoch,
            rev,
            ServerMessage::Resync(Resync { snapshot }),
        ))?;
        for _ in 0..10 {
            write_frame(&mut send, &state).await?;
        }
        let notice = encode(&Envelope::new(
            epoch,
            rev,
            ServerMessage::ServerRestarting(ServerRestarting {
                retry_after_ms: 4_500,
            }),
        ))?;
        write_frame(&mut send, &notice).await?;
        send.finish()?;
        assert_eq!(send.stopped().await?, None);
        connection.close(quinn::VarInt::from_u32(RESTART_CLOSE_CODE), b"restart");

        let stopped = loop {
            if let Err(error) = client.drive().await {
                break error;
            }
        };
        assert!(matches!(stopped, QuicClientError::ServerRestarting));
        // The default delay plus jitter is at most 1.25 s.
        assert!(client.restart_delay() > Duration::from_secs(3));
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn stale_controls_cannot_keep_a_quic_session_alive() -> TestResult {
    timeout(BUDGET, async {
        let room = RoomId("expired-controls".into());
        let member = ClientId([10; 16]);
        let tls = rcgen::generate_simple_self_signed(vec![NAME.into()])?;
        let endpoint = client_endpoint(loopback(), tls.cert.der().clone())?;
        let server = server_endpoint(
            loopback(),
            tls.cert.der().clone(),
            PrivatePkcs8KeyDer::from(tls.key_pair.serialize_der()).into(),
        )?;
        let target = server.local_addr()?;
        let (_, state) = Room::new(room.clone(), RoomConfig::default());
        let mut snapshot = state.snapshot();
        snapshot.host = Some(member);
        snapshot.members.push(Member {
            client_id: member,
            ready: true,
            buffered_until: None,
        });
        snapshot.queue.push(QueueEntry {
            entry_id: 1,
            content: Content {
                provider: "local".into(),
                id: "track.wav".into(),
                duration_hint: None,
                fingerprint: None,
            },
            added_by: Some(member),
        });
        snapshot.queue_rev = Rev(1);
        snapshot.state = PlaybackState::Playing;
        snapshot.timeline.rate = Rate::NORMAL;

        let previous_epoch = Epoch(1);
        let (client, peer) = tokio::join!(
            QuicSession::connect(&endpoint, target, NAME, room, member),
            accept_with_welcome(&server, previous_epoch, Rev(1), &snapshot),
        );
        let mut client = client?;
        let (connection, mut send, _recv) = peer?;
        let (epoch, rev) = (Epoch(2), Rev(2));
        let current = Envelope::new(
            epoch,
            rev,
            ServerMessage::Resync(Resync {
                snapshot: snapshot.clone(),
            }),
        );
        write_frame(&mut send, &encode(&current)?).await?;
        wait_for(&mut client, |client| client.version() == Some((epoch, rev))).await?;

        let reply_to_probe = async {
            let request = connection.read_datagram().await?;
            let Some(Envelope {
                body: ClientMessage::Probe(probe),
                ..
            }) = decode_probe_datagram(&request)
            else {
                return Err::<(), Box<dyn Error>>("expected a room clock probe".into());
            };
            let reply = ServerMessage::ProbeReply(ProbeReply {
                seq: probe.seq,
                t0: probe.t0,
                t1: HostTime(probe.t0),
                t2: HostTime(probe.t0),
            });
            connection.send_datagram(encode(&Envelope::new(epoch, rev, reply))?.into())?;
            Ok(())
        };
        tokio::try_join!(
            wait_for(&mut client, |client| client.playback_state()
                == Some(PlaybackState::Playing)),
            reply_to_probe,
        )?;

        let mut stale_snapshot = snapshot.clone();
        stale_snapshot.state = PlaybackState::Paused;
        stale_snapshot.timeline.rate = Rate::ZERO;
        let stale = encode(&Envelope::new(
            previous_epoch,
            Rev(3),
            ServerMessage::Resync(Resync {
                snapshot: stale_snapshot,
            }),
        ))?;
        let stopped = tokio::select! {
            result = timeout(Duration::from_secs(7), async {
                loop {
                    if let Err(error) = client.drive().await {
                        break error;
                    }
                }
            }) => result.map_err(|_| "old-epoch frames prevented the room silence timeout")?,
            error = async {
                let mut cadence = interval(Duration::from_millis(100));
                loop {
                    cadence.tick().await;
                    if let Err(error) = write_frame(&mut send, &stale).await {
                        break error;
                    }
                }
            } => return Err(error.into()),
        };
        assert!(matches!(stopped, QuicClientError::ConnectionSilent));
        assert_eq!(client.version(), Some((epoch, rev)));
        assert_eq!(client.snapshot(), Some(&snapshot));
        assert_eq!(client.playback_state(), Some(PlaybackState::Playing));
        Ok(())
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_established_client_matches_the_newcomers_roster_and_applies_the_next_queue_update()
-> TestResult {
    let room = RoomId("roster".into());
    let tls = rcgen::generate_simple_self_signed(vec![NAME.into()])?;
    let server = server_endpoint(
        loopback(),
        tls.cert.der().clone(),
        PrivatePkcs8KeyDer::from(tls.key_pair.serialize_der()).into(),
    )?;
    let target = server.local_addr()?;
    let handling = tokio::spawn(serve(server.clone(), room.clone(), RoomConfig::default()));
    let endpoint = client_endpoint(loopback(), tls.cert.der().clone())?;
    let mut host =
        QuicSession::connect(&endpoint, target, NAME, room.clone(), ClientId([7; 16])).await?;
    let mut guest = QuicSession::connect(&endpoint, target, NAME, room, ClientId([2; 16])).await?;
    let joined = guest.version();
    wait_for(&mut host, |client| client.version() == joined).await?;
    assert_eq!(host.snapshot(), guest.snapshot());

    host.send(ClientMessage::Suggest(Suggest {
        track: Content {
            provider: "local".into(),
            id: "track".into(),
            duration_hint: None,
            fingerprint: None,
        },
        client_seq: 0,
    }))
    .await?;
    for client in [&mut host, &mut guest] {
        wait_for(client, |client| {
            client
                .snapshot()
                .is_some_and(|snapshot| snapshot.queue.len() == 1)
        })
        .await?;
    }
    assert_eq!(host.version(), guest.version());
    assert_eq!(host.snapshot(), guest.snapshot());
    let (epoch, revision) = host.version().ok_or("host has no applied revision")?;
    drop(guest);
    wait_for(&mut host, |client| {
        client
            .snapshot()
            .is_some_and(|snapshot| snapshot.members.len() == 1)
    })
    .await?;
    let (next_epoch, next_revision) = host.version().ok_or("host lost its applied revision")?;
    assert_eq!(next_epoch, epoch);
    assert_eq!(next_revision.0, revision.0 + 1);
    assert!(
        host.snapshot()
            .is_some_and(|snapshot| snapshot.queue.len() == 1)
    );
    server.close(0u32.into(), b"test ended");
    timeout(BUDGET, handling).await???;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resync_request_survives_reliable_control_pacing() -> TestResult {
    let room = RoomId("pacing".into());
    let tls = rcgen::generate_simple_self_signed(vec![NAME.into()])?;
    let server = server_endpoint(
        loopback(),
        tls.cert.der().clone(),
        PrivatePkcs8KeyDer::from(tls.key_pair.serialize_der()).into(),
    )?;
    let target = server.local_addr()?;
    let handling = tokio::spawn(serve(server.clone(), room.clone(), RoomConfig::default()));
    let endpoint = client_endpoint(loopback(), tls.cert.der().clone())?;
    let session = Session::new(room, ClientId([41; 16]));
    let (peer, mut send, mut recv) = open_control(&endpoint, target, session.hello(), None).await?;
    let welcome = receive_control(&mut recv).await?;
    let frame = |name: &str| {
        encode(&Envelope::new(
            welcome.epoch,
            welcome.rev,
            ClientMessage::Extension(Extension {
                name: name.into(),
                payload: Vec::new(),
            }),
        ))
    };

    let ignored = frame("x.test.noop")?;
    timeout(BUDGET, async {
        for _ in 0..32 {
            write_frame(&mut send, &ignored).await?;
        }
        write_frame(
            &mut send,
            &frame(lmp_core::message::RESYNC_REQUEST_EXTENSION)?,
        )
        .await?;
        Ok::<_, Box<dyn Error>>(())
    })
    .await??;
    let snapshot = receive_control(&mut recv).await?;
    assert!(matches!(snapshot.body, ServerMessage::Resync(_)));
    peer.close(0u32.into(), b"test ended");
    server.close(0u32.into(), b"test ended");
    timeout(BUDGET, handling).await???;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticated_replacement_keeps_the_existing_room_slot() -> TestResult {
    let room = RoomId("replacement".into());
    let tls = rcgen::generate_simple_self_signed(vec![NAME.into()])?;
    let server = server_endpoint(
        loopback(),
        tls.cert.der().clone(),
        PrivatePkcs8KeyDer::from(tls.key_pair.serialize_der()).into(),
    )?;
    let target = server.local_addr()?;
    let server_task = tokio::spawn(serve(
        server.clone(),
        room.clone(),
        RoomConfig {
            max_members: 2,
            ..RoomConfig::default()
        },
    ));
    let endpoint = client_endpoint(loopback(), tls.cert.der().clone())?;
    let host = ClientId([7; 16]);
    let hello = Session::new(room.clone(), host).hello();
    let (first, _send, mut first_recv) =
        open_control(&endpoint, target, hello.clone(), Some(vec![0])).await?;
    receive_control(&mut first_recv).await?;
    let mut credential = [0; 32];
    first
        .export_keying_material(
            &mut credential,
            b"EXPORTER-ListenMesh-v0-membership",
            &host.0,
        )
        .map_err(|_| "could not derive membership credential")?;

    let observer = Session::new(room, ClientId([8; 16]));
    let (_observer, _observer_send, mut observer_recv) =
        open_control(&endpoint, target, observer.hello(), None).await?;
    let prior = receive_control(&mut observer_recv).await?;
    let ServerMessage::Welcome(prior_snapshot) = &prior.body else {
        return Err("observer did not join the room".into());
    };
    receive_control(&mut first_recv).await?;

    let mut incorrect = vec![1];
    incorrect.extend([0xA5; 32]);
    let (rejected, _rejected_send, _rejected_recv) =
        open_control(&endpoint, target, hello.clone(), Some(incorrect)).await?;
    assert!(matches!(timeout(BUDGET, rejected.closed()).await?,
        quinn::ConnectionError::ApplicationClosed(close) if close.error_code.into_inner() == 1));
    assert!(first.close_reason().is_none());

    let mut proof = vec![1];
    proof.extend(credential);
    let (_second, _second_send, mut second_recv) =
        open_control(&endpoint, target, hello, Some(proof)).await?;
    let replacement = receive_control(&mut second_recv).await?;
    let ServerMessage::Welcome(rejoined) = replacement.body else {
        return Err("replacement did not receive a full Welcome".into());
    };
    assert_eq!(replacement.rev, prior.rev);
    assert_eq!(replacement.epoch, prior.epoch);
    assert_eq!(rejoined.snapshot, prior_snapshot.snapshot);
    assert_eq!(rejoined.snapshot.host, Some(host));
    assert!(matches!(timeout(BUDGET, first.closed()).await?,
        quinn::ConnectionError::ApplicationClosed(close) if close.error_code.into_inner() == 10));
    assert!(
        timeout(Duration::from_millis(100), read_frame(&mut observer_recv))
            .await
            .is_err()
    );

    server.close(0u32.into(), b"test ended");
    timeout(BUDGET, server_task).await???;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_room_admits_only_a_matching_join_token() -> TestResult {
    let room = RoomId("private".into());
    let token = MembershipSecret::new([42; 32]);
    let tls = rcgen::generate_simple_self_signed(vec![NAME.into()])?;
    let server = server_endpoint(
        loopback(),
        tls.cert.der().clone(),
        PrivatePkcs8KeyDer::from(tls.key_pair.serialize_der()).into(),
    )?;
    let target = server.local_addr()?;
    let server_task = tokio::spawn(serve(
        server.clone(),
        room.clone(),
        RoomConfig {
            join_token: Some(token),
            ..RoomConfig::default()
        },
    ));
    let endpoint = client_endpoint(loopback(), tls.cert.der().clone())?;
    let id = ClientId([12; 16]);
    for credential in [None, Some(MembershipSecret::new([43; 32]))] {
        assert!(
            QuicSession::connect_session_with_token(
                &endpoint,
                target,
                NAME,
                Session::new(room.clone(), id),
                credential
            )
            .await
            .is_err()
        );
    }
    let client = QuicSession::connect_session_with_token(
        &endpoint,
        target,
        NAME,
        Session::new(room, id),
        Some(token),
    )
    .await?;
    assert_eq!(
        client.snapshot().and_then(|snapshot| snapshot.host),
        Some(id)
    );
    drop(client);
    server.close(0u32.into(), b"test ended");
    timeout(BUDGET, server_task).await???;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resume_without_an_existing_slot_requires_fresh_admission() -> TestResult {
    let room = RoomId("expired".into());
    let tls = rcgen::generate_simple_self_signed(vec![NAME.into()])?;
    let server = server_endpoint(
        loopback(),
        tls.cert.der().clone(),
        PrivatePkcs8KeyDer::from(tls.key_pair.serialize_der()).into(),
    )?;
    let target = server.local_addr()?;
    let server_task = tokio::spawn(serve(server.clone(), room.clone(), RoomConfig::default()));
    let endpoint = client_endpoint(loopback(), tls.cert.der().clone())?;
    let id = ClientId([13; 16]);
    let hello = Session::new(room.clone(), id).hello();

    let mut proof = vec![1];
    proof.extend([14; 32]);
    let (attempt, _send, mut recv) = open_control(&endpoint, target, hello, Some(proof)).await?;
    assert!(timeout(BUDGET, read_frame(&mut recv)).await?.is_err());
    assert!(matches!(timeout(BUDGET, attempt.closed()).await?,
        quinn::ConnectionError::ApplicationClosed(close) if close.error_code.into_inner() == 11));
    let client = QuicSession::connect(&endpoint, target, NAME, room, id).await?;
    assert_eq!(
        client.snapshot().map(|snapshot| snapshot.members.len()),
        Some(1)
    );

    drop(client);
    server.close(0u32.into(), b"test ended");
    timeout(BUDGET, server_task).await???;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disconnected_member_can_rejoin_a_protected_room() -> TestResult {
    let room = RoomId("readmission".into());
    let token = MembershipSecret::new([21; 32]);
    let tls = rcgen::generate_simple_self_signed(vec![NAME.into()])?;
    let server = server_endpoint(
        loopback(),
        tls.cert.der().clone(),
        PrivatePkcs8KeyDer::from(tls.key_pair.serialize_der()).into(),
    )?;
    let target = server.local_addr()?;
    let server_task = tokio::spawn(serve(
        server.clone(),
        room.clone(),
        RoomConfig {
            join_token: Some(token),
            ..RoomConfig::default()
        },
    ));
    let host_endpoint = client_endpoint(loopback(), tls.cert.der().clone())?;
    let guest_endpoint = client_endpoint(loopback(), tls.cert.der().clone())?;
    let host_id = ClientId([22; 16]);
    let guest_id = ClientId([23; 16]);
    let mut host = QuicSession::connect_session_with_token(
        &host_endpoint,
        target,
        NAME,
        Session::new(room.clone(), host_id),
        Some(token),
    )
    .await?;
    let mut guest = QuicSession::connect_session_with_token(
        &guest_endpoint,
        target,
        NAME,
        Session::new(room, guest_id),
        Some(token),
    )
    .await?;
    wait_for(&mut host, |host| {
        host.snapshot()
            .is_some_and(|snapshot| snapshot.members.len() == 2)
    })
    .await?;
    guest_endpoint.close(0u32.into(), b"test confirms the transport closed");
    wait_for(&mut host, |host| {
        host.snapshot()
            .is_some_and(|snapshot| snapshot.members.len() == 1)
    })
    .await?;

    guest.reconnect(&host_endpoint, target, NAME).await?;
    let snapshot = guest.snapshot().ok_or("guest did not rejoin")?;
    assert_eq!(snapshot.members.len(), 2);
    assert_eq!(snapshot.host, Some(host_id));
    assert!(
        snapshot
            .members
            .iter()
            .any(|member| member.client_id == guest_id)
    );
    guest.reconnect(&host_endpoint, target, NAME).await?;
    assert_eq!(
        guest.snapshot().and_then(|snapshot| snapshot.host),
        Some(host_id)
    );

    drop((guest, host));
    server.close(0u32.into(), b"test ended");
    timeout(BUDGET, server_task).await???;
    Ok(())
}

fn intent(action: PlayAction) -> ClientMessage {
    ClientMessage::Intent(Intent {
        action,
        at_host_time: None,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn planned_restart_delivers_the_notice_and_restores_authority_and_playback() -> TestResult {
    let dir = tempfile::tempdir()?;
    let room = RoomId("restart".into());
    let tls = rcgen::generate_simple_self_signed(vec![NAME.into()])?;
    let start = |bind| -> TestResult<_> {
        let store = RoomStore::open(dir.path())?;
        let server = server_endpoint(
            bind,
            tls.cert.der().clone(),
            PrivatePkcs8KeyDer::from(tls.key_pair.serialize_der()).into(),
        )?;
        let target = server.local_addr()?;
        let (shutdown, signal) = oneshot::channel();
        let task = tokio::spawn(serve_persistent(
            server,
            room.clone(),
            RoomConfig::default(),
            store,
            async { signal.await.map_err(io::Error::other) },
        ));
        Ok((target, shutdown, task))
    };
    let (target, shutdown, server_task) = start(loopback())?;
    let endpoint = client_endpoint(loopback(), tls.cert.der().clone())?;
    let host_id = ClientId([31; 16]);
    let guest_id = ClientId([32; 16]);
    let mut host = QuicSession::connect(&endpoint, target, NAME, room.clone(), host_id).await?;
    let mut guest = QuicSession::connect(&endpoint, target, NAME, room.clone(), guest_id).await?;
    let observer = Session::new(room.clone(), ClientId([33; 16]));
    let (observer_connection, _send, mut observer_recv) =
        open_control(&endpoint, target, observer.hello(), None).await?;
    receive_control(&mut observer_recv).await?;
    host.send(ClientMessage::Suggest(Suggest {
        track: Content {
            provider: "local".into(),
            id: "restart-track".into(),
            duration_hint: None,
            fingerprint: None,
        },
        client_seq: 1,
    }))
    .await?;
    host.send(intent(PlayAction::Play)).await?;
    wait_for(&mut guest, |guest| {
        guest.playback_state() == Some(PlaybackState::Playing) && guest.position().is_some()
    })
    .await?;
    let before = guest.version().ok_or("missing pre-restart version")?;
    let timeline = guest
        .snapshot()
        .ok_or("missing pre-restart snapshot")?
        .timeline;
    let position = guest.position().ok_or("missing pre-restart position")?.0;

    shutdown
        .send(())
        .map_err(|_| "room ended before shutdown")?;
    let hint = timeout(BUDGET, async {
        loop {
            if let ServerMessage::ServerRestarting(notice) =
                receive_control(&mut observer_recv).await?.body
            {
                break Ok::<_, Box<dyn Error>>(notice);
            }
        }
    })
    .await??;
    assert_eq!(hint.retry_after_ms, 1_000);
    assert!(matches!(
        timeout(BUDGET, observer_connection.closed()).await?,
        quinn::ConnectionError::ApplicationClosed(close) if close.error_code.into_inner() == u64::from(RESTART_CLOSE_CODE)
    ));
    timeout(BUDGET, server_task).await???;

    // The QUIC transport can already be closed when the renderer next polls.
    let reply = timeout(BUDGET, async {
        loop {
            if let Err(error) = guest.drive().await {
                break error;
            }
        }
    })
    .await?;
    assert!(
        matches!(reply, QuicClientError::ServerRestarting),
        "unexpected restart signal: {reply:?}"
    );
    assert!(guest.restart_delay() > Duration::from_millis(800));

    let (_, shutdown, server_task) = start(target)?;
    let impostor = QuicSession::connect(&endpoint, target, NAME, room, host_id).await;
    assert!(
        impostor.is_err(),
        "old host identity was admitted without a resume credential"
    );
    let reconnect_delay = guest.restart_delay();
    let reconnect_at = tokio::time::Instant::now();
    guest.reconnect(&endpoint, target, NAME).await?;
    assert!(reconnect_at.elapsed() >= reconnect_delay.saturating_sub(Duration::from_millis(5)));
    let after = guest.version().ok_or("missing restored version")?;
    assert_eq!(after.0.0, before.0.0 + 1);
    assert!(after.1 > before.1);
    assert_eq!(
        guest.snapshot().map(|snapshot| snapshot.timeline),
        Some(timeline)
    );
    assert_eq!(
        guest.snapshot().and_then(|snapshot| snapshot.host),
        Some(host_id)
    );
    assert!(
        guest
            .position()
            .is_some_and(|current| current.0 >= position + 800)
    );
    host.reconnect(&endpoint, target, NAME).await?;
    host.send(intent(PlayAction::Pause)).await?;
    wait_for(&mut guest, |guest| {
        guest.playback_state() == Some(PlaybackState::Paused)
    })
    .await?;

    shutdown
        .send(())
        .map_err(|_| "restored room ended before shutdown")?;
    timeout(BUDGET, server_task).await???;
    Ok(())
}

#[cfg(any(unix, windows))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_killed_server_recovers_within_its_revision_window() -> TestResult {
    use std::process::Stdio;

    use quinn::rustls::pki_types::CertificateDer;
    use tokio::io::{AsyncBufReadExt as _, BufReader};

    let dir = tempfile::tempdir()?;
    let certificate = dir.path().join("room.der");
    let state = dir.path().join("state");
    let room = RoomId("crash-recovery".into());
    let start = async |bind: SocketAddr, revisions: u32, delay_ms: u64| {
        let mut server = support::lmp()
            .arg("serve")
            .arg(bind.to_string())
            .arg(&room.0)
            .arg(NAME)
            .arg(&certificate)
            .arg("--state-dir")
            .arg(&state)
            .arg("--checkpoint-revs")
            .arg(revisions.to_string())
            .arg("--checkpoint-ms")
            .arg(delay_ms.to_string())
            .stdout(Stdio::piped())
            .spawn()?;
        let stdout = server.stdout.take().ok_or("missing server stdout")?;
        let line = timeout(BUDGET, BufReader::new(stdout).lines().next_line())
            .await??
            .ok_or("server ended before listening")?;
        let target = line
            .split_whitespace()
            .find_map(|field| field.strip_prefix("listening="))
            .ok_or("missing listening address")?
            .parse::<SocketAddr>()?;
        Ok::<_, Box<dyn Error>>((server, target))
    };
    let (mut server, target) = start(loopback(), 3, 60_000).await?;
    let pinned = tokio::fs::read(&certificate).await?;
    let endpoint = client_endpoint(loopback(), CertificateDer::from(pinned.clone()))?;
    let host_id = ClientId([61; 16]);
    let mut host = QuicSession::connect(&endpoint, target, NAME, room.clone(), host_id).await?;
    for client_seq in 1..=22 {
        host.send(ClientMessage::Suggest(Suggest {
            track: Content {
                provider: "local".into(),
                id: client_seq.to_string(),
                duration_hint: None,
                fingerprint: None,
            },
            client_seq,
        }))
        .await?;
    }
    wait_for(&mut host, |host| {
        host.snapshot().is_some_and(|room| room.queue.len() == 22)
    })
    .await?;
    let before = host.version().ok_or("missing pre-crash version")?;
    server.kill().await?;

    let (mut server, _) = start(target, 1, 60_000).await?;
    assert_eq!(tokio::fs::read(&certificate).await?, pinned);
    timeout(BUDGET, host.reconnect(&endpoint, target, NAME)).await??;
    let after = host.version().ok_or("missing recovered version")?;
    assert_eq!(after.0.0, before.0.0 + 1);
    assert!(after.1 > before.1);
    let snapshot = host.snapshot().ok_or("missing recovered snapshot")?;
    assert_eq!(snapshot.host, Some(host_id));
    assert_eq!(22 - snapshot.queue.len(), 3);
    for (i, track) in snapshot.queue.iter().enumerate() {
        assert_eq!(track.content.id, (i + 1).to_string());
    }

    server.kill().await?;
    let (mut server, _) = start(target, 3, 40).await?;
    timeout(BUDGET, host.reconnect(&endpoint, target, NAME)).await??;
    let next = host.version().ok_or("missing second recovery version")?;
    assert_eq!(next.0.0, after.0.0 + 1);
    assert!(next.1 > after.1);
    host.send(ClientMessage::Suggest(Suggest {
        track: Content {
            provider: "local".into(),
            id: "idle-checkpoint".into(),
            duration_hint: None,
            fingerprint: None,
        },
        client_seq: 23,
    }))
    .await?;
    let has_idle_track = |host: &mut QuicSession| {
        host.snapshot()
            .and_then(|room| room.queue.last())
            .is_some_and(|track| track.content.id == "idle-checkpoint")
    };
    wait_for(&mut host, has_idle_track).await?;
    sleep(Duration::from_millis(300)).await;
    server.kill().await?;

    let (mut server, _) = start(target, 3, 60_000).await?;
    timeout(BUDGET, host.reconnect(&endpoint, target, NAME)).await??;
    assert!(
        has_idle_track(&mut host),
        "idle timer did not checkpoint the track"
    );
    let deputy_id = ClientId([62; 16]);
    let mut deputy = QuicSession::connect(&endpoint, target, NAME, room.clone(), deputy_id).await?;
    deputy
        .send(ClientMessage::SetReady(SetReady {
            ready: true,
            buffered_until: Some(PosMs(120_000)),
        }))
        .await?;
    wait_for(&mut deputy, |deputy| {
        deputy.snapshot().is_some_and(|room| {
            room.members
                .iter()
                .any(|member| member.client_id == deputy_id && member.ready)
        })
    })
    .await?;
    let before_handoff = deputy.version().ok_or("missing pre-handoff version")?;
    sleep(Duration::from_secs(2)).await;
    drop(host);
    wait_for(&mut deputy, |deputy| {
        deputy.snapshot().and_then(|room| room.host) == Some(deputy_id)
    })
    .await?;
    let handoff = deputy.version().ok_or("missing handoff version")?;
    assert_eq!(handoff.0.0, before_handoff.0.0 + 1);
    server.kill().await?;

    let (mut server, _) = start(target, 3, 60_000).await?;
    timeout(BUDGET, deputy.reconnect(&endpoint, target, NAME)).await??;
    let recovered = deputy
        .version()
        .ok_or("missing version after the handoff crash")?;
    assert_eq!(recovered.0.0, handoff.0.0 + 1);
    assert!(recovered.1 > handoff.1);
    assert_eq!(
        deputy.snapshot().and_then(|room| room.host),
        Some(deputy_id)
    );
    server.kill().await?;
    Ok(())
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn track_waits_for_its_own_queue_head_before_sending_play() -> TestResult {
    use std::process::Stdio;

    async fn receive_client(recv: &mut quinn::RecvStream) -> TestResult<Envelope<ClientMessage>> {
        loop {
            let bytes = read_frame(recv).await?.ok_or("missing client frame")?;
            let message = decode::<ClientMessage>(&bytes)?;
            if !matches!(message.body, ClientMessage::Extension(_)) {
                return Ok(message);
            }
        }
    }

    timeout(BUDGET, async {
        let tls = rcgen::generate_simple_self_signed(vec![NAME.into()])?;
        let server = server_endpoint(
            loopback(),
            tls.cert.der().clone(),
            PrivatePkcs8KeyDer::from(tls.key_pair.serialize_der()).into(),
        )?;
        let work = tempfile::tempdir()?;
        let certificate = work.path().join("cert.der");
        tokio::fs::write(&certificate, tls.cert.der()).await?;
        for scenario in ["competing", "handoff", "confirmed", "restored", "silent"] {
            let seconds = if scenario == "restored" { "2" } else { "1" };
            let child = support::lmp()
                .arg("join")
                .arg(server.local_addr()?.to_string())
                .args([scenario, NAME])
                .arg(&certificate)
                .args(["--track", "requested", "--seconds", seconds])
                .stderr(Stdio::piped())
                .spawn()?;
            let mut connection = server.accept().await.ok_or("no CLI connection")?.await?;
            let (mut send, mut recv) = connection.accept_bi().await?;
            let ClientMessage::Hello(hello) = receive_client(&mut recv).await?.body else {
                return Err("missing CLI Hello".into());
            };
            let host = hello.client_id;
            let guest = ClientId([9; 16]);
            let (_, room) = Room::new(RoomId(scenario.into()), RoomConfig::default());
            let mut snapshot = room.snapshot();
            snapshot.host = Some(host);
            snapshot.members = [host, guest]
                .map(|client_id| Member {
                    client_id,
                    ready: false,
                    buffered_until: None,
                })
                .into();
            let welcome = ServerMessage::Welcome(Welcome {
                epoch: Epoch(0),
                snapshot: snapshot.clone(),
            });
            write_frame(
                &mut send,
                &encode(&Envelope::new(Epoch(0), Rev(2), welcome))?,
            )
            .await?;
            let ClientMessage::Suggest(proposal) = receive_client(&mut recv).await?.body else {
                return Err("expected Suggest before any playback control".into());
            };
            let epoch = Epoch(u64::from(matches!(scenario, "restored" | "handoff")));
            if scenario != "silent" {
                // Even an identical song submitted by a guest is not our entry.
                snapshot.queue.push(QueueEntry {
                    entry_id: 3,
                    content: proposal.track,
                    added_by: Some(if scenario == "competing" { guest } else { host }),
                });
                snapshot.queue_rev = Rev(3);
                if scenario == "handoff" {
                    snapshot.host = Some(guest);
                }
                let update = if scenario == "restored" {
                    // Drop the first reply. The replacement Welcome confirms
                    // the original proposal without a duplicate Suggest.
                    connection.close(0_u32.into(), b"fixture disconnected");
                    connection = server.accept().await.ok_or("no reconnect")?.await?;
                    (send, recv) = connection.accept_bi().await?;
                    assert!(matches!(receive_client(&mut recv).await?.body,
                        ClientMessage::Hello(hello) if hello.client_id == host));
                    ServerMessage::Welcome(Welcome { epoch, snapshot })
                } else {
                    ServerMessage::Resync(Resync { snapshot })
                };
                write_frame(&mut send, &encode(&Envelope::new(epoch, Rev(3), update))?).await?;
            }
            let confirmed = matches!(scenario, "confirmed" | "restored");
            if confirmed {
                let play = receive_client(&mut recv).await?;
                assert_eq!(play.epoch, epoch);
                assert_eq!(play.rev, Rev(3), "Play was sent before admission");
                assert_eq!(play.body, intent(PlayAction::Play));
            } else {
                assert!(
                    !matches!(read_frame(&mut recv).await, Ok(Some(_))),
                    "unexpected control in {scenario}"
                );
            }
            let output = child.wait_with_output().await?;
            assert_eq!(output.status.success(), confirmed, "{scenario}: {output:?}");
            if !output.status.success() {
                assert!(String::from_utf8(output.stderr)?.contains("--track"));
            }
        }
        Ok::<_, Box<dyn Error>>(())
    })
    .await?
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn track_rejects_a_retained_queue_and_releases_the_host_slot() -> TestResult {
    let room = RoomId("retained".into());
    let tls = rcgen::generate_simple_self_signed(vec![NAME.into()])?;
    let server = server_endpoint(
        loopback(),
        tls.cert.der().clone(),
        PrivatePkcs8KeyDer::from(tls.key_pair.serialize_der()).into(),
    )?;
    let target = server.local_addr()?;
    let task = tokio::spawn(serve(server.clone(), room.clone(), RoomConfig::default()));
    let work = tempfile::tempdir()?;
    let certificate = work.path().join("cert.der");
    tokio::fs::write(&certificate, tls.cert.der()).await?;
    for (track, expected_code) in [("first", 0), ("second", 1)] {
        let output = timeout(
            BUDGET,
            support::lmp()
                .arg("join")
                .arg(target.to_string())
                .args([room.0.as_str(), NAME])
                .arg(&certificate)
                .args(["--track", track, "--seconds", "1"])
                .output(),
        )
        .await??;
        assert_eq!(
            output.status.code(),
            Some(expected_code),
            "{track}: {output:?}"
        );
        if track == "second" {
            assert!(String::from_utf8(output.stderr)?.contains("--track requires an empty queue"));
        }
    }
    let endpoint = client_endpoint(loopback(), tls.cert.der().clone())?;
    let id = ClientId([3; 16]);
    let next = QuicSession::connect(&endpoint, target, NAME, room, id).await?;
    let snapshot = next.snapshot().ok_or("missing Welcome")?;
    assert_eq!(snapshot.host, Some(id));
    assert_eq!(snapshot.queue.len(), 1);
    assert_eq!(snapshot.queue[0].content.id, "first");
    server.close(0u32.into(), b"test ended");
    timeout(BUDGET, task).await???;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_host_leave_transfers_authority_and_the_former_host_can_reclaim() -> TestResult {
    let room = RoomId("reclaim".into());
    let tls = rcgen::generate_simple_self_signed(vec![NAME.into()])?;
    let server = server_endpoint(
        loopback(),
        tls.cert.der().clone(),
        PrivatePkcs8KeyDer::from(tls.key_pair.serialize_der()).into(),
    )?;
    let target = server.local_addr()?;
    let deputy_min_tenure = Duration::from_millis(200);
    let server_task = tokio::spawn(serve(
        server.clone(),
        room.clone(),
        RoomConfig {
            deputy_min_tenure,
            ..RoomConfig::default()
        },
    ));
    let host_endpoint = client_endpoint(loopback(), tls.cert.der().clone())?;
    let guest_endpoint = client_endpoint(loopback(), tls.cert.der().clone())?;
    let host_id = ClientId([24; 16]);
    let guest_id = ClientId([25; 16]);
    let mut host =
        QuicSession::connect(&host_endpoint, target, NAME, room.clone(), host_id).await?;
    let mut guest =
        QuicSession::connect(&guest_endpoint, target, NAME, room.clone(), guest_id).await?;
    guest
        .send(ClientMessage::SetReady(SetReady {
            ready: true,
            buffered_until: None,
        }))
        .await?;
    wait_for(&mut host, |host| {
        host.snapshot().is_some_and(|snapshot| {
            snapshot
                .members
                .iter()
                .any(|member| member.client_id == guest_id && member.ready)
        })
    })
    .await?;
    let initial_epoch = host.version().ok_or("missing initial version")?.0;
    let timeline = host.snapshot().ok_or("missing initial snapshot")?.timeline;

    sleep(deputy_min_tenure).await;
    host_endpoint.close(0u32.into(), b"explicit host departure");
    wait_for(&mut guest, |guest| {
        guest
            .snapshot()
            .is_some_and(|snapshot| snapshot.host == Some(guest_id))
    })
    .await
    .map_err(|error| format!("deputy did not become host after departure: {error}"))?;
    let deputy_epoch = guest.version().ok_or("missing deputy version")?.0;
    assert_eq!(deputy_epoch.0, initial_epoch.0 + 1);
    assert_eq!(
        guest.snapshot().map(|snapshot| snapshot.timeline),
        Some(timeline)
    );

    let impostor = QuicSession::connect(&guest_endpoint, target, NAME, room, host_id).await;
    assert!(
        impostor.is_err(),
        "former host identity was accepted without its credential"
    );
    host.reconnect(&guest_endpoint, target, NAME).await?;
    assert_eq!(
        host.snapshot().and_then(|snapshot| snapshot.host),
        Some(guest_id)
    );
    host.request_host_reclaim().await?;
    wait_for(&mut guest, |guest| {
        guest
            .snapshot()
            .is_some_and(|snapshot| snapshot.host == Some(host_id))
    })
    .await
    .map_err(|error| format!("authenticated former host did not reclaim: {error}"))?;
    let reclaimed_epoch = guest.version().ok_or("missing reclaimed version")?.0;
    assert_eq!(reclaimed_epoch.0, deputy_epoch.0 + 1);
    assert_eq!(
        guest.snapshot().map(|snapshot| snapshot.timeline),
        Some(timeline)
    );

    drop(host);
    drop(guest);
    server.close(0u32.into(), b"test ended");
    timeout(BUDGET, server_task).await???;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_preserves_playback_until_new_clock_samples_arrive() -> TestResult {
    let room = RoomId("continuous".into());
    let tls = rcgen::generate_simple_self_signed(vec![NAME.into()])?;
    let server = server_endpoint(
        loopback(),
        tls.cert.der().clone(),
        PrivatePkcs8KeyDer::from(tls.key_pair.serialize_der()).into(),
    )?;
    let target = server.local_addr()?;
    let server_task = tokio::spawn(serve(server.clone(), room.clone(), RoomConfig::default()));
    let endpoint = client_endpoint(loopback(), tls.cert.der().clone())?;
    let id = ClientId([9; 16]);
    let mut client = QuicSession::connect(&endpoint, target, NAME, room, id).await?;
    client
        .send(ClientMessage::Suggest(Suggest {
            track: Content {
                provider: "local".into(),
                id: "test.wav".into(),
                duration_hint: None,
                fingerprint: None,
            },
            client_seq: 1,
        }))
        .await?;
    client.send(intent(PlayAction::Play)).await?;
    wait_for(&mut client, |client| {
        client
            .position()
            .is_some_and(|position| position >= PosMs(200))
    })
    .await?;
    let clock = client.clock();
    let before = client
        .position()
        .ok_or("missing playhead before replacement")?;

    assert!(
        client
            .reconnect(&endpoint, target, "wrong-name.test")
            .await
            .is_err()
    );
    assert!(client.position().is_some_and(|position| position >= before));
    client.reconnect(&endpoint, target, NAME).await?;
    assert_eq!(
        client.snapshot().and_then(|snapshot| snapshot.host),
        Some(id)
    );
    let left = clock.now_ns();
    let current = client.clock().now_ns();
    assert!(
        (left..=clock.now_ns()).contains(&current),
        "local clock origin changed"
    );
    assert!(
        client.playback_schedule().is_some(),
        "playback schedule absent before driving the new transport"
    );
    assert!(client.position().is_some_and(|position| position >= before));

    client.send(intent(PlayAction::Pause)).await?;
    wait_for(&mut client, |client| {
        client.playback_state() == Some(PlaybackState::Paused)
    })
    .await?;
    assert!(client.position().is_some_and(|position| position >= before));
    drop(client);
    server.close(0u32.into(), b"test ended");
    timeout(BUDGET, server_task).await???;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_joiner_syncs_over_quic_and_follows_the_hosts_pause() -> TestResult {
    let room = RoomId("loopback".into());
    let tls = rcgen::generate_simple_self_signed(vec![NAME.into()])?;
    let server = server_endpoint(
        loopback(),
        tls.cert.der().clone(),
        PrivatePkcs8KeyDer::from(tls.key_pair.serialize_der()).into(),
    )?;
    let target = server.local_addr()?;
    let server_task = tokio::spawn(serve(server.clone(), room.clone(), RoomConfig::default()));
    let host_transport = client_endpoint(loopback(), tls.cert.der().clone())?;
    let guest_transport = client_endpoint(loopback(), tls.cert.der().clone())?;
    let host_id = ClientId([1; 16]);
    let guest_id = ClientId([2; 16]);
    let mut host =
        QuicSession::connect(&host_transport, target, NAME, room.clone(), host_id).await?;
    assert_eq!(
        host.snapshot().and_then(|snapshot| snapshot.host),
        Some(host_id)
    );
    assert!(
        QuicSession::connect(&guest_transport, target, NAME, room.clone(), host_id)
            .await
            .is_err(),
        "a duplicate identity should not replace the current host"
    );

    host.send(ClientMessage::Suggest(Suggest {
        track: Content {
            provider: "local".into(),
            id: "fixture.wav".into(),
            duration_hint: None,
            fingerprint: None,
        },
        client_seq: 1,
    }))
    .await?;
    host.send(intent(PlayAction::Play)).await?;
    wait_for(&mut host, |client| {
        client.position().is_some_and(|pos| pos.0 >= 200)
    })
    .await?;

    let mut guest = QuicSession::connect(&guest_transport, target, NAME, room, guest_id).await?;
    let snapshot = guest.snapshot().ok_or("missing join snapshot")?;
    assert_eq!(snapshot.members.len(), 2);
    assert_eq!(snapshot.state, PlaybackState::Playing);
    assert_eq!(
        snapshot.queue.first().ok_or("missing track")?.content.id,
        "fixture.wav"
    );
    wait_for(&mut guest, |client| client.position().is_some()).await?;
    let host_pos = host.position().ok_or("missing host position")?;
    let guest_pos = guest.position().ok_or("missing guest position")?;
    assert!(
        host_pos.0.abs_diff(guest_pos.0) < 50,
        "loopback room positions diverged: {host_pos:?}, {guest_pos:?}"
    );

    host.send(intent(PlayAction::Pause)).await?;
    for client in [&mut host, &mut guest] {
        wait_for(client, |client| {
            client
                .snapshot()
                .is_some_and(|snapshot| snapshot.state == PlaybackState::Paused)
        })
        .await?;
    }
    sleep(Duration::from_millis(150)).await;
    let stopped = host.position().ok_or("missing paused host position")?;
    assert_eq!(guest.position(), Some(stopped));
    sleep(Duration::from_millis(50)).await;
    assert_eq!(guest.position(), Some(stopped));

    drop(host);
    drop(guest);
    server.close(quinn::VarInt::from_u32(0), b"test ended");
    timeout(BUDGET, server_task).await???;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quic_join_rejects_an_untrusted_certificate_and_a_wrong_name() -> TestResult {
    let room = RoomId("loopback".into());
    let tls = rcgen::generate_simple_self_signed(vec![NAME.into()])?;
    let unrelated = rcgen::generate_simple_self_signed(vec![NAME.into()])?;
    let server = server_endpoint(
        loopback(),
        tls.cert.der().clone(),
        PrivatePkcs8KeyDer::from(tls.key_pair.serialize_der()).into(),
    )?;
    let target = server.local_addr()?;
    let server_task = tokio::spawn(serve(server.clone(), room.clone(), RoomConfig::default()));

    let untrusted = client_endpoint(loopback(), unrelated.cert.der().clone())?;
    let trusted = client_endpoint(loopback(), tls.cert.der().clone())?;
    let id = ClientId([3; 16]);
    assert!(
        QuicSession::connect(&untrusted, target, NAME, room.clone(), id)
            .await
            .is_err()
    );
    assert!(
        QuicSession::connect(&trusted, target, "other.test", room, id)
            .await
            .is_err()
    );

    server.close(quinn::VarInt::from_u32(0), b"test ended");
    timeout(BUDGET, server_task).await???;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_seek_over_quic_resumes_when_a_member_never_reports_ready() -> TestResult {
    const SEEK_TIMEOUT: Duration = Duration::from_secs(1);
    let room = RoomId("seek".into());
    let tls = rcgen::generate_simple_self_signed(vec![NAME.into()])?;
    let server = server_endpoint(
        loopback(),
        tls.cert.der().clone(),
        PrivatePkcs8KeyDer::from(tls.key_pair.serialize_der()).into(),
    )?;
    let address = server.local_addr()?;
    let server_task = tokio::spawn(serve(
        server.clone(),
        room.clone(),
        RoomConfig {
            seek_timeout: SEEK_TIMEOUT,
            ..RoomConfig::default()
        },
    ));
    let endpoint = client_endpoint(loopback(), tls.cert.der().clone())?;
    let mut host =
        QuicSession::connect(&endpoint, address, NAME, room.clone(), ClientId([1; 16])).await?;
    let mut follower =
        QuicSession::connect(&endpoint, address, NAME, room.clone(), ClientId([2; 16])).await?;
    let mut stalled =
        QuicSession::connect(&endpoint, address, NAME, room, ClientId([3; 16])).await?;

    host.send(ClientMessage::Suggest(Suggest {
        track: Content {
            provider: "local".into(),
            id: "fixture.wav".into(),
            duration_hint: None,
            fingerprint: None,
        },
        client_seq: 1,
    }))
    .await?;
    host.send(intent(PlayAction::Play)).await?;
    for client in [&mut host, &mut follower, &mut stalled] {
        wait_for(client, |client| {
            client.playback_state() == Some(PlaybackState::Playing)
        })
        .await?;
    }

    let target = PosMs(8_000);
    host.send(intent(PlayAction::Seek { pos_ms: target }))
        .await?;
    for client in [&mut host, &mut follower, &mut stalled] {
        wait_for(client, |client| client.active_group_seek().is_some()).await?;
        assert_eq!(client.position(), Some(target));
    }
    let suspended_at = host
        .snapshot()
        .ok_or("missing suspension")?
        .timeline
        .base_host_time;
    let report = SetReady {
        ready: true,
        buffered_until: None,
    };
    for client in [&mut host, &mut follower] {
        let request = client.active_group_seek().ok_or("missing active seek")?;
        assert_eq!(request.target, target);
        assert!(client.report_group_seek_readiness(request, report).await?);
    }

    // The third connection stays open, but never sends SetReady.
    for client in [&mut host, &mut follower] {
        wait_for(client, |client| {
            client.position().is_some_and(|position| position > target)
        })
        .await?;
    }
    let resumed = host.snapshot().ok_or("missing resume")?.timeline;
    assert_eq!(resumed.base_pos_ms, target);
    assert_eq!(
        resumed,
        follower
            .snapshot()
            .ok_or("follower missing resume")?
            .timeline
    );
    assert!(u128::from(resumed.base_host_time.0 - suspended_at.0) >= SEEK_TIMEOUT.as_nanos());
    assert_eq!(host.playback_state(), Some(PlaybackState::Playing));
    let observed = host.position().ok_or("missing host position")?;
    let follower_pos = follower.position().ok_or("missing follower position")?;
    assert!(observed.0.abs_diff(follower_pos.0) < 50);

    drop((host, follower, stalled));
    server.close(quinn::VarInt::from_u32(0), b"test ended");
    timeout(BUDGET, server_task).await???;
    Ok(())
}
