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

Use `quic::serve_node_with_room_tokens` for room-specific admission.
Pass an exact map of room IDs to distinct tokens and optionally a WSS
listener. It replaces the default join token. An empty map denies all
rooms. See the [CLI example](../lmp-cli/README.md#share-rooms-with-mobile-and-web-clients)
for startup and rotation. The live `recovery::scoped_room_tokens` test
exercises both transports, room removal and membership after rotation.

The node bounds in-flight handshakes across all ports and transports at 128.
The `listenmesh_node_handshake_refusals_total` counter reports connections
refused at this limit, labeled by `transport` (`quic` or `wss`).
A WSS accept error increments `listenmesh_node_wss_accept_errors_total`
with `listener` set to the zero-based index in the `--wss-bind` list.
Only the affected listener backs off, for 5 ms after an interrupted or
aborted connection and 100 ms for other errors such as file descriptor
exhaustion. Check the node's resource limits if this counter keeps rising.
Startup still fails if a configured address cannot bind.

Each room has 16 pending join slots in addition to its membership limit.
Cold-room admissions use a per-source budget. A full queue can drop a new
connection before the application close frame is sent. Room-local failures
increment `listenmesh_room_actor_failures_total` and leave other actors serving.

The reference server limits admissions per validated source IP and identity.
Verified resumes have a separate per-IP allowance. See
[the threat model](../../docs/threat-model.md#threats) for budgets and coverage.

## Rehearse a planned restart

On Linux with OpenSSL and `kill` installed, run the following from the workspace
root. The drill launches a temporary CLI node with its own catalog, TLS
identity, token and loopback sockets. It sends SIGINT only to that child.

```sh
cargo build --locked -p lmp-cli
LMP_RECOVERY_CLI="$PWD/target/debug/lmp" cargo test --locked -p lmp-ffi --test web_interop \
  recovery::sigint_restart -- --ignored --exact --nocapture
```

Four rooms each have one WSS host, a WSS guest and a native QUIC guest.
Two rooms keep playing and two stay paused. After the first process exits,
the drill rotates the fresh-join token without updating any client. Both WSS
peers switch ports. All twelve clients must resume their previous memberships.
A fresh join using the original token must fail in every room.

Per-room output checks member IDs, host authority, queue identity and revision,
unchanged timeline, epoch and revision advancement and the number of WSS
playback commands and suggestions. The signal-to-recovery interval includes
the client's normal restart backoff and 150 ms of observation after the last
join in that room. Positions come from SDK playback targets and the native
client's room clock. Paused playheads must match exactly. Running playheads
must lie within 250 ms of the pre-signal position plus elapsed time on the
same Linux boot. These results measure loopback protocol recovery with
simulated players. They do not measure physical audio output or a failover
to another node.

Linux CI runs this drill via `bash tools/test_live_rooms.sh` after building the
workspace. The same check starts disposable two-room nodes for native QUIC,
mixed traffic and WSS. Each run verifies 48 timeline receipts across eight
connections and a complete set of process measurements.

Licensed under either of MIT or Apache-2.0 at your option.
