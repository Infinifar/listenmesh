//! Shared Kotlin and Swift room driver over the binary WebSocket binding.

mod invite;
pub use invite::{room_from_invite, room_invite_link};
mod player;

use std::fmt;
use std::sync::{Mutex, MutexGuard};

use lmp_client::web::{WebError, WebSession};
use lmp_core::clock::MonotonicClock;
use lmp_core::message::{
    ClientId, ClientMessage, Content, Intent, PlayAction, RoomId, Snapshot, Suggest,
};
use lmp_core::time::{PosMs, Rate};

use player::Renderer;
pub use player::{PlaybackTarget, PlayerAdapter, PlayerSample};

const SECOND: u64 = 1_000_000_000;
const SILENCE_NS: u64 = 5 * SECOND;
const LEAD_NS: u64 = 450_000_000;

/// WebSocket operations supplied by the app. Post callbacks onto the client's
/// serial executor. Never block, throw or call the client from these methods.
#[uniffi::export(callback_interface)]
pub trait RoomTransport: Send + Sync {
    /// Open a trusted WSS endpoint with the supplied path, allowed Origin and lmp.v0.
    fn connect(&self, connection: u64, path: String);
    /// Queue exactly one binary message. False abandons this connection.
    fn send(&self, connection: u64, frame: Vec<u8>) -> bool;
    /// Close with 1000 on leave. Otherwise abort without relinquishing membership.
    fn close(&self, connection: u64, leave: bool);
}

/// Observable connection lifecycle. Joined precedes clock convergence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum RoomStatus {
    /// Call start once to begin.
    Idle,
    /// Opening a socket.
    Connecting,
    /// Awaiting Welcome and the membership proof.
    Joining,
    /// The membership handshake has completed.
    Joined,
    /// Waiting to reconnect. Keep ticking.
    Reconnecting,
    /// Left, rejected or superseded. Create a new client to join again.
    Closed,
}

/// A routing rejection requires a trusted application decision before reconnecting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum RoomRouteIssue {
    /// This node does not own the room (WSS 4014).
    WrongNode,
    /// The owner could not open the room's stored state (WSS 4015).
    RoomUnavailable,
}

/// Rejected client operations. No diagnostic contains credentials or raw frames.
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum RoomError {
    /// Calls must be serialized, including all socket notifications.
    #[error("concurrent or reentrant room call")]
    Busy,
    /// An input or wire message failed validation.
    #[error("{reason}")]
    Invalid {
        /// Safe explanation of the rejection.
        reason: String,
    },
    /// An operation needs a joined room, current state or clock.
    #[error("room is not ready for this operation")]
    NotReady,
    /// Only the active host can change playback.
    #[error("playback commands require the host role")]
    NotHost,
    /// The frame was not queued. The driver will reconnect without replaying commands.
    #[error("socket send failed")]
    SendFailed,
}

impl From<WebError> for RoomError {
    fn from(error: WebError) -> Self {
        match error {
            WebError::NotCurrent => Self::NotReady,
            WebError::NotHost => Self::NotHost,
            _ => Self::Invalid {
                reason: error.to_string(),
            },
        }
    }
}

/// One room membership. Drive from one serial executor and call leave before disposal.
#[derive(uniffi::Object)]
pub struct RoomClient {
    clock: MonotonicClock,
    driver: Mutex<Driver>,
}

impl fmt::Debug for RoomClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RoomClient").finish_non_exhaustive()
    }
}

struct Driver {
    web: WebSession,
    id: ClientId,
    link: Box<dyn RoomTransport>,
    player: Renderer,
    status: RoomStatus,
    route_issue: Option<RoomRouteIssue>,
    connection: u64,
    last_rx: u64,
    retry_at: u64,
    retries: u32,
    suggestion: u32,
}

impl Driver {
    fn connect(&mut self, now: u64) {
        self.connection = self.connection.wrapping_add(1);
        self.last_rx = now;
        self.status = RoomStatus::Connecting;
        self.link.connect(self.connection, self.web.path());
    }

