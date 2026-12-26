//! Two SDK clients on the reference server's actual TLS WebSocket binding.

use std::collections::HashMap;
use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use lmp_client::{
    quic::{QuicClientError, QuicSession},
    session::Session,
};
use lmp_core::message::{
    ClientId, ClientMessage, Content, PlaybackState, RoomId, ServerMessage, Suggest,
};
use lmp_ffi::{
    PlaybackTarget, PlayerAdapter, PlayerSample, RoomClient, RoomRouteIssue, RoomStatus,
    RoomTransport,
};
use lmp_quic::MembershipSecret;
use lmp_server::quic::web::{Listener, NodeListener, WebConfig, serve};
use lmp_server::quic::{
    NodeConfig, QuicServerError, serve_node_with_room_tokens, serve_node_with_wss,
};
use lmp_server::room::RoomConfig;
use lmp_server::sharding::{ShardNode, Topology, rebalance};
use lmp_server::storage::{RoomStore, WriteBehindConfig};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_rustls::{TlsConnector, client::TlsStream, rustls};
use tokio_tungstenite::{
    WebSocketStream, client_async,
    tungstenite::{Message, client::IntoClientRequest, http::header, protocol::CloseFrame},
};

#[cfg(target_os = "linux")]
#[path = "web_interop/recovery.rs"]
mod recovery;

const ORIGIN: &str = "https://player.example";
const TOKEN: [u8; 32] = [7; 32];
type TestResult<T = ()> = Result<T, Box<dyn Error>>;
type Socket = WebSocketStream<TlsStream<TcpStream>>;

struct Endpoint {
    address: SocketAddr,
    connector: TlsConnector,
}

impl Endpoint {
    async fn connect(&self, path: &str) -> TestResult<Socket> {
        self.upgrade(path, ORIGIN, "lmp.v0").await
    }

    async fn upgrade(&self, path: &str, origin: &str, protocol: &str) -> TestResult<Socket> {
        let tcp = TcpStream::connect(self.address).await?;
        tcp.set_nodelay(true)?;
        let tls = self.connector.connect("localhost".try_into()?, tcp).await?;
        let mut request =
            format!("wss://localhost:{}{path}", self.address.port()).into_client_request()?;
        request
            .headers_mut()
            .insert(header::ORIGIN, origin.parse()?);
        request
            .headers_mut()
            .insert(header::SEC_WEBSOCKET_PROTOCOL, protocol.parse()?);
        let (socket, response) = client_async(request, tls).await?;
        assert_eq!(response.headers()[header::SEC_WEBSOCKET_PROTOCOL], "lmp.v0");
        Ok(socket)
    }
}

enum Operation {
    Connect(u64, String),
    Send(u64, Vec<u8>),
    Close,
}

struct Transport(mpsc::UnboundedSender<Operation>);

impl RoomTransport for Transport {
    fn connect(&self, id: u64, path: String) {
        let _ = self.0.send(Operation::Connect(id, path));
    }

    fn send(&self, id: u64, frame: Vec<u8>) -> bool {
        self.0.send(Operation::Send(id, frame)).is_ok()
    }

    fn close(&self, _: u64, _: bool) {
        let _ = self.0.send(Operation::Close);
    }
}

// An in-memory player that settles the current target by the next tick.
struct Player(watch::Sender<Option<PlaybackTarget>>);

impl PlayerAdapter for Player {
    fn apply(&self, target: Option<PlaybackTarget>) {
        let _ = self.0.send_replace(target);
    }

    fn sample(&self) -> Option<PlayerSample> {
        self.0.borrow().as_ref().map(|target| PlayerSample {
            generation: target.generation,
            position_ms: target.position_ms,
            ready: true,
            buffered_until: None,
            ended: false,
        })
    }
}

struct Peer {
    client: RoomClient,
    connection: u64,
    socket: Option<Socket>,
    controls: usize,
    actions: mpsc::UnboundedReceiver<Operation>,
    player: watch::Receiver<Option<PlaybackTarget>>,
}

