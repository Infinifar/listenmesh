//! Script individual admission replies and replay frames over a real loopback TLS socket.

use std::sync::atomic::Ordering;

use lmp_core::codec::{decode, encode};
use lmp_core::message::{
    Envelope, Extension, Member, ProbeReply, ServerMessage, ServerRestarting, Welcome,
};
use lmp_core::time::{Epoch, HostTime, Rev};
use lmp_server::room::Room;
use rustls::pki_types::PrivatePkcs8KeyDer;
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::{
    handshake::server::{Request, Response},
    http::HeaderValue,
    protocol::CloseFrame,
};

use super::*;
use crate::capacity::{Config, Load, Peer as TransportPeer};

const ID: ClientId = ClientId([1; 16]);
const BUDGET: Duration = Duration::from_secs(6);
type ServerSocket = WebSocketStream<tokio_rustls::server::TlsStream<TcpStream>>;

struct Fixture {
    tcp: TcpListener,
    tls: TlsAcceptor,
    load: Load,
}

impl Fixture {
    async fn new() -> Result<Self> {
        let tcp = TcpListener::bind("127.0.0.1:0").await?;
        let addr = tcp.local_addr()?.to_string();
        let identity = rcgen::generate_simple_self_signed(vec![TLS_NAME.into()])?;
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(
            vec![identity.cert.der().clone()],
            PrivatePkcs8KeyDer::from(identity.key_pair.serialize_der()).into(),
        )?;
        let tls = TlsAcceptor::from(Arc::new(config));
        let dir = tempfile::tempdir()?;
        let cert = dir.path().join("node.der");
        let token = dir.path().join("join.token");
        std::fs::write(&cert, identity.cert.der())?;
        std::fs::write(&token, [7; 32])?;
        let load = Load::new(Config::parse(&[
            addr.clone().into(),
            TLS_NAME.into(),
            cert.clone().into(),
            token.into(),
            "1".into(),
            "1".into(),
            "--transport".into(),
            "wss".into(),
            "--wss-address".into(),
            addr.into(),
            "--wss-cert-der".into(),
            cert.into(),
        ])?)?;
        Ok(Self { tcp, tls, load })
    }

    async fn connect(&self) -> Result<Box<Peer>> {
        let peer = self.load.connect(0, 0, &RoomId("demo".into()), ID).await?;
        let TransportPeer::Web(peer) = peer else {
            return Err("expected WSS".into());
        };
        Ok(peer)
    }

    async fn accept(&self, negotiate: bool) -> Result<ServerSocket> {
        let (tcp, _) = self.tcp.accept().await?;
        tcp.set_nodelay(true)?;
        let tls = self.tls.accept(tcp).await?;
        let validate = |req: &Request, mut response: Response| {
            assert_eq!(req.uri().to_string(), "/rooms/64656d6f");
            assert_eq!(req.headers()[header::ORIGIN], "https://player.example");
            assert_eq!(req.headers()[header::SEC_WEBSOCKET_PROTOCOL], "lmp.v0");
            if negotiate {
                response.headers_mut().insert(
                    header::SEC_WEBSOCKET_PROTOCOL,
                    HeaderValue::from_static("lmp.v0"),
                );
            }
            Ok(response)
        };
        let mut socket = accept_hdr_async(tls, validate).await?;
        if negotiate {
            assert!(
                matches!(read(&mut socket).await?, ClientMessage::Hello(hello) if hello.client_id == ID)
            );
            assert!(
                matches!(read(&mut socket).await?, ClientMessage::Extension(proof)
                if proof.name == "x.lmp.membership" && proof.payload == [vec![2], vec![7; 32]].concat())
            );
        }
        Ok(socket)
    }

    async fn reject(&self, code: u16) -> Result<()> {
        self.accept(true)
            .await?
            .close(Some(CloseFrame {
                code: code.into(),
                reason: "test".into(),
            }))
            .await?;
        Ok(())
    }

    async fn throttle_once(&self) -> Result<ServerSocket> {
        self.reject(4012).await?;
        let mut socket = self.accept(true).await?;
        let (_, room) = Room::new(RoomId("demo".into()), Default::default());
        let mut snapshot = room.snapshot();
        snapshot.host = Some(ID);
        snapshot.members.push(Member {
            client_id: ID,
            ready: false,
            buffered_until: None,
        });
        let welcome = Welcome {
            epoch: Epoch(1),
            snapshot,
        };
        let credential = Extension {
            name: "x.lmp.web-membership".into(),
            payload: vec![8; 32],
        };
        socket
            .send(frame(1, ServerMessage::Welcome(welcome))?)
            .await?;
        socket
            .send(frame(1, ServerMessage::Extension(credential))?)
            .await?;
        Ok(socket)
    }
}

