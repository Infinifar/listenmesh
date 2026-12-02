//! Native QUIC binding for one control-only room.

use std::collections::HashMap;
use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

use lmp_core::clock::MonotonicClock;
use lmp_core::codec::decode;
use lmp_core::message::{ClientEnvelope, ClientId, ClientMessage, ProbeTransport, RoomId};
use lmp_core::time::HostTime;
use lmp_quic::{
    MEMBERSHIP_EXTENSION, MembershipProof, MembershipSecret, RESUME_EXPIRED_CLOSE_CODE,
    SUPERSEDED_CLOSE_CODE, has_lmp_alpn, read_frame, write_frame,
};
use quinn::{Connection, Endpoint, Incoming, RecvStream, SendStream, VarInt};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::task::{Id, JoinSet};
use tokio::time::{sleep, timeout};

use crate::room::{Admission, Room, RoomConfig, RoomError, RoomInput};

const MAX_PENDING_HANDSHAKES: usize = 16;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
// A v0 Probe and its envelope take under 64 bytes even at each field's maximum.
const MAX_PROBE_DATAGRAM: usize = 64;
const PROBE_YIELD_INTERVAL: u8 = 32;

/// The room could not finish an internal state transition.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum QuicServerError {
    /// Failed to process a timer or a disconnected member.
    #[error("could not advance room state: {0}")]
    Room(#[from] RoomError),
}

/// Serves one room on an already configured LMP QUIC endpoint.
///
/// The endpoint selects the room, and each connection opens one bidirectional
/// control stream. The room has one owner and never waits on client I/O.
/// Peer failures end their own connections. Close the endpoint to stop serving.
///
/// # Errors
///
/// Returns an error if advancing a room timer or removing a disconnected member fails.
pub async fn serve(
    endpoint: Endpoint,
    room_id: RoomId,
    config: RoomConfig,
) -> Result<(), QuicServerError> {
    let clock = MonotonicClock::new();
    let capacity = config.inbox_capacity.clamp(1, Semaphore::MAX_PERMITS);
    let max_tasks = config.max_members.saturating_add(MAX_PENDING_HANDSHAKES);
    let (sender, mut events) = mpsc::channel(capacity);
    // The room owner processes this asynchronous inbox directly.
    let (_, room) = Room::new(
        room_id,
        RoomConfig {
            inbox_capacity: 1,
            ..config
        },
    );
    let mut driver = Driver {
        room,
        clock,
        members: HashMap::new(),
    };
    let mut workers = JoinSet::new();
    loop {
        let now = HostTime(driver.clock.now_ns());
        let timer_wait = driver
            .room
            .next_tick_at()
            .map(|deadline| Duration::from_nanos(deadline.0.saturating_sub(now.0)));
        if timer_wait == Some(Duration::ZERO) {
            driver.advance(&mut events, None, now)?;
            continue;
        }
        tokio::select! {
            () = wait_for_timer(timer_wait) => {
                driver.advance(&mut events, None, HostTime(driver.clock.now_ns()))?;
            }
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else {
                    break;
                };
                if workers.len() < max_tasks {
                    workers.spawn(run_connection(incoming, sender.clone(), driver.clock.clone()));
                } else {
                    incoming.refuse();
                }
            }
            Some(event) = events.recv() => {
                driver.advance(&mut events, Some(event), HostTime(driver.clock.now_ns()))?;
            }
            Some(result) = workers.join_next_with_id(), if !workers.is_empty() => {
                let task = match result {
                    Ok((task, ())) => task,
                    Err(error) => error.id(),
                };
                let now = HostTime(driver.clock.now_ns());
                if driver.room.host_silence_due(now) {
                    driver.advance(&mut events, None, now)?;
                }
                driver.disconnect(task, now)?;
            }
        }
    }
    workers.shutdown().await;
    Ok(())
}

