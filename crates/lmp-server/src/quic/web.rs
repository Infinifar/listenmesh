//! Secure browser listeners for the room actor.

use std::fmt;
use std::future::{Future, pending};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::{
    SinkExt as _, StreamExt as _,
    stream::{SplitSink, SplitStream},
};
use lmp_core::clock::MonotonicClock;
use lmp_core::codec::{MAX_MESSAGE_SIZE, decode, encode};
use lmp_core::message::{
    ClientMessage, Envelope, Extension, ProbeTransport, RoomId, ServerMessage,
};
use lmp_core::time::HostTime;
use lmp_quic::{
    MEMBERSHIP_EXTENSION, MembershipProof, MembershipSecret, RESTART_CLOSE_CODE,
    decode_probe_datagram, read_stream_frame, write_stream_frame,
};
use quinn::rustls::{
    self,
    pki_types::{CertificateDer, PrivateKeyDer},
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::Id;
use tokio::time::{sleep, timeout};
use tokio_rustls::{TlsAcceptor, server::TlsStream};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        protocol::{CloseFrame, WebSocketConfig, frame::coding::CloseCode},
    },
};
use web_transport_quinn as wt;
use wt::http::{HeaderMap, HeaderValue, StatusCode, header};

use super::link::{Link, SocketClose, SocketLink};
use super::{
    CONTROL_WRITE_TIMEOUT, Event, HANDSHAKE_TIMEOUT, Outbound, PeerHello, QuicServerError,
    RestartFrames, RoomIngress, admit_peer, serve_persistent_room,
};
use crate::limits::{Budget, CONTROL_TRAFFIC, PROBE_TRAFFIC};
use crate::room::{Admission, Room, RoomConfig};
use crate::storage::{RoomStore, WriteBehindConfig};

mod node;
pub use node::NodeListener;
pub(super) use node::{Accepted, Rejected};

const CLOCK_DATAGRAM: &str = "x.lmp.clock.datagram";
const CLOCK_STREAM: &str = "x.lmp.clock.stream";
const WEB_MEMBERSHIP: &str = "x.lmp.web-membership";
const SOCKET_PROTOCOL: &str = "lmp.v0";
const EPHEMERAL_PORT_RETRIES: usize = 7;

/// Browser binding address, room and exact permitted page origin.
#[derive(Debug)]
pub struct WebConfig {
    /// Listen address for both TCP and UDP. The TCP port selects a shared ephemeral port when zero.
    pub address: SocketAddr,
    /// Room served by this pair of listeners.
    pub room: RoomId,
    /// Exact serialized browser origin such as `https://listen.example`.
    pub origin: String,
    /// Serve WSS only where UDP cannot be reached.
    pub websocket_only: bool,
}

/// A bound pair of secure browser listeners for one room.
pub struct Listener {
    tcp: TcpListener,
    tls: TlsAcceptor,
    quic: Option<quinn::Endpoint>,
    config: Arc<Binding>,
}