impl Peer {
    fn new(room: &RoomId, id: ClientId) -> TestResult<Self> {
        Self::with_token(room, id, Some(TOKEN.to_vec()))
    }

    fn with_token(room: &RoomId, id: ClientId, token: Option<Vec<u8>>) -> TestResult<Self> {
        let (tx, actions) = mpsc::unbounded_channel();
        let (targets, player) = watch::channel(None);
        let client = RoomClient::new(
            room.0.clone(),
            id,
            token,
            Box::new(Transport(tx)),
            Box::new(Player(targets)),
        )?;
        client.start()?;
        Ok(Self {
            client,
            actions,
            player,
            connection: 0,
            socket: None,
            controls: 0,
        })
    }

    async fn restart_notice(&mut self) -> TestResult {
        let mut socket = self.socket.take().ok_or("missing room socket")?;
        let mut announced = false;
        loop {
            match socket.next().await.ok_or("missing restart close")?? {
                Message::Binary(bytes) => {
                    let envelope = lmp_core::codec::decode::<ServerMessage>(&bytes)?;
                    announced |= matches!(envelope.body, ServerMessage::ServerRestarting(_));
                    self.client.receive(self.connection, bytes.to_vec())?;
                }
                Message::Close(Some(frame)) => {
                    assert_eq!(u16::from(frame.code), 1012);
                    break;
                }
                _ => return Err("unexpected restart frame".into()),
            }
        }
        assert!(announced);
        assert_eq!(self.client.status()?, RoomStatus::Reconnecting);
        assert!(matches!(self.actions.try_recv(), Ok(Operation::Close)));
        Ok(())
    }

    async fn until(
        &mut self,
        server: &Endpoint,
        done: impl Fn(Option<&PlaybackTarget>) -> bool,
    ) -> TestResult {
        let close = self
            .drive(server, |peer| Ok(done(peer.player.borrow().as_ref())))
            .await?;
        assert_eq!(close, None, "unexpected WebSocket close");
        Ok(())
    }

    async fn drive(
        &mut self,
        server: &Endpoint,
        done: impl Fn(&Self) -> TestResult<bool>,
    ) -> TestResult<Option<u16>> {
        let mut ticks = tokio::time::interval(Duration::from_millis(10));
        loop {
            self.client.tick()?;
            while let Ok(action) = self.actions.try_recv() {
                match action {
                    Operation::Connect(id, path) => {
                        self.connection = id;
                        self.socket = Some(server.connect(&path).await?);
                        self.client.opened(id)?;
                    }
                    Operation::Send(id, frame) => {
                        assert_eq!(id, self.connection);
                        if matches!(
                            lmp_core::codec::decode::<ClientMessage>(&frame)?.body,
                            ClientMessage::Intent(_) | ClientMessage::Suggest(_)
                        ) {
                            self.controls += 1;
                        }
                        let socket = self.socket.as_mut().ok_or("send before connect")?;
                        socket.send(Message::Binary(frame.into())).await?;
                    }
                    Operation::Close => return Err("unexpected connection close".into()),
                }
            }
            if self.client.status()? == RoomStatus::Joined && done(self)? {
                return Ok(None);
            }
            if let Some(socket) = self.socket.as_mut() {
                tokio::select! {
                    frame = socket.next() => {
                        match frame.ok_or("socket closed")?? {
                            Message::Binary(bytes) => self.client.receive(self.connection, bytes.to_vec())?,
                            Message::Close(Some(frame)) => {
                                let code = u16::from(frame.code);
                                self.socket = None;
                                self.client.disconnected(self.connection, code)?;
                                return Ok(Some(code));
                            }
                            _ => return Err("expected binary LMP frame or close code".into()),
                        }
                    }
                    _ = ticks.tick() => {}
                }
            } else {
                ticks.tick().await;
            }
        }
    }
}

