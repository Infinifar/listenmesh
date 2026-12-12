//! A running room session over the QUIC binding (protocol §2.2).

use std::future::{pending, poll_fn};
use std::net::SocketAddr;
use std::task::Poll;
use std::time::Duration;

use lmp_core::clock::MonotonicClock;
use lmp_core::codec::{CodecError, decode, encode};
use lmp_core::message::{
    ClientEnvelope, ClientId, ClientMessage, Envelope, Extension, HOST_RECLAIM_EXTENSION,
    PlaybackState, RoomId, ServerMessage, SetReady, Snapshot,
};
use lmp_core::time::{Epoch, PosMs, Rev};
use lmp_quic::{
    ADMISSION_RATE_LIMITED_CLOSE_CODE, CONTROL_RATE_LIMITED_CLOSE_CODE, DEFAULT_RESTART_RETRY_MS,
    FrameError, FrameReader, MEMBERSHIP_EXTENSION, MembershipProof, MembershipSecret,
    RESTART_CLOSE_CODE, RESUME_EXPIRED_CLOSE_CODE, ROOM_ROUTE_EXTENSION,
    ROOM_UNAVAILABLE_CLOSE_CODE, SUPERSEDED_CLOSE_CODE, WRONG_NODE_CLOSE_CODE,
    encode_probe_datagram, encode_room_route, has_lmp_alpn, read_frame, write_frame,
};
use quinn::{Connection, Endpoint, SendStream, VarInt};
use tokio::sync::mpsc::{self, Receiver, Sender, error::TrySendError};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use crate::session::{
    DriftCanary, DriftMeasurement, GroupSeek, Session, SessionDiagnostics, SessionError,
    head_identity,
};
use crate::timeline::PlaybackSchedule;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const CONTROL_QUEUE_CAPACITY: usize = 8;
const SERVER_SILENCE_NS: u64 = 5_000_000_000;

