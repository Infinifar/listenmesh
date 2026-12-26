//! WebSocket upgrades for the leased, multi-room listener.

use std::fmt;
use std::future::poll_fn;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use lmp_core::clock::MonotonicClock;
use lmp_quic::MembershipSecret;
use quinn::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::{Sleep, sleep, timeout};
use tokio_rustls::TlsAcceptor;
use web_transport_quinn::http::{HeaderValue, uri::Authority};

use super::super::{Handshake, Streams};
use super::{
    Connected, Event, HANDSHAKE_TIMEOUT, PeerHello, authenticate, flush_close, run_joined, socket,
    socket_tls,
};

// Store the timer with its listener. The dispatcher cancels the accept
// future every time another transport, a room or shutdown wins the select.
#[derive(Debug)]
struct Entry {
    tcp: TcpListener,
    retry: Option<Pin<Box<Sleep>>>,
}

const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);
const ACCEPT_ERRORS: &str = "listenmesh_node_wss_accept_errors_total";

impl Entry {
    fn poll_accept(&mut self, index: usize, cx: &mut Context<'_>) -> Poll<(TcpStream, SocketAddr)> {
        loop {
            if let Some(timer) = &mut self.retry {
                ready!(timer.as_mut().poll(cx));
                self.retry = None;
            }
            match ready!(self.tcp.poll_accept(cx)) {
                Ok(peer) => return Poll::Ready(peer),
                Err(error) => {
                    // The OS may report resource pressure as an unmapped
                    // errno. Keep *all* runtime errors local to this port.
                    metrics::counter!(ACCEPT_ERRORS, "listener" => index.to_string()).increment(1);
                    let delay = match error.kind() {
                        io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::Interrupted => Duration::from_millis(5),
                        _ => ACCEPT_BACKOFF,
                    };
                    self.retry = Some(Box::pin(sleep(delay)));
                }
            }
        }
    }
}

/// Additional WSS entry points for a single leased node and one exact Origin.
pub struct NodeListener {
    sockets: Vec<Entry>,
    next: usize,
    tls: TlsAcceptor,
    origin: HeaderValue,
}

impl fmt::Debug for NodeListener {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output
            .debug_struct("NodeListener")
            .field("sockets", &self.sockets)
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

fn exact_origin(origin: &str) -> io::Result<HeaderValue> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an exact HTTP(S) Origin",
        )
    };
    let host = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"))
        .ok_or_else(invalid)?;
    let authority = host.parse::<Authority>().map_err(|_| invalid())?;
    if authority.host().is_empty()
        || host.contains(['@', '*'])
        || (host != authority.host() && authority.port_u16().is_none())
    {
        return Err(invalid());
    }
    HeaderValue::from_str(origin).map_err(|_| invalid())
}

impl NodeListener {
    /// Bind all TCP sockets before serving. Each zero port requests a fresh ephemeral port.
    /// # Errors
    /// Fails on invalid TLS identity, Origin or addresses, or if any bind fails.
    pub async fn bind(
        addresses: &[SocketAddr],
        origin: &str,
        chain: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
    ) -> io::Result<Self> {
        if addresses.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "missing WSS address",
            ));
        }
        let origin = exact_origin(origin)?;
        let tls = TlsAcceptor::from(Arc::new(socket_tls(chain, key)?));
        let mut sockets = Vec::with_capacity(addresses.len());
        for address in addresses {
            sockets.push(Entry {
                tcp: TcpListener::bind(address).await?,
                retry: None,
            });
        }
        Ok(Self {
            sockets,
            next: 0,
            tls,
            origin,
        })
    }

    /// Bound TCP addresses in configuration order.
    /// # Errors
    /// Propagates socket address lookup errors.
    pub fn local_addrs(&self) -> io::Result<Vec<SocketAddr>> {
        self.sockets
            .iter()
            .map(|entry| entry.tcp.local_addr())
            .collect()
    }

    pub(in crate::quic) async fn accept(&mut self) -> Incoming {
        // Poll listeners fairly without a task, a queue or reserved handshakes per port.
        poll_fn(|cx| {
            let count = self.sockets.len();
            let start = self.next;
            for offset in 0..count {
                let index = (start + offset) % count;
                if let Poll::Ready((tcp, addr)) = self.sockets[index].poll_accept(index, cx) {
                    self.next = (index + 1) % count;
                    return Poll::Ready(Incoming {
                        tcp,
                        addr,
                        tls: self.tls.clone(),
                        origin: self.origin.clone(),
                    });
                }
            }
            Poll::Pending
        })
        .await
    }
}

