//! Native QUIC binding for control-only rooms.

use std::collections::HashMap;
use std::future::{Future, pending};
use std::io;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use lmp_core::clock::MonotonicClock;
use lmp_core::codec::decode;
use lmp_core::message::{
    ClientEnvelope, ClientId, ClientMessage, Extension, ProbeTransport, RoomId,
};
use lmp_core::time::{Epoch, HostTime, Rev};
use lmp_quic::{
    ADMISSION_RATE_LIMITED_CLOSE_CODE, CONTROL_RATE_LIMITED_CLOSE_CODE, DEFAULT_RESTART_RETRY_MS,
    MEMBERSHIP_EXTENSION, MembershipProof, MembershipSecret, RESTART_CLOSE_CODE,
    RESUME_EXPIRED_CLOSE_CODE, ROOM_ROUTE_EXTENSION, SUPERSEDED_CLOSE_CODE, decode_probe_datagram,
    decode_room_route, has_lmp_alpn, read_frame, write_shared_frame,
};
use quinn::{Connection, Endpoint, Incoming, RecvStream, SendStream, VarInt};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::task::{Id, JoinSet};
use tokio::time::{sleep, timeout};

use crate::limits::{
    AdmissionLimits, Budget, CONTROL_TRAFFIC, PROBE_TRAFFIC, SOURCE_ADMISSION, SOURCE_RESUME,
};
use crate::room::{Admission, ProbeResponse, Room, RoomConfig, RoomError, RoomInput};
use crate::storage::{RoomStore, StorageError, WriteBehindConfig};

mod durability;
mod link;
mod node;
pub mod web;

use durability::Durability;
use link::Link;
pub use node::{NodeConfig, serve_node, serve_node_with_room_tokens, serve_node_with_wss};

