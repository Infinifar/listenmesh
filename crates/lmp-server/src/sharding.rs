//! Consistent placement and offline migration of native QUIC rooms.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::SocketAddr;

use lmp_core::message::RoomId;
use ring::digest::{Context, SHA256};

pub use crate::storage::catalog::{ROUTING_FILE, RebalanceReport, ShardNode, rebalance};

const VIRTUAL_POINTS: u16 = 256;
const MAX_NODES: usize = 256;
pub(crate) const MAX_TOPOLOGY_BYTES: usize = 65_536;

/// The input routing table could not be used.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TopologyError {
    /// A line did not contain a valid node ID and advertised socket address.
    #[error("invalid node ID or UDP address on routing line {0}")]
    InvalidLine(usize),
    /// Two routing lines name the same node.
    #[error("duplicate node ID {0:?}")]
    DuplicateNode(String),
    /// Two nodes advertise the same UDP socket address.
    #[error("duplicate node address {0}")]
    DuplicateAddress(SocketAddr),
    /// The routing table had no nodes, too many nodes, or was too large.
    #[error("routing table must have 1–256 nodes and be no larger than 64 KiB")]
    Size,
}

/// Stable node identities, advertised UDP addresses and their hash ring.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Topology {
    nodes: Vec<(String, SocketAddr)>,
    points: Vec<(u64, usize)>,
}

impl Topology {
    /// Parses one `node-id address:port` entry per line. Comments start with `#`.
    /// # Errors
    /// Returns an error for malformed, duplicate, empty or oversized routing input.
    pub fn parse(text: &str) -> Result<Self, TopologyError> {
        if text.len() > MAX_TOPOLOGY_BYTES {
            return Err(TopologyError::Size);
        }
        let mut nodes = BTreeMap::new();
        let mut addresses = BTreeSet::new();
        for (line, row) in text.lines().enumerate() {
            let entry = row.split('#').next().unwrap_or_default();
            let mut fields = entry.split_whitespace();
            let Some(id) = fields.next() else { continue };
            let invalid = || TopologyError::InvalidLine(line + 1);
            let address: SocketAddr = fields
                .next()
                .ok_or_else(invalid)?
                .parse()
                .map_err(|_| invalid())?;
            if !valid_node_id(id)
                || address.port() == 0
                || address.ip().is_unspecified()
                || fields.next().is_some()
            {
                return Err(invalid());
            }
            if nodes.insert(id.to_owned(), address).is_some() {
                return Err(TopologyError::DuplicateNode(id.into()));
            }
            if !addresses.insert(address) {
                return Err(TopologyError::DuplicateAddress(address));
            }
        }
        if !(1..=MAX_NODES).contains(&nodes.len()) {
            return Err(TopologyError::Size);
        }
        let nodes: Vec<_> = nodes.into_iter().collect();
        let mut points = Vec::with_capacity(nodes.len() * usize::from(VIRTUAL_POINTS));
        for (index, (node, _)) in nodes.iter().enumerate() {
            for virtual_index in 0..VIRTUAL_POINTS {
                points.push((
                    placement(b"node\0", node.as_bytes(), &virtual_index.to_be_bytes()),
                    index,
                ));
            }
        }
        points.sort_unstable();
        Ok(Self { nodes, points })
    }

    /// Returns the stable ID and address of the node assigned to this room.
    #[must_use]
    pub fn owner(&self, room: &RoomId) -> (&str, SocketAddr) {
        let hash = placement(b"room\0", room.0.as_bytes(), &[]);
        let index = self.points.partition_point(|(point, _)| *point < hash) % self.points.len();
        let (node, address) = &self.nodes[self.points[index].1];
        (node, *address)
    }

    /// Enumerates the nodes in stable ID order.
    pub fn nodes(&self) -> impl Iterator<Item = (&str, SocketAddr)> {
        self.nodes
            .iter()
            .map(|(node, address)| (node.as_str(), *address))
    }
}

impl fmt::Display for Topology {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (node, address) in self.nodes() {
            writeln!(f, "{node} {address}")?;
        }
        Ok(())
    }
}

fn valid_node_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
}

fn placement(domain: &[u8], key: &[u8], suffix: &[u8]) -> u64 {
    let mut hash = Context::new(&SHA256);
    hash.update(domain);
    hash.update(key);
    hash.update(suffix);
    let mut first = [0; 8];
    first.copy_from_slice(&hash.finish().as_ref()[..8]);
    u64::from_be_bytes(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adding_a_node_moves_only_its_new_share_of_rooms() -> Result<(), TopologyError> {
        let original = Topology::parse("alpha 127.0.0.1:4311\nbeta 127.0.0.1:4312\n")?;
        let expanded =
            Topology::parse("beta 127.0.0.1:4512\ngamma 127.0.0.1:4313\nalpha 127.0.0.1:4311\n")?;
        let mut moved = 0;
        for i in 0..1_000 {
            let room = RoomId(format!("room-{i}"));
            if original.owner(&room).0 != expanded.owner(&room).0 {
                assert_eq!(expanded.owner(&room).0, "gamma");
                moved += 1;
            }
        }
        assert!((250..450).contains(&moved), "moved {moved} rooms");
        assert_eq!(original.owner(&RoomId("moved-room".into())).0, "beta");
        assert_eq!(original.owner(&RoomId("other-room".into())).0, "alpha");
        Ok(())
    }
}
