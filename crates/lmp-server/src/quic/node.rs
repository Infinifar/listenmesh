//! Dispatch a node's QUIC and optional WSS listeners to independent room actors on this node.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use lmp_core::clock::MonotonicClock;
use lmp_core::message::RoomId;
use lmp_core::time::HostTime;
use lmp_quic::{
    ADMISSION_RATE_LIMITED_CLOSE_CODE, MembershipProof, MembershipSecret, RESTART_CLOSE_CODE,
    RESUME_EXPIRED_CLOSE_CODE, ROOM_UNAVAILABLE_CLOSE_CODE, WRONG_NODE_CLOSE_CODE,
};
use quinn::{Endpoint, VarInt};
use tokio::sync::{mpsc, watch};
use tokio::task::{Id, JoinSet};
use tokio::time::timeout;

use super::durability::{self, Store, Writer};
use super::{
    HANDSHAKE_TIMEOUT, Handshake, QuicServerError, RoomIngress, handshake, reject_pending,
    serve_room, web,
};
use crate::limits::{AdmissionLimits, SOURCE_ADMISSION};
use crate::room::RoomConfig;
use crate::sharding::{ShardNode, Topology};
use crate::storage::WriteBehindConfig;

pub(super) const MAX_PENDING_NODE_HANDSHAKES: usize = 128;
const ROOM_JOIN_INBOX: usize = 16;

struct Route {
    queue: mpsc::Sender<Handshake>,
    active: Arc<AtomicBool>,
}

/// Operating bounds for a sharded listener.
#[derive(Clone, Copy, Debug)]
pub struct NodeConfig {
    /// Maximum number of active room actors on the node.
    pub max_rooms: usize,
    /// The same membership, buffer and admission policy for each room.
    pub room: RoomConfig,
    /// The checkpoint owner's revision and time bounds for each room.
    pub write_behind: WriteBehindConfig,
}

impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            max_rooms: 10_000,
            room: RoomConfig::default(),
            write_behind: WriteBehindConfig::default(),
        }
    }
}

/// Accepts native QUIC rooms assigned to this node by its leased topology.
/// The caller configures the endpoint with the node's TLS identity. Shutdown
/// commits and drains the active rooms before releasing the catalog lease.
/// # Errors
/// Returns an error if node storage or shutdown fails. Room errors during
/// normal service are isolated to their routes and counted in metrics.
pub async fn serve_node(
    endpoint: Endpoint,
    node: ShardNode,
    config: NodeConfig,
    shutdown: impl Future<Output = io::Result<()>>,
) -> Result<(), QuicServerError> {
    serve_node_inner(endpoint, node, config, None, None, shutdown).await
}

/// Accepts QUIC and WSS peers through one dispatcher, catalog lease and set
/// of room actors. All listener addresses share the same admission budgets.
/// # Errors
/// Returns an error on node storage or shutdown failure. An accept error
/// temporarily backs off just the affected WSS listener.
pub async fn serve_node_with_wss(
    endpoint: Endpoint,
    node: ShardNode,
    config: NodeConfig,
    wss: web::NodeListener,
    shutdown: impl Future<Output = io::Result<()>>,
) -> Result<(), QuicServerError> {
    serve_node_inner(endpoint, node, config, Some(wss), None, shutdown).await
}

/// Serve only the listed rooms. Each room's token replaces the default
/// fresh-join token for all listeners. An empty map denies every room.
/// Restart with a new map to change admission. Existing resume proofs stay
/// valid for listed rooms until their normal expiry.
/// # Errors
/// Returns an error if node storage or shutdown fails.
pub async fn serve_node_with_room_tokens(
    endpoint: Endpoint,
    node: ShardNode,
    config: NodeConfig,
    wss: Option<web::NodeListener>,
    tokens: HashMap<RoomId, MembershipSecret>,
    shutdown: impl Future<Output = io::Result<()>>,
) -> Result<(), QuicServerError> {
    serve_node_inner(endpoint, node, config, wss, Some(tokens), shutdown).await
}

struct NodePolicy {
    defaults: NodeConfig,
    tokens: Option<HashMap<RoomId, MembershipSecret>>,
}

impl NodePolicy {
    fn for_room(&self, room: &RoomId) -> Option<NodeConfig> {
        let mut config = self.defaults;
        if let Some(tokens) = &self.tokens {
            config.room.join_token = Some(*tokens.get(room)?);
        }
        Some(config)
    }
}