enum Event {
    Join {
        task: Id,
        client_id: ClientId,
        connection: Connection,
        envelope: ClientEnvelope,
        admission: Option<Admission>,
        accepted: oneshot::Sender<Result<(), RoomError>>,
    },
    Control {
        task: Id,
        envelope: ClientEnvelope,
        received_at: HostTime,
    },
    Probe {
        task: Id,
        envelope: ClientEnvelope,
        received_at: HostTime,
        request_len: usize,
    },
    NextFrame {
        task: Id,
        destination: oneshot::Sender<Arc<[u8]>>,
    },
}

struct Peer {
    client_id: ClientId,
    connection: Connection,
    writer: Option<oneshot::Sender<Arc<[u8]>>>,
}

struct Driver {
    room: Room,
    clock: MonotonicClock,
    members: HashMap<Id, Peer>,
}

impl Driver {
    fn advance(
        &mut self,
        events: &mut mpsc::Receiver<Event>,
        event: Option<Event>,
        now: HostTime,
    ) -> Result<(), QuicServerError> {
        let Some(deadline) = self
            .room
            .host_silence_at()
            .filter(|deadline| *deadline <= now)
        else {
            return match event {
                Some(event) => self.dispatch(event, now),
                None => self.tick(now),
            };
        };
        // Use the state received before the deadline, including readiness.
        // Bound the drain so continued traffic cannot delay expiry.
        let mut pending = Vec::with_capacity(events.len() + usize::from(event.is_some()));
        pending.extend(event);
        for _ in 0..events.len() {
            let Ok(event) = events.try_recv() else {
                break;
            };
            pending.push(event);
        }
        let before_deadline = HostTime(deadline.0.saturating_sub(1));
        let mut deferred = Vec::new();
        for event in pending {
            match &event {
                Event::Control { received_at, .. } | Event::Probe { received_at, .. }
                    if *received_at < deadline =>
                {
                    self.dispatch(event, before_deadline)?
                }
                _ => deferred.push(event),
            }
        }
        if self.room.host_silence_due(now) {
            let explicit_host = self.members.iter().find_map(|(&task, peer)| {
                (self.room.is_host(peer.client_id) && explicitly_left(&peer.connection))
                    .then_some(task)
            });
            if let Some(task) = explicit_host {
                self.disconnect(task, now)?;
            } else {
                self.sample_deputies();
            }
        }
        self.tick(now)?;
        for event in deferred {
            self.dispatch(event, now)?;
        }
        Ok(())
    }

    fn tick(&mut self, now: HostTime) -> Result<(), QuicServerError> {
        self.room.handle(RoomInput::Tick { now })?;
        self.flush();
        Ok(())
    }

    fn sample_deputies(&mut self) {
        for peer in self.members.values() {
            if peer.connection.close_reason().is_some() {
                self.room.mark_offline(peer.client_id);
            } else {
                self.room.update_rtt(peer.client_id, peer.connection.rtt());
            }
        }
    }

    fn dispatch(&mut self, event: Event, now: HostTime) -> Result<(), QuicServerError> {
        match event {
            Event::Join {
                task,
                client_id,
                connection,
                envelope,
                admission,
                accepted,
            } => {
                if accepted.is_closed() || connection.close_reason().is_some() {
                    return Ok(());
                }
                if let Err(error) = self
                    .room
                    .admit_connection(client_id, envelope, admission, now)
                {
                    let _ = accepted.send(Err(error));
                    return Ok(());
                }
                let prior = self
                    .members
                    .iter()
                    .find_map(|(&id, peer)| (peer.client_id == client_id).then_some(id));
                if let Some(prior) = prior
                    && let Some(old) = self.members.remove(&prior)
                {
                    old.connection.close(
                        VarInt::from_u32(SUPERSEDED_CLOSE_CODE),
                        b"room connection replaced",
                    );
                }
                self.members.insert(
                    task,
                    Peer {
                        client_id,
                        connection,
                        writer: None,
                    },
                );
                if accepted.send(Ok(())).is_err() {
                    return self.disconnect(task, now);
                }
                self.flush();
            }
            Event::Control {
                task,
                envelope,
                received_at,
            } => {
                let Some(peer) = self.members.get(&task) else {
                    return Ok(());
                };
                if peer.connection.close_reason().is_some() {
                    return self.disconnect(task, now);
                }
                if self
                    .room
                    .message(peer.client_id, envelope, received_at, now)
                    .is_err()
                {
                    close_protocol(&peer.connection);
                    return self.disconnect(task, now);
                }
                self.flush();
            }
            Event::Probe {
                task,
                envelope,
                received_at,
                request_len,
            } => {
                if let Some(peer) = self.members.get(&task)
                    && let Ok(Some(response)) = self.room.datagram_probe_reply(
                        peer.client_id,
                        envelope,
                        request_len,
                        received_at,
                        &self.clock,
                    )
                {
                    let _ = peer.connection.send_datagram(response.into());
                }
            }
            Event::NextFrame { task, destination } => {
                if let Some(peer) = self.members.get_mut(&task) {
                    // The connection writer has at most one outstanding request.
                    peer.writer = Some(destination);
                    Self::flush_peer(&mut self.room, peer);
                }
            }
        }
        Ok(())
    }