    fn live(&self) -> bool {
        matches!(
            self.status,
            RoomStatus::Connecting | RoomStatus::Joining | RoomStatus::Joined
        )
    }

    fn stop(&mut self) {
        self.status = RoomStatus::Closed;
        self.route_issue = None;
        self.web.forget_membership();
        self.player.stop();
    }

    fn retry(&mut self, now: u64, restart: bool) {
        self.player.preserve(self.web.session(), now);
        self.status = RoomStatus::Reconnecting;
        // Stagger clients by their random identity, even if an entire node restarts.
        let jitter = u64::from(self.id.0[0]) * 1_000_000;
        let delay = 250_000_000u64 << self.retries.min(5);
        let minimum = self
            .web
            .session()
            .restart_not_before_ns()
            .unwrap_or_else(|| {
                if restart {
                    now.saturating_add(SECOND)
                } else {
                    0
                }
            });
        self.retries = self.retries.saturating_add(1);
        self.retry_at = now
            .saturating_add(delay)
            .max(minimum)
            .saturating_add(jitter);
    }

    fn send(&mut self, frame: Vec<u8>, now: u64) -> Result<(), RoomError> {
        if !self.link.send(self.connection, frame) {
            self.link.close(self.connection, false);
            self.retry(now, false);
            return Err(RoomError::SendFailed);
        }
        Ok(())
    }

    fn message(&mut self, message: ClientMessage, now: u64) -> Result<(), RoomError> {
        if self.status != RoomStatus::Joined {
            return Err(RoomError::NotReady);
        }
        self.send(self.web.send(message)?, now)
    }

    fn intent(&mut self, action: PlayAction, now: u64) -> Result<(), RoomError> {
        if !self.web.current()
            || self
                .web
                .session()
                .snapshot()
                .is_none_or(|s| s.queue.is_empty())
        {
            return Err(RoomError::NotReady);
        }
        let at = self
            .web
            .session()
            .room_time(now.saturating_add(LEAD_NS))
            .ok_or(RoomError::NotReady)?;
        self.message(
            ClientMessage::Intent(Intent {
                action,
                at_host_time: Some(at),
            }),
            now,
        )
    }

    fn tick(&mut self, now: u64) -> Result<(), RoomError> {
        if self.status == RoomStatus::Reconnecting
            && self.route_issue.is_none()
            && now >= self.retry_at
        {
            self.connect(now);
        }
        if self.live() && now.saturating_sub(self.last_rx) >= SILENCE_NS {
            self.link.close(self.connection, false);
            self.retry(now, false);
            return Ok(());
        }
        if self.status != RoomStatus::Joined {
            self.player.offline_tick(now);
            return Ok(());
        }
        for frame in self.web.poll(now)? {
            self.send(frame, now)?;
        }
        if !self.web.current() {
            if self.web.session().playback_schedule().is_none() {
                self.player.stop();
            }
            return Ok(());
        }
        let host = self
            .web
            .session()
            .snapshot()
            .is_some_and(|s| s.host == Some(self.id));
        let (ready, advance) = self.player.update(self.web.session(), now, host);
        if let Some(value) = ready {
            self.message(ClientMessage::SetReady(value), now)?;
        }
        if advance {
            self.message(
                ClientMessage::Intent(Intent {
                    action: PlayAction::SkipNext,
                    at_host_time: None,
                }),
                now,
            )?;
        }
        Ok(())
    }
}

impl RoomClient {
    // Foreign callbacks can synchronously reenter. Fail fast instead of waiting
    // for a lock held by the enclosing callback.
    fn driver(&self) -> Result<MutexGuard<'_, Driver>, RoomError> {
        self.driver.try_lock().map_err(|_| RoomError::Busy)
    }

    fn intent(&self, action: PlayAction) -> Result<(), RoomError> {
        self.driver()?.intent(action, self.clock.now_ns())
    }
}

