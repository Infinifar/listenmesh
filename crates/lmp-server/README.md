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
Cold-room admissions use a per-source budget. Room-local failures increment
`listenmesh_room_actor_failures_total` and leave other actors serving.

The reference server limits admissions per validated source IP and identity.
Verified resumes have a separate per-IP allowance. See
[the threat model](../../docs/threat-model.md#threats) for budgets and coverage.

Licensed under either of MIT or Apache-2.0 at your option.
