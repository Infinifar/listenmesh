//! A running room session over the QUIC binding (protocol §2.2).

use std::future::pending;
use std::net::SocketAddr;
use std::time::Duration;

use lmp_core::clock::MonotonicClock;
use lmp_core::codec::{CodecError, decode, encode};
use lmp_core::message::{
    ClientEnvelope, ClientId, ClientMessage, Envelope, PlaybackState, RoomId, ServerMessage,
    SetReady, Snapshot,
};
use lmp_core::time::PosMs;
use lmp_quic::{FrameError, has_lmp_alpn, read_frame, write_frame};
use quinn::{Connection, Endpoint, RecvStream, SendStream, VarInt};
use tokio::sync::mpsc::{self, Receiver, Sender, error::TrySendError};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use crate::session::{DriftCanary, DriftMeasurement, GroupSeek, Session, SessionError};
use crate::timeline::PlaybackSchedule;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const CONTROL_QUEUE_CAPACITY: usize = 8;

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
    /// The peer did not negotiate the LMP application protocol.
    #[error("the peer did not negotiate LMP over QUIC")]
    ApplicationProtocolUnavailable,
    /// The peer has not enabled QUIC datagrams.
    #[error("the peer did not negotiate QUIC datagrams")]
    DatagramsUnavailable,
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
    #[error("Hello and Probe are sent by the session driver")]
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
    inbound: Receiver<Result<Vec<u8>, QuicClientError>>,
    outbound: Sender<Vec<u8>>,
    pending_resync: Option<Vec<u8>>,
    stream_tasks: JoinSet<()>,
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
        if session.snapshot().is_some() {
            return Err(QuicClientError::SessionStillJoined);
        }
        timeout(
            HANDSHAKE_TIMEOUT,
            Self::join(endpoint, remote, server_name, session),
        )
        .await
        .map_err(|_| QuicClientError::HandshakeTimeout)?
    }

    async fn join(
        endpoint: &Endpoint,
        remote: SocketAddr,
        server_name: &str,
        mut session: Session,
    ) -> Result<Self, QuicClientError> {
        let connection = endpoint.connect(remote, server_name)?.await?;
        if !has_lmp_alpn(&connection) {
            return Err(QuicClientError::ApplicationProtocolUnavailable);
        }
        if connection.max_datagram_size().is_none() {
            return Err(QuicClientError::DatagramsUnavailable);
        }
        let (mut send, mut recv) = connection.open_bi().await?;
        let clock = MonotonicClock::new();
        write_frame(&mut send, &encode(&session.hello())?).await?;
        let welcome = read_frame(&mut recv)
            .await?
            .ok_or(QuicClientError::ControlClosed)?;
        session.receive(&welcome, clock.now_ns())?;
        if session.snapshot().is_none() {
            return Err(QuicClientError::ExpectedWelcome);
        }

        let (input, inbound) = mpsc::channel(CONTROL_QUEUE_CAPACITY);
        let (outbound, output) = mpsc::channel(CONTROL_QUEUE_CAPACITY);
        let mut stream_tasks = JoinSet::new();
        stream_tasks.spawn(read_control(recv, input.clone()));
        stream_tasks.spawn(write_control(send, output, input));
        Ok(Self {
            connection,
            session,
            clock,
            inbound,
            outbound,
            pending_resync: None,
            stream_tasks,
        })
    }

    /// Returns the last accepted room state.
    #[must_use]
    pub fn snapshot(&self) -> Option<&Snapshot> {
        self.session.snapshot()
    }

    /// Clones the local monotonic clock used by this session's schedules.
    #[must_use]
    pub fn clock(&self) -> MonotonicClock {
        self.clock.clone()
    }

    /// Captures the known playback schedule for device presentation times.
    #[must_use]
    pub fn playback_schedule(&self) -> Option<PlaybackSchedule> {
        self.session.playback_schedule()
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
        self.session.position(self.clock.now_ns())
    }

    /// Returns the playback state at the local playhead, including suspension.
    pub fn playback_state(&mut self) -> Option<PlaybackState> {
        self.session.playback_state(self.clock.now_ns())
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

    /// Queues one reliable control message for transmission.
    ///
    /// The version comes from the last applied room state. A successful return
    /// means the writer accepted the frame, rather than delivery to the peer.
    /// Cancelling while waiting to queue the frame leaves that frame unsent.
    /// # Errors
    /// Rejects Hello and Probe, a frame that the codec cannot encode, or a
    /// closed writer.
    pub async fn send(&mut self, body: ClientMessage) -> Result<(), QuicClientError> {
        if matches!(&body, ClientMessage::Hello(_) | ClientMessage::Probe(_)) {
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
    /// The stream tasks complete each frame independently, so this future can
    /// be cancelled while waiting without losing partially consumed frames.
    /// A missing, corrupt or invalid control envelope requests resync when
    /// the framing still permits reading subsequent envelopes.
    /// # Errors
    /// Returns an error if the connection or control stream fails, if the peer
    /// sends a probe reply on the control stream, or if a probe cannot be sent.
    pub async fn drive(&mut self) -> Result<(), QuicClientError> {
        self.queue_resync()?;
        if self.session.activate_playback(self.clock.now_ns()) || self.send_due_probe()? {
            return Ok(());
        }

        let delay = self
            .session
            .next_probe_at()
            .into_iter()
            .chain(self.session.next_playback_at())
            .min()
            .map(|deadline| Duration::from_nanos(deadline.saturating_sub(self.clock.now_ns())));
        let deadline_elapsed = tokio::select! {
            control = self.inbound.recv() => {
                let bytes = control.ok_or(QuicClientError::ControlClosed)??;
                if let Ok(envelope) = self.session.decode_control(&bytes) {
                    if matches!(&envelope.body, ServerMessage::ProbeReply(_)) {
                        return Err(QuicClientError::ProbeOnControlStream);
                    }
                    // The session records a resync request on validation failure.
                    let _ = self.session.apply_envelope(envelope, self.clock.now_ns());
                }
                false
            },
            datagram = self.connection.read_datagram() => {
                let datagram = datagram?;
                let received_at = self.clock.now_ns();
                if let Ok(envelope) = decode::<ServerMessage>(&datagram)
                    && matches!(&envelope.body, ServerMessage::ProbeReply(_))
                {
                    let _ = self.session.apply_envelope(envelope, received_at);
                }
                false
            },
            () = wait_for_deadline(delay) => true,
            slot = self.outbound.reserve(), if self.pending_resync.is_some() => {
                let slot = slot.map_err(|_| QuicClientError::ControlClosed)?;
                if let Some(resync) = self.pending_resync.take() {
                    slot.send(resync);
                }
                false
            },
        };
        if deadline_elapsed && !self.session.activate_playback(self.clock.now_ns()) {
            self.send_due_probe()?;
        }
        self.queue_resync()
    }

    fn send_due_probe(&mut self) -> Result<bool, QuicClientError> {
        let Some(probe) = self.session.poll_probe(self.clock.now_ns()) else {
            return Ok(false);
        };
        self.connection.send_datagram(encode(&probe)?.into())?;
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

impl Drop for QuicSession {
    fn drop(&mut self) {
        self.connection.close(VarInt::from_u32(0), b"client left");
        self.stream_tasks.abort_all();
    }
}

async fn read_control(mut recv: RecvStream, events: Sender<Result<Vec<u8>, QuicClientError>>) {
    loop {
        let event = match read_frame(&mut recv).await {
            Ok(Some(bytes)) => Ok(bytes),
            Ok(None) => Err(QuicClientError::ControlClosed),
            Err(error) => Err(error.into()),
        };
        let closed = event.is_err();
        if events.send(event).await.is_err() || closed {
            break;
        }
    }
}

async fn write_control(
    mut send: SendStream,
    mut output: Receiver<Vec<u8>>,
    events: Sender<Result<Vec<u8>, QuicClientError>>,
) {
    while let Some(bytes) = output.recv().await {
        if let Err(error) = write_frame(&mut send, &bytes).await {
            let _ = events.send(Err(error.into())).await;
            break;
        }
    }
}

async fn wait_for_deadline(delay: Option<Duration>) {
    match delay {
        Some(delay) => sleep(delay).await,
        None => pending::<()>().await,
    }
}
