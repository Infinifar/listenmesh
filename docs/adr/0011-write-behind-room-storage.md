# ADR-0011: Persist room snapshots and revision ceilings in redb

Status: Proposed

## Context

The planned-restart checkpoint is written on graceful shutdown. A killed
process can lose all changes since the previous shutdown. A node hosting
several rooms needs an embedded store with one record per room and atomic
updates to each record. A returning client retains its last observed epoch
and revision, including when the node lost some recent room state.

## Decision

Use [redb 2.6.4](https://docs.rs/crate/redb/2.6.4) with immediate durability
and a UTF-8 room ID key. This release supports the workspace Rust 1.88 floor.
A record contains the existing postcard room checkpoint and the highest
revision the actor may publish against that checkpoint. Keep the TLS identity
in the existing private identity file. Import either version of the legacy
room file when the room first opens a database without its record.

Publish ordinary room changes within the durable revision window. Schedule
a checkpoint on the first dirty revision and commit by the deadline or before
publishing a revision past the ceiling. Before publishing an authority change,
commit its checkpoint and epoch. One dedicated worker owns the database
and its directory lock. The room actor waits for commits through a bounded
channel. Each room keeps its own timing and revision state.
The worker commits up to 32 consecutive queued writes in a single durable
transaction and acknowledges them after the commit. A room open is processed
after preceding writes. Failed batches are retried per room to isolate errors.
The reference policy allows up to 16 uncommitted revisions and schedules a
write after one second. Exceeding the revision window requires a successful
commit even when storage is slow. On I/O failure the actor stops publishing.

Restore the durable snapshot, increment the epoch, and advance the envelope
revision past the saved ceiling. Commit the restored state and its new ceiling
before serving a client. Keep the restored timeline and queue revisions so
clients can identify the underlying media state. Planned shutdown commits the
final snapshot before announcing restart.

## Consequences

The revision window bounds state lost in a process crash, including when a
client observed a newer revision than the snapshot on disk. The time interval
controls when a dirty snapshot is submitted under normal operation. A stalled
storage device can delay commits or room progress. The database contains room
credentials and belongs in the same private state directory as the TLS key.
The existing room snapshot can seed the database on upgrade. The database is
authoritative once it contains the room record.

### Scheduled skips across restarts

A pending skip belongs to the queue head and playhead that the host observed.
The server saves its deadline and the room's readiness revision together in
record suffix 1. A head change or group seek advances that revision. A tail
append, pause, speed change or restart leaves it intact. Restore drops older
timers before advancing the room clock and rejects a timer with a future
media revision. The publication ceiling never substitutes for this revision.

Version 0.1.1 stored only the deadline and nominal speed in suffix 0. A seek
could leave that deadline armed even after playback resumed. On upgrade, the
server discards a legacy skip during a seek. Otherwise it keeps the timer
only if the readiness revision matches the head's entry ID, the queue revision
or the active timeline revision. Each match identifies a head change in that
version. When none matches, a valid skip could be lost, but the room keeps
its current song. A host can request another skip.

Records without a pending skip retain their previous encoding. Version 0.1.1
cannot read suffix 1. Use a pre-upgrade backup to roll back.

This is the persistence design for [#13](https://github.com/Infinifar/listenmesh/issues/13).
Node routing and migration use the same room records. See
[ADR-0006](0006-per-room-actor-no-global-lock.md) and
[ADR-0010](0010-planned-restart-checkpoints.md) for actor ownership and the
planned restart exchange.
