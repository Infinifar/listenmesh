//! A catalog lease and atomic publication of new offline shard placements.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use super::database::CheckpointDb;
use super::{
    CHECKPOINT, IDENTITY, ROOMS, RoomStore, StorageError, invalid, io_at, lock_file,
    private_directory, read, sync_directory,
};
use crate::sharding::{MAX_TOPOLOGY_BYTES, Topology};

/// Published cluster routes, also containing the active database generation.
pub const ROUTING_FILE: &str = "routing.conf";
const CATALOG_LOCK: &str = "catalog.lock";
const HEADER: &str = "# listenmesh generation ";
const GENERATION_PREFIX: &str = "generation-";
const STAGING_PREFIX: &str = ".staging-";

struct CatalogWriteLease(File);

impl Drop for CatalogWriteLease {
    fn drop(&mut self) {
        // Closing this handle can leave the lock live in a child until exec.
        let _ = fs4::FileExt::unlock(&self.0);
    }
}

struct Layout {
    generation: String,
    topology: Topology,
}

impl Layout {
    fn read(root: &Path) -> Result<Option<Self>, StorageError> {
        let path = root.join(ROUTING_FILE);
        let Some(bytes) = read(&path, MAX_TOPOLOGY_BYTES)? else {
            return Ok(None);
        };
        let text =
            std::str::from_utf8(&bytes).map_err(|_| invalid(&path, "routing file is not UTF-8"))?;
        let generation = text
            .lines()
            .next()
            .and_then(|line| line.strip_prefix(HEADER))
            .filter(|name| valid_generation(name))
            .ok_or_else(|| invalid(&path, "invalid shard generation"))?;
        let topology =
            Topology::parse(text).map_err(|_| invalid(&path, "invalid routing table"))?;
        Ok(Some(Self {
            generation: generation.into(),
            topology,
        }))
    }

    fn node_path(&self, root: &Path, node: &str) -> PathBuf {
        root.join(&self.generation).join(format!("node-{node}"))
    }
}

fn valid_generation(name: &str) -> bool {
    name.strip_prefix(GENERATION_PREFIX).is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

fn check_new_catalog(root: &Path) -> Result<(), StorageError> {
    for entry in io_at(fs::read_dir(root), root)? {
        let entry = io_at(entry, root)?;
        let file = entry.file_name();
        if let Some(name) = file.to_str() {
            if valid_generation(name) || name == "identities" {
                return Err(invalid(
                    root,
                    "catalog has room generations but routing.conf is missing",
                ));
            }
            if matches!(name, CHECKPOINT | IDENTITY | ROOMS) {
                return Err(invalid(
                    root,
                    "single-room state needs a separate shard catalog",
                ));
            }
        }
    }
    Ok(())
}

/// A node's live share of a catalog and its exclusive database and TLS identity leases.
#[derive(Debug)]
pub struct ShardNode {
    pub(crate) id: String,
    pub(crate) topology: Topology,
    rooms: RoomStore,
    identity: RoomStore,
    _catalog: File,
}

impl ShardNode {
    /// Locks one node in the current generation and keeps the topology stable while it serves.
    /// # Errors
    /// Returns an error if the node is absent, the catalog is invalid, or ownership cannot be acquired.
    pub fn open(root: &Path, id: &str) -> Result<Self, StorageError> {
        let root = private_directory(root)?;
        let catalog = lock_file(root.join(CATALOG_LOCK), true)?;
        let layout =
            Layout::read(&root)?.ok_or_else(|| invalid(&root, "no published shard layout"))?;
        if !layout.topology.nodes().any(|(node, _)| node == id) {
            return Err(invalid(&root, "node is absent from the published topology"));
        }
        let path = layout.node_path(&root, id);
        let database = path.join(ROOMS);
        io_at(fs::metadata(&database), &database)?;
        let rooms = RoomStore::open(path)?;
        let identity = RoomStore::open(root.join("identities").join(format!("node-{id}")))?;
        Ok(Self {
            id: id.into(),
            topology: layout.topology,
            rooms,
            identity,
            _catalog: catalog,
        })
    }

    /// The node's private TLS identity store. It stays fixed across rebalances.
    #[must_use]
    pub const fn identity(&self) -> &RoomStore {
        &self.identity
    }

    pub(crate) fn open_database(&self) -> Result<CheckpointDb, StorageError> {
        CheckpointDb::open_existing(self.rooms.directory.join(ROOMS))
    }
}

/// Number of copied records and changed owners in the newly published layout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RebalanceReport {
    /// Total room records copied to the new generation.
    pub rooms: usize,
    /// Number of records assigned to a different node ID.
    pub moved: usize,
}