impl fmt::Debug for Listener {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output
            .debug_struct("Listener")
            .field("tcp", &self.tcp)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
struct Binding {
    room: RoomId,
    path: String,
    origin: HeaderValue,
}

async fn bind_udp_on_tcp_port<T>(
    requested: SocketAddr,
    tcp: &mut TcpListener,
    mut bind_udp: impl FnMut(SocketAddr) -> io::Result<T>,
) -> io::Result<T> {
    let mut retries = if requested.port() == 0 {
        EPHEMERAL_PORT_RETRIES
    } else {
        0
    };
    loop {
        match bind_udp(tcp.local_addr()?) {
            Err(error) if error.kind() == io::ErrorKind::AddrInUse && retries > 0 => {
                retries -= 1;
                // Keep the old TCP port occupied until the OS picks another one.
                *tcp = TcpListener::bind(requested).await?;
            }
            result => return result,
        }
    }
}

fn socket_tls(
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> io::Result<rustls::ServerConfig> {
    let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(io::Error::other)?
    .with_no_client_auth()
    .with_single_cert(chain, key)
    .map_err(io::Error::other)?;
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(tls)
}

impl Listener {
    /// Binds TLS WebSocket and, unless disabled, HTTP/3 WebTransport.
    /// # Errors
    /// Returns an error if the room or origin is invalid or TLS or binding fails.
    pub async fn bind(
        config: WebConfig,
        chain: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
    ) -> io::Result<Self> {
        let room = config.room;
        if !(1..=lmp_quic::MAX_ROUTED_ROOM_BYTES).contains(&room.0.len()) || config.origin == "null"
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid browser room or origin",
            ));
        }
        let origin = HeaderValue::from_str(&config.origin).map_err(io::Error::other)?;
        let mut path = String::from("/rooms/");
        for byte in room.0.as_bytes() {
            use std::fmt::Write as _;
            write!(path, "{byte:02x}").map_err(io::Error::other)?;
        }
        let mut tcp = TcpListener::bind(config.address).await?;
        let tls = socket_tls(chain, key)?;
        let quic = if config.websocket_only {
            None
        } else {
            let mut h3 = tls.clone();
            h3.alpn_protocols = vec![wt::ALPN.as_bytes().to_vec()];
            let crypto =
                quinn::crypto::rustls::QuicServerConfig::try_from(h3).map_err(io::Error::other)?;
            let mut configuration = quinn::ServerConfig::with_crypto(Arc::new(crypto));
            let mut transport = quinn::TransportConfig::default();
            transport
                .max_concurrent_bidi_streams(4_u8.into())
                .max_concurrent_uni_streams(8_u8.into());
            configuration.transport_config(Arc::new(transport));
            let endpoint = bind_udp_on_tcp_port(config.address, &mut tcp, |address| {
                quinn::Endpoint::server(configuration.clone(), address)
            })
            .await?;
            Some(endpoint)
        };
        Ok(Self {
            tcp,
            tls: TlsAcceptor::from(Arc::new(tls)),
            quic,
            config: Arc::new(Binding { room, path, origin }),
        })
    }

    /// Returns the TCP and shared UDP local address.
    /// # Errors
    /// Propagates the TCP listener's address lookup error.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.tcp.local_addr()
    }

    pub(super) async fn accept(&self) -> io::Result<Option<Incoming>> {
        let quic = async {
            match &self.quic {
                Some(endpoint) => endpoint.accept().await,
                None => pending().await,
            }
        };
        tokio::select! {
            socket = self.tcp.accept() => {
                let (stream, addr) = socket?;
                Ok(Some(Incoming { kind: Candidate::Socket(stream, addr, self.tls.clone()), config: Arc::clone(&self.config) }))
            }
            incoming = quic => Ok(incoming.map(|incoming| Incoming { kind: Candidate::Transport(Box::new(incoming)), config: Arc::clone(&self.config) })),
        }
    }

    pub(super) async fn finish(self) {
        if let Some(endpoint) = self.quic {
            // Allow the session's HTTP/3 close capsule to make it to the peer
            // before falling back to closing any remaining QUIC connections.
            let _ = timeout(super::RESTART_DRAIN_TIMEOUT, endpoint.wait_idle()).await;
            endpoint.close(RESTART_CLOSE_CODE.into(), b"service restart");
            endpoint.wait_idle().await;
        }
    }
}

/// Serves one persistent room on its secure browser listeners.
/// # Errors
/// Returns an error if restoring, advancing or saving the room fails.
pub async fn serve(
    listener: Listener,
    config: RoomConfig,
    store: RoomStore,
    policy: WriteBehindConfig,
    shutdown: impl Future<Output = io::Result<()>>,
) -> Result<(), QuicServerError> {
    let room_id = listener.config.room.clone();
    serve_persistent_room(
        RoomIngress::Browser(Box::new(listener)),
        room_id,
        config,
        store,
        policy,
        shutdown,
    )
    .await
}

enum Candidate {
    Transport(Box<quinn::Incoming>),
    Socket(TcpStream, SocketAddr, TlsAcceptor),
}

pub(super) struct Incoming {
    kind: Candidate,
    config: Arc<Binding>,
}

impl Incoming {
    pub(super) fn refuse(self) {
        if let Candidate::Transport(incoming) = self.kind {
            incoming.refuse();
        }
    }
}

type WebSocket = WebSocketStream<TlsStream<TcpStream>>;

enum Reader {
    Transport(wt::RecvStream),
    Socket(SplitStream<WebSocket>, SocketLink),
}

enum Writer {
    Transport(wt::SendStream),
    Socket(SplitSink<WebSocket, Message>),
}

