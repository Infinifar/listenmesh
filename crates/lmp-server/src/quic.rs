//! Native QUIC binding for one control-only room.

use std::collections::HashMap;
use std::future::{Future, pending};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use lmp_core::clock::MonotonicClock;
use lmp_core::codec::decode;
use lmp_core::message::{ClientEnvelope, ClientId, ClientMessage, ProbeTransport, RoomId};
use lmp_core::time::HostTime;
use lmp_quic::{
    DEFAULT_RESTART_RETRY_MS, MEMBERSHIP_EXTENSION, MembershipProof, MembershipSecret,
    RESTART_CLOSE_CODE, RESUME_EXPIRED_CLOSE_CODE, SUPERSEDED_CLOSE_CODE, has_lmp_alpn, read_frame,
    write_frame,
};
use quinn::{Connection, Endpoint, Incoming, RecvStream, SendStream, VarInt};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::task::{Id, JoinSet};
use tokio::time::{sleep, timeout};

use crate::room::checkpoint::BootTime;
use crate::room::{Admission, Room, RoomConfig, RoomError, RoomInput};
use crate::storage::{RoomStore, StorageError};

const MAX_PENDING_HANDSHAKES: usize = 16;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const RESTART_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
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
    /// The room's durable state could not be recovered or committed.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// A state file worker exited before completing.
    #[error("restart state worker failed: {0}")]
    StorageTask(#[from] tokio::task::JoinError),
    /// The requested shutdown signal could not be read.
    #[error("could not read the shutdown signal: {0}")]
    Shutdown(#[source] io::Error),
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
    let (_, room) = Room::new(room_id, actor_config(config));
    serve_room(
        endpoint,
        room,
        MonotonicClock::new(),
        config,
        None,
        pending(),
    )
    .await
}

/// Serves a single room, restoring it from its last checkpoint if present.
/// When shutdown resolves, the server commits room state, sends its final
/// snapshot and a restart notice, and closes QUIC connections with code 1012.
/// The caller supplies an endpoint using its stable TLS identity.
/// # Errors
/// Returns an error if state cannot be restored or saved, the room cannot be
/// advanced, or the shutdown signal fails.
pub async fn serve_persistent(
    endpoint: Endpoint,
    room_id: RoomId,
    config: RoomConfig,
    store: RoomStore,
    shutdown: impl Future<Output = io::Result<()>>,
) -> Result<(), QuicServerError> {
    let (store, room, clock) = tokio::task::spawn_blocking(move || {
        let (_, mut room) = Room::new(room_id, actor_config(config));
        let mut clock = MonotonicClock::new();
        if let Some(checkpoint) = store.load_checkpoint()? {
            let boot = BootTime::sample();
            let elapsed = checkpoint.elapsed_to(boot.as_ref());
            let room_time = checkpoint.room_time_after(elapsed.unwrap_or_default())?;
            clock = MonotonicClock::starting_at(room_time.0);
            room.restore_checkpoint(checkpoint, room_time, elapsed.is_some())?;
            // Commit the new epoch before it can be observed by any client.
            store.save_checkpoint(&room.checkpoint(room_time, boot))?;
        }
        Ok::<_, QuicServerError>((store, room, clock))
    })
    .await??;
    serve_room(endpoint, room, clock, config, Some(store), shutdown).await
}

fn actor_config(config: RoomConfig) -> RoomConfig {
    // The room owner processes a bounded asynchronous inbox directly.
    RoomConfig {
        inbox_capacity: 1,
        ..config
    }
}

async fn serve_room(
    endpoint: Endpoint,
    room: Room,
    clock: MonotonicClock,
    config: RoomConfig,
    store: Option<RoomStore>,
    shutdown: impl Future<Output = io::Result<()>>,
) -> Result<(), QuicServerError> {
    let capacity = config.inbox_capacity.clamp(1, Semaphore::MAX_PERMITS);
    let max_tasks = config.max_members.saturating_add(MAX_PENDING_HANDSHAKES);
    let (sender, mut events) = mpsc::channel(capacity);
    let mut driver = Driver {
        room,
        clock,
        members: HashMap::new(),
    };
    let mut workers = JoinSet::new();
    let restarting_peers = Arc::new(AtomicBool::new(false));
    tokio::pin!(shutdown);
    let restarting = loop {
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
            signal = &mut shutdown => {
                signal.map_err(QuicServerError::Shutdown)?;
                restarting_peers.store(true, Ordering::Release);
                break true;
            }
            () = wait_for_timer(timer_wait) => {
                driver.advance(&mut events, None, HostTime(driver.clock.now_ns()))?;
            }
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else {
                    break false;
                };
                if workers.len() < max_tasks {
                    workers.spawn(run_connection(
                        incoming, sender.clone(), driver.clock.clone(), Arc::clone(&restarting_peers),
                    ));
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
    };
    if restarting && let Some(store) = store {
        driver.settle_before_restart(HostTime(driver.clock.now_ns()))?;
        let boot = BootTime::sample();
        let now = HostTime(driver.clock.now_ns());
        let checkpoint = driver.room.checkpoint(now, boot);
        let store = tokio::task::spawn_blocking(move || {
            store.save_checkpoint(&checkpoint)?;
            Ok::<_, StorageError>(store)
        })
        .await??;

        driver.announce_restart()?;
        let _ = timeout(RESTART_DRAIN_TIMEOUT, async {
            while workers.join_next().await.is_some() {}
        })
        .await;
        endpoint.close(VarInt::from_u32(RESTART_CLOSE_CODE), b"service restart");
        workers.shutdown().await;
        endpoint.wait_idle().await;
        drop(store);
    } else {
        workers.shutdown().await;
    }
    Ok(())
}

type RestartFrames = Vec<Arc<[u8]>>;

enum Event {
    Join {
        task: Id,
        client_id: ClientId,
        connection: Connection,
        envelope: ClientEnvelope,
        admission: Option<Admission>,
        accepted: oneshot::Sender<Result<(), RoomError>>,
        restart: oneshot::Sender<RestartFrames>,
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
    restart: Option<oneshot::Sender<RestartFrames>>,
}

struct Driver {
    room: Room,
    clock: MonotonicClock,
    members: HashMap<Id, Peer>,
}

impl Driver {
    fn settle_before_restart(&mut self, now: HostTime) -> Result<(), QuicServerError> {
        self.sample_deputies();
        // Apply observed departures before taking the snapshot. No queued
        // client intent is processed once the shutdown signal has won.
        let leaving_host = self.members.iter().find_map(|(&task, peer)| {
            (self.room.is_host(peer.client_id) && explicitly_left(&peer.connection)).then_some(task)
        });
        if let Some(task) = leaving_host {
            self.disconnect(task, now)?;
        }
        let departed: Vec<_> = self
            .members
            .iter()
            .filter_map(|(&task, peer)| peer.connection.close_reason().is_some().then_some(task))
            .collect();
        for task in departed {
            self.disconnect(task, now)?;
        }
        self.tick(now)
    }

    fn announce_restart(&mut self) -> Result<(), RoomError> {
        let welcome = self.room.snapshot_frame(true)?;
        let resync = self.room.snapshot_frame(false)?;
        let notice = self.room.restart_notice(DEFAULT_RESTART_RETRY_MS)?;
        for peer in self.members.values_mut() {
            if let Some(destination) = peer.restart.take() {
                let mut frames = Vec::new();
                while let Some(frame) = self.room.pop_for(peer.client_id) {
                    frames.push(frame);
                }
                let snapshot = if self.room.needs_welcome(peer.client_id) {
                    &welcome
                } else {
                    &resync
                };
                frames.push(Arc::clone(snapshot));
                frames.push(Arc::clone(&notice));
                let _ = destination.send(frames);
            }
        }
        Ok(())
    }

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
                restart,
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
                        restart: Some(restart),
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

async fn run_connection(
    incoming: Incoming,
    sender: mpsc::Sender<Event>,
    clock: MonotonicClock,
    restarting: Arc<AtomicBool>,
) {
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
    let (restart, draining) = oneshot::channel();
    if sender
        .send(Event::Join {
            task,
            client_id,
            connection: connection.clone(),
            envelope,
            admission,
            accepted,
            restart,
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
        () = write_control(send, &connection, &sender, task, draining) => {}
    }
    // Preserve a peer close reason for the actor's departure classification.
    // During drain the coordinator owns fallback connection closes. A worker
    // whose ordinary write failed must not hide code 1012 with a local close.
    if connection.close_reason().is_none() && !restarting.load(Ordering::Acquire) {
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

async fn write_control(
    mut send: SendStream,
    connection: &Connection,
    sender: &mpsc::Sender<Event>,
    task: Id,
    mut draining: oneshot::Receiver<RestartFrames>,
) {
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
            // A frame already assigned by the actor precedes the final snapshot.
            frame = next => frame,
            Ok(restart) = &mut draining => {
                finish_control(&mut send, restart).await;
                connection.close(VarInt::from_u32(RESTART_CLOSE_CODE), b"service restart");
                return;
            }
        };
        let Some(frame) = frame else {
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

async fn finish_control(send: &mut SendStream, frames: RestartFrames) {
    for frame in frames {
        if write_frame(send, &frame).await.is_err() {
            return;
        }
    }
    if send.finish().is_ok() {
        let _ = send.stopped().await;
    }
}

fn close_protocol(connection: &Connection) {
    connection.close(VarInt::from_u32(1), b"invalid LMP connection");
}
