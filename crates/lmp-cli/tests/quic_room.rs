//! Exercise room and clock state with two clients over real QUIC sockets.

use std::error::Error;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use lmp_client::quic::QuicSession;
use lmp_core::message::{
    ClientId, ClientMessage, Content, Intent, PlayAction, PlaybackState, RoomId, Suggest,
};
use lmp_quic::{client_endpoint, server_endpoint};
use lmp_server::quic::serve;
use lmp_server::room::RoomConfig;
use quinn::rustls::pki_types::PrivatePkcs8KeyDer;
use tokio::time::{sleep, timeout};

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

fn intent(action: PlayAction) -> ClientMessage {
    ClientMessage::Intent(Intent {
        action,
        at_host_time: None,
    })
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