impl Reader {
    async fn next(&mut self) -> Option<Vec<u8>> {
        match self {
            Self::Transport(stream) => read_stream_frame(stream).await.ok().flatten(),
            Self::Socket(socket, link) => loop {
                match socket.next().await {
                    Some(Ok(Message::Binary(data))) if !data.is_empty() => {
                        return Some(data.to_vec());
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    Some(Ok(Message::Close(frame))) => {
                        link.record_end(frame.is_some_and(|frame| frame.code == CloseCode::Normal));
                        return None;
                    }
                    Some(Ok(Message::Text(_) | Message::Binary(_))) => {
                        link.close(1, b"expected a binary LMP envelope");
                        return None;
                    }
                    _ => {
                        link.record_end(false);
                        return None;
                    }
                }
            },
        }
    }
}

impl Writer {
    async fn write(&mut self, frame: &[u8]) -> bool {
        match self {
            Self::Transport(stream) => write_stream_frame(stream, frame).await.is_ok(),
            Self::Socket(socket) => socket
                .send(Message::Binary(frame.to_vec().into()))
                .await
                .is_ok(),
        }
    }

    async fn finish(&mut self) {
        match self {
            Self::Transport(stream) => {
                if stream.finish().is_ok() {
                    let _ = stream.stopped().await;
                }
            }
            Self::Socket(socket) => {
                let _ = socket.flush().await;
            }
        }
    }

    async fn socket_close(&mut self, close: SocketClose) {
        if let Self::Socket(socket) = self {
            let code = match close.code {
                0 => CloseCode::Normal,
                1 => CloseCode::Protocol,
                RESTART_CLOSE_CODE => CloseCode::Restart,
                code => {
                    CloseCode::Library(u16::try_from(4000_u32.saturating_add(code)).unwrap_or(4000))
                }
            };
            let reason = String::from_utf8_lossy(close.reason).into_owned().into();
            let _ = socket
                .send(Message::Close(Some(CloseFrame { code, reason })))
                .await;
        }
    }
}

struct Connected {
    link: Link,
    read: Reader,
    write: Writer,
    source: IpAddr,
    probe: ProbeTransport,
    close: Option<watch::Receiver<Option<SocketClose>>>,
}

fn allowed_origin(headers: &HeaderMap, expected: &HeaderValue) -> bool {
    let mut values = headers.get_all(header::ORIGIN).iter();
    values.next() == Some(expected) && values.next().is_none()
}

async fn connect(incoming: Incoming) -> Option<Connected> {
    match incoming.kind {
        Candidate::Transport(incoming_quic) => {
            let source = incoming_quic.remote_address().ip().to_canonical();
            let request = wt::Request::accept((*incoming_quic).await.ok()?)
                .await
                .ok()?;
            if request.url.path() != incoming.config.path || request.url.query().is_some() {
                let _ = request.reject(StatusCode::NOT_FOUND).await;
                return None;
            }
            if !allowed_origin(&request.headers, &incoming.config.origin) {
                let _ = request.reject(StatusCode::FORBIDDEN).await;
                return None;
            }
            let session = Arc::new(request.ok().await.ok()?);
            if session.max_datagram_size() < lmp_quic::PROBE_DATAGRAM_SIZE {
                session.close(1, b"clock datagrams unavailable");
                return None;
            }
            let (write, read) = session.accept_bi().await.ok()?;
            Some(Connected {
                link: Link::Transport(session),
                read: Reader::Transport(read),
                write: Writer::Transport(write),
                source,
                probe: ProbeTransport::Datagram,
                close: None,
            })
        }
        Candidate::Socket(tcp, addr, acceptor) => socket(
            tcp,
            addr,
            acceptor,
            &incoming.config.origin,
            Some(&incoming.config.path),
        )
        .await
        .map(|(_, connected)| connected),
    }
}

fn room_from_path(path: &str) -> Option<RoomId> {
    fn digit(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            _ => None,
        }
    }

    let (pairs, tail) = path.strip_prefix("/rooms/")?.as_bytes().as_chunks::<2>();
    if !tail.is_empty() || !(1..=lmp_quic::MAX_ROUTED_ROOM_BYTES).contains(&pairs.len()) {
        return None;
    }
    let mut bytes = Vec::with_capacity(pairs.len());
    for &[high, low] in pairs {
        bytes.push(digit(high)? << 4 | digit(low)?);
    }
    Some(RoomId(String::from_utf8(bytes).ok()?))
}