/// Initializes a catalog or replaces its topology after all live nodes stop.
/// A failed copy keeps the preceding routing file active.
/// # Errors
/// Returns an error if any node still holds the catalog, a checkpoint is invalid,
/// or the new generation cannot be written or published.
pub fn rebalance(root: &Path, topology: &Topology) -> Result<RebalanceReport, StorageError> {
    let root = private_directory(root)?;
    let _catalog = CatalogWriteLease(lock_file(root.join(CATALOG_LOCK), false)?);
    let old = Layout::read(&root)?;
    if old.is_none() {
        check_new_catalog(&root)?;
    }
    if old.as_ref().is_some_and(|old| &old.topology == topology) {
        return Ok(RebalanceReport::default());
    }
    let generation = io_at(
        tempfile::Builder::new()
            .prefix(STAGING_PREFIX)
            .tempdir_in(&root),
        &root,
    )?;
    let next_path = generation.path();
    let destinations = topology
        .nodes()
        .map(|(name, _)| {
            let directory = private_directory(&next_path.join(format!("node-{name}")))?;
            let database = CheckpointDb::open(directory.join(ROOMS))?;
            Ok::<_, StorageError>((name, database))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;

    let mut report = RebalanceReport::default();
    if let Some(old) = &old {
        let batches = destinations
            .iter()
            .map(|(&node, db)| Ok((node, db.batch()?)))
            .collect::<Result<BTreeMap<_, _>, StorageError>>()?;
        for (node, _) in old.topology.nodes() {
            let path = old.node_path(&root, node).join(ROOMS);
            CheckpointDb::open_existing(path.clone())?.visit_rooms(|room, bytes| {
                if old.topology.owner(room).0 != node {
                    return Err(invalid(
                        &path,
                        "room record does not belong to its old node",
                    ));
                }
                let destination = topology.owner(room).0;
                let batch = batches
                    .get(destination)
                    .ok_or_else(|| invalid(next_path, "missing destination node"))?;
                batch.insert_new(room, bytes)?;
                report.rooms += 1;
                report.moved += usize::from(destination != node);
                Ok(())
            })?;
        }
        for batch in batches.into_values() {
            batch.commit()?;
        }
    }
    drop(destinations);

    sync_directory(next_path)?;
    let route_path = root.join(ROUTING_FILE);
    let suffix = next_path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix(STAGING_PREFIX))
        .ok_or_else(|| invalid(next_path, "invalid generation directory name"))?;
    let name = format!("{GENERATION_PREFIX}{suffix}");
    let mut output = io_at(tempfile::NamedTempFile::new_in(&root), &route_path)?;
    io_at(writeln!(output, "{HEADER}{name}\n{topology}"), &route_path)?;
    io_at(output.as_file().sync_all(), &route_path)?;
    let published_directory = root.join(name);
    io_at(
        fs::rename(next_path, &published_directory),
        &published_directory,
    )?;
    let _ = generation.keep();
    sync_directory(&root)?;
    io_at(
        output.persist(&route_path).map_err(|error| error.error),
        &route_path,
    )?;
    sync_directory(&root)?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn catalog_write_lease_releases_while_a_duplicate_is_still_open()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let path = root.path().join(CATALOG_LOCK);
        let writing = CatalogWriteLease(lock_file(path.clone(), false)?);
        let inherited = writing.0.try_clone()?;
        assert!(matches!(
            lock_file(path.clone(), true),
            Err(StorageError::Lock {
                source: fs4::TryLockError::WouldBlock,
                ..
            })
        ));

        drop(writing);

        let _reading = lock_file(path, true)?;
        drop(inherited);
        Ok(())
    }

    #[test]
    fn a_missing_source_database_leaves_the_previous_generation_published()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let topology = Topology::parse("alpha 127.0.0.1:4311\nbeta 127.0.0.1:4312\n")?;
        rebalance(root.path(), &topology)?;
        let file = root.path().join(ROUTING_FILE);
        let before = fs::read(&file)?;
        let active = Layout::read(root.path())?.ok_or("missing test layout")?;
        fs::remove_file(active.node_path(root.path(), "beta").join(ROOMS))?;
        let next = Topology::parse("alpha 127.0.0.1:4311\ngamma 127.0.0.1:4313\n")?;
        assert!(rebalance(root.path(), &next).is_err());
        assert_eq!(fs::read(&file)?, before);
        let alpha = ShardNode::open(root.path(), "alpha")?;
        alpha.open_database()?;
        Ok(())
    }

    #[test]
    fn a_catalog_that_lost_its_routing_file_cannot_initialize_empty()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let layout = Topology::parse("alpha 127.0.0.1:4311\n")?;
        rebalance(root.path(), &layout)?;
        let route = root.path().join(ROUTING_FILE);
        fs::remove_file(&route)?;
        assert!(rebalance(root.path(), &layout).is_err());
        assert!(!route.exists());
        Ok(())
    }
}