/// Why the QUIC client could not join or drive the room session.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum QuicClientError {
    /// QUIC or the application join handshake exceeded its deadline.
    #[error("timed out waiting for the room Welcome")]
    HandshakeTimeout,
    /// The endpoint could not start a connection.
    #[error("could not start QUIC connection: {0}")]
    Connect(#[from] quinn::ConnectError),
    /// The connection was closed or could not be established.
    #[error("QUIC connection failed: {0}")]
    Connection(#[from] quinn::ConnectionError),
    /// The room stopped responding before the transport closed.
    #[error("the room did not respond for five seconds")]
    ConnectionSilent,
    /// The room is draining for a planned restart.
    #[error("the room server is restarting")]
    ServerRestarting,
    /// The peer did not negotiate the LMP application protocol.
    #[error("the peer did not negotiate LMP over QUIC")]
    ApplicationProtocolUnavailable,
    /// The peer has not enabled QUIC datagrams.
    #[error("the peer did not negotiate QUIC datagrams")]
    DatagramsUnavailable,
    /// The TLS connection did not supply a membership secret.
    #[error("could not derive the TLS membership secret")]
    MembershipSecretUnavailable,
    /// The peer requested fresh admission because the previous membership ended.
    #[error("the previous room membership has expired")]
    ResumeExpired,
    /// The server temporarily refused room admission due to a rate limit.
    #[error("room admission rate limited")]
    AdmissionRateLimited,
    /// The topology assigns this room to a different server.
    #[error("this node does not own the requested room")]
    WrongNode,
    /// The node could not open this room's state.
    #[error("the node could not open the requested room")]
    RoomUnavailable,
    /// The server closed this connection after its member exceeded the control budget.
    #[error("room control rate limited")]
    ControlRateLimited,
    /// A probe could not be queued as a datagram.
    #[error("could not send clock probe: {0}")]
    Datagram(#[from] quinn::SendDatagramError),
    /// A control frame could not be read or written.
    #[error("control frame failed: {0}")]
    Frame(#[from] FrameError),
    /// The control stream ended.
    #[error("the control stream is closed")]
    ControlClosed,
    /// An outgoing envelope could not be encoded.
    #[error("could not encode client message: {0}")]
    Codec(#[from] CodecError),
    /// The peer did not provide a valid Welcome.
    #[error("room join was rejected: {0}")]
    Session(#[from] SessionError),
    /// The initial reliable frame did not establish a room session.
    #[error("the first control frame was not a valid Welcome")]
    ExpectedWelcome,
    /// A furnished session must be ready to accept a Welcome.
    #[error("prepare the joined room session for rejoin before connecting")]
    SessionStillJoined,
    /// The peer used the reliable stream for a clock probe reply.
    #[error("received a clock probe reply on the control stream")]
    ProbeOnControlStream,
    /// The caller tried to send a message reserved for the transport itself.
    #[error("this control message is sent by the session driver")]
    ReservedControlMessage,
}

/// A joined room session using a verified QUIC connection.
///
/// Keep calling [`drive`](Self::drive) to receive control updates and keep the
/// clock estimate current. The client sends control messages on the stream
/// and exchanges clock probes separately as QUIC datagrams.
#[derive(Debug)]
pub struct QuicSession {
    connection: Connection,
    session: Session,
    clock: MonotonicClock,
    membership_secret: MembershipSecret,
    join_token: Option<MembershipSecret>,
    held_playback: Option<(u64, PlaybackSchedule)>,
    restart_jitter_ns: u64,
    restart_fallback_ns: Option<u64>,
    last_server_activity_ns: u64,
    inbound: FrameReader,
    outbound: Sender<Vec<u8>>,
    pending_resync: Option<Vec<u8>>,
    writer: Option<JoinHandle<Result<(), FrameError>>>,
}

impl QuicSession {
    /// Connects using the endpoint's TLS configuration and waits for Welcome.
    ///
    /// `server_name` is the DNS name to verify against the server certificate.
    /// The snapshot must identify the requested room and include this client.
    /// # Errors
    /// Returns an error if TLS, stream or datagram negotiation fails, if joining
    /// takes too long, or if an accepted Welcome cannot be obtained.
    pub async fn connect(
        endpoint: &Endpoint,
        remote: SocketAddr,
        server_name: &str,
        room: RoomId,
        client_id: ClientId,
    ) -> Result<Self, QuicClientError> {
        Self::connect_session(endpoint, remote, server_name, Session::new(room, client_id)).await
    }

    /// Connects using the options of a session that is waiting for Welcome.
    ///
    /// # Errors
    /// Returns an error if the session is already joined, joining takes too long,
    /// or a Welcome cannot be accepted.
    pub async fn connect_session(
        endpoint: &Endpoint,
        remote: SocketAddr,
        server_name: &str,
        session: Session,
    ) -> Result<Self, QuicClientError> {
        Self::connect_session_with_token(endpoint, remote, server_name, session, None).await
    }

    /// Connects with an optional room admission token.
    ///
    /// # Errors
    /// Returns an error if the server rejects admission or the handshake fails.
    pub async fn connect_session_with_token(
        endpoint: &Endpoint,
        remote: SocketAddr,
        server_name: &str,
        session: Session,
        join_token: Option<MembershipSecret>,
    ) -> Result<Self, QuicClientError> {
        if session.snapshot().is_some() {
            return Err(QuicClientError::SessionStillJoined);
        }
        timeout(
            HANDSHAKE_TIMEOUT,
            Self::join(
                endpoint,
                remote,
                server_name,
                session,
                MonotonicClock::new(),
                MembershipProof {
                    resume: None,
                    join: join_token,
                },
            ),
        )
        .await
        .map_err(|_| QuicClientError::HandshakeTimeout)?
    }

    async fn join(
        endpoint: &Endpoint,
        remote: SocketAddr,
        server_name: &str,
        mut session: Session,
        clock: MonotonicClock,
        proof: MembershipProof,
    ) -> Result<Self, QuicClientError> {
        let connection = endpoint.connect(remote, server_name)?.await?;
        if !has_lmp_alpn(&connection) {
            return Err(QuicClientError::ApplicationProtocolUnavailable);
        }
        if connection.max_datagram_size().is_none() {
            return Err(QuicClientError::DatagramsUnavailable);
        }
        let (mut send, mut recv) = connection.open_bi().await?;
        let membership_secret = proof
            .resume
            .or_else(|| MembershipSecret::from_connection(&connection, session.client_id()))
            .ok_or(QuicClientError::MembershipSecretUnavailable)?;
        let route = encode_room_route(session.room());
        let mut hello = session.hello();
        if let ClientMessage::Hello(body) = &mut hello.body {
            body.caps.extensions.push(MEMBERSHIP_EXTENSION.into());
            if route.is_some() {
                body.caps.extensions.push(ROOM_ROUTE_EXTENSION.into());
            }
        }
        write_frame(&mut send, &encode(&hello)?).await?;
        let membership = Envelope::new(
            hello.epoch,
            hello.rev,
            ClientMessage::Extension(proof.into_extension()),
        );
        let welcome = async {
            write_frame(&mut send, &encode(&membership)?).await?;
            if let Some(route) = route {
                let frame = Envelope::new(hello.epoch, hello.rev, ClientMessage::Extension(route));
                write_frame(&mut send, &encode(&frame)?).await?;
            }
            read_frame(&mut recv)
                .await?
                .ok_or(QuicClientError::ControlClosed)
        }
        .await
        .map_err(|error| {
            if proof.resume.is_some() && closed_with(&connection, RESUME_EXPIRED_CLOSE_CODE) {
                QuicClientError::ResumeExpired
            } else if closed_with(&connection, ADMISSION_RATE_LIMITED_CLOSE_CODE) {
                QuicClientError::AdmissionRateLimited
            } else if closed_with(&connection, WRONG_NODE_CLOSE_CODE) {
                QuicClientError::WrongNode
            } else if closed_with(&connection, ROOM_UNAVAILABLE_CLOSE_CODE) {
                QuicClientError::RoomUnavailable
            } else {
                error
            }
        })?;
        let received_at = clock.now_ns();
        session.receive(&welcome, received_at)?;
        if session.snapshot().is_none() {
            return Err(QuicClientError::ExpectedWelcome);
        }

        let (outbound, output) = mpsc::channel(CONTROL_QUEUE_CAPACITY);
        let writer = tokio::spawn(write_control(send, output));
        Ok(Self {
            connection,
            session,
            clock,
            membership_secret,
            join_token: proof.join,
            held_playback: None,
            restart_jitter_ns: u64::from(1 + getrandom::u32().unwrap_or_default() % 250)
                * 1_000_000,
            restart_fallback_ns: None,
            last_server_activity_ns: received_at,
            inbound: FrameReader::new(recv),
            outbound,
            pending_resync: None,
            writer: Some(writer),
        })
    }

    /// Replaces the transport using the current membership credential and revision floor.
    ///
    /// Retains the local monotonic clock and keeps playing the current track
    /// while fresh probes establish the replacement connection's room clock.
    ///
    /// # Errors
    /// Returns an error and keeps the previous session if rejoining fails.
    pub async fn reconnect(
        &mut self,
        endpoint: &Endpoint,
        remote: SocketAddr,
        server_name: &str,
    ) -> Result<(), QuicClientError> {
        loop {
            self.prepare_reconnect().await;
            let delay = self.restart_delay();
            if delay.is_zero() {
                break;
            }
            sleep(delay).await;
        }
        let join = |resume| {
            Self::join(
                endpoint,
                remote,
                server_name,
                self.session.for_rejoin(),
                self.clock.clone(),
                MembershipProof {
                    resume,
                    join: self.join_token,
                },
            )
        };
        let mut next = timeout(HANDSHAKE_TIMEOUT, async {
            match join(Some(self.membership_secret)).await {
                Err(QuicClientError::ResumeExpired) => join(None).await,
                result => result,
            }
        })
        .await
        .map_err(|_| QuicClientError::HandshakeTimeout)??;
        let head = self
            .snapshot()
            .and_then(|state| head_identity(&state.queue));
        if let Some((entry_id, ..)) = head
            && let Some(snapshot) = next.snapshot()
            && head == head_identity(&snapshot.queue)
            && let Some(schedule) = self.playback_schedule()
        {
            let held = schedule.retain_announced(snapshot.timeline, self.clock.now_ns());
            next.held_playback = Some((entry_id, held));
        }
        *self = next;
        Ok(())
    }

    /// Applies final control frames from the previous connection before retrying.
    /// Call this before updating a renderer that remains active while offline.
    pub async fn prepare_reconnect(&mut self) {
        if self.session.restart_not_before_ns().is_some() {
            return;
        }
        for _ in 0..CONTROL_QUEUE_CAPACITY {
            let ready = poll_fn(|cx| Poll::Ready(self.inbound.poll_read(cx))).await;
            let Poll::Ready(Ok(Some(frame))) = ready else {
                break;
            };
            let _ = Self::apply_control(&mut self.session, &self.clock, &frame);
        }
        if self.session.restart_not_before_ns().is_some()
            || self.restart_fallback_ns.is_some()
            || !closed_with(&self.connection, RESTART_CLOSE_CODE)
        {
            return;
        }
        // Drain control bytes buffered before the restart close.
        let _ = timeout(Duration::from_millis(100), async {
            while let Ok(Some(frame)) = self.inbound.read().await {
                let _ = Self::apply_control(&mut self.session, &self.clock, &frame);
                if self.session.restart_not_before_ns().is_some() {
                    break;
                }
            }
        })
        .await;
        if self.session.restart_not_before_ns().is_none() {
            self.restart_fallback_ns = Some(
                self.clock
                    .now_ns()
                    .saturating_add(u64::from(DEFAULT_RESTART_RETRY_MS) * 1_000_000),
            );
        }
    }

    fn restart_not_before_ns(&self) -> Option<u64> {
        self.session
            .restart_not_before_ns()
            .max(self.restart_fallback_ns)
    }

    /// Remaining time before a reconnect may start, including restart jitter.
    #[must_use]
    pub fn restart_delay(&self) -> Duration {
        self.restart_not_before_ns()
            .map_or(Duration::ZERO, |deadline| {
                Duration::from_nanos(
                    deadline
                        .saturating_add(self.restart_jitter_ns)
                        .saturating_sub(self.clock.now_ns()),
                )
            })
    }

    /// Reports an intentional replacement by a newer authenticated connection.
    #[must_use]
    pub fn was_superseded(&self) -> bool {
        closed_with(&self.connection, SUPERSEDED_CLOSE_CODE)
    }

    /// Returns the last accepted room state.
    #[must_use]
    pub fn snapshot(&self) -> Option<&Snapshot> {
        self.session.snapshot()
    }

    /// Returns clock and playback safeguards triggered on this connection.
    #[must_use]
    pub fn diagnostics(&self) -> SessionDiagnostics {
        self.session.diagnostics()
    }

    /// Returns the epoch and revision of the last applied room state.
    #[must_use]
    pub fn version(&self) -> Option<(Epoch, Rev)> {
        self.session.version()
    }

    /// Clones the local monotonic clock used by this session's schedules.
    #[must_use]
    pub fn clock(&self) -> MonotonicClock {
        self.clock.clone()
    }

    /// Captures the known playback schedule for device presentation times.
    #[must_use]
    pub fn playback_schedule(&self) -> Option<PlaybackSchedule> {
        let schedule = self.session.playback_schedule();
        match (schedule, self.held_schedule()) {
            (Some(schedule), Some(held)) => Some(schedule.with_fallback(held, self.clock.now_ns())),
            (schedule, held) => schedule.or(held),
        }
    }

    fn held_schedule(&self) -> Option<PlaybackSchedule> {
        let (entry_id, schedule) = self.held_playback?;
        let head = self.session.playable_snapshot()?.queue.first()?;
        (head.entry_id == entry_id).then_some(schedule)
    }

    fn release_held_schedule(&mut self) {
        let Some((entry_id, held)) = self.held_playback else {
            return;
        };
        let now = self.clock.now_ns();
        if let Some(snapshot) = self.session.playable_snapshot()
            && snapshot
                .queue
                .first()
                .is_some_and(|entry| entry.entry_id == entry_id)
            && self
                .session
                .playback_schedule()
                .and_then(|schedule| schedule.at(now))
                .is_none()
        {
            self.held_playback = Some((entry_id, held.retain_announced(snapshot.timeline, now)));
        } else {
            self.held_playback = None;
        }
    }

    /// Takes the latest drift canary for the local media pipeline.
    pub fn take_drift_canary(&mut self) -> Option<DriftCanary> {
        self.session.take_drift_canary()
    }

    /// Queues a reply if the measurement still applies to the requested timeline.
    ///
    /// # Errors
    /// Returns an error if the reply cannot be encoded or the writer is closed.
    pub async fn reply_to_drift_canary(
        &mut self,
        request: DriftCanary,
        measurement: DriftMeasurement,
    ) -> Result<bool, QuicClientError> {
        let Some(reply) =
            self.session
                .drift_canary_reply(request, measurement, self.clock.now_ns())
        else {
            return Ok(false);
        };
        self.send_envelope(reply).await?;
        Ok(true)
    }

    /// Returns the active playhead once the room clock and track are known.
    pub fn position(&mut self) -> Option<PosMs> {
        let now = self.clock.now_ns();
        self.session
            .position(now)
            .or_else(|| self.held_schedule()?.at(now).map(|point| point.position))
    }

    /// Returns the playback state at the local playhead, including suspension.
    pub fn playback_state(&mut self) -> Option<PlaybackState> {
        let now = self.clock.now_ns();
        self.session
            .playback_state(now)
            .or_else(|| self.held_schedule()?.at(now).map(|point| point.state))
    }

    /// Returns the active group seek if the media pipeline can start buffering it.
    pub fn active_group_seek(&mut self) -> Option<GroupSeek> {
        self.session.active_group_seek(self.clock.now_ns())
    }

    /// Queues readiness for the group seek that the media pipeline observed.
    ///
    /// Returns false if the seek no longer accepts readiness or needs resync.
    /// # Errors
    /// Returns an error if the report cannot be encoded or the writer is closed.
    pub async fn report_group_seek_readiness(
        &mut self,
        seek: GroupSeek,
        readiness: SetReady,
    ) -> Result<bool, QuicClientError> {
        let Some(report) = self
            .session
            .group_seek_readiness(seek, readiness, self.clock.now_ns())
        else {
            return Ok(false);
        };
        self.send_envelope(report).await?;
        Ok(true)
    }

    /// Asks the server to restore authority after an authenticated reconnect.
    /// The resulting room snapshot indicates whether the request was granted.
    /// # Errors
    /// Returns an error if the request cannot be encoded or the writer is closed.
    pub async fn request_host_reclaim(&mut self) -> Result<(), QuicClientError> {
        self.send(ClientMessage::Extension(Extension {
            name: HOST_RECLAIM_EXTENSION.into(),
            payload: Vec::new(),
        }))
        .await
    }

    /// Queues one reliable control message for transmission.
    ///
    /// The version comes from the last applied room state. A successful return
    /// means the writer accepted the frame, rather than delivery to the peer.
    /// Cancelling while waiting to queue the frame leaves that frame unsent.
    /// # Errors
    /// Rejects Hello and Probe, a frame that the codec cannot encode, or a
    /// closed writer.
    pub async fn send(&mut self, body: ClientMessage) -> Result<(), QuicClientError> {
        if matches!(&body, ClientMessage::Hello(_) | ClientMessage::Probe(_))
            || matches!(&body, ClientMessage::Extension(extension) if extension.name == ROOM_ROUTE_EXTENSION)
        {
            return Err(QuicClientError::ReservedControlMessage);
        }
        let (epoch, rev) = self
            .session
            .version()
            .ok_or(QuicClientError::ExpectedWelcome)?;
        self.send_envelope(Envelope::new(epoch, rev, body)).await
    }

    async fn send_envelope(&mut self, envelope: ClientEnvelope) -> Result<(), QuicClientError> {
        let bytes = encode(&envelope)?;
        if self.pending_resync.is_some() {
            let permit = self
                .outbound
                .reserve()
                .await
                .map_err(|_| QuicClientError::ControlClosed)?;
            if let Some(request) = self.pending_resync.take() {
                permit.send(request);
            }
        }
        self.outbound
            .send(bytes)
            .await
            .map_err(|_| QuicClientError::ControlClosed)
    }

    /// Drives one stream update, datagram or scheduled playback/probe deadline.
    ///
    /// The reader retains partially consumed frames between calls, so this
    /// future can be cancelled while waiting.
    /// A missing, corrupt or invalid control envelope requests resync when
    /// the framing still permits reading subsequent envelopes.
    /// # Errors
    /// Returns an error if the connection or control stream fails, if the peer
    /// sends a probe reply on the control stream, if a probe cannot be sent,
    /// or if the room announces a restart.
    pub async fn drive(&mut self) -> Result<(), QuicClientError> {
        let result = self.drive_once().await;
        if result.is_err() && self.restart_not_before_ns().is_none() {
            self.prepare_reconnect().await;
            if self.restart_not_before_ns().is_some() {
                return Err(QuicClientError::ServerRestarting);
            }
        }
        if result.is_err() && closed_with(&self.connection, CONTROL_RATE_LIMITED_CLOSE_CODE) {
            return Err(QuicClientError::ControlRateLimited);
        }
        result
    }

    async fn drive_once(&mut self) -> Result<(), QuicClientError> {
        if self.restart_not_before_ns().is_some() {
            return Err(QuicClientError::ServerRestarting);
        }
        let silent_at = self
            .last_server_activity_ns
            .saturating_add(SERVER_SILENCE_NS);
        let now = self.clock.now_ns();
        if now >= silent_at {
            return Err(QuicClientError::ConnectionSilent);
        }
        self.queue_resync()?;
        if self.session.activate_playback(now) || self.send_due_probe()? {
            self.release_held_schedule();
            return Ok(());
        }
        if self.inbound.is_closed() && self.writer.is_none() {
            return Err(QuicClientError::ControlClosed);
        }

        let delay = self
            .session
            .next_probe_at()
            .into_iter()
            .chain(self.session.next_playback_at())
            .chain([silent_at])
            .min()
            .map(|deadline| Duration::from_nanos(deadline.saturating_sub(self.clock.now_ns())));
        let deadline_elapsed = tokio::select! {
            control = self.inbound.read(), if !self.inbound.is_closed() => {
                let bytes = control?.ok_or(QuicClientError::ControlClosed)?;
                if let Some(received_at) = Self::apply_control(&mut self.session, &self.clock, &bytes)? {
                    self.last_server_activity_ns = received_at;
                }
                if self.session.restart_not_before_ns().is_some() {
                    return Err(QuicClientError::ServerRestarting);
                }
                false
            },
            datagram = self.connection.read_datagram() => {
                let datagram = datagram?;
                let received_at = self.clock.now_ns();
                if let Ok(envelope) = decode::<ServerMessage>(&datagram)
                    && let ServerMessage::ProbeReply(reply) = envelope.body
                    && matches!(self.session.receive_probe_reply(envelope.epoch, &reply, received_at), Ok(true))
                {
                    self.last_server_activity_ns = received_at;
                }
                false
            },
            error = wait_for_writer_error(&mut self.writer) => return Err(error),
            () = wait_for_deadline(delay) => true,
            slot = self.outbound.reserve(), if self.pending_resync.is_some() => {
                let slot = slot.map_err(|_| QuicClientError::ControlClosed)?;
                if let Some(resync) = self.pending_resync.take() {
                    slot.send(resync);
                }
                false
            },
        };
        if deadline_elapsed {
            let now = self.clock.now_ns();
            if now >= silent_at {
                return Err(QuicClientError::ConnectionSilent);
            }
            if !self.session.activate_playback(now) {
                self.send_due_probe()?;
            }
        }
        self.release_held_schedule();
        self.queue_resync()
    }

    fn apply_control(
        session: &mut Session,
        clock: &MonotonicClock,
        bytes: &[u8],
    ) -> Result<Option<u64>, QuicClientError> {
        if let Ok(Some(envelope)) = session.decode_control(bytes) {
            if matches!(&envelope.body, ServerMessage::ProbeReply(_)) {
                return Err(QuicClientError::ProbeOnControlStream);
            }
            let received_at = clock.now_ns();
            if session.apply_envelope(envelope, received_at).is_ok() {
                return Ok(Some(received_at));
            }
        }
        Ok(None)
    }

    fn send_due_probe(&mut self) -> Result<bool, QuicClientError> {
        let Some(Envelope {
            epoch,
            rev,
            body: ClientMessage::Probe(probe),
            ..
        }) = self.session.poll_probe(self.clock.now_ns())
        else {
            return Ok(false);
        };
        self.connection
            .send_datagram(encode_probe_datagram(epoch, rev, probe)?.into())?;
        Ok(true)
    }

    fn queue_resync(&mut self) -> Result<(), QuicClientError> {
        if let Some(request) = self.session.take_resync_request() {
            self.pending_resync = Some(encode(&request)?);
        }
        if let Some(bytes) = self.pending_resync.take() {
            match self.outbound.try_send(bytes) {
                Ok(()) => {}
                Err(TrySendError::Full(bytes)) => self.pending_resync = Some(bytes),
                Err(TrySendError::Closed(_)) => return Err(QuicClientError::ControlClosed),
            }
        }
        Ok(())
    }
}

fn closed_with(connection: &Connection, code: u32) -> bool {
    matches!(connection.close_reason(), Some(quinn::ConnectionError::ApplicationClosed(close))
        if close.error_code.into_inner() == u64::from(code))
}

impl Drop for QuicSession {
    fn drop(&mut self) {
        self.connection.close(VarInt::from_u32(0), b"client left");
        if let Some(writer) = &self.writer {
            writer.abort();
        }
    }
}

async fn write_control(
    mut send: SendStream,
    mut output: Receiver<Vec<u8>>,
) -> Result<(), FrameError> {
    while let Some(bytes) = output.recv().await {
        write_frame(&mut send, &bytes).await?;
    }
    Ok(())
}

async fn wait_for_writer_error(
    writer: &mut Option<JoinHandle<Result<(), FrameError>>>,
) -> QuicClientError {
    let Some(task) = writer else {
        return pending().await;
    };
    let result = task.await;
    *writer = None;
    match result {
        Ok(Err(error)) => error.into(),
        _ => QuicClientError::ControlClosed,
    }
}

async fn wait_for_deadline(delay: Option<Duration>) {
    match delay {
        Some(delay) => sleep(delay).await,
        None => pending::<()>().await,
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;

    use super::*;

    #[tokio::test]
    async fn writer_error_is_reported_once() {
        let code = VarInt::from_u32(7);
        let mut writer = Some(tokio::spawn(async move {
            Err(FrameError::Write(quinn::WriteError::Stopped(code)))
        }));
        assert!(matches!(
            wait_for_writer_error(&mut writer).await,
            QuicClientError::Frame(FrameError::Write(quinn::WriteError::Stopped(seen)))
                if seen == code
        ));

        // The receive half and connection can still deliver updates after STOP_SENDING.
        let mut reported = pin!(wait_for_writer_error(&mut writer));
        assert!(
            poll_fn(|cx| Poll::Ready(reported.as_mut().poll(cx)))
                .await
                .is_pending()
        );
    }
}
