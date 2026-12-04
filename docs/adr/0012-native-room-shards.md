# ADR-0012: Route native rooms through a consistent-hash ring

Status: Proposed

## Context

A node must accept multiple rooms on a single native QUIC listener. Every room
needs one state owner and a deterministic destination. A change in node
membership must carry the room snapshot and its authority counters to the new
owner. See [#13](https://github.com/Infinifar/listenmesh/issues/13).

## Decision

Each node has a stable ID and a published UDP address. The topology places
256 points per node on an unsigned 64-bit ring. A point is the first eight
bytes of SHA-256 of `node\0`, the ID bytes, and the virtual index as a two-byte
big-endian integer. Hash `room\0` and the UTF-8 room ID the same way. Choose the
first point at or clockwise from that hash and wrap at the end. Equal points
sort by node ID. The advertised address can change independently of placement.

Native peers announce `x.lmp.room-route` in `Hello`. A reliable extension
with the same epoch and revision follows the optional membership proof. Its
payload is the room ID as 1–512 UTF-8 bytes. A sharded listener checks the
destination against the ring before forwarding the connection to a room
actor. Each actor keeps its own inbox, clock, membership and durability
window. A room retires after two seconds without peers or reserved memberships.
It commits its final snapshot before releasing its active slot. One database
worker per node handles room records, with bounded queues.
Single-room listeners still select the room by port and accept the existing
handshake without a route extension.

Rebalance during coordinated downtime. Running nodes take a shared catalog
lock for the lifetime of their database. Rebalance takes the exclusive lock,
copies all records to new per-node redb files and verifies prior ownership.
It atomically publishes the new routing file after all new databases are
durable. A failed copy leaves the current routing file in place. Keep prior
generations so an interrupted maintenance operation has its original inputs.
A node retains its own TLS identity across generations. Each room activation
restores snapshot, resumes above the durable revision ceiling and advances
the epoch before admitting peers, including after a move.

## Consequences

All destinations use the same published topology. Multi-host operators can
stage the stopped node databases in one management catalog and distribute the
published generation to each node before admitting clients. This requires
coordinated downtime and one live process per node identity. Clients obtain
the routing table and per-node certificate pins over a trusted channel. A
crashed node retains ownership until it restarts or an operator rebalances
from the last durable snapshots. Automatic election of a replacement node
would require a separate distributed ownership protocol.