async fn socket(
    tcp: TcpStream,
    addr: SocketAddr,
    acceptor: TlsAcceptor,
    origin: &HeaderValue,
    expected_path: Option<&str>,
) -> Option<(RoomId, Connected)> {
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
    tcp.set_nodelay(true).ok()?;
    let tls = acceptor.accept(tcp).await.ok()?;
    let mut room = None;
    let validate = |request: &Request, mut response: Response| {
        let uri = request.uri();
        room = room_from_path(uri.path());
        if room.is_none()
            || expected_path.is_some_and(|path| uri.path() != path)
            || uri.query().is_some()
            || uri.authority().is_some()
        {
            let mut error = ErrorResponse::new(None);
            *error.status_mut() = StatusCode::NOT_FOUND;
            return Err(error);
        }
        if !allowed_origin(request.headers(), origin) {
            let mut error = ErrorResponse::new(None);
            *error.status_mut() = StatusCode::FORBIDDEN;
            return Err(error);
        }
        let supported = request
            .headers()
            .get_all(header::SEC_WEBSOCKET_PROTOCOL)
            .iter()
            .any(|value| {
                value
                    .to_str()
                    .is_ok_and(|list| list.split(',').any(|name| name.trim() == SOCKET_PROTOCOL))
            });
        if !supported {
            let mut error = ErrorResponse::new(None);
            *error.status_mut() = StatusCode::BAD_REQUEST;
            return Err(error);
        }
        response.headers_mut().insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static(SOCKET_PROTOCOL),
        );
        Ok(response)
    };
    let limits = WebSocketConfig::default()
        .read_buffer_size(4096)
        .write_buffer_size(0)
        .max_message_size(Some(MAX_MESSAGE_SIZE))
        .max_frame_size(Some(MAX_MESSAGE_SIZE));
    let socket = tokio_tungstenite::accept_hdr_async_with_config(tls, validate, Some(limits))
        .await
        .ok()?;
    let (write, read) = socket.split();
    let (link, close) = SocketLink::new();
    Some((
        room?,
        Connected {
            link: Link::Socket(link.clone()),
            read: Reader::Socket(read, link),
            write: Writer::Socket(write),
            source: addr.ip().to_canonical(),
            probe: ProbeTransport::Stream,
            close: Some(close),
        },
    ))
}

async fn hello(connected: &mut Connected) -> Option<(PeerHello, MembershipSecret)> {
    let envelope = decode::<ClientMessage>(&connected.read.next().await?).ok()?;
    let ClientMessage::Hello(body) = &envelope.body else {
        return None;
    };
    let probe_cap = match connected.probe {
        ProbeTransport::Datagram => CLOCK_DATAGRAM,
        ProbeTransport::Stream => CLOCK_STREAM,
    };
    if body.clock_req.transport != connected.probe
        || body.clock_req.max_probe_hz == 0
        || !Room::supports_hello(body)
        || ![MEMBERSHIP_EXTENSION, WEB_MEMBERSHIP, probe_cap]
            .iter()
            .all(|required| {
                body.caps
                    .extensions
                    .iter()
                    .any(|offered| offered == required)
            })
    {
        return None;
    }
    let proof = decode::<ClientMessage>(&connected.read.next().await?).ok()?;
    if (proof.epoch, proof.rev) != (envelope.epoch, envelope.rev) {
        return None;
    }
    let ClientMessage::Extension(extension) = proof.body else {
        return None;
    };
    let proof = MembershipProof::from_extension(&extension)?;
    let mut secret = [0; 32];
    getrandom::fill(&mut secret).ok()?;
    let initial_secret = MembershipSecret::new(secret);
    let visible_secret = proof.resume.unwrap_or(initial_secret);
    Some((
        PeerHello {
            link: connected.link.clone(),
            client_id: body.client_id,
            source: connected.source,
            envelope,
            admission: Some(Admission {
                proof,
                initial_secret,
            }),
        },
        visible_secret,
    ))
}

pub(super) async fn run_connection(
    incoming: Incoming,
    sender: mpsc::Sender<Event>,
    clock: MonotonicClock,
    restarting: Arc<AtomicBool>,
) {
    let admission = async { authenticate(connect(incoming).await?).await };
    if let Ok(Some((connected, hello, secret))) = timeout(HANDSHAKE_TIMEOUT, admission).await {
        run_joined(connected, hello, secret, sender, clock, restarting).await;
    }
}

