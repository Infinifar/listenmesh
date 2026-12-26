# lmp-server

Part of the [ListenMesh Protocol (LMP)](https://github.com/Infinifar/listenmesh) workspace.

Each room actor processes a bounded inbox, publishes encoded updates to bounded
connection outboxes and coordinates group seeks. A native QUIC listener can serve
one room directly or route many rooms to their actors on a sharded node.

The actor promotes a ready member after 30 seconds of host silence or on an
explicit host departure. It ranks eligible members with at least two seconds
of membership by QUIC's smoothed RTT and then by client ID. Playback keeps
its timeline through the authority change.
A former host can reclaim authority after reconnecting with its original
membership credential within 10 minutes. Each room retains up to its
configured member limit of reclaim grants and drops the oldest grant on
overflow. See the [roadmap](../../docs/roadmap.md) for the remaining milestones.

The persistent QUIC entry point writes revision-bounded snapshots to redb in
a single-owner state directory. It flushes state before a planned shutdown
notice. After either a crash or a planned restart, the room restores at a new
epoch and above the previous revision ceiling.
[ADR-0010](../../docs/adr/0010-planned-restart-checkpoints.md) · [ADR-0011](../../docs/adr/0011-write-behind-room-storage.md)

`quic::serve_node` takes a catalog lease and a per-node database. Refer to the
[CLI cluster workflow](../lmp-cli/README.md#serve-a-sharded-cluster) and
[ADR-0012](../../docs/adr/0012-native-room-shards.md) for placement and migration.
For mobile SDKs and web players, pass a `quic::web::NodeListener` to
`quic::serve_node_with_wss`. Each TCP entry uses the same
[WSS handshake](../../docs/protocol.md#browser-bindings) as the single-room
server. The node dispatches the URL's room ID and the native route extension
through the same hash ring. They share the room's authority, admission limits,
drift metrics, checkpoint and restart notice.

The node bounds in-flight handshakes across all ports and transports at 128.
The `listenmesh_node_handshake_refusals_total` counter reports connections
refused at this limit, labeled by `transport` (`quic` or `wss`).
Each room has 16 pending join slots in addition to its membership limit.
Cold-room admissions use a per-source budget. A full queue can drop a new
connection before the application close frame is sent. Room-local failures
increment `listenmesh_room_actor_failures_total` and leave other actors serving.

The reference server limits admissions per validated source IP and identity.
Verified resumes have a separate per-IP allowance. See
[the threat model](../../docs/threat-model.md#threats) for budgets and coverage.

Licensed under either of MIT or Apache-2.0 at your option.
