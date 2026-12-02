//! Crash recovery and publication gates for a persistent room actor.

use lmp_core::clock::MonotonicClock;
use lmp_core::message::RoomId;
use lmp_core::time::{Epoch, HostTime, Rev};
use tokio::sync::{mpsc, oneshot};

use super::{QuicServerError, actor_config};
use crate::room::checkpoint::{BootTime, Checkpoint};
use crate::room::{Room, RoomConfig, RoomError};
use crate::storage::database::{CheckpointDb, SavedRoom};
use crate::storage::{RoomStore, StorageError, WriteBehindConfig};

struct WriteRequest {
    checkpoint: Checkpoint,
    through: Rev,
    complete: oneshot::Sender<Result<(), StorageError>>,
}

type ReadyRoom = (Room, MonotonicClock, Durability);

pub(super) struct Worker {
    pub(super) ready: oneshot::Receiver<ReadyRoom>,
    pub(super) done: oneshot::Receiver<Result<(), QuicServerError>>,
}

pub(super) fn start(
    store: RoomStore,
    id: RoomId,
    config: RoomConfig,
    policy: WriteBehindConfig,
) -> Result<Worker, QuicServerError> {
    let (started, ready) = oneshot::channel();
    let (finished, done) = oneshot::channel();
    let (writer, mut requests) = mpsc::channel::<WriteRequest>(1);
    std::thread::Builder::new()
        .name("lmp-checkpoint".into())
        .spawn(move || {
            let result = (|| {
                let database = store.checkpoint_db()?;
                let saved = match database.load(&id)? {
                    Some(saved) => Some(saved),
                    None => store.load_checkpoint()?.map(|checkpoint| SavedRoom {
                        through: checkpoint.version().1,
                        checkpoint,
                    }),
                };
                let (_, room) = Room::new(id, actor_config(config));
                let restored = Durability::restore(room, &database, saved, policy, writer)?;
                if started.send(restored).is_ok() {
                    while let Some(request) = requests.blocking_recv() {
                        let saved = database.save(&request.checkpoint, request.through);
                        let _ = request.complete.send(saved);
                    }
                }
                // redb can flush on close. Hold the directory lock until it
                // closes, even if the room actor was cancelled.
                drop(database);
                drop(store);
                Ok(())
            })();
            let _ = finished.send(result);
        })
        .map_err(QuicServerError::StorageStart)?;
    Ok(Worker { ready, done })
}

pub(super) struct Durability {
    writer: mpsc::Sender<WriteRequest>,
    policy: WriteBehindConfig,
    boot_time: Option<BootTime>,
    committed: (Epoch, Rev),
    through: Rev,
    due_at: Option<HostTime>,
}

impl Durability {
    fn restore(
        mut room: Room,
        database: &CheckpointDb,
        saved: Option<SavedRoom>,
        policy: WriteBehindConfig,
        writer: mpsc::Sender<WriteRequest>,
    ) -> Result<ReadyRoom, QuicServerError> {
        let mut clock = MonotonicClock::new();
        let boot_time = BootTime::sample();
        if let Some(SavedRoom {
            checkpoint,
            through,
        }) = saved
        {
            let elapsed = checkpoint.elapsed_to(boot_time.as_ref());
            let now = checkpoint.room_time_after(elapsed.unwrap_or_default())?;
            clock = MonotonicClock::starting_at(now.0);
            room.restore_checkpoint(checkpoint, through, now, elapsed.is_some())?;
        }
        let committed = room.version();
        let through = ceiling(committed.1, policy)?;
        let boot = boot_time.as_ref().and_then(BootTime::resample);
        database.save(&room.checkpoint(HostTime(clock.now_ns()), boot), through)?;
        let durability = Self {
            writer,
            policy,
            boot_time,
            committed,
            through,
            due_at: None,
        };
        Ok((room, clock, durability))
    }

    pub(super) const fn due_at(&self) -> Option<HostTime> {
        self.due_at
    }

    pub(super) async fn before_publish(
        &mut self,
        room: &mut Room,
        clock: &MonotonicClock,
    ) -> Result<(), QuicServerError> {
        let (epoch, rev) = room.version();
        if (epoch, rev) == self.committed {
            return Ok(());
        }
        let now = HostTime(clock.now_ns());
        let delay = u64::try_from(self.policy.max_delay.as_nanos()).unwrap_or(u64::MAX);
        let due = *self
            .due_at
            .get_or_insert(HostTime(now.0.saturating_add(delay)));
        if epoch != self.committed.0 || rev > self.through || now >= due {
            self.commit(room, clock).await?;
        }
        Ok(())
    }

    pub(super) async fn commit(
        &mut self,
        room: &mut Room,
        clock: &MonotonicClock,
    ) -> Result<(), QuicServerError> {
        let committed = room.version();
        let through = ceiling(committed.1, self.policy)?;
        let boot = self.boot_time.as_ref().and_then(BootTime::resample);
        let checkpoint = room.checkpoint(HostTime(clock.now_ns()), boot);
        let (complete, written) = oneshot::channel();
        self.writer
            .send(WriteRequest {
                checkpoint,
                through,
                complete,
            })
            .await
            .map_err(|_| QuicServerError::StorageStopped)?;
        written
            .await
            .map_err(|_| QuicServerError::StorageStopped)??;
        self.committed = committed;
        self.through = through;
        self.due_at = None;
        Ok(())
    }
}

fn ceiling(rev: Rev, policy: WriteBehindConfig) -> Result<Rev, RoomError> {
    rev.0
        .checked_add(u64::from(policy.max_revisions))
        .map(Rev)
        .ok_or(RoomError::CounterExhausted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn redb_imports_the_legacy_checkpoint_once() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let id = RoomId("legacy-import".into());
        let config = RoomConfig::default();
        let saved_at = HostTime(2_000_000_000);
        let (_, room) = Room::new(id.clone(), config);
        let store = RoomStore::open(directory.path())?;
        store.save_legacy_checkpoint(&room.checkpoint(saved_at, None))?;

        let policy = WriteBehindConfig::default();
        let Worker { ready, done } = start(store, id.clone(), config, policy)?;
        let (room, clock, durable) = ready.await?;
        let imported = room.version();
        assert_eq!(imported.0, Epoch(1));
        assert!(clock.now_ns() >= saved_at.0);
        drop(durable);
        done.await??;

        // A later restart uses redb even if the obsolete checkpoint is unreadable.
        std::fs::write(directory.path().join("room.postcard"), b"obsolete")?;
        let store = RoomStore::open(directory.path())?;
        let Worker { ready, done } = start(store, id, config, policy)?;
        let (room, _, durable) = ready.await?;
        assert_eq!(room.version().0, Epoch(2));
        assert!(room.version().1 > imported.1);
        drop(durable);
        done.await??;
        Ok(())
    }
}