async fn authenticate(
    mut connected: Connected,
) -> Option<(Connected, PeerHello, MembershipSecret)> {
    let Some((hello, secret)) = hello(&mut connected).await else {
        connected.link.close(1, b"invalid LMP browser join");
        flush_close(&mut connected.write, connected.close).await;
        return None;
    };
    Some((connected, hello, secret))
}

async fn run_joined(
    mut connected: Connected,
    hello: PeerHello,
    secret: MembershipSecret,
    sender: mpsc::Sender<Event>,
    clock: MonotonicClock,
    restarting: Arc<AtomicBool>,
) {
    let task = tokio::task::id();
    let Some((budget, draining)) = admit_peer(hello, &sender, task).await else {
        flush_close(&mut connected.write, connected.close).await;
        return;
    };
    let mut close = connected.close.clone();
    tokio::select! {
        () = read_control(&mut connected.read, &connected.link, &sender, &clock, task, budget) => {}
        () = read_datagrams(&connected.link, &sender, &clock, task) => {}
        () = write_control(&mut connected.write, &connected.link, &clock, &sender, task, draining, secret) => {}
        () = wait_close(&mut close) => {}
    }
    if !restarting.load(Ordering::Acquire) && !connected.link.ended() {
        connected.link.close(0, b"room connection ended");
    }
    flush_close(&mut connected.write, connected.close).await;
}

async fn wait_close(close: &mut Option<watch::Receiver<Option<SocketClose>>>) {
    if let Some(close) = close {
        let _ = close.wait_for(Option::is_some).await;
    } else {
        pending().await
    }
}

async fn flush_close(writer: &mut Writer, close: Option<watch::Receiver<Option<SocketClose>>>) {
    if let Some(close) = close {
        let request = *close.borrow();
        let _ = timeout(CONTROL_WRITE_TIMEOUT, async {
            if let Some(request) = request {
                writer.socket_close(request).await;
            }
            writer.finish().await;
        })
        .await;
    }
}