async fn serve_node_inner(
    endpoint: Endpoint,
    node: ShardNode,
    config: NodeConfig,
    wss: Option<web::NodeListener>,
    tokens: Option<HashMap<RoomId, MembershipSecret>>,
    shutdown: impl Future<Output = io::Result<()>>,
) -> Result<(), QuicServerError> {
    let id = node.id.clone();
    let topology = node.topology.clone();
    let worker = durability::start(Store::Node(node)).await?;
    let result = dispatch_rooms(
        endpoint,
        &id,
        &topology,
        NodePolicy {
            defaults: config,
            tokens,
        },
        &worker.writer,
        wss,
        shutdown,
    )
    .await;
    let storage = worker.stop().await;
    result.and(storage)
}

async fn dispatch_rooms(
    endpoint: Endpoint,
    node: &str,
    topology: &Topology,
    policy: NodePolicy,
    writer: &Writer,
    mut wss: Option<web::NodeListener>,
    shutdown: impl Future<Output = io::Result<()>>,
) -> Result<(), QuicServerError> {
    let mut routes = HashMap::<RoomId, Route>::new();
    let mut peers = JoinSet::<Option<Handshake>>::new();
    // Rejected WSS peers need a short async write to convey their close code.
    // Give them a bounded queue and charge every write to the handshake cap.
    let (reject, mut rejected) = mpsc::channel::<web::Rejected>(MAX_PENDING_NODE_HANDSHAKES);
    let mut rooms = JoinSet::new();
    let mut room_tasks = HashMap::<Id, RoomId>::new();
    let cold_opens = MonotonicClock::new();
    let mut opening_limits = AdmissionLimits::new(SOURCE_ADMISSION);
    let (stop, stopping) = watch::channel(false);
    tokio::pin!(shutdown);
    let mut result = loop {
        tokio::select! {
            signal = &mut shutdown => break signal.map_err(QuicServerError::Shutdown),
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break Ok(()) };
                if peers.len() < MAX_PENDING_NODE_HANDSHAKES {
                    peers.spawn(async { timeout(HANDSHAKE_TIMEOUT, handshake(incoming)).await.ok().flatten().map(Into::into) });
                } else {
                    metrics::counter!("listenmesh_node_handshake_refusals_total", "transport" => "quic").increment(1);
                    incoming.refuse();
                }
            }
            incoming = async {
                match &mut wss {
                    Some(listener) => listener.accept().await,
                    None => std::future::pending().await,
                }
            } => {
                if peers.len() < MAX_PENDING_NODE_HANDSHAKES {
                    peers.spawn(incoming.handshake(reject.clone()));
                } else {
                    metrics::counter!("listenmesh_node_handshake_refusals_total", "transport" => "wss").increment(1);
                }
            }
            Some(peer) = rejected.recv(), if peers.len() < MAX_PENDING_NODE_HANDSHAKES => {
                peers.spawn(async move { peer.flush().await; None });
            }
            result = peers.join_next(), if !peers.is_empty() => {
                let Some(Ok(Some(mut peer))) = result else { continue };
                let Some(room) = peer.room.take() else {
                    peer.reject(1, b"missing LMP room route");
                    continue;
                };
                // Resolve the same admission policy before revealing ownership,
                // accepting a resume or creating an actor for either transport.
                let Some(config) = policy.for_room(&room) else {
                    peer.reject(1, b"invalid LMP connection");
                    continue;
                };
                let owner = topology.owner(&room).0 == node;
                let proof = peer.proof();
                // A resume-only proof can be validated only on the owner. Do
                // not reveal a protected route or expire a secret elsewhere.
                if let Some(required) = config.room.join_token
                    && !proof.join.is_some_and(|offered| required.matches(&offered))
                    && (!owner || proof.resume.is_none())
                {
                    peer.reject(1, b"invalid LMP connection");
                    continue;
                }
                if !owner {
                    peer.reject(WRONG_NODE_CLOSE_CODE, b"room assigned to another node");
                    continue;
                }
                if let Some(route) = routes.get(&room) {
                    if !route.active.load(Ordering::Acquire)
                        && !opening_limits.take(peer.hello.source, HostTime(cold_opens.now_ns()))
                    {
                        busy(peer);
                        continue;
                    }
                    if let Err(error) = route.queue.try_send(peer) {
                        busy(error.into_inner());
                    }
                    continue;
                }
                if routes.len() >= config.max_rooms
                    || !opening_limits.take(peer.hello.source, HostTime(cold_opens.now_ns()))
                {
                    busy(peer);
                    continue;
                }
                let (queue, recv) = mpsc::channel(ROOM_JOIN_INBOX);
                let active = Arc::new(AtomicBool::new(false));
                routes.insert(room.clone(), Route { queue, active: Arc::clone(&active) });
                let writer = writer.clone();
                let stopping = stopping.clone();
                let room_id = room.clone();
                let task = rooms.spawn(async move { open_routed_room(&room_id, peer, recv, writer, config, stopping, active).await });
                room_tasks.insert(task.id(), room);
            }
            Some(completed) = rooms.join_next_with_id(), if !rooms.is_empty() => {
                let (task, outcome) = match completed {
                    Ok((task, outcome)) => (task, outcome),
                    Err(error) => (error.id(), Err(QuicServerError::RoomTask(error))),
                };
                if let Some(room) = room_tasks.remove(&task) {
                    routes.remove(&room);
                }
                if matches!(&outcome, Err(QuicServerError::StorageStopped)) {
                    break outcome;
                }
                if outcome.is_err() {
                    metrics::counter!("listenmesh_room_actor_failures_total").increment(1);
                }
            }
        }
    };
    drop(wss);
    drop(rejected);
    peers.shutdown().await;
    stop.send_replace(true);
    while let Some(completed) = rooms.join_next().await {
        let finished = completed
            .map_err(QuicServerError::RoomTask)
            .and_then(|value| value);
        result = result.and(finished);
    }
    endpoint.close(VarInt::from_u32(RESTART_CLOSE_CODE), b"service restart");
    endpoint.wait_idle().await;
    result
}

