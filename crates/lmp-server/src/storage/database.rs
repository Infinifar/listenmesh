//! Transactional room records shared by the transport and the room owner.

use std::error::Error;
use std::fs::OpenOptions;
use std::path::PathBuf;

use lmp_core::message::RoomId;
use lmp_core::time::{HostTime, Rate, Rev};
use redb::{
    Database, Durability, ReadableTable as _, TableDefinition, TableError, WriteTransaction,
};

use super::{MAX_STATE_BYTES, StorageError, decode, invalid, io_at, sync_directory};
use crate::room::checkpoint::{Checkpoint, ElectionCheckpoint};
use crate::room::{PendingSkip, PlaybackOptions};

const ROOMS: TableDefinition<'_, &str, &[u8]> = TableDefinition::new("rooms-v1");

#[derive(serde::Deserialize, serde::Serialize)]
enum RecordSuffix {
    // Keep tag 0 and its field order byte-compatible with v0.1.1.
    Playback {
        nominal_rate: Rate,
        skip_at: Option<HostTime>,
    },
    ScheduledSkip {
        nominal_rate: Rate,
        skip: PendingSkip,
    },
}

impl RecordSuffix {
    fn for_playback(options: PlaybackOptions) -> Option<Self> {
        let PlaybackOptions { nominal_rate, skip } = options;
        match skip {
            Some(skip) => Some(Self::ScheduledSkip { nominal_rate, skip }),
            None if nominal_rate == Rate::NORMAL => None,
            None => Some(Self::Playback {
                nominal_rate,
                skip_at: None,
            }),
        }
    }
}

pub(crate) struct SavedRoom {
    pub(crate) checkpoint: Checkpoint,
    pub(crate) through: Rev,
}

#[derive(Debug)]
pub(crate) struct CheckpointDb {
    database: Database,
    path: PathBuf,
}

impl CheckpointDb {
    pub(crate) fn open(path: PathBuf) -> Result<Self, StorageError> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let file = io_at(options.open(&path), &path)?;
        let database =
            Database::builder()
                .create_file(file)
                .map_err(|source| StorageError::Database {
                    path: path.clone(),
                    source: Box::new(source),
                })?;
        if let Some(directory) = path.parent() {
            sync_directory(directory)?;
        }
        Ok(Self { database, path })
    }

    pub(crate) fn open_existing(path: PathBuf) -> Result<Self, StorageError> {
        let database = Database::open(&path).map_err(|source| StorageError::Database {
            path: path.clone(),
            source: Box::new(source),
        })?;
        Ok(Self { database, path })
    }

    pub(crate) fn load(&self, id: &RoomId) -> Result<Option<SavedRoom>, StorageError> {
        let read = self.database.begin_read().map_err(|e| self.error(e))?;
        let table = match read.open_table(ROOMS) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(error) => return Err(self.error(error)),
        };
        let Some(record) = table.get(id.0.as_str()).map_err(|e| self.error(e))? else {
            return Ok(None);
        };
        self.decode_record(&id.0, record.value()).map(Some)
    }

    pub(crate) fn visit_rooms(
        &self,
        mut visit: impl FnMut(&RoomId, &[u8]) -> Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        let read = self.database.begin_read().map_err(|e| self.error(e))?;
        let table = match read.open_table(ROOMS) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(()),
            Err(error) => return Err(self.error(error)),
        };
        for entry in table.iter().map_err(|e| self.error(e))? {
            let (key, data) = entry.map_err(|e| self.error(e))?;
            let saved = self.decode_record(key.value(), data.value())?;
            visit(saved.checkpoint.room_id(), data.value())?;
        }
        Ok(())
    }

    fn decode_record(&self, key: &str, data: &[u8]) -> Result<SavedRoom, StorageError> {
        if data.len() > MAX_STATE_BYTES {
            return Err(invalid(&self.path, "room record exceeds its size limit"));
        }
        let ((mut checkpoint, election, through), suffix) =
            postcard::take_from_bytes::<(Checkpoint, ElectionCheckpoint, Rev)>(data)
                .map_err(|_| invalid(&self.path, "invalid encoding"))?;
        if !suffix.is_empty() {
            checkpoint.playback = match decode(suffix, &self.path)? {
                RecordSuffix::Playback {
                    nominal_rate,
                    skip_at,
                } => PlaybackOptions {
                    nominal_rate,
                    skip: skip_at.and_then(|at| checkpoint.legacy_skip(at)),
                },
                RecordSuffix::ScheduledSkip { nominal_rate, skip } => PlaybackOptions {
                    nominal_rate,
                    skip: Some(skip),
                },
            };
        }
        if checkpoint.room_id().0 != key || checkpoint.version().1 > through {
            return Err(invalid(
                &self.path,
                "room record has invalid identity or ceiling",
            ));
        }
        checkpoint.election = election;
        Ok(SavedRoom {
            checkpoint,
            through,
        })
    }

    pub(crate) fn save(&self, checkpoint: &Checkpoint, through: Rev) -> Result<(), StorageError> {
        self.save_all([(checkpoint, through)])
    }

    pub(crate) fn save_all<'a>(
        &self,
        records: impl IntoIterator<Item = (&'a Checkpoint, Rev)>,
    ) -> Result<(), StorageError> {
        let write = self.batch()?;
        {
            let mut table = write
                .transaction
                .open_table(ROOMS)
                .map_err(|e| self.error(e))?;
            for (checkpoint, through) in records {
                let record = (checkpoint, &checkpoint.election, through);
                let data = match RecordSuffix::for_playback(checkpoint.playback) {
                    Some(suffix) => postcard::to_allocvec(&(record, suffix)),
                    None => postcard::to_allocvec(&record),
                }
                .map_err(|_| invalid(&self.path, "could not encode room record"))?;
                if data.len() > MAX_STATE_BYTES {
                    return Err(invalid(&self.path, "room record exceeds its size limit"));
                }
                table
                    .insert(checkpoint.room_id().0.as_str(), data.as_slice())
                    .map_err(|e| self.error(e))?;
            }
        }
        write.commit()
    }

    pub(crate) fn batch(&self) -> Result<CheckpointBatch<'_>, StorageError> {
        let mut transaction = self.database.begin_write().map_err(|e| self.error(e))?;
        transaction.set_durability(Durability::Immediate);
        Ok(CheckpointBatch {
            database: self,
            transaction,
        })
    }

    fn error(&self, source: impl Error + Send + Sync + 'static) -> StorageError {
        StorageError::Database {
            path: self.path.clone(),
            source: Box::new(source),
        }
    }
}