    fn disconnect(&mut self, task: Id, now: HostTime) -> Result<(), QuicServerError> {
        if let Some(peer) = self.members.remove(&task) {
            let explicit = explicitly_left(&peer.connection);
            if explicit && self.room.is_host(peer.client_id) {
                self.sample_deputies();
            }
            self.room.transport_closed(peer.client_id, now, explicit)?;
            self.flush();
        }
        Ok(())
    }

    fn flush(&mut self) {
        for peer in self.members.values_mut() {
            Self::flush_peer(&mut self.room, peer);
        }
    }

    fn flush_peer(room: &mut Room, peer: &mut Peer) {
        let Some(writer) = peer.writer.take() else {
            return;
        };
        if writer.is_closed() {
            return;
        }
        if let Some(frame) = room.pop_for(peer.client_id) {
            let _ = writer.send(frame);
        } else {
            peer.writer = Some(writer);
        }
    }
}

fn explicitly_left(connection: &Connection) -> bool {
    matches!(
        connection.close_reason(),
        Some(quinn::ConnectionError::ApplicationClosed(close)) if close.error_code.into_inner() == 0
    )
}

async fn wait_for_timer(delay: Option<Duration>) {
    match delay {
        Some(delay) => sleep(delay).await,
        None => pending().await,
    }
}

async fn run_connection(incoming: Incoming, sender: mpsc::Sender<Event>, clock: MonotonicClock) {
    let task = tokio::task::id();
    let Ok(Some(Handshake {
        connection,
        send,
        recv,
        client_id,
        envelope,
        admission,
    })) = timeout(HANDSHAKE_TIMEOUT, handshake(incoming)).await
    else {
        return;
    };
    let (accepted, result) = oneshot::channel();
    if sender
        .send(Event::Join {
            task,
            client_id,
            connection: connection.clone(),
            envelope,
            admission,
            accepted,
        })
        .await
        .is_err()
    {
        return;
    }
    // Once the admission request is queued, wait for the actor's decision.
    // Cancelling this wait can abandon a replacement already installed by it.
    match result.await {
        Ok(Ok(())) => {}
        Ok(Err(RoomError::ResumeExpired)) => {
            connection.close(
                VarInt::from_u32(RESUME_EXPIRED_CLOSE_CODE),
                b"room membership expired",
            );
            return;
        }
        Ok(Err(_)) => {
            close_protocol(&connection);
            return;
        }
        Err(_) => return,
    }
    // The read and write futures are created once. A partly consumed frame
    // is abandoned only when the connection itself is being closed.
    tokio::select! {
        () = read_control(recv, &clock, &sender, task) => {}
        () = read_probes(&connection, &clock, &sender, task) => {}
        () = write_control(send, &sender, task) => {}
    }
    // Preserve a peer close reason for the actor's departure classification.
    if connection.close_reason().is_none() {
        connection.close(VarInt::from_u32(0), b"room connection ended");
    }
}

struct Handshake {
    connection: Connection,
    send: SendStream,
    recv: RecvStream,
    client_id: ClientId,
    envelope: ClientEnvelope,
    admission: Option<Admission>,
}

