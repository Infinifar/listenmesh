//! Local, single-owner storage for a planned restart.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use lmp_core::codec::MAX_MESSAGE_SIZE;
use quinn::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::room::checkpoint::Checkpoint;

const CHECKPOINT: &str = "room.postcard";
const IDENTITY: &str = "identity.postcard";
const ROOM_FORMAT: &[u8] = b"LMP-room\x01";
const IDENTITY_FORMAT: &[u8] = b"LMP-tls\x01";
const MAX_STATE_BYTES: usize = 8 * MAX_MESSAGE_SIZE;
const MAX_IDENTITY_BYTES: usize = 64 * 1024;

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
        let directory = path.as_ref();
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        io_at(builder.create(directory), directory)?;
        let directory = io_at(fs::canonicalize(directory), directory)?;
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
        let path = directory.join("room.lock");
        let lock = io_at(
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path),
            &path,
        )?;
        fs4::FileExt::try_lock(&lock).map_err(|source| StorageError::Lock { path, source })?;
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
        self.load(CHECKPOINT, ROOM_FORMAT, MAX_STATE_BYTES)
    }

    pub(crate) fn save_checkpoint(&self, checkpoint: &Checkpoint) -> Result<(), StorageError> {
        self.save(CHECKPOINT, ROOM_FORMAT, MAX_STATE_BYTES, checkpoint)
    }

    fn load<T: DeserializeOwned>(
        &self,
        name: &str,
        format: &[u8],
        limit: usize,
    ) -> Result<Option<T>, StorageError> {
        let path = self.directory.join(name);
        let file = match File::open(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => io_at(result, &path)?,
        };
        let mut bytes = Vec::new();
        io_at(file.take(limit as u64 + 1).read_to_end(&mut bytes), &path)?;
        let data = bytes
            .strip_prefix(format)
            .filter(|_| bytes.len() <= limit)
            .ok_or_else(|| invalid(&path, "unsupported format or file size"))?;
        let (value, rest) =
            postcard::take_from_bytes(data).map_err(|_| invalid(&path, "invalid encoding"))?;
        if !rest.is_empty() {
            return Err(invalid(&path, "trailing data"));
        }
        Ok(Some(value))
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
        #[cfg(unix)]
        io_at(
            File::open(&self.directory).and_then(|dir| dir.sync_all()),
            &self.directory,
        )?;
        Ok(())
    }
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