#[uniffi::export]
impl RoomClient {
    /// Bind an app-owned WebSocket and player to one room and stable 16-byte random ID.
    /// # Errors
    /// Rejects invalid room names and admission tokens.
    #[uniffi::constructor]
    pub fn new(
        room: String,
        client_id: ClientId,
        join_token: Option<Vec<u8>>,
        transport: Box<dyn RoomTransport>,
        player: Box<dyn PlayerAdapter>,
    ) -> Result<Self, RoomError> {
        let web = WebSession::new(RoomId(room), client_id, join_token)?;
        Ok(Self {
            clock: MonotonicClock::new(),
            driver: Mutex::new(Driver {
                web,
                id: client_id,
                link: transport,
                player: Renderer::new(player),
                status: RoomStatus::Idle,
                route_issue: None,
                connection: 0,
                last_rx: 0,
                retry_at: 0,
                retries: 0,
                suggestion: 0,
            }),
        })
    }

    /// Request the first socket. The transport posts opened or disconnected later.
    /// # Errors
    /// Fails for an already started client or concurrent call.
    pub fn start(&self) -> Result<(), RoomError> {
        let mut d = self.driver()?;
        if d.status != RoomStatus::Idle {
            return Err(RoomError::NotReady);
        }
        d.connect(self.clock.now_ns());
        Ok(())
    }

    /// The socket negotiated lmp.v0. Late callbacks from old sockets are ignored.
    /// # Errors
    /// Fails on reentry or if the handshake cannot be sent.
    pub fn opened(&self, connection: u64) -> Result<(), RoomError> {
        let mut d = self.driver()?;
        if d.connection != connection || d.status != RoomStatus::Connecting {
            return Ok(());
        }
        let now = self.clock.now_ns();
        d.last_rx = now;
        d.status = RoomStatus::Joining;
        for frame in d.web.start()? {
            d.send(frame, now)?;
        }
        Ok(())
    }

    /// Deliver one binary message immediately, preserving arrival order.
    /// # Errors
    /// Fails on reentry or invalid data. An invalid handshake closes the client.
    pub fn receive(&self, connection: u64, frame: Vec<u8>) -> Result<(), RoomError> {
        let now = self.clock.now_ns();
        let mut d = self.driver()?;
        if d.connection != connection
            || !matches!(d.status, RoomStatus::Joining | RoomStatus::Joined)
        {
            return Ok(());
        }
        match d.web.receive(&frame, now) {
            Ok(false) => return Ok(()),
            Ok(true) => {}
            Err(error) => {
                if d.status == RoomStatus::Joining {
                    d.link.close(connection, false);
                    d.stop();
                }
                return Err(error.into());
            }
        }
        if d.web.joined() {
            if d.status == RoomStatus::Joining {
                d.status = RoomStatus::Joined;
                d.retries = 0;
            }
            d.last_rx = now;
            if d.web.session().restart_not_before_ns().is_some() {
                d.link.close(connection, false);
                d.retry(now, true);
            }
        }
        Ok(())
    }

    /// Report a closed or failed socket, using 1006 for transport loss.
    /// # Errors
    /// Fails on concurrent calls.
    pub fn disconnected(&self, connection: u64, code: u16) -> Result<(), RoomError> {
        let mut d = self.driver()?;
        if d.connection == connection && d.live() {
            match code {
                1000 | 1002 | 4010 => d.stop(),
                _ => {
                    d.retry(self.clock.now_ns(), code == 1012);
                    match code {
                        4011 => d.web.forget_membership(),
                        4014 => d.route_issue = Some(RoomRouteIssue::WrongNode),
                        4015 => d.route_issue = Some(RoomRouteIssue::RoomUnavailable),
                        _ => {}
                    }
                }
            }
        }
        Ok(())
    }

    /// Pump probes, recovery, media transitions and drift at a regular cadence (e.g. 50 ms).
    /// # Errors
    /// Fails on reentry, invalid outgoing data or transport rejection.
    pub fn tick(&self) -> Result<(), RoomError> {
        self.driver()?.tick(self.clock.now_ns())
    }