async fn handshake(incoming: Incoming) -> Option<Handshake> {
    let connection = incoming.await.ok()?;
    if !has_lmp_alpn(&connection) || connection.max_datagram_size().is_none() {
        close_protocol(&connection);
        return None;
    }
    let (send, mut recv) = connection.accept_bi().await.ok()?;
    let Some(envelope) = read_frame(&mut recv)
        .await
        .ok()
        .flatten()
        .and_then(|bytes| decode::<ClientMessage>(&bytes).ok())
    else {
        close_protocol(&connection);
        return None;
    };
    let ClientMessage::Hello(hello) = &envelope.body else {
        close_protocol(&connection);
        return None;
    };
    if hello.clock_req.transport != ProbeTransport::Datagram || hello.clock_req.max_probe_hz == 0 {
        close_protocol(&connection);
        return None;
    }
    let admission = if hello
        .caps
        .extensions
        .iter()
        .any(|name| name == MEMBERSHIP_EXTENSION)
    {
        let proof = read_frame(&mut recv)
            .await
            .ok()
            .flatten()
            .and_then(|bytes| decode::<ClientMessage>(&bytes).ok())
            .filter(|proof| (proof.epoch, proof.rev) == (envelope.epoch, envelope.rev))
            .and_then(|proof| match proof.body {
                ClientMessage::Extension(extension) => MembershipProof::from_extension(&extension),
                _ => None,
            });
        let (Some(proof), Some(initial_secret)) = (
            proof,
            MembershipSecret::from_connection(&connection, hello.client_id),
        ) else {
            close_protocol(&connection);
            return None;
        };
        Some(Admission {
            proof,
            initial_secret,
        })
    } else {
        None
    };

    Some(Handshake {
        connection,
        send,
        recv,
        client_id: hello.client_id,
        envelope,
        admission,
    })
}

async fn read_control(
    mut recv: RecvStream,
    clock: &MonotonicClock,
    sender: &mpsc::Sender<Event>,
    task: Id,
) {
    while let Ok(Some(bytes)) = read_frame(&mut recv).await {
        let Ok(envelope) = decode::<ClientMessage>(&bytes) else {
            return;
        };
        if matches!(
            envelope.body,
            ClientMessage::Hello(_) | ClientMessage::Probe(_)
        ) {
            return;
        }
        if sender
            .send(Event::Control {
                task,
                envelope,
                received_at: HostTime(clock.now_ns()),
            })
            .await
            .is_err()
        {
            return;
        }
    }
}

async fn read_probes(
    connection: &Connection,
    clock: &MonotonicClock,
    sender: &mpsc::Sender<Event>,
    task: Id,
) {
    let mut since_yield = 0;
    while let Ok(bytes) = connection.read_datagram().await {
        let received_at = HostTime(clock.now_ns());
        if bytes.len() <= MAX_PROBE_DATAGRAM
            && let Ok(envelope) = decode::<ClientMessage>(&bytes)
            && matches!(envelope.body, ClientMessage::Probe(_))
        {
            // Overloaded rooms drop probes; control readers apply backpressure.
            let event = Event::Probe {
                task,
                envelope,
                received_at,
                request_len: bytes.len(),
            };
            if matches!(
                sender.try_send(event),
                Err(mpsc::error::TrySendError::Closed(_))
            ) {
                return;
            }
        }
        // A ready datagram backlog must not monopolize this task.
        since_yield += 1;
        if since_yield == PROBE_YIELD_INTERVAL {
            since_yield = 0;
            tokio::task::yield_now().await;
        }
    }
}

async fn write_control(mut send: SendStream, sender: &mpsc::Sender<Event>, task: Id) {
    loop {
        let (destination, frame) = oneshot::channel();
        if sender
            .send(Event::NextFrame { task, destination })
            .await
            .is_err()
        {
            return;
        }
        let Ok(frame) = frame.await else {
            return;
        };
        if !matches!(
            timeout(CONTROL_WRITE_TIMEOUT, write_frame(&mut send, &frame)).await,
            Ok(Ok(()))
        ) {
            return;
        }
    }
}

fn close_protocol(connection: &Connection) {
    connection.close(VarInt::from_u32(1), b"invalid LMP connection");
}
