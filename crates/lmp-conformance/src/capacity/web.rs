//! Locally pinned WebSocket transport for the same capacity sessions as QUIC.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use lmp_client::web::WebSession;
use lmp_core::clock::MonotonicClock;
use lmp_core::codec::MAX_MESSAGE_SIZE;
use lmp_core::message::{ClientId, ClientMessage, RoomId};
use lmp_quic::{ADMISSION_RATE_LIMITED_CLOSE_CODE, MembershipSecret};
use tokio::net::{TcpSocket, TcpStream};
use tokio::time::sleep;
use tokio_rustls::{TlsConnector, client::TlsStream, rustls};
use tokio_tungstenite::{
    WebSocketStream, client_async_with_config,
    tungstenite::{Message, client::IntoClientRequest, http::header, protocol::WebSocketConfig},
};

use super::{Result, require};

pub(super) const TLS_NAME: &str = "capacity.listenmesh.test";
const ORIGIN: &str = "https://player.example";
const PROTOCOL: &str = "lmp.v0";
const SILENCE_NS: u64 = 5_000_000_000;
type Socket = WebSocketStream<TlsStream<TcpStream>>;

pub(super) struct Endpoint {
    pub(super) address: SocketAddr,
    pub(super) fingerprint: String,
    connector: TlsConnector,
}

impl Endpoint {
    pub(super) fn new(address: SocketAddr, certificate: Vec<u8>) -> Result<Self> {
        let fingerprint = super::fingerprint(&certificate);
        let mut roots = rustls::RootCertStore::empty();
        roots.add(certificate.into())?;
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
        Ok(Self {
            address,
            fingerprint,
            connector: TlsConnector::from(Arc::new(config)),
        })
    }

    // None denotes an explicit admission throttle. Certificate, protocol and
    // credential failures are terminal and never enter the retry loop.
    pub(super) async fn join(
        &self,
        source: IpAddr,
        room: &RoomId,
        client: ClientId,
        token: MembershipSecret,
    ) -> Result<Option<Peer>> {
        require(
            source.is_loopback() && self.address.ip().is_loopback(),
            "capacity WebSockets require loopback",
        )?;
        let socket = TcpSocket::new_v4()?;
        socket.bind(SocketAddr::new(source, 0))?;
        let tcp = socket.connect(self.address).await?;
        tcp.set_nodelay(true)?;
        let tls = self.connector.connect(TLS_NAME.try_into()?, tcp).await?;
        let mut session = WebSession::new(room.clone(), client, Some(token.to_bytes().to_vec()))?;
        let mut request = format!("wss://{TLS_NAME}:{}{}", self.address.port(), session.path())
            .into_client_request()?;
        request
            .headers_mut()
            .insert(header::ORIGIN, ORIGIN.parse()?);
        request
            .headers_mut()
            .insert(header::SEC_WEBSOCKET_PROTOCOL, PROTOCOL.parse()?);
        let limits = WebSocketConfig::default()
            .read_buffer_size(4096)
            .write_buffer_size(0)
            .max_frame_size(Some(MAX_MESSAGE_SIZE))
            .max_message_size(Some(MAX_MESSAGE_SIZE));
        let (mut socket, response) = client_async_with_config(request, tls, Some(limits)).await?;
        require(
            response
                .headers()
                .get(header::SEC_WEBSOCKET_PROTOCOL)
                .is_some_and(|value| value == PROTOCOL),
            "capacity node did not negotiate lmp.v0",
        )?;
        for frame in session.start()? {
            socket.send(Message::Binary(frame.into())).await?;
        }
        let clock = MonotonicClock::new();
        while !session.joined() {
            match socket.next().await.ok_or("socket ended before Welcome")?? {
                Message::Binary(bytes) => {
                    session.receive(&bytes, clock.now_ns())?;
                }
                Message::Ping(_) | Message::Pong(_) => {}
                Message::Close(Some(close))
                    if u32::from(u16::from(close.code))
                        == 4000 + ADMISSION_RATE_LIMITED_CLOSE_CODE =>
                {
                    return Ok(None);
                }
                _ => return Err("expected binary Welcome and membership".into()),
            }
        }
        Ok(Some(Peer {
            socket,
            session,
            last_activity: clock.now_ns(),
            clock,
        }))
    }
}

pub(super) struct Peer {
    pub(super) session: WebSession,
    socket: Socket,
    clock: MonotonicClock,
    last_activity: u64,
}

impl Peer {
    pub(super) async fn send(&mut self, message: ClientMessage) -> Result<()> {
        self.socket
            .send(Message::Binary(self.session.send(message)?.into()))
            .await?;
        Ok(())
    }

    pub(super) async fn drive(&mut self) -> Result<()> {
        let silent_at = self.last_activity.saturating_add(SILENCE_NS);
        let now = self.clock.now_ns();
        require(now < silent_at, "capacity WebSocket stopped responding")?;
        for frame in self.session.poll(now)? {
            self.socket.send(Message::Binary(frame.into())).await?;
        }
        // Wake on the next probe or playback transition, as QUIC does.
        let due = self
            .session
            .session()
            .next_poll_at()
            .unwrap_or(silent_at)
            .min(silent_at);
        let wait = Duration::from_nanos(due.saturating_sub(self.clock.now_ns()));
        tokio::select! {
            frame = self.socket.next() => match frame.ok_or("capacity WebSocket ended")?? {
                Message::Binary(bytes) => {
                    let now = self.clock.now_ns();
                    // Stale state and duplicate or expired probe replies are
                    // decodable, but must not keep a dead session alive.
                    if self.session.receive(&bytes, now)? {
                        self.last_activity = now;
                    }
                }
                Message::Ping(_) | Message::Pong(_) => {}
                _ => return Err("expected a binary capacity update".into()),
            },
            () = sleep(wait) => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
