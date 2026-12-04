//! Connection state needed by the room owner across native and web transports.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use quinn::{Connection, VarInt};
use tokio::sync::watch;
use web_transport_quinn::{Session, SessionError, WebTransportError};

#[derive(Clone)]
pub(super) enum Link {
    Native(Connection),
    Transport(Arc<Session>),
    Socket(SocketLink),
}

impl Link {
    pub(super) fn close(&self, code: u32, reason: &'static [u8]) {
        match self {
            Self::Native(connection) => connection.close(VarInt::from_u32(code), reason),
            Self::Transport(session) => session.close(code, reason),
            Self::Socket(socket) => socket.close(code, reason),
        }
    }

    pub(super) fn ended(&self) -> bool {
        match self {
            Self::Native(connection) => connection.close_reason().is_some(),
            Self::Transport(session) => session.close_reason().is_some(),
            Self::Socket(socket) => socket.status.load(Ordering::Acquire) != 0,
        }
    }

    pub(super) fn explicitly_left(&self) -> bool {
        match self {
            Self::Native(connection) => {
                matches!(connection.close_reason(), Some(quinn::ConnectionError::ApplicationClosed(close)) if close.error_code.into_inner() == 0)
            }
            Self::Transport(session) => matches!(
                session.close_reason(),
                Some(SessionError::WebTransportError(WebTransportError::Closed(
                    0,
                    _
                )))
            ),
            Self::Socket(socket) => socket.status.load(Ordering::Acquire) == 1,
        }
    }

    pub(super) fn rtt(&self) -> Option<Duration> {
        match self {
            Self::Native(connection) => Some(connection.rtt()),
            Self::Transport(session) => Some(session.rtt()),
            Self::Socket(_) => None,
        }
    }

    pub(super) fn send_datagram(&self, payload: Vec<u8>) {
        match self {
            Self::Native(connection) => {
                let _ = connection.send_datagram(payload.into());
            }
            Self::Transport(session) => {
                let _ = session.send_datagram(payload.into());
            }
            Self::Socket(_) => {}
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct SocketClose {
    pub(super) code: u32,
    pub(super) reason: &'static [u8],
}

#[derive(Clone)]
pub(super) struct SocketLink {
    status: Arc<AtomicU8>,
    request: watch::Sender<Option<SocketClose>>,
}

impl SocketLink {
    pub(super) fn new() -> (Self, watch::Receiver<Option<SocketClose>>) {
        let (request, receive) = watch::channel(None);
        (
            Self {
                status: Arc::new(AtomicU8::new(0)),
                request,
            },
            receive,
        )
    }

    pub(super) fn record_end(&self, explicit: bool) {
        let _ = self.status.compare_exchange(
            0,
            if explicit { 1 } else { 2 },
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    pub(super) fn close(&self, code: u32, reason: &'static [u8]) {
        if self
            .status
            .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.request
                .send_replace(Some(SocketClose { code, reason }));
        }
    }
}
