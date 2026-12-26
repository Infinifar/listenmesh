//! Two SDK clients on the reference server's actual TLS WebSocket binding.

use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use lmp_core::message::{ClientId, Content, PlaybackState, RoomId};
use lmp_ffi::{PlaybackTarget, PlayerAdapter, PlayerSample, RoomClient, RoomStatus, RoomTransport};
use lmp_quic::MembershipSecret;
use lmp_server::quic::web::{Listener, WebConfig, serve};
use lmp_server::room::RoomConfig;
use lmp_server::storage::{RoomStore, WriteBehindConfig};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_rustls::{TlsConnector, client::TlsStream, rustls};
use tokio_tungstenite::{
    WebSocketStream, client_async,
    tungstenite::{Message, client::IntoClientRequest, http::header, protocol::CloseFrame},
};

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
        let tcp = TcpStream::connect(self.address).await?;
        tcp.set_nodelay(true)?;
        let tls = self.connector.connect("localhost".try_into()?, tcp).await?;
        let mut request =
            format!("wss://localhost:{}{path}", self.address.port()).into_client_request()?;
        request
            .headers_mut()
            .insert(header::ORIGIN, ORIGIN.parse()?);
        request
            .headers_mut()
            .insert(header::SEC_WEBSOCKET_PROTOCOL, "lmp.v0".parse()?);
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
        })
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

async fn with_room(run: impl AsyncFnOnce(Endpoint, RoomId) -> TestResult) -> TestResult {
    let room = RoomId("β/room".into());
    let tls = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
    let mut roots = rustls::RootCertStore::empty();
    roots.add(tls.cert.der().clone())?;
    let client = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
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
        connector: TlsConnector::from(Arc::new(client)),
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