async fn exchange(server: Endpoint, room: RoomId) -> TestResult {
    let host_id = ClientId([1; 16]);
    let mut host = Peer::new(&room, host_id)?;
    host.until(&server, |_| true).await?;
    let mut guest = Peer::new(&room, ClientId([2; 16]))?;
    guest.until(&server, |_| true).await?;
    let track = Content {
        provider: "opensubsonic:home".into(),
        id: "song-42".into(),
        duration_hint: None,
        fingerprint: None,
    };
    guest.client.suggest(track.clone())?;
    let both = |target: Option<&PlaybackTarget>| target.is_some_and(|t| t.current.content == track);
    tokio::try_join!(host.until(&server, both), guest.until(&server, both))?;
    host.client.play()?;
    let playing =
        |target: Option<&PlaybackTarget>| target.is_some_and(|t| t.state == PlaybackState::Playing);
    tokio::try_join!(host.until(&server, playing), guest.until(&server, playing))?;

    host.client.seek(30_000)?;
    let suspended = |target: Option<&PlaybackTarget>| {
        target.is_some_and(|t| {
            t.state == PlaybackState::Suspending && t.seek && t.position_ms == 30_000
        })
    };
    tokio::try_join!(
        host.until(&server, suspended),
        guest.until(&server, suspended)
    )?;
    let resumed = |target: Option<&PlaybackTarget>| {
        playing(target) && target.is_some_and(|t| t.position_ms >= 30_000)
    };
    tokio::try_join!(host.until(&server, resumed), guest.until(&server, resumed))?;

    // Keep the original socket live. Admission without a resume proof would fail.
    let old_id = guest.connection;
    let _original = guest.socket.take().ok_or("guest has no socket")?;
    guest.client.disconnected(old_id, 1006)?;
    guest
        .until(&server, |target| {
            resumed(target) && target.is_some_and(|t| t.seek)
        })
        .await?;
    assert_ne!(guest.connection, old_id);
    let host_state = host.client.snapshot()?.ok_or("host lost room state")?;
    let restored = guest.client.snapshot()?.ok_or("guest lost room state")?;
    assert_eq!(restored.host, Some(host_id));
    assert_eq!(restored.members.len(), 2);
    assert_eq!(restored.queue, host_state.queue);
    assert_eq!(restored.timeline, host_state.timeline);
    Ok(())
}

#[tokio::test]
async fn web_clients_share_queue_timeline_and_resume_live_membership() -> TestResult {
    with_room(exchange).await
}

#[tokio::test]
async fn denied_admission_stops_but_expired_membership_rejoins_with_token() -> TestResult {
    with_room(async |server, room| {
        for token in [None, Some(vec![8; 32])] {
            let mut denied = Peer::with_token(&room, ClientId([3; 16]), token)?;
            assert_eq!(denied.drive(&server, |_| Ok(true)).await?, Some(1002));
            assert_eq!(denied.client.status()?, RoomStatus::Closed);
            assert!(denied.client.snapshot()?.is_none());
        }

        let mut host = Peer::new(&room, ClientId([1; 16]))?;
        host.until(&server, |_| true).await?;
        let mut guest = Peer::new(&room, ClientId([2; 16]))?;
        guest.until(&server, |_| true).await?;
        let members = |peer: &Peer| -> TestResult<usize> {
            let snapshot = peer.client.snapshot()?.ok_or("missing room snapshot")?;
            Ok(snapshot.members.len())
        };
        assert_eq!(host.drive(&server, |p| Ok(members(p)? == 2)).await?, None);

        // A clean server-side leave invalidates the credential. Simulate a
        // client which missed that acknowledgement and still tries to resume.
        let mut socket = guest.socket.take().ok_or("guest has no socket")?;
        socket
            .close(Some(CloseFrame {
                code: 1000.into(),
                reason: "".into(),
            }))
            .await?;
        assert_eq!(host.drive(&server, |p| Ok(members(p)? == 1)).await?, None);
        guest.client.disconnected(guest.connection, 1006)?;
        assert_eq!(guest.drive(&server, |_| Ok(true)).await?, Some(4011));
        assert_eq!(guest.client.status()?, RoomStatus::Reconnecting);
        guest.until(&server, |_| true).await?;
        assert_eq!(members(&guest)?, 2);
        assert_eq!(guest.connection, 3);
        Ok(())
    })
    .await
}

