//! Transactional room records shared by the transport and the room owner.

use std::error::Error;
use std::fs::OpenOptions;
use std::path::PathBuf;

use lmp_core::message::RoomId;
use lmp_core::time::Rev;
use redb::{Database, Durability, TableDefinition, TableError};

use super::{MAX_STATE_BYTES, StorageError, decode, invalid, io_at, sync_directory};
use crate::room::checkpoint::{Checkpoint, ElectionCheckpoint};

const ROOMS: TableDefinition<'_, &str, &[u8]> = TableDefinition::new("rooms-v1");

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
        let data = record.value();
        if data.len() > MAX_STATE_BYTES {
            return Err(invalid(&self.path, "room record exceeds its size limit"));
        }
        let (mut checkpoint, election, through): (Checkpoint, ElectionCheckpoint, Rev) =
            decode(data, &self.path)?;
        if checkpoint.room_id() != id || checkpoint.version().1 > through {
            return Err(invalid(
                &self.path,
                "room record has invalid identity or ceiling",
            ));
        }
        checkpoint.election = election;
        Ok(Some(SavedRoom {
            checkpoint,
            through,
        }))
    }

    pub(crate) fn save(&self, checkpoint: &Checkpoint, through: Rev) -> Result<(), StorageError> {
        let data = postcard::to_allocvec(&(checkpoint, &checkpoint.election, through))
            .map_err(|_| invalid(&self.path, "could not encode room record"))?;
        if data.len() > MAX_STATE_BYTES {
            return Err(invalid(&self.path, "room record exceeds its size limit"));
        }
        let mut write = self.database.begin_write().map_err(|e| self.error(e))?;
        write.set_durability(Durability::Immediate);
        {
            let mut table = write.open_table(ROOMS).map_err(|e| self.error(e))?;
            table
                .insert(checkpoint.room_id().0.as_str(), data.as_slice())
                .map_err(|e| self.error(e))?;
        }
        write.commit().map_err(|e| self.error(e))
    }

    fn error(&self, source: impl Error + Send + Sync + 'static) -> StorageError {
        StorageError::Database {
            path: self.path.clone(),
            source: Box::new(source),
        }
    }
}