pub(crate) struct CheckpointBatch<'a> {
    database: &'a CheckpointDb,
    transaction: WriteTransaction,
}

impl CheckpointBatch<'_> {
    pub(crate) fn insert_new(&self, id: &RoomId, data: &[u8]) -> Result<(), StorageError> {
        let mut table = self
            .transaction
            .open_table(ROOMS)
            .map_err(|e| self.database.error(e))?;
        if table
            .insert(id.0.as_str(), data)
            .map_err(|e| self.database.error(e))?
            .is_some()
        {
            return Err(invalid(
                &self.database.path,
                "a room appears in multiple source databases",
            ));
        }
        Ok(())
    }

    pub(crate) fn commit(self) -> Result<(), StorageError> {
        self.transaction
            .commit()
            .map_err(|e| self.database.error(e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::room::{Room, RoomConfig};

    #[test]
    fn default_room_retains_the_legacy_layout_and_rejects_invalid_suffixes()
    -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let database = CheckpointDb::open(directory.path().join("rooms.redb"))?;
        let id = RoomId("legacy".into());
        let (_, room) = Room::new(id.clone(), RoomConfig::default());
        let checkpoint = room.checkpoint(HostTime(1), None);
        let through = Rev(8);
        let legacy = postcard::to_allocvec(&(&checkpoint, &checkpoint.election, through))?;
        let saved = database.decode_record(&id.0, &legacy)?;
        assert_eq!(saved.checkpoint.playback, PlaybackOptions::default());
        database.save(&saved.checkpoint, saved.through)?;
        let mut visited = false;
        database.visit_rooms(|room_id, bytes| {
            assert_eq!(room_id, &id);
            assert_eq!(bytes, legacy);
            visited = true;
            Ok(())
        })?;
        assert!(visited);

        let mut record = legacy;
        record.push(0); // Truncated playback payload.
        assert!(database.decode_record(&id.0, &record).is_err());
        record.pop();
        record.push(1); // Truncated revision-bound skip.
        assert!(database.decode_record(&id.0, &record).is_err());
        record.pop();
        record.push(2); // Unknown suffix variant.
        assert!(database.decode_record(&id.0, &record).is_err());
        Ok(())
    }

    #[test]
    fn a_rate_without_a_skip_keeps_the_v011_encoding() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let database = CheckpointDb::open(directory.path().join("rooms.redb"))?;
        let id = RoomId("speed-only".into());
        let (_, room) = Room::new(id.clone(), RoomConfig::default());
        let mut checkpoint = room.checkpoint(HostTime(1), None);
        let rate = Rate(1_500_000);
        checkpoint.playback.nominal_rate = rate;
        let through = Rev(8);
        let record = (&checkpoint, &checkpoint.election, through);
        let expected = postcard::to_allocvec(&(record, 0_u8, rate, None::<HostTime>))?;
        database.save(&checkpoint, through)?;
        let saved = database.load(&id)?.ok_or("missing checkpoint")?;
        assert_eq!(saved.checkpoint.playback, checkpoint.playback);
        database.visit_rooms(|_, bytes| {
            assert_eq!(bytes, expected);
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn checkpoint_batch_commits_all_rooms_or_preserves_their_previous_records()
    -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let database = CheckpointDb::open(directory.path().join("rooms.redb"))?;
        let alpha = RoomId("alpha".into());
        let beta = RoomId("beta".into());
        let (_, first) = Room::new(alpha.clone(), RoomConfig::default());
        let (_, second) = Room::new(beta.clone(), RoomConfig::default());
        let first = first.checkpoint(HostTime(1), None);
        let second = second.checkpoint(HostTime(2), None);
        database.save_all([(&first, Rev(5)), (&second, Rev(6))])?;
        assert_eq!(
            database
                .load(&alpha)
                .map(|room| room.map(|saved| saved.through))?,
            Some(Rev(5))
        );
        assert_eq!(
            database
                .load(&beta)
                .map(|room| room.map(|saved| saved.through))?,
            Some(Rev(6))
        );

        let (_, oversized) = Room::new(RoomId("x".repeat(MAX_STATE_BYTES)), RoomConfig::default());
        let oversized = oversized.checkpoint(HostTime(3), None);
        assert!(
            database
                .save_all([(&first, Rev(7)), (&oversized, Rev(8))])
                .is_err()
        );
        let retained = database.load(&alpha)?.ok_or("missing earlier checkpoint")?;
        assert_eq!(
            retained.through,
            Rev(5),
            "failed batch changed the previous checkpoint"
        );
        Ok(())
    }
}
