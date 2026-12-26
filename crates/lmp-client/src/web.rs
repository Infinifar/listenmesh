//! LMP v0 over a caller-owned binary WebSocket (protocol §2.2).
//!
//! Open a trusted TLS connection with subprotocol `lmp.v0` and the configured
//! origin. Send each returned byte vector as its own binary message, in order.
//! The owner handles I/O, reconnect delays, and discarding old socket callbacks.

use std::fmt::{self, Write as _};

use lmp_core::codec::{CodecError, encode};
use lmp_core::message::{
    ClientId, ClientMessage, Extension, ProbeTransport, RoomId, ServerEnvelope, ServerMessage,
};

use crate::session::{Session, SessionError};

const MEMBERSHIP: &str = "x.lmp.membership";
const WEB_MEMBERSHIP: &str = "x.lmp.web-membership";
const STREAM: &str = "x.lmp.clock.stream";
type Secret = [u8; 32];

/// A WebSocket configuration, protocol, or operation error.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WebError {
    /// The room identifier is outside the WebSocket path limit.
    #[error("a room identifier must contain 1 to 512 UTF-8 bytes")]
    InvalidRoom,
    /// Admission tokens have a fixed wire length.
    #[error("a join token must contain 32 bytes")]
    InvalidToken,
    /// Expected Welcome followed by its matching membership credential.
    #[error("invalid WebSocket membership handshake")]
    Handshake,
    /// The client is joining, awaiting room state, or preparing for restart.
    #[error("room state is not current")]
    NotCurrent,
    /// A guest cannot change the playback timeline.
    #[error("playback commands require the host role")]
    NotHost,
    /// The session owns this message type.
    #[error("reserved session message")]
    ReservedMessage,
    /// The outgoing message could not be encoded.
    #[error(transparent)]
    Codec(#[from] CodecError),
    /// A received message failed validation.
    #[error(transparent)]
    Session(#[from] SessionError),
}

enum Phase {
    Closed,
    Welcome,
    Credential(Box<ServerEnvelope>),
    Joined,
}

/// Stateful WebSocket protocol driver for one room and one stable client ID.
pub struct WebSession {
    session: Session,
    phase: Phase,
    join: Option<Secret>,
    resume: Option<Secret>,
}

impl fmt::Debug for WebSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebSession")
            .field("joined", &self.joined())
            .field("version", &self.session.version())
            .finish_non_exhaustive()
    }
}

impl WebSession {
    /// Creates a driver. Keep it bound to one trusted server across reconnects.
    ///
    /// # Errors
    /// Returns an error for invalid room or admission token lengths.
    pub fn new(
        room: RoomId,
        client_id: ClientId,
        join_token: Option<Vec<u8>>,
    ) -> Result<Self, WebError> {
        if !(1..=512).contains(&room.0.len()) {
            return Err(WebError::InvalidRoom);
        }
        let join = join_token
            .map(|bytes| bytes.try_into().map_err(|_| WebError::InvalidToken))
            .transpose()?;
        Ok(Self {
            session: Session::for_transport(room, client_id, ProbeTransport::Stream),
            phase: Phase::Closed,
            join,
            resume: None,
        })
    }

    /// Returns the canonical path without any credentials or query string.
    #[must_use]
    pub fn path(&self) -> String {
        let mut path = String::from("/rooms/");
        for byte in self.session.room().0.as_bytes() {
            let _ = write!(path, "{byte:02x}");
        }
        path
    }

    /// Begins a new connection, preserving membership and the version floor.
    /// Send Hello and the private proof immediately. Never log the frames.
    ///
    /// # Errors
    /// Returns an error if either frame cannot be encoded.
    pub fn start(&mut self) -> Result<Vec<Vec<u8>>, WebError> {
        self.session.rejoin();
        let hello = self
            .session
            .hello_with_extensions(&[MEMBERSHIP, WEB_MEMBERSHIP, STREAM]);
        let flags = u8::from(self.resume.is_some()) | (u8::from(self.join.is_some()) << 1);
        let mut payload = vec![flags];
        for secret in self.resume.iter().chain(&self.join) {
            payload.extend_from_slice(secret);
        }
        let proof = self.session.envelope(ClientMessage::Extension(Extension {
            name: MEMBERSHIP.into(),
            payload,
        }));
        self.phase = Phase::Welcome;
        Ok(vec![encode(&hello)?, encode(&proof)?])
    }