async fn read(socket: &mut ServerSocket) -> Result<ClientMessage> {
    let Some(Ok(Message::Binary(bytes))) = socket.next().await else {
        return Err("expected binary client frame".into());
    };
    Ok(decode::<ClientMessage>(&bytes)?.body)
}

fn frame(rev: u64, body: ServerMessage) -> Result<Message> {
    Ok(Message::Binary(
        encode(&Envelope::new(Epoch(1), Rev(rev), body))?.into(),
    ))
}

#[tokio::test]
async fn wrong_certificate_missing_protocol_and_invalid_credentials_are_terminal() -> Result<()> {
    let mut f = Fixture::new().await?;
    let (client, server) =
        timeout(BUDGET, async { tokio::join!(f.connect(), f.accept(false)) }).await?;
    server?;
    assert!(
        client.is_err_and(|error| {
            error.is::<tokio_tungstenite::tungstenite::Error>()
                || error.to_string() == "capacity node did not negotiate lmp.v0"
        }),
        "missing subprotocol must fail during upgrade"
    );
    let (client, server) =
        timeout(BUDGET, async { tokio::join!(f.connect(), f.reject(4011)) }).await?;
    server?;
    assert!(
        client.is_err_and(|error| error.to_string() == "expected binary Welcome and membership")
    );

    let wrong = rcgen::generate_simple_self_signed(vec![TLS_NAME.into()])?;
    f.load.web = Some(Endpoint::new(
        f.tcp.local_addr()?,
        wrong.cert.der().to_vec(),
    )?);
    let (client, server) =
        timeout(BUDGET, async { tokio::join!(f.connect(), f.accept(true)) }).await?;
    assert!(
        server.is_err() && client.is_err_and(|error| error.is::<std::io::Error>()),
        "accepted another certificate for the same name"
    );
    assert_eq!(f.load.admission_retries.load(Ordering::Relaxed), 0);
    Ok(())
}

#[tokio::test]
async fn retries_4012_and_only_accepted_activity_refreshes_the_watchdog() -> Result<()> {
    let f = Fixture::new().await?;
    let (mut peer, mut server) = timeout(BUDGET, async {
        tokio::try_join!(f.connect(), f.throttle_once())
    })
    .await??;
    assert_eq!(f.load.admission_retries.load(Ordering::Relaxed), 1);
    assert!(peer.session.current());

    let joined = peer.last_activity;
    let answer = async {
        let ClientMessage::Probe(probe) = read(&mut server).await? else {
            return Err("expected a probe".into());
        };
        let reply = frame(
            1,
            ServerMessage::ProbeReply(ProbeReply {
                seq: probe.seq,
                t0: probe.t0,
                t1: HostTime(10),
                t2: HostTime(10),
            }),
        )?;
        server.send(reply.clone()).await?;
        Result::Ok(reply)
    };
    let receive = async {
        while peer.session.session().room_time(0).is_none() {
            peer.drive().await?;
        }
        Result::Ok(())
    };
    let (reply, ()) = timeout(BUDGET, async { tokio::try_join!(answer, receive) }).await??;
    let accepted = peer.last_activity;
    assert!(accepted > joined);

    // Advance the local clock without waiting five seconds. The ordered
    // close marks the end of the replay stream even if a probe timer fires.
    peer.clock = MonotonicClock::starting_at(accepted + 1_000_000_000);
    server.send(reply).await?;
    let stale = ServerRestarting {
        retry_after_ms: 100,
    };
    server
        .send(frame(0, ServerMessage::ServerRestarting(stale))?)
        .await?;
    server.close(None).await?;
    let end = timeout(BUDGET, async {
        loop {
            if let Err(error) = peer.drive().await {
                break error;
            }
        }
    })
    .await?;
    assert_eq!(end.to_string(), "expected a binary capacity update");
    assert_eq!(peer.last_activity, accepted);
    assert!(peer.session.current());
    peer.clock = MonotonicClock::starting_at(accepted + 5_000_000_000);
    let error = peer
        .drive()
        .await
        .expect_err("stale frames renewed the watchdog");
    assert_eq!(error.to_string(), "capacity WebSocket stopped responding");
    Ok(())
}
