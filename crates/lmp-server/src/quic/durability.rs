//! Crash recovery and publication gates for a persistent room actor.

use lmp_core::clock::MonotonicClock;
use lmp_core::message::{ClientId, RoomId};
use lmp_core::time::{Epoch, HostTime, Rev};
use lmp_quic::MembershipProof;
use tokio::sync::{mpsc, oneshot};

use super::{QuicServerError, actor_config};
use crate::room::checkpoint::{BootTime, Checkpoint};
use crate::room::{Room, RoomConfig, RoomError};
use crate::sharding::ShardNode;
use crate::storage::database::{CheckpointDb, SavedRoom};
use crate::storage::{RoomStore, StorageError, WriteBehindConfig};

struct WriteRequest {
    checkpoint: Checkpoint,
    through: Rev,
    complete: oneshot::Sender<Result<(), StorageError>>,
}

type ReadyRoom = (Room, MonotonicClock, Durability);

pub(super) enum Store {
    Single(RoomStore),
    Node(ShardNode),
}

impl Store {
    fn database(&self) -> Result<CheckpointDb, StorageError> {
        match self {
            Self::Single(store) => store.checkpoint_db(),
            Self::Node(node) => node.open_database(),
        }
    }

    fn load(
        &self,
        database: &CheckpointDb,
        id: &RoomId,
    ) -> Result<Option<SavedRoom>, StorageError> {
        match (database.load(id)?, self) {
            (None, Self::Single(store)) => {
                Ok(store.load_checkpoint()?.map(|checkpoint| SavedRoom {
                    through: checkpoint.version().1,
                    checkpoint,
                }))
            }
            (saved, _) => Ok(saved),
        }
    }
}

enum Request {
    Write(WriteRequest),
    Open {
        id: RoomId,
        config: RoomConfig,
        policy: WriteBehindConfig,
        first_join: Option<(ClientId, MembershipProof)>,
        writer: Writer,
        restored: oneshot::Sender<Result<Option<ReadyRoom>, QuicServerError>>,
    },
}

#[derive(Clone)]
pub(super) struct Writer(mpsc::Sender<Request>);

impl Writer {
    pub(super) async fn open_room(
        &self,
        id: RoomId,
        config: RoomConfig,
        policy: WriteBehindConfig,
        first_join: Option<(ClientId, MembershipProof)>,
    ) -> Result<Option<ReadyRoom>, QuicServerError> {
        let (restored, ready) = oneshot::channel();
        self.0
            .send(Request::Open {
                id,
                config,
                policy,
                first_join,
                writer: self.clone(),
                restored,
            })
            .await
            .map_err(|_| QuicServerError::StorageStopped)?;
        ready.await.map_err(|_| QuicServerError::StorageStopped)?
    }
}

pub(super) struct Worker {
    pub(super) writer: Writer,
    done: oneshot::Receiver<Result<(), QuicServerError>>,
}

impl Worker {
    pub(super) async fn stop(self) -> Result<(), QuicServerError> {
        drop(self.writer);
        self.done
            .await
            .map_err(|_| QuicServerError::StorageStopped)?
    }
}

pub(super) async fn start(store: Store) -> Result<Worker, QuicServerError> {
    let (started, ready) = oneshot::channel();
    let (finished, done) = oneshot::channel();
    let (writer, mut requests) = mpsc::channel::<Request>(128);
    std::thread::Builder::new()
        .name("lmp-checkpoint".into())
        .spawn(move || {
            let result = (|| {
                let database = store.database()?;
                if started.send(()).is_ok() {
                    while let Some(request) = requests.blocking_recv() {
                        match request {
                            Request::Write(request) => {
                                let saved = database.save(&request.checkpoint, request.through);
                                let _ = request.complete.send(saved);
                            }
                            Request::Open {
                                id,
                                config,
                                policy,
                                first_join,
                                writer,
                                restored,
                            } => {
                                if restored.is_closed() {
                                    continue;
                                }
                                let result = (|| {
                                    let saved = store.load(&database, &id)?;
                                    Durability::restore(
                                        id, config, &database, saved, policy, writer, first_join,
                                    )
                                })();
                                let _ = restored.send(result);
                            }
                        }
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
    if ready.await.is_err() {
        done.await.map_err(|_| QuicServerError::StorageStopped)??;
        return Err(QuicServerError::StorageStopped);
    }
    Ok(Worker {
        writer: Writer(writer),
        done,
    })
}

pub(super) struct Durability {
    writer: Writer,
    policy: WriteBehindConfig,
    boot_time: Option<BootTime>,
    committed: (Epoch, Rev),
    through: Rev,
    due_at: Option<HostTime>,
}

impl Durability {
    fn restore(
        id: RoomId,
        config: RoomConfig,
        database: &CheckpointDb,
        saved: Option<SavedRoom>,
        policy: WriteBehindConfig,
        writer: Writer,
        first_join: Option<(ClientId, MembershipProof)>,
    ) -> Result<Option<ReadyRoom>, QuicServerError> {
        if saved.is_none()
            && let Some((_, proof)) = first_join
            && (proof.resume.is_some()
                || config.join_token.is_some_and(|expected| {
                    !proof.join.is_some_and(|offered| expected.matches(&offered))
                }))
        {
            return Ok(None);
        }
        let (_, mut room) = Room::new(id, actor_config(config));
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
        if let Some((client, proof)) = first_join
            && let Some(token) = config.join_token
            && !proof.join.is_some_and(|offered| token.matches(&offered))
            && room
                .verified_resume(client, proof.resume, HostTime(clock.now_ns()))
                .is_none()
        {
            return Ok(None);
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
        Ok(Some((room, clock, durability)))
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
            .0
            .send(Request::Write(WriteRequest {
                checkpoint,
                through,
                complete,
            }))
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
        let worker = start(Store::Single(store)).await?;
        let (room, clock, durable) = worker
            .writer
            .open_room(id.clone(), config, policy, None)
            .await?
            .ok_or("legacy room was rejected")?;
        let imported = room.version();
        assert_eq!(imported.0, Epoch(1));
        assert!(clock.now_ns() >= saved_at.0);
        drop(durable);
        worker.stop().await?;

        // A later restart uses redb even if the obsolete checkpoint is unreadable.
        std::fs::write(directory.path().join("room.postcard"), b"obsolete")?;
        let store = RoomStore::open(directory.path())?;
        let worker = start(Store::Single(store)).await?;
        let (room, _, durable) = worker
            .writer
            .open_room(id, config, policy, None)
            .await?
            .ok_or("imported room was rejected")?;
        assert_eq!(room.version().0, Epoch(2));
        assert!(room.version().1 > imported.1);
        drop(durable);
        worker.stop().await?;
        Ok(())
    }
}