const MAX_PENDING_HANDSHAKES: usize = 16;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const RESTART_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const RESTART_CLOSE_TIMEOUT: Duration = Duration::from_millis(500);
const EMPTY_ROOM_IDLE_NS: u64 = 2_000_000_000;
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
    /// The checkpoint thread could not start.
    #[error("could not start checkpoint worker: {0}")]
    StorageStart(#[source] io::Error),
    /// The checkpoint worker stopped before delivering its result.
    #[error("checkpoint worker stopped")]
    StorageStopped,
    /// The requested shutdown signal could not be read.
    #[error("could not read the shutdown signal: {0}")]
    Shutdown(#[source] io::Error),
    /// A shard's room actor stopped unexpectedly.
    #[error("room actor failed: {0}")]
    RoomTask(#[source] tokio::task::JoinError),
    /// Creating or accepting a browser listener failed.
    #[error("browser listener failed: {0}")]
    WebIo(#[source] io::Error),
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
        RoomIngress::Socket(endpoint),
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
    serve_persistent_with_policy(
        endpoint,
        room_id,
        config,
        store,
        WriteBehindConfig::default(),
        shutdown,
    )
    .await
}

/// Serves a room with a configurable crash-loss revision bound and checkpoint delay.
/// # Errors
/// Returns an error if recovery, checkpointing, the room or the shutdown signal fails.
pub async fn serve_persistent_with_policy(
    endpoint: Endpoint,
    room_id: RoomId,
    config: RoomConfig,
    store: RoomStore,
    policy: WriteBehindConfig,
    shutdown: impl Future<Output = io::Result<()>>,
) -> Result<(), QuicServerError> {
    serve_persistent_room(
        RoomIngress::Socket(endpoint),
        room_id,
        config,
        store,
        policy,
        shutdown,
    )
    .await
}

async fn serve_persistent_room(
    ingress: RoomIngress,
    room_id: RoomId,
    config: RoomConfig,
    store: RoomStore,
    policy: WriteBehindConfig,
    shutdown: impl Future<Output = io::Result<()>>,
) -> Result<(), QuicServerError> {
    let worker = durability::start(durability::Store::Single(store)).await?;
    let result = async {
        let (room, clock, durable) = worker
            .writer
            .open_room(room_id, config, policy, None)
            .await?
            .ok_or(RoomError::AdmissionDenied)?;
        serve_room(ingress, room, clock, config, Some(durable), shutdown).await
    }
    .await;
    let storage = worker.stop().await;
    result.and(storage)
}

fn actor_config(config: RoomConfig) -> RoomConfig {
    // The room owner processes a bounded asynchronous inbox directly.
    RoomConfig {
        inbox_capacity: 1,
        ..config
    }
}

enum RoomIngress {
    Socket(Endpoint),
    Browser(Box<web::Listener>),
    Routed {
        first: Option<Box<Handshake>>,
        recv: mpsc::Receiver<Handshake>,
    },
}

enum JoiningPeer {
    Incoming(Incoming),
    Routed(Handshake),
    Browser(web::Incoming),
}

impl RoomIngress {
    async fn accept(&mut self) -> Result<Option<JoiningPeer>, QuicServerError> {
        match self {
            Self::Socket(endpoint) => Ok(endpoint.accept().await.map(JoiningPeer::Incoming)),
            Self::Browser(listener) => listener
                .accept()
                .await
                .map(|peer| peer.map(JoiningPeer::Browser))
                .map_err(QuicServerError::WebIo),
            Self::Routed { first, recv } => Ok(match first.take() {
                Some(peer) => Some(JoiningPeer::Routed(*peer)),
                None => recv.recv().await.map(JoiningPeer::Routed),
            }),
        }
    }
}

async fn serve_room(
    mut ingress: RoomIngress,
    room: Room,
    clock: MonotonicClock,
    config: RoomConfig,
    durability: Option<Durability>,
    shutdown: impl Future<Output = io::Result<()>>,
) -> Result<(), QuicServerError> {
    let capacity = config.inbox_capacity.clamp(1, Semaphore::MAX_PERMITS);
    let max_tasks = config.max_members.saturating_add(MAX_PENDING_HANDSHAKES);
    let (sender, mut events) = mpsc::channel(capacity);
    let mut driver = Driver {
        room,
        clock,
        members: HashMap::new(),
        source_admissions: AdmissionLimits::new(SOURCE_ADMISSION),
        source_resumes: AdmissionLimits::new(SOURCE_RESUME),
        durability,
    };
    let mut workers = JoinSet::new();
    let restarting_peers = Arc::new(AtomicBool::new(false));
    let mut idle_at = None;
    tokio::pin!(shutdown);
    let restarting = loop {
        let now = HostTime(driver.clock.now_ns());
        if let RoomIngress::Routed { first: None, recv } = &mut ingress
            && workers.is_empty()
            && !driver.room.has_members()
            && recv.is_empty()
        {
            let due = *idle_at.get_or_insert(HostTime(now.0.saturating_add(EMPTY_ROOM_IDLE_NS)));
            if due <= now {
                // The route remains registered until its final write finishes.
                // A handshake racing retirement can retry once it is removed.
                reject_pending(recv, ADMISSION_RATE_LIMITED_CLOSE_CODE, b"room is retiring").await;
                driver.checkpoint().await?;
                break false;
            }
        } else {
            idle_at = None;
        }
        let timer_wait = driver.timer_wait(now, idle_at);
        if timer_wait == Some(Duration::ZERO) {
            driver.advance(&mut events, None, now).await?;
            continue;
        }
        tokio::select! {
            signal = &mut shutdown => {
                signal.map_err(QuicServerError::Shutdown)?;
                restarting_peers.store(true, Ordering::Release);
                break true;
            }
            () = wait_for_timer(timer_wait) => {
                driver.advance(&mut events, None, HostTime(driver.clock.now_ns())).await?;
            }
            incoming = ingress.accept() => {
                let Some(incoming) = incoming? else {
                    break false;
                };
                if workers.len() < max_tasks {
                    spawn_connection(
                        &mut workers, incoming, sender.clone(), driver.clock.clone(), Arc::clone(&restarting_peers),
                    );
                } else {
                    match incoming {
                        JoiningPeer::Incoming(incoming) => incoming.refuse(),
                        JoiningPeer::Routed(peer) => peer.reject(ADMISSION_RATE_LIMITED_CLOSE_CODE, b"room is busy"),
                        JoiningPeer::Browser(peer) => peer.refuse(),
                    }
                }
            }
            Some(event) = events.recv() => {
                driver.advance(&mut events, Some(event), HostTime(driver.clock.now_ns())).await?;
            }
            Some(result) = workers.join_next_with_id(), if !workers.is_empty() => {
                let task = match result {
                    Ok((task, ())) => task,
                    Err(error) => error.id(),
                };
                let now = HostTime(driver.clock.now_ns());
                if driver.room.next_election_at().is_some_and(|deadline| deadline <= now) {
                    driver.advance(&mut events, None, now).await?;
                }
                driver.disconnect(task, now).await?;
            }
        }
    };
    if restarting && driver.durability.is_some() {
        driver
            .settle_before_restart(HostTime(driver.clock.now_ns()))
            .await?;
        driver.announce_restart()?;
        let _ = timeout(RESTART_DRAIN_TIMEOUT, async {
            while workers.join_next().await.is_some() {}
        })
        .await;
        let code = VarInt::from_u32(RESTART_CLOSE_CODE);
        match &ingress {
            RoomIngress::Socket(endpoint) => endpoint.close(code, b"service restart"),
            RoomIngress::Routed { .. } | RoomIngress::Browser(_) => {
                for peer in driver.members.values() {
                    peer.connection
                        .close(RESTART_CLOSE_CODE, b"service restart");
                }
            }
        }
        // WSS application closes are written by the connection worker.
        if !matches!(ingress, RoomIngress::Socket(_)) {
            let _ = timeout(RESTART_CLOSE_TIMEOUT, async {
                while workers.join_next().await.is_some() {}
            })
            .await;
        }
        workers.shutdown().await;
        if let RoomIngress::Socket(endpoint) = ingress {
            endpoint.wait_idle().await;
        } else if let RoomIngress::Browser(listener) = ingress {
            listener.finish().await;
        }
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
        source: IpAddr,
        connection: Link,
        envelope: ClientEnvelope,
        admission: Option<Admission>,
        accepted: oneshot::Sender<Result<Budget, RoomError>>,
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
        destination: oneshot::Sender<Outbound>,
    },
}

enum Outbound {
    Control(Arc<[u8]>),
    Probe(ProbeResponse),
}

struct Peer {
    client_id: ClientId,
    connection: Link,
    writer: Option<oneshot::Sender<Outbound>>,
    stream_probe: Option<ProbeResponse>,
    restart: Option<oneshot::Sender<RestartFrames>>,
}

struct Driver {
    room: Room,
    clock: MonotonicClock,
    members: HashMap<Id, Peer>,
    source_admissions: AdmissionLimits<IpAddr>,
    source_resumes: AdmissionLimits<IpAddr>,
    durability: Option<Durability>,
}

impl Driver {
    fn timer_wait(&self, now: HostTime, idle_at: Option<HostTime>) -> Option<Duration> {
        self.room
            .next_tick_at()
            .into_iter()
            .chain(self.durability.as_ref().and_then(Durability::due_at))
            .chain(idle_at)
            .min()
            .map(|deadline| Duration::from_nanos(deadline.0.saturating_sub(now.0)))
    }

    async fn settle_before_restart(&mut self, now: HostTime) -> Result<(), QuicServerError> {
        self.sample_deputies();
        // Apply observed departures before taking the snapshot. No queued
        // client intent is processed once the shutdown signal has won.
        let leaving_host = self.members.iter().find_map(|(&task, peer)| {
            (self.room.is_host(peer.client_id) && peer.connection.explicitly_left()).then_some(task)
        });
        if let Some(task) = leaving_host {
            self.disconnect(task, now).await?;
        }
        let departed: Vec<_> = self
            .members
            .iter()
            .filter_map(|(&task, peer)| peer.connection.ended().then_some(task))
            .collect();
        for task in departed {
            self.disconnect(task, now).await?;
        }
        self.room.handle(RoomInput::Tick { now })?;
        self.checkpoint().await
    }

    async fn checkpoint(&mut self) -> Result<(), QuicServerError> {
        if let Some(durability) = &mut self.durability {
            durability.commit(&mut self.room, &self.clock).await?;
        }
        Ok(())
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

    async fn advance(
        &mut self,
        events: &mut mpsc::Receiver<Event>,
        event: Option<Event>,
        now: HostTime,
    ) -> Result<(), QuicServerError> {
        if self
            .room
            .next_election_at()
            .is_none_or(|deadline| deadline > now)
        {
            return match event {
                Some(event) => self.dispatch(event, now).await,
                None => self.tick(now).await,
            };
        }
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
        let mut deferred = Vec::with_capacity(pending.len());
        while let Some(deadline) = self
            .room
            .next_election_at()
            .filter(|deadline| *deadline <= now)
        {
            let before_deadline = HostTime(deadline.0.saturating_sub(1));
            for event in pending.drain(..) {
                match &event {
                    Event::Control { received_at, .. } | Event::Probe { received_at, .. }
                        if *received_at < deadline =>
                    {
                        self.dispatch(event, before_deadline).await?
                    }
                    _ => deferred.push(event),
                }
            }
            std::mem::swap(&mut pending, &mut deferred);
            // Readiness can move maturity to another member's deadline.
            // Process inputs before that deadline before electing anyone.
            if self.room.next_election_at() != Some(deadline) {
                continue;
            }
            let explicit_host = self.members.iter().find_map(|(&task, peer)| {
                (self.room.is_host(peer.client_id) && peer.connection.explicitly_left())
                    .then_some(task)
            });
            if let Some(task) = explicit_host {
                self.disconnect(task, deadline).await?;
            } else {
                self.sample_deputies();
                self.tick(deadline).await?;
            }
        }
        self.tick(now).await?;
        for event in pending {
            self.dispatch(event, now).await?;
        }
        Ok(())
    }

    async fn tick(&mut self, now: HostTime) -> Result<(), QuicServerError> {
        self.room.handle(RoomInput::Tick { now })?;
        self.publish().await
    }

    fn sample_deputies(&mut self) {
        for peer in self.members.values() {
            if peer.connection.ended() {
                self.room.mark_offline(peer.client_id);
            } else if let Some(rtt) = peer.connection.rtt() {
                self.room.update_rtt(peer.client_id, rtt);
            }
        }
    }

    async fn dispatch(&mut self, event: Event, now: HostTime) -> Result<(), QuicServerError> {
        match event {
            Event::Join {
                task,
                client_id,
                source,
                connection,
                envelope,
                admission,
                accepted,
                restart,
            } => {
                if accepted.is_closed() || connection.ended() {
                    return Ok(());
                }
                // The connection completed its QUIC handshake before Join,
                // so an unvalidated source cannot spend an IP's allowance.
                let resume = admission
                    .as_ref()
                    .and_then(|admission| admission.proof.resume);
                let budget = if self.room.verified_resume(client_id, resume, now).is_some() {
                    &mut self.source_resumes
                } else {
                    &mut self.source_admissions
                };
                if !budget.take(source, now) {
                    let _ = accepted.send(Err(RoomError::AdmissionRateLimited));
                    return Ok(());
                }
                let control_budget = match self
                    .room
                    .admit_connection(client_id, envelope, admission, now)
                {
                    Ok(budget) => budget,
                    Err(error) => {
                        let _ = accepted.send(Err(error));
                        return self.persist().await;
                    }
                };
                let prior = self
                    .members
                    .iter()
                    .find_map(|(&id, peer)| (peer.client_id == client_id).then_some(id));
                if let Some(prior) = prior
                    && let Some(old) = self.members.remove(&prior)
                {
                    old.connection
                        .close(SUPERSEDED_CLOSE_CODE, b"room connection replaced");
                }
                self.members.insert(
                    task,
                    Peer {
                        client_id,
                        connection,
                        writer: None,
                        stream_probe: None,
                        restart: Some(restart),
                    },
                );
                if accepted.send(Ok(control_budget)).is_err() {
                    return self.disconnect(task, now).await;
                }
                self.publish().await?;
            }
            Event::Control {
                task,
                envelope,
                received_at,
            } => {
                let Some(peer) = self.members.get(&task) else {
                    return Ok(());
                };
                if peer.connection.ended() {
                    return self.disconnect(task, now).await;
                }
                if let Err(error) = self
                    .room
                    .message(peer.client_id, envelope, received_at, now)
                {
                    if matches!(error, RoomError::ControlRateLimited) {
                        peer.connection.close(
                            CONTROL_RATE_LIMITED_CLOSE_CODE,
                            b"room control rate limited",
                        );
                    } else {
                        peer.connection.close(1, b"invalid LMP connection");
                    }
                    return self.disconnect(task, now).await;
                }
                self.publish().await?;
            }
            Event::Probe {
                task,
                envelope,
                received_at,
                request_len,
            } => {
                if let Some(peer) = self.members.get_mut(&task)
                    && let Some(response) =
                        self.room
                            .receive_probe(peer.client_id, envelope, request_len, received_at)
                {
                    if matches!(peer.connection, Link::Socket(_)) {
                        // An old pending probe can be dropped behind reliable controls.
                        peer.stream_probe = Some(response);
                        Self::flush_peer(&mut self.room, peer);
                    } else if let Ok(Some(frame)) = response.encode(HostTime(self.clock.now_ns())) {
                        peer.connection.send_datagram(frame);
                    }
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

    async fn disconnect(&mut self, task: Id, now: HostTime) -> Result<(), QuicServerError> {
        if let Some(peer) = self.members.remove(&task) {
            let explicit = peer.connection.explicitly_left();
            if explicit && self.room.is_host(peer.client_id) {
                self.sample_deputies();
            }
            self.room.transport_closed(peer.client_id, now, explicit)?;
            self.publish().await?;
        }
        Ok(())
    }

    async fn publish(&mut self) -> Result<(), QuicServerError> {
        self.persist().await?;
        for peer in self.members.values_mut() {
            Self::flush_peer(&mut self.room, peer);
        }
        Ok(())
    }

    async fn persist(&mut self) -> Result<(), QuicServerError> {
        if let Some(durability) = &mut self.durability {
            durability
                .before_publish(&mut self.room, &self.clock)
                .await?;
        }
        Ok(())
    }

    fn flush_peer(room: &mut Room, peer: &mut Peer) {
        let Some(writer) = peer.writer.take() else {
            return;
        };
        if writer.is_closed() {
            return;
        }
        let next = room
            .pop_for(peer.client_id)
            .map(Outbound::Control)
            .or_else(|| peer.stream_probe.take().map(Outbound::Probe));
        if let Some(frame) = next {
            let _ = writer.send(frame);
        } else {
            peer.writer = Some(writer);
        }
    }
}

async fn wait_for_timer(delay: Option<Duration>) {
    match delay {
        Some(delay) => sleep(delay).await,
        None => pending().await,
    }
}

fn spawn_connection(
    workers: &mut JoinSet<()>,
    incoming: JoiningPeer,
    sender: mpsc::Sender<Event>,
    clock: MonotonicClock,
    restarting: Arc<AtomicBool>,
) {
    // Allocate the task for the selected transport and handshake stage.
    match incoming {
        JoiningPeer::Incoming(incoming) => workers.spawn(async move {
            if let Ok(Some(peer)) = timeout(HANDSHAKE_TIMEOUT, handshake(incoming)).await {
                run_native_connection(peer.hello, peer.streams, sender, clock, restarting).await;
            }
        }),
        JoiningPeer::Routed(peer) => match peer.streams {
            Streams::Native(streams) => workers.spawn(run_native_connection(
                peer.hello, streams, sender, clock, restarting,
            )),
            Streams::Browser(socket) => {
                workers.spawn(socket.run(peer.hello, sender, clock, restarting))
            }
        },
        JoiningPeer::Browser(peer) => {
            workers.spawn(web::run_connection(peer, sender, clock, restarting))
        }
    };
}

async fn run_native_connection(
    hello: PeerHello,
    streams: NativeStreams,
    sender: mpsc::Sender<Event>,
    clock: MonotonicClock,
    restarting: Arc<AtomicBool>,
) {
    let task = tokio::task::id();
    let NativeStreams {
        connection,
        send,
        recv,
    } = streams;
    let Some((control_budget, draining)) = admit_peer(hello, &sender, task).await else {
        return;
    };
    // The read and write futures are created once. A partly consumed frame
    // is abandoned only when the connection itself is being closed.
    tokio::select! {
        () = read_control(recv, &clock, &sender, task, control_budget) => {}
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

struct PeerHello {
    link: Link,
    client_id: ClientId,
    source: IpAddr,
    envelope: ClientEnvelope,
    admission: Option<Admission>,
}

async fn admit_peer(
    hello: PeerHello,
    sender: &mpsc::Sender<Event>,
    task: Id,
) -> Option<(Budget, oneshot::Receiver<RestartFrames>)> {
    let (accepted, result) = oneshot::channel();
    let (restart, draining) = oneshot::channel();
    sender
        .send(Event::Join {
            task,
            client_id: hello.client_id,
            source: hello.source,
            connection: hello.link.clone(),
            envelope: hello.envelope,
            admission: hello.admission,
            accepted,
            restart,
        })
        .await
        .ok()?;
    // Cancelling here could abandon an already installed replacement.
    match result.await.ok()? {
        Ok(budget) => return Some((budget, draining)),
        Err(RoomError::ResumeExpired) => hello
            .link
            .close(RESUME_EXPIRED_CLOSE_CODE, b"room membership expired"),
        Err(RoomError::AdmissionRateLimited) => hello.link.close(
            ADMISSION_RATE_LIMITED_CLOSE_CODE,
            b"room admission rate limited",
        ),
        Err(_) => hello.link.close(1, b"invalid LMP connection"),
    }
    None
}

struct NativeStreams {
    connection: Connection,
    send: SendStream,
    recv: RecvStream,
}

enum Streams {
    Native(NativeStreams),
    Browser(Box<web::Accepted>),
}

// Keep the single-room native listener's worker specialized to QUIC.
struct Handshake<S = Streams> {
    hello: PeerHello,
    streams: S,
    room: Option<RoomId>,
}

impl Handshake {
    fn reject(self, code: u32, reason: &'static [u8]) {
        self.hello.link.close(code, reason);
        if let Streams::Browser(socket) = self.streams {
            socket.reject();
        }
    }
}

impl From<Handshake<NativeStreams>> for Handshake {
    fn from(peer: Handshake<NativeStreams>) -> Self {
        Self {
            hello: peer.hello,
            streams: Streams::Native(peer.streams),
            room: peer.room,
        }
    }
}

async fn reject_pending(recv: &mut mpsc::Receiver<Handshake>, code: u32, reason: &'static [u8]) {
    recv.close();
    while let Some(peer) = recv.recv().await {
        peer.reject(code, reason);
    }
}

async fn handshake(incoming: Incoming) -> Option<Handshake<NativeStreams>> {
    let source = incoming.remote_address().ip().to_canonical();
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
    if hello.clock_req.transport != ProbeTransport::Datagram
        || hello.clock_req.max_probe_hz == 0
        || !Room::supports_hello(hello)
    {
        close_protocol(&connection);
        return None;
    }
    let supports = |extension| hello.caps.extensions.iter().any(|name| name == extension);
    let version = (envelope.epoch, envelope.rev);
    let admission = if supports(MEMBERSHIP_EXTENSION) {
        let proof = handshake_extension(&mut recv, version)
            .await
            .as_ref()
            .and_then(MembershipProof::from_extension);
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
    let room = if supports(ROOM_ROUTE_EXTENSION) {
        let Some(room) = handshake_extension(&mut recv, version)
            .await
            .and_then(decode_room_route)
        else {
            close_protocol(&connection);
            return None;
        };
        Some(room)
    } else {
        None
    };

    Some(Handshake {
        hello: PeerHello {
            link: Link::Native(connection.clone()),
            client_id: hello.client_id,
            source,
            envelope,
            admission,
        },
        streams: NativeStreams {
            connection,
            send,
            recv,
        },
        room,
    })
}

async fn handshake_extension(recv: &mut RecvStream, version: (Epoch, Rev)) -> Option<Extension> {
    let frame = read_frame(recv).await.ok().flatten()?;
    let envelope = decode::<ClientMessage>(&frame).ok()?;
    if (envelope.epoch, envelope.rev) != version {
        return None;
    }
    match envelope.body {
        ClientMessage::Extension(extension) => Some(extension),
        _ => None,
    }
}

async fn read_control(
    mut recv: RecvStream,
    clock: &MonotonicClock,
    sender: &mpsc::Sender<Event>,
    task: Id,
    mut budget: Budget,
) {
    loop {
        let delay = budget.wait_ns(CONTROL_TRAFFIC, HostTime(clock.now_ns()));
        if delay != 0 {
            sleep(Duration::from_nanos(delay)).await;
            continue;
        }
        let Ok(Some(bytes)) = read_frame(&mut recv).await else {
            return;
        };
        let received_at = HostTime(clock.now_ns());
        let _ = budget.take(CONTROL_TRAFFIC, received_at);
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
                received_at,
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
    let mut budget = Budget::default();
    while let Ok(bytes) = connection.read_datagram().await {
        let received_at = HostTime(clock.now_ns());
        if budget.take(PROBE_TRAFFIC, received_at)
            && let Some(envelope) = decode_probe_datagram(&bytes)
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
        let Some(Outbound::Control(frame)) = frame else {
            return;
        };
        if !matches!(
            timeout(CONTROL_WRITE_TIMEOUT, write_shared_frame(&mut send, frame)).await,
            Ok(Ok(()))
        ) {
            return;
        }
    }
}

async fn finish_control(send: &mut SendStream, frames: RestartFrames) {
    for frame in frames {
        if write_shared_frame(send, frame).await.is_err() {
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