pub(in crate::quic) struct Incoming {
    tcp: TcpStream,
    addr: SocketAddr,
    tls: TlsAcceptor,
    origin: HeaderValue,
}

impl Incoming {
    pub(in crate::quic) async fn handshake(
        self,
        rejections: mpsc::Sender<Rejected>,
    ) -> Option<Handshake> {
        timeout(HANDSHAKE_TIMEOUT, async {
            let (room, connected) =
                socket(self.tcp, self.addr, self.tls, &self.origin, None).await?;
            let (connected, hello, secret) = authenticate(connected).await?;
            Some(Handshake {
                room: Some(room),
                hello,
                streams: Streams::Browser(Box::new(Accepted {
                    connected,
                    secret,
                    rejections,
                })),
            })
        })
        .await
        .ok()
        .flatten()
    }
}

pub(in crate::quic) struct Accepted {
    connected: Connected,
    secret: MembershipSecret,
    rejections: mpsc::Sender<Rejected>,
}

impl Accepted {
    pub(in crate::quic) async fn run(
        self: Box<Self>,
        hello: PeerHello,
        sender: mpsc::Sender<Event>,
        clock: MonotonicClock,
        restarting: Arc<AtomicBool>,
    ) {
        let Self {
            connected, secret, ..
        } = *self;
        run_joined(connected, hello, secret, sender, clock, restarting).await;
    }

    pub(in crate::quic) fn reject(self) {
        // Never wait on network I/O in the dispatcher or room actor. Overload
        // may drop the TLS socket instead of sending an application close.
        let _ = self.rejections.try_send(Rejected(self.connected));
    }
}

pub(in crate::quic) struct Rejected(Connected);

impl Rejected {
    pub(in crate::quic) async fn flush(mut self) {
        flush_close(&mut self.0.write, self.0.close).await;
    }
}

#[cfg(all(test, target_os = "linux"))]
mod accept_tests;

#[cfg(test)]
mod tests {
    use super::{super::room_from_path, exact_origin};
    use lmp_core::message::RoomId;

    #[test]
    fn origin_is_an_exact_web_origin() {
        for origin in [
            "null",
            "",
            "*",
            "https://*.example",
            "wss://example",
            "https://example/",
            "https://user@example",
            "https://example:hello",
            "https://example?c",
            "http://",
        ] {
            assert!(exact_origin(origin).is_err(), "{origin}");
        }
        for origin in [
            "https://example",
            "http://localhost:1234",
            "https://[::1]:8443",
        ] {
            assert!(exact_origin(origin).is_ok(), "{origin}");
        }
    }

    #[test]
    fn only_canonical_utf8_room_paths_route() {
        for path in [
            "/",
            "/rooms/",
            "/rooms/0",
            "/rooms/41/42",
            "/rooms/4F",
            "/rooms/ff",
            "/rooms/%41",
            "/rooms/音乐",
        ] {
            assert!(room_from_path(path).is_none(), "{path}");
        }
        assert!(room_from_path(&format!("/rooms/{}", "61".repeat(513))).is_none());
        assert_eq!(
            room_from_path(&format!("/rooms/{}", "61".repeat(512))),
            Some(RoomId("a".repeat(512)))
        );
        assert_eq!(
            room_from_path("/rooms/e99fb3e4b990"),
            Some(RoomId("音乐".into()))
        );
    }
}