    /// Drops expired membership on close code 4011. Call `start` on the new socket.
    pub fn forget_membership(&mut self) {
        self.phase = Phase::Closed;
        self.resume = None;
        self.session.rejoin();
    }

    /// True only after both handshake frames have been accepted.
    #[must_use]
    pub fn joined(&self) -> bool {
        matches!(self.phase, Phase::Joined)
    }

    /// True when current room state permits sending application messages.
    #[must_use]
    pub fn current(&self) -> bool {
        self.joined() && self.session.current()
    }

    /// Inspect the accepted snapshot, clock, and playback schedule.
    #[must_use]
    pub fn session(&self) -> &Session {
        &self.session
    }

    /// Accepts one complete binary message with its monotonic receive time.
    /// A failed handshake invalidates this connection. No partial Welcome is
    /// published or used to advance the version floor. Returns true only for
    /// handshake progress, accepted control state, or a matched live probe.
    /// Ignore false results when refreshing a connection watchdog.
    ///
    /// # Errors
    /// Returns an error on malformed, inconsistent or out-of-order join frames
    /// and on invalid session messages.
    pub fn receive(&mut self, bytes: &[u8], now_ns: u64) -> Result<bool, WebError> {
        if self.joined() {
            let Some(frame) = self.session.decode_control(bytes)? else {
                return Ok(false);
            };
            // A probe belongs to its outstanding request, independent of
            // intervening changes to room state.
            if !matches!(frame.body, ServerMessage::ProbeReply(_))
                && self.session.stale_revision(frame.rev)
            {
                return Ok(false);
            }
            let accepted = self.session.apply_envelope(frame, now_ns)?;
            self.session.activate_playback(now_ns);
            return Ok(accepted);
        }
        let phase = std::mem::replace(&mut self.phase, Phase::Closed);
        let frame = self
            .session
            .decode_control(bytes)?
            .ok_or(WebError::Handshake)?;
        match (phase, &frame.body) {
            (Phase::Welcome, ServerMessage::Welcome(welcome))
                if welcome.epoch == frame.epoch && !self.session.stale_revision(frame.rev) =>
            {
                self.phase = Phase::Credential(Box::new(frame));
            }
            (Phase::Credential(welcome), ServerMessage::Extension(extension))
                if extension.name == WEB_MEMBERSHIP
                    && (frame.epoch, frame.rev) == (welcome.epoch, welcome.rev) =>
            {
                let secret: Secret = extension
                    .payload
                    .as_slice()
                    .try_into()
                    .map_err(|_| WebError::Handshake)?;
                if !self.session.apply_envelope(*welcome, now_ns)? {
                    return Err(WebError::Handshake);
                }
                self.resume = Some(secret);
                self.phase = Phase::Joined;
            }
            _ => return Err(WebError::Handshake),
        }
        Ok(true)
    }

    /// Advances the playhead and emits any snapshot request and due clock probe.
    /// Poll regularly and transmit immediately using the same clock as `receive`.
    ///
    /// # Errors
    /// Returns an error if a frame cannot be encoded.
    pub fn poll(&mut self, now_ns: u64) -> Result<Vec<Vec<u8>>, WebError> {
        let mut frames = Vec::new();
        if self.joined() {
            self.session.activate_playback(now_ns);
            if let Some(request) = self.session.take_resync_request() {
                frames.push(encode(&request)?);
            }
            if let Some(probe) = self.session.poll_probe(now_ns) {
                frames.push(encode(&probe)?);
            }
        }
        Ok(frames)
    }

    /// Frames a suggestion, readiness report or host intent at the accepted version.
    ///
    /// # Errors
    /// Returns an error for stale state, guest intents, reserved message types,
    /// or an invalid envelope.
    pub fn send(&self, message: ClientMessage) -> Result<Vec<u8>, WebError> {
        if !self.current() {
            return Err(WebError::NotCurrent);
        }
        match &message {
            ClientMessage::Intent(_) => {
                let host = self.session.snapshot().and_then(|snapshot| snapshot.host);
                if host != Some(self.session.client_id()) {
                    return Err(WebError::NotHost);
                }
            }
            ClientMessage::Suggest(_) | ClientMessage::SetReady(_) => {}
            _ => return Err(WebError::ReservedMessage),
        }
        Ok(encode(&self.session.envelope(message))?)
    }
}