fn connector(certificate: rustls::pki_types::CertificateDer<'static>) -> TestResult<TlsConnector> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certificate)?;
    let client = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(client)))
}

async fn with_room(run: impl AsyncFnOnce(Endpoint, RoomId) -> TestResult) -> TestResult {
    let room = RoomId("β/room".into());
    let tls = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
    let listener = Listener::bind(
        WebConfig {
            address: "127.0.0.1:0".parse()?,
            room: room.clone(),
            origin: ORIGIN.into(),
            websocket_only: true,
        },
        vec![tls.cert.der().clone()],
        rustls::pki_types::PrivatePkcs8KeyDer::from(tls.key_pair.serialize_der()).into(),
    )
    .await?;
    let endpoint = Endpoint {
        address: listener.local_addr()?,
        connector: connector(tls.cert.der().clone())?,
    };
    let directory = tempfile::tempdir()?;
    let (stop, stopped) = oneshot::channel();
    let server = tokio::spawn(serve(
        listener,
        RoomConfig {
            join_token: Some(MembershipSecret::new(TOKEN)),
            // Resuming inside the test deadline requires both readiness reports.
            seek_timeout: Duration::from_secs(60),
            ..RoomConfig::default()
        },
        RoomStore::open(directory.path())?,
        WriteBehindConfig::default(),
        async {
            let _ = stopped.await;
            Ok(())
        },
    ));
    let result = tokio::time::timeout(Duration::from_secs(15), run(endpoint, room)).await;
    let _ = stop.send(());
    server.await??;
    result?
}

struct Node {
    wss: [Endpoint; 2],
    udp: SocketAddr,
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<Result<(), QuicServerError>>,
}

impl Node {
    async fn start(
        root: &std::path::Path,
        tls: &rcgen::CertifiedKey,
        tokens: Option<HashMap<RoomId, MembershipSecret>>,
    ) -> TestResult<Self> {
        let bind = "127.0.0.1:0".parse()?;
        let key =
            || rustls::pki_types::PrivatePkcs8KeyDer::from(tls.key_pair.serialize_der()).into();
        let certificate = tls.cert.der();
        let endpoint = lmp_quic::server_endpoint(bind, certificate.clone(), key())?;
        let udp = endpoint.local_addr()?;
        let listener =
            NodeListener::bind(&[bind, bind], ORIGIN, vec![certificate.clone()], key()).await?;
        let addresses = listener.local_addrs()?;
        let connector = connector(certificate.clone())?;
        assert_eq!(addresses.len(), 2);
        assert_ne!(addresses[0], addresses[1]);
        let wss = [addresses[0], addresses[1]].map(|address| Endpoint {
            address,
            connector: connector.clone(),
        });
        let (stop, stopped) = oneshot::channel();
        let shard = ShardNode::open(root, "alpha")?;
        let config = NodeConfig {
            max_rooms: 2,
            room: RoomConfig {
                join_token: Some(MembershipSecret::new(TOKEN)),
                ..RoomConfig::default()
            },
            ..NodeConfig::default()
        };
        let shutdown = async {
            let _ = stopped.await;
            Ok(())
        };
        let task = if let Some(tokens) = tokens {
            tokio::spawn(serve_node_with_room_tokens(
                endpoint,
                shard,
                config,
                Some(listener),
                tokens,
                shutdown,
            ))
        } else {
            tokio::spawn(serve_node_with_wss(
                endpoint, shard, config, listener, shutdown,
            ))
        };
        Ok(Self {
            wss,
            udp,
            stop,
            task,
        })
    }

    async fn shutdown(self) -> TestResult {
        let _ = self.stop.send(());
        self.task.await??;
        Ok(())
    }
}

#[tokio::test]
async fn shard_routes_wss_and_native_to_one_durable_owner() -> TestResult {
    tokio::time::timeout(Duration::from_secs(20), shared_node()).await?
}

