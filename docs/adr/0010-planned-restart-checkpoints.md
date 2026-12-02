# ADR-0010: Checkpoint the room and TLS identity for planned restarts

Status: Proposed

## Context

Clients keep rendering after a planned server stop. When the server returns,
its authority, playback schedule and TLS identity must still match the room
those clients joined.

## Decision

The single-room server can own a private state directory. An operating-system
file lock excludes concurrent server processes and is released when the owner
exits. Versioned postcard files hold the TLS identity and the authoritative
room checkpoint. The room file includes both timeline anchors, any group seek,
the queue, counters, resume credentials and unexpired reclaim grants. Format
2 adds membership ages and a pending election so that the room remembers
an unfinished deputy handoff. Format 1 checkpoints remain readable.

On shutdown the room actor stops accepting control updates and saves the
checkpoint. It synchronizes a temporary file, replaces the checkpoint atomically
and synchronizes the containing directory on Unix. It sends a final snapshot
and `ServerRestarting` on each control stream and waits up to two seconds for
delivery before closing QUIC with application code 1012. Clients whose notice
is lost use the binding's default delay and jitter.

Startup reserves the next epoch durably before serving the restored room.
Authenticated members have 30 seconds to reconnect. Readiness and network
measurements are rebuilt by the returning connections. On Linux the checkpoint
records the kernel boot ID, time namespace and monotonic timestamp. With a
matching boot and namespace, startup advances the room clock by the measured
elapsed time. Without a comparable timestamp, the room resumes from the checkpoint's
playhead and prior reclaim windows expire. Clients run fresh probes after
Welcome.

## Consequences

Use the same state directory and TLS name on restart. The directory contains
credentials and should be private to the server account. Unauthenticated
connections join again as new members. An unexpected process exit can lose
updates made after the latest checkpoint. Clients that already observed those
revisions may need a new session. Write-behind persistence and multi-room
ownership are tracked in [#13](https://github.com/Infinifar/listenmesh/issues/13).
See [protocol §6.8](../protocol.md#68-server-restart).