    /// Routing failure holding the client in Reconnecting. Keep ticking for offline playback.
    /// # Errors
    /// Fails on concurrent calls.
    pub fn route_issue(&self) -> Result<Option<RoomRouteIssue>, RoomError> {
        Ok(self.driver()?.route_issue)
    }

    /// Resume backoff after the app has selected a trusted route for the same room.
    /// No socket is opened until a subsequent tick. Never follow a peer-supplied URL.
    /// # Errors
    /// Fails without a pending routing failure or on concurrent calls.
    pub fn retry_route(&self) -> Result<(), RoomError> {
        self.driver()?
            .route_issue
            .take()
            .ok_or(RoomError::NotReady)?;
        Ok(())
    }

    /// Inspect connection progress.
    /// # Errors
    /// Fails on concurrent calls.
    pub fn status(&self) -> Result<RoomStatus, RoomError> {
        Ok(self.driver()?.status)
    }

    /// True when the local member can schedule host actions.
    /// # Errors
    /// Fails on concurrent calls.
    pub fn can_control(&self) -> Result<bool, RoomError> {
        let d = self.driver()?;
        Ok(d.status == RoomStatus::Joined
            && d.web.current()
            && d.web.session().room_time(self.clock.now_ns()).is_some()
            && d.web
                .session()
                .snapshot()
                .is_some_and(|s| s.host == Some(d.id) && !s.queue.is_empty()))
    }

    /// Read accepted state after the full admission handshake.
    /// # Errors
    /// Fails on concurrent calls.
    pub fn snapshot(&self) -> Result<Option<Snapshot>, RoomError> {
        let d = self.driver()?;
        Ok(d.web
            .session()
            .snapshot()
            .filter(|_| d.status == RoomStatus::Joined)
            .cloned())
    }

    /// Suggest a locally resolvable track without sending its URL or account data.
    /// # Errors
    /// Fails if the session is not current or cannot send.
    pub fn suggest(&self, content: Content) -> Result<(), RoomError> {
        let mut d = self.driver()?;
        d.suggestion = d.suggestion.wrapping_add(1);
        let client_seq = d.suggestion;
        d.message(
            ClientMessage::Suggest(Suggest {
                track: content,
                client_seq,
            }),
            self.clock.now_ns(),
        )
    }

    /// Start playback at a shared future room time.
    /// # Errors
    /// Requires a synchronized host and working transport.
    pub fn play(&self) -> Result<(), RoomError> {
        self.intent(PlayAction::Play)
    }

    /// Schedule a pause.
    /// # Errors
    /// Requires a synchronized host and working transport.
    pub fn pause(&self) -> Result<(), RoomError> {
        self.intent(PlayAction::Pause)
    }

    /// Ask all players to seek and report readiness at the target.
    /// # Errors
    /// Requires a synchronized host and working transport.
    pub fn seek(&self, position_ms: u64) -> Result<(), RoomError> {
        self.intent(PlayAction::Seek {
            pos_ms: PosMs(position_ms),
        })
    }

    /// Schedule advancement of the current queue entry.
    /// # Errors
    /// Requires a synchronized host and working transport.
    pub fn skip_next(&self) -> Result<(), RoomError> {
        self.intent(PlayAction::SkipNext)
    }

    /// Set the nominal rate in millionths (1,000,000 is normal speed).
    /// # Errors
    /// Requires a valid rate, synchronized host and working transport.
    pub fn set_rate(&self, rate: u32) -> Result<(), RoomError> {
        let rate = Rate(rate);
        if rate.is_stopped() || !rate.is_valid_playback() {
            return Err(RoomError::Invalid {
                reason: "rate must be between 250000 and 4000000".into(),
            });
        }
        self.intent(PlayAction::SetRate { rate })
    }

    /// End this membership, cancel retries and release playback. Safe to repeat.
    /// # Errors
    /// Fails on concurrent calls.
    pub fn leave(&self) -> Result<(), RoomError> {
        let mut d = self.driver()?;
        if d.live() {
            d.link.close(d.connection, true);
        }
        d.stop();
        Ok(())
    }
}

#[cfg(test)]
mod tests;
