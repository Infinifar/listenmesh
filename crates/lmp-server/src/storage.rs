//! Local durable checkpoints and TLS credentials for room owners.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use lmp_core::codec::MAX_MESSAGE_SIZE;
use quinn::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::room::checkpoint::{Checkpoint, ElectionCheckpoint};

pub(crate) mod catalog;
pub(crate) mod database;

use database::CheckpointDb;

const CHECKPOINT: &str = "room.postcard";
const ROOMS: &str = "rooms.redb";
const IDENTITY: &str = "identity.postcard";
const ROOM_FORMAT_V1: &[u8] = b"LMP-room\x01";
const ROOM_FORMAT: &[u8] = b"LMP-room\x02";
const IDENTITY_FORMAT: &[u8] = b"LMP-tls\x01";
const MAX_STATE_BYTES: usize = 8 * MAX_MESSAGE_SIZE;
const MAX_IDENTITY_BYTES: usize = 64 * 1024;

/// Revision bound and scheduled delay for durable room snapshots.
#[derive(Clone, Copy, Debug)]
pub struct WriteBehindConfig {
    /// Maximum published revisions that a crash can roll back. Zero commits
    /// each revision before publication.
    pub max_revisions: u32,
    /// Time from the first dirty revision until a checkpoint is submitted.
    pub max_delay: Duration,
}

impl Default for WriteBehindConfig {
    fn default() -> Self {
        Self {
            max_revisions: 16,
            max_delay: Duration::from_secs(1),
        }
    }
}

/// State could not be read, written or exclusively owned.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StorageError {
    /// Opening, reading, replacing or synchronizing a file failed.
    #[error("could not access restart state at {path}: {source}")]
    Io {
        /// File or directory affected.
        path: PathBuf,
        /// Underlying file system error.
        source: io::Error,
    },
    /// Another process may own this directory.
    #[error("could not lock restart state at {path}: {source}")]
    Lock {
        /// Lock file affected.
        path: PathBuf,
        /// Underlying lock error.
        source: fs4::TryLockError,
    },
    /// The file is too large, corrupt, or uses an unsupported format.
    #[error("invalid restart state at {path}: {reason}")]
    Invalid {
        /// File affected.
        path: PathBuf,
        /// Validation failure.
        reason: &'static str,
    },
    /// Opening, reading or committing the embedded database failed.
    #[error("could not access room database at {path}: {source}")]
    Database {
        /// Database file affected.
        path: PathBuf,
        /// Underlying database error.
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    /// The stored TLS identity already exists.
    #[error("TLS identity already exists at {0}")]
    IdentityExists(PathBuf),
}

/// TLS certificate and private key retained by a server across restarts.
#[derive(Debug)]
pub struct ServerIdentity {
    /// Certificate available for clients to pin.
    pub certificate: CertificateDer<'static>,
    /// Private PKCS#8 key for the certificate.
    pub key: PrivatePkcs8KeyDer<'static>,
}

#[derive(Deserialize, Serialize)]
struct StoredIdentity {
    certificate: Vec<u8>,
    key: Vec<u8>,
}

/// An exclusively locked state directory for one room and its TLS identity.
/// Keep this owner alive for the server's lifetime. The files can contain
/// membership credentials and the TLS private key.
#[derive(Debug)]
pub struct RoomStore {
    directory: PathBuf,
    _lock: File,
}

impl RoomStore {
    /// Opens or creates a directory and acquires its nonblocking process lock.
    /// # Errors
    /// Returns an error if the directory cannot be opened or is already locked.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let directory = private_directory(path.as_ref())?;
        let lock = lock_file(directory.join("room.lock"), false)?;
        Ok(Self {
            directory,
            _lock: lock,
        })
    }

    /// Reads the saved TLS identity, if one has been provisioned.
    /// # Errors
    /// Returns an error if the identity file cannot be read or decoded.
    pub fn load_identity(&self) -> Result<Option<ServerIdentity>, StorageError> {
        let identity: Option<StoredIdentity> =
            self.load(IDENTITY, IDENTITY_FORMAT, MAX_IDENTITY_BYTES)?;
        Ok(identity.map(|stored| ServerIdentity {
            certificate: CertificateDer::from(stored.certificate),
            key: PrivatePkcs8KeyDer::from(stored.key),
        }))
    }

    /// Persists the initial server identity before accepting any connections.
    /// # Errors
    /// Returns an error if an identity exists or if the file cannot be committed.
    pub fn save_identity(&self, identity: &ServerIdentity) -> Result<(), StorageError> {
        let path = self.directory.join(IDENTITY);
        if io_at(path.try_exists(), &path)? {
            return Err(StorageError::IdentityExists(path));
        }
        self.save(
            IDENTITY,
            IDENTITY_FORMAT,
            MAX_IDENTITY_BYTES,
            &StoredIdentity {
                certificate: identity.certificate.as_ref().to_vec(),
                key: identity.key.secret_pkcs8_der().to_vec(),
            },
        )
    }

    pub(crate) fn load_checkpoint(&self) -> Result<Option<Checkpoint>, StorageError> {
        let path = self.directory.join(CHECKPOINT);
        let Some(bytes) = read(&path, MAX_STATE_BYTES)? else {
            return Ok(None);
        };
        if let Some(data) = bytes.strip_prefix(ROOM_FORMAT) {
            let (mut checkpoint, election): (Checkpoint, ElectionCheckpoint) = decode(data, &path)?;
            checkpoint.election = election;
            return Ok(Some(checkpoint));
        }
        let data = bytes
            .strip_prefix(ROOM_FORMAT_V1)
            .ok_or_else(|| invalid(&path, "unsupported format"))?;
        decode(data, &path).map(Some)
    }

    #[cfg(test)]
    pub(crate) fn save_legacy_checkpoint(
        &self,
        checkpoint: &Checkpoint,
    ) -> Result<(), StorageError> {
        self.save(
            CHECKPOINT,
            ROOM_FORMAT,
            MAX_STATE_BYTES,
            &(checkpoint, &checkpoint.election),
        )
    }

    pub(crate) fn checkpoint_db(&self) -> Result<CheckpointDb, StorageError> {
        CheckpointDb::open(self.directory.join(ROOMS))
    }

    fn load<T: DeserializeOwned>(
        &self,
        name: &str,
        format: &[u8],
        limit: usize,
    ) -> Result<Option<T>, StorageError> {
        let path = self.directory.join(name);
        let Some(bytes) = read(&path, limit)? else {
            return Ok(None);
        };
        let data = bytes
            .strip_prefix(format)
            .ok_or_else(|| invalid(&path, "unsupported format"))?;
        decode(data, &path).map(Some)
    }

    fn save<T: Serialize>(
        &self,
        name: &str,
        format: &[u8],
        limit: usize,
        value: &T,
    ) -> Result<(), StorageError> {
        let path = self.directory.join(name);
        let data =
            postcard::to_allocvec(value).map_err(|_| invalid(&path, "could not encode state"))?;
        if data.len() + format.len() > limit {
            return Err(invalid(&path, "state exceeds its size limit"));
        }
        let mut output = io_at(tempfile::NamedTempFile::new_in(&self.directory), &path)?;
        io_at(output.write_all(format), &path)?;
        io_at(output.write_all(&data), &path)?;
        io_at(output.as_file().sync_all(), &path)?;
        io_at(output.persist(&path).map_err(|error| error.error), &path)?;
        sync_directory(&self.directory)
    }
}