async fn shared_node() -> TestResult {
    let directory = tempfile::tempdir()?;
    let topology = Topology::parse("alpha 127.0.0.1:4433\nbeta 127.0.0.1:4434")?;
    rebalance(directory.path(), &topology)?;
    let tls = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
    let node = Node::start(directory.path(), &tls, None).await?;
    let [first, second] = &node.wss;
    let topology = &topology;
    let rooms = |id: &'static str| {
        (0..256)
            .map(|i| RoomId(format!("β/{i}")))
            .filter(move |room| topology.owner(room).0 == id)
    };
    let mut owned = rooms("alpha");
    let room = owned.next().ok_or("no local room")?;
    let other = owned.next().ok_or("no second local room")?;
    let wrong = rooms("beta").next().ok_or("no remote room")?;

    for (path, origin, protocol) in [
        ("/rooms/61?token=invalid", ORIGIN, "lmp.v0"),
        ("/rooms/61", "https://other.example", "lmp.v0"),
        ("/rooms/61", ORIGIN, "lmp.v2"),
        ("/rooms/A0", ORIGIN, "lmp.v0"),
    ] {
        assert!(
            first.upgrade(path, origin, protocol).await.is_err(),
            "{path}"
        );
    }
    let host_id = ClientId([1; 16]);
    for denied_room in [&room, &wrong] {
        let mut denied = Peer::with_token(denied_room, host_id, None)?;
        assert_eq!(denied.drive(first, |_| Ok(true)).await?, Some(1002));
    }
    let mut remote = Peer::new(&wrong, host_id)?;
    assert_eq!(remote.drive(first, |_| Ok(true)).await?, Some(4014));
    assert_eq!(
        remote.client.route_issue()?,
        Some(RoomRouteIssue::WrongNode)
    );
    assert_eq!(remote.client.status()?, RoomStatus::Reconnecting);
    remote.client.leave()?;

    let mut host = Peer::new(&room, host_id)?;
    host.until(first, |_| true).await?;
    let mut guest = Peer::new(&room, ClientId([2; 16]))?;
    guest.until(second, |_| true).await?;
    let native = lmp_quic::client_endpoint("127.0.0.1:0".parse()?, tls.cert.der().clone())?;
    let mut quic = QuicSession::connect_session_with_token(
        &native,
        node.udp,
        "localhost",
        Session::new(room.clone(), ClientId([3; 16])),
        Some(MembershipSecret::new(TOKEN)),
    )
    .await?;
    let state = quic.snapshot().ok_or("missing QUIC snapshot")?;
    assert_eq!(state.host, Some(host_id));
    assert_eq!(state.members.len(), 3);
    let track = Content {
        provider: "opensubsonic:home".into(),
        id: "song-42".into(),
        duration_hint: None,
        fingerprint: None,
    };
    quic.send(ClientMessage::Suggest(Suggest {
        track: track.clone(),
        client_seq: 1,
    }))
    .await?;
    let received =
        |target: Option<&PlaybackTarget>| target.is_some_and(|t| t.current.content == track);
    tokio::try_join!(host.until(first, received), guest.until(second, received))?;
    host.client.play()?;
    tokio::try_join!(
        host.until(first, |target| target
            .is_some_and(|t| t.state == PlaybackState::Playing)),
        async {
            while quic
                .snapshot()
                .is_none_or(|s| s.state != PlaybackState::Playing)
            {
                quic.drive().await?;
            }
            Ok::<_, Box<dyn Error>>(())
        }
    )?;

    // The same ID can independently own another room, with no inherited queue.
    let mut isolated = Peer::new(&other, host_id)?;
    isolated.until(first, |_| true).await?;
    let state = isolated.client.snapshot()?.ok_or("missing isolated room")?;
    assert_eq!(state.room, other);
    assert_eq!(state.members.len(), 1);
    assert!(state.queue.is_empty());
    let mut overflow = Peer::new(&owned.next().ok_or("no third local room")?, host_id)?;
    assert_eq!(overflow.drive(second, |_| Ok(true)).await?, Some(4012));

    node.shutdown().await?;
    host.restart_notice().await?;
    // The new TCP listeners have different addresses. Resume through a
    // different entry and recover the queue that originated over QUIC.
    let next = Node::start(directory.path(), &tls, None).await?;
    host.until(&next.wss[1], received).await?;
    assert_eq!(host.connection, 2);
    assert_eq!(
        host.client.snapshot()?.ok_or("lost durable state")?.host,
        Some(host_id)
    );
    next.shutdown().await
}