async fn open_routed_room(
    id: &RoomId,
    first: Handshake,
    mut recv: mpsc::Receiver<Handshake>,
    writer: Writer,
    config: NodeConfig,
    mut stopping: watch::Receiver<bool>,
    active: Arc<AtomicBool>,
) -> Result<(), QuicServerError> {
    let stop = async move {
        stopping
            .wait_for(|&value| value)
            .await
            .map_err(io::Error::other)?;
        Ok(())
    };
    let mut first = Some(first);
    while let Some(peer) = first.take().or_else(|| recv.try_recv().ok()) {
        if peer.hello.link.ended() {
            continue;
        }
        let proof = peer.proof();
        let restored = writer
            .open_room(
                id.clone(),
                config.room,
                config.write_behind,
                Some((peer.hello.client_id, proof)),
            )
            .await;
        let restored = match restored {
            Ok(value) => value,
            Err(error) => {
                let reason = b"room state unavailable";
                peer.reject(ROOM_UNAVAILABLE_CLOSE_CODE, reason);
                reject_pending(&mut recv, ROOM_UNAVAILABLE_CLOSE_CODE, reason).await;
                return Err(error);
            }
        };
        if let Some((room, clock, durable)) = restored {
            drop(writer);
            active.store(true, Ordering::Release);
            let ingress = RoomIngress::Routed {
                first: Some(Box::new(peer)),
                recv,
            };
            return serve_room(ingress, room, clock, config.room, Some(durable), stop).await;
        }
        if proof.resume.is_some() {
            peer.reject(RESUME_EXPIRED_CLOSE_CODE, b"room membership expired");
        } else {
            peer.reject(1, b"invalid LMP connection");
        }
    }
    reject_pending(
        &mut recv,
        ADMISSION_RATE_LIMITED_CLOSE_CODE,
        b"room is retiring",
    )
    .await;
    Ok(())
}

impl Handshake {
    fn proof(&self) -> MembershipProof {
        self.hello
            .admission
            .as_ref()
            .map_or(MembershipProof::default(), |admission| admission.proof)
    }
}

fn busy(peer: Handshake) {
    peer.reject(ADMISSION_RATE_LIMITED_CLOSE_CODE, b"room or node is busy");
}

#[cfg(test)]
mod tests {
    use super::{HashMap, MembershipSecret, NodeConfig, NodePolicy, RoomId};

    #[test]
    fn scoped_admission_never_falls_back_to_shared_token() {
        let room = RoomId("listed".into());
        let shared = MembershipSecret::new([1; 32]);
        let scoped = MembershipSecret::new([2; 32]);
        let mut defaults = NodeConfig::default();
        defaults.room.join_token = Some(shared);
        let mut policy = NodePolicy {
            defaults,
            tokens: Some(HashMap::new()),
        };
        assert!(policy.for_room(&room).is_none());
        policy.tokens = Some(HashMap::from([(room.clone(), scoped)]));
        assert!(policy.for_room(&RoomId("other".into())).is_none());
        assert!(
            policy
                .for_room(&room)
                .and_then(|c| c.room.join_token)
                .is_some_and(|token| token.matches(&scoped))
        );
        policy.tokens = None;
        assert!(
            policy
                .for_room(&room)
                .and_then(|c| c.room.join_token)
                .is_some_and(|token| token.matches(&shared))
        );
    }
}