async fn read_control(
    reader: &mut Reader,
    link: &Link,
    sender: &mpsc::Sender<Event>,
    clock: &MonotonicClock,
    task: Id,
    mut controls: Budget,
) {
    let mut probes = Budget::default();
    loop {
        let delay = controls.wait_ns(CONTROL_TRAFFIC, HostTime(clock.now_ns()));
        if delay != 0 {
            sleep(std::time::Duration::from_nanos(delay)).await;
            continue;
        }
        let Some(frame) = reader.next().await else {
            return;
        };
        let received_at = HostTime(clock.now_ns());
        let _ = controls.take(CONTROL_TRAFFIC, received_at);
        let Ok(envelope) = decode::<ClientMessage>(&frame) else {
            link.close(1, b"invalid LMP envelope");
            return;
        };
        match envelope.body {
            ClientMessage::Hello(_) => {
                link.close(1, b"unexpected LMP Hello");
                return;
            }
            ClientMessage::Probe(_) if !matches!(link, Link::Socket(_)) => {
                link.close(1, b"probe on wrong channel");
                return;
            }
            ClientMessage::Probe(_) => {
                if probes.take(PROBE_TRAFFIC, received_at)
                    && sender
                        .try_send(Event::Probe {
                            task,
                            envelope,
                            received_at,
                            request_len: frame.len() + 16,
                        })
                        .is_err_and(|error| matches!(error, mpsc::error::TrySendError::Closed(_)))
                {
                    return;
                }
            }
            _ => {
                if sender
                    .send(Event::Control {
                        task,
                        envelope,
                        received_at,
                    })
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
    }
}

async fn read_datagrams(
    link: &Link,
    sender: &mpsc::Sender<Event>,
    clock: &MonotonicClock,
    task: Id,
) {
    let Link::Transport(session) = link else {
        return pending().await;
    };
    let mut budget = Budget::default();
    let mut burst = 0;
    while let Ok(data) = session.read_datagram().await {
        let received_at = HostTime(clock.now_ns());
        if budget.take(PROBE_TRAFFIC, received_at)
            && let Some(envelope) = decode_probe_datagram(&data)
            && sender
                .try_send(Event::Probe {
                    task,
                    envelope,
                    received_at,
                    request_len: data.len(),
                })
                .is_err_and(|error| matches!(error, mpsc::error::TrySendError::Closed(_)))
        {
            return;
        }
        burst += 1;
        if burst == super::PROBE_YIELD_INTERVAL {
            burst = 0;
            tokio::task::yield_now().await;
        }
    }
}

async fn write_control(
    writer: &mut Writer,
    link: &Link,
    clock: &MonotonicClock,
    sender: &mpsc::Sender<Event>,
    task: Id,
    mut draining: oneshot::Receiver<RestartFrames>,
    secret: MembershipSecret,
) {
    let mut credential = Some(secret);
    loop {
        let (destination, frame) = oneshot::channel();
        let next = async {
            sender
                .send(Event::NextFrame { task, destination })
                .await
                .ok()?;
            frame.await.ok()
        };
        let frame = tokio::select! {
            biased;
            frame = next => frame,
            Ok(frames) = &mut draining => {
                let _ = timeout(CONTROL_WRITE_TIMEOUT, async {
                    for frame in frames {
                        if write_room_frame(writer, &frame, &mut credential).await.is_none() { break; }
                    }
                    writer.finish().await;
                }).await;
                link.close(RESTART_CLOSE_CODE, b"service restart");
                return;
            }
        };
        let Some(frame) = frame else { return };
        let write = async {
            match frame {
                Outbound::Control(frame) => write_room_frame(writer, &frame, &mut credential).await,
                Outbound::Probe(response) => {
                    if let Some(frame) = response.encode(HostTime(clock.now_ns())).ok()?
                        && !writer.write(&frame).await
                    {
                        return None;
                    }
                    Some(())
                }
            }
        };
        if !matches!(timeout(CONTROL_WRITE_TIMEOUT, write).await, Ok(Some(()))) {
            return;
        }
    }
}

async fn write_room_frame(
    writer: &mut Writer,
    frame: &[u8],
    credential: &mut Option<MembershipSecret>,
) -> Option<()> {
    if !writer.write(frame).await {
        return None;
    }
    if let Some(secret) = credential.take() {
        let welcome = decode::<ServerMessage>(frame).ok()?;
        if !matches!(welcome.body, ServerMessage::Welcome(_)) {
            return None;
        }
        let proof = encode(&Envelope::new(
            welcome.epoch,
            welcome.rev,
            ServerMessage::Extension(Extension {
                name: WEB_MEMBERSHIP.into(),
                payload: secret.to_bytes().to_vec(),
            }),
        ))
        .ok()?;
        if !writer.write(&proof).await {
            return None;
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::{EPHEMERAL_PORT_RETRIES, SocketAddr, TcpListener, bind_udp_on_tcp_port, io};

    #[tokio::test]
    async fn udp_collision_reselects_the_shared_ephemeral_port() -> io::Result<()> {
        let requested = SocketAddr::from(([127, 0, 0, 1], 0));
        let mut tcp = TcpListener::bind(requested).await?;
        let busy = tcp.local_addr()?;
        let udp = bind_udp_on_tcp_port(requested, &mut tcp, |address| {
            if address == busy {
                return Err(io::ErrorKind::AddrInUse.into());
            }
            Ok(address)
        })
        .await?;
        assert_ne!(udp, busy);
        assert_eq!(udp, tcp.local_addr()?);
        Ok(())
    }

    #[tokio::test]
    async fn only_ephemeral_udp_collisions_are_retried_and_retries_are_bounded() -> io::Result<()> {
        let ephemeral = SocketAddr::from(([127, 0, 0, 1], 0));
        let mut tcp = TcpListener::bind(ephemeral).await?;
        let fixed = tcp.local_addr()?;
        for (requested, kind, attempts) in [
            (fixed, io::ErrorKind::AddrInUse, 1),
            (ephemeral, io::ErrorKind::PermissionDenied, 1),
            (
                ephemeral,
                io::ErrorKind::AddrInUse,
                EPHEMERAL_PORT_RETRIES + 1,
            ),
        ] {
            let mut calls = 0;
            let result = bind_udp_on_tcp_port(requested, &mut tcp, |_| {
                calls += 1;
                assert!(calls <= attempts);
                Err::<(), _>(kind.into())
            })
            .await;
            assert_eq!(result.err().map(|error| error.kind()), Some(kind));
            assert_eq!(calls, attempts);
        }
        Ok(())
    }
}