#[tokio::test]
async fn scoped_admission_protects_routing_and_native_resume() -> TestResult {
    tokio::time::timeout(Duration::from_secs(20), scoped_node()).await?
}

async fn scoped_node() -> TestResult {
    let directory = tempfile::tempdir()?;
    let topology = Topology::parse("alpha 127.0.0.1:4433\nbeta 127.0.0.1:4434")?;
    rebalance(directory.path(), &topology)?;
    let tls = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
    let rooms = |owner: &'static str| {
        let layout = &topology;
        (0..256)
            .map(|i| RoomId(format!("private-{i}")))
            .filter(move |room| layout.owner(room).0 == owner)
    };
    let mut locals = rooms("alpha");
    let local = locals.next().ok_or("missing local room")?;
    let absent = locals.next().ok_or("missing excluded room")?;
    let mut others = rooms("beta");
    let remote = others.next().ok_or("missing remote room")?;
    let absent_remote = others.next().ok_or("missing excluded remote room")?;
    let private = [8; 32];
    let policy = |key| {
        Some(HashMap::from([
            (local.clone(), MembershipSecret::new(key)),
            (remote.clone(), MembershipSecret::new([9; 32])),
        ]))
    };
    let node = Node::start(directory.path(), &tls, policy(private)).await?;
    let id = ClientId([9; 16]);
    for (room, token, code) in [
        (&local, TOKEN, 1002),
        (&remote, private, 1002),
        (&absent_remote, [9; 32], 1002),
        (&remote, [9; 32], 4014),
    ] {
        let mut peer = Peer::with_token(room, id, Some(token.to_vec()))?;
        assert_eq!(peer.drive(&node.wss[0], |_| Ok(true)).await?, Some(code));
    }
    let udp = lmp_quic::client_endpoint("127.0.0.1:0".parse()?, tls.cert.der().clone())?;
    let connect = |room, key| {
        QuicSession::connect_session_with_token(
            &udp,
            node.udp,
            "localhost",
            Session::new(room, id),
            Some(MembershipSecret::new(key)),
        )
    };
    assert!(connect(absent, TOKEN).await.is_err());
    assert!(matches!(
        connect(remote.clone(), [9; 32]).await,
        Err(QuicClientError::WrongNode)
    ));
    let mut host = connect(local.clone(), private).await?;
    assert_eq!(host.snapshot().ok_or("missing snapshot")?.host, Some(id));
    let drain = async {
        loop {
            match host.drive().await {
                Ok(()) => (),
                Err(QuicClientError::ServerRestarting) => return Ok::<_, Box<dyn Error>>(()),
                Err(e) => return Err(e.into()),
            }
        }
    };
    tokio::try_join!(node.shutdown(), drain)?;
    // An old token cannot admit a new member. Only the host has a resume proof.
    let next = Node::start(directory.path(), &tls, policy([10; 32])).await?;
    host.reconnect(&udp, next.udp, "localhost").await?;
    let mut guest = Peer::with_token(&local, ClientId([10; 16]), Some(private.to_vec()))?;
    assert_eq!(guest.drive(&next.wss[0], |_| Ok(true)).await?, Some(1002));
    let mut joined = Peer::with_token(&local, ClientId([10; 16]), Some(vec![10; 32]))?;
    joined.until(&next.wss[1], |_| true).await?;
    let state = joined.client.snapshot()?.ok_or("missing shared state")?;
    assert_eq!(state.host, Some(id));
    assert_eq!(state.members.len(), 2);
    next.shutdown().await
}