fn private_directory(path: &Path) -> Result<PathBuf, StorageError> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    io_at(builder.create(path), path)?;
    let directory = io_at(fs::canonicalize(path), path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let permissions = io_at(fs::metadata(&directory), &directory)?.permissions();
        if permissions.mode() & 0o022 != 0 {
            return Err(invalid(
                &directory,
                "state directory is writable by other accounts",
            ));
        }
    }
    Ok(directory)
}

fn lock_file(path: PathBuf, shared: bool) -> Result<File, StorageError> {
    let lock = io_at(
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path),
        &path,
    )?;
    let result = if shared {
        fs4::FileExt::try_lock_shared(&lock)
    } else {
        fs4::FileExt::try_lock(&lock)
    };
    result.map_err(|source| StorageError::Lock { path, source })?;
    Ok(lock)
}

fn sync_directory(path: &Path) -> Result<(), StorageError> {
    #[cfg(unix)]
    io_at(File::open(path).and_then(|dir| dir.sync_all()), path)?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn read(path: &Path, limit: usize) -> Result<Option<Vec<u8>>, StorageError> {
    let file = match File::open(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => io_at(result, path)?,
    };
    let mut bytes = Vec::new();
    io_at(file.take(limit as u64 + 1).read_to_end(&mut bytes), path)?;
    if bytes.len() > limit {
        return Err(invalid(path, "state exceeds its size limit"));
    }
    Ok(Some(bytes))
}

fn decode<T: DeserializeOwned>(data: &[u8], path: &Path) -> Result<T, StorageError> {
    let (value, rest) =
        postcard::take_from_bytes(data).map_err(|_| invalid(path, "invalid encoding"))?;
    if !rest.is_empty() {
        return Err(invalid(path, "trailing data"));
    }
    Ok(value)
}

fn io_at<T>(result: io::Result<T>, path: &Path) -> Result<T, StorageError> {
    result.map_err(|source| StorageError::Io {
        path: path.into(),
        source,
    })
}

fn invalid(path: &Path, reason: &'static str) -> StorageError {
    StorageError::Invalid {
        path: path.into(),
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_checkpoints_written_before_election_metadata() -> Result<(), Box<dyn std::error::Error>>
    {
        use crate::room::{Room, RoomConfig};
        use lmp_core::message::RoomId;
        use lmp_core::time::HostTime;

        let id = RoomId("legacy-room".into());
        let (_, room) = Room::new(id.clone(), RoomConfig::default());
        let dir = tempfile::tempdir()?;
        let store = RoomStore::open(dir.path())?;
        store.save(
            CHECKPOINT,
            ROOM_FORMAT_V1,
            MAX_STATE_BYTES,
            &room.checkpoint(HostTime(0), None),
        )?;
        let saved = store
            .load_checkpoint()?
            .ok_or("missing old-format checkpoint")?;
        let (_, mut restored) = Room::new(id, RoomConfig::default());
        restored.restore_checkpoint(saved, room.version().1, HostTime(0), false)?;
        assert_eq!(restored.snapshot(), room.snapshot());
        Ok(())
    }

    #[test]
    fn the_store_rejects_concurrent_owners_and_corrupt_state()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let store = RoomStore::open(dir.path())?;
        assert!(matches!(
            RoomStore::open(dir.path()),
            Err(StorageError::Lock { .. })
        ));
        fs::write(dir.path().join(CHECKPOINT), b"invalid")?;
        assert!(matches!(
            store.load_checkpoint(),
            Err(StorageError::Invalid { .. })
        ));
        drop(store);
        RoomStore::open(dir.path())?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn existing_state_directory_must_exclude_other_writers()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir()?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o770))?;
        assert!(matches!(
            RoomStore::open(dir.path()),
            Err(StorageError::Invalid { .. })
        ));
        Ok(())
    }
}
