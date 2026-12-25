//! Snapshot domain type and manager.
//!
//! `SnapshotInfo` is the public-facing snapshot metadata type (like `BoxConfig`
//! for boxes). `SnapshotManager` orchestrates snapshot creation, removal, and
//! restore operations using per-box snapshot directories.
//!
//! # Storage Layout
//!
//! ```text
//! ~/.boxlite/boxes/{box_id}/
//! ├── disks/
//! │   ├── disk.qcow2              # Live container disk (COW child)
//! │   └── guest-rootfs.qcow2
//! └── snapshots/
//!     ├── snap-1/
//!     │   └── disk.qcow2          # Snapshot container disk (immutable)
//!     └── snap-2/
//!         └── disk.qcow2
//! ```
//!
//! # Relationship to `BaseDiskManager`
//!
//! Clone bases remain in flat `bases/` dir, managed by `BaseDiskManager`.
//! Snapshots have their own per-box directories and dedicated `snapshot` table.
//! The only interaction is that snapshot files may reference clone bases in
//! `bases/` via qcow2 backing chains, which index-find GC accounts for.

use std::fs::{self, File};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use crate::db::snapshot::SnapshotStore;
use crate::disk::constants::filenames as disk_filenames;
use crate::disk::{BackingFormat, Qcow2Helper};

pub(crate) struct SnapshotCopy {
    source: PathBuf,
    directory: tempfile::TempDir,
    info: SnapshotInfo,
    intent: crate::db::backing::Intent,
}

// ============================================================================
// Domain Type
// ============================================================================

/// Public-facing snapshot metadata.
///
/// Serialized to JSON blob in the `snapshot` table. Follows the same pattern
/// as `BoxConfig` — domain type in `litebox/`, stored via `db/` layer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotInfo {
    /// Unique snapshot ID (nanoid).
    pub id: String,
    /// ID of the box this snapshot belongs to.
    pub box_id: String,
    /// User-provided snapshot name (unique per box).
    pub name: String,
    /// Unix timestamp (seconds since epoch) when the snapshot was created.
    pub created_at: i64,
    /// Disk path and size metadata.
    #[serde(flatten)]
    pub disk_info: crate::disk::DiskInfo,
}

// ============================================================================
// Name Validation
// ============================================================================

/// Validate that a snapshot name is safe (no path traversal, no special chars).
pub(crate) fn validate_snapshot_name(name: &str) -> BoxliteResult<()> {
    if name.is_empty() {
        return Err(BoxliteError::InvalidArgument(
            "Snapshot name cannot be empty".into(),
        ));
    }
    if name.len() > 255 {
        return Err(BoxliteError::InvalidArgument(format!(
            "Snapshot name too long ({} chars, max 255)",
            name.len()
        )));
    }
    if name == "." || name == ".." {
        return Err(BoxliteError::InvalidArgument(format!(
            "Snapshot name '{}' is not allowed",
            name
        )));
    }
    if name.starts_with('.') {
        return Err(BoxliteError::InvalidArgument(
            "Snapshot name cannot start with '.'".into(),
        ));
    }
    if name.contains('/') || name.contains('\\') || name.contains('\0') {
        return Err(BoxliteError::InvalidArgument(
            "Snapshot name contains invalid characters (/, \\, or null byte)".into(),
        ));
    }
    Ok(())
}

// ============================================================================
// Manager
// ============================================================================

/// Snapshot business logic: creation, lookup, removal, restore, cleanup.
///
/// VM-agnostic — no quiescing, no locking. `LocalSnapshotBackend` orchestrates
/// those concerns and delegates the disk + DB operations here.
///
/// Snapshots are stored in per-box directories:
///   `boxes/{box_id}/snapshots/{name}/disk.qcow2`
#[derive(Clone)]
pub(crate) struct SnapshotManager {
    store: SnapshotStore,
    backing: crate::db::BackingDb,
}

impl SnapshotManager {
    pub(crate) fn new(store: SnapshotStore) -> Self {
        let backing = crate::db::BackingDb::new(store.db());
        Self { store, backing }
    }

    #[cfg(test)]
    pub(crate) fn backing(&self) -> &crate::db::BackingDb {
        &self.backing
    }

    /// Expose the underlying store for direct queries.
    #[allow(dead_code)] // reserved for future use
    pub(crate) fn store(&self) -> &SnapshotStore {
        &self.store
    }

    /// Check if a snapshot with the given name exists for a box.
    pub(crate) fn exists(&self, box_id: &str, name: &str) -> BoxliteResult<bool> {
        Ok(self.store.find(box_id, name)?.is_some())
    }

    /// List all snapshots for a box. Newest first.
    pub(crate) fn list(&self, box_id: &str) -> BoxliteResult<Vec<SnapshotInfo>> {
        self.store.list(box_id)
    }

    /// Get a single snapshot by box ID and name.
    pub(crate) fn get(&self, box_id: &str, name: &str) -> BoxliteResult<Option<SnapshotInfo>> {
        self.store.find(box_id, name)
    }

    pub(super) fn reserve_directory(
        box_home: &Path,
        name: &str,
    ) -> BoxliteResult<tempfile::TempDir> {
        let parent = box_home.join("snapshots");
        fs::create_dir_all(&parent)?;
        // Use the exact snapshot name and clean up until the directory is retained.
        tempfile::Builder::new()
            .prefix(name)
            .rand_bytes(0)
            .tempdir_in(&parent)
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::AlreadyExists => BoxliteError::AlreadyExists(format!(
                    "snapshot directory '{}' already exists",
                    parent.join(name).display()
                )),
                _ => error.into(),
            })
    }

    pub(crate) fn prepare_copy(
        &self,
        box_home: &Path,
        name: &str,
        box_id: &str,
    ) -> BoxliteResult<SnapshotCopy> {
        let source = box_home.join("disks").join(disk_filenames::CONTAINER_DISK);
        let directory = Self::reserve_directory(box_home, name)?;
        let path = directory.path().join(disk_filenames::CONTAINER_DISK);
        let info = SnapshotInfo {
            id: nanoid::nanoid!(8),
            box_id: box_id.to_owned(),
            name: name.to_owned(),
            created_at: chrono::Utc::now().timestamp(),
            disk_info: crate::disk::DiskInfo {
                base_path: path.to_string_lossy().into_owned(),
                container_disk_bytes: 0,
                size_bytes: 0,
            },
        };
        let edges: Vec<_> = crate::disk::read_backing_file_path(&source)?
            .map(|parent| vec![(parent, path.to_string_lossy().into_owned())])
            .unwrap_or_default();
        let intent = self.backing.begin(&[], &edges)?;
        Ok(SnapshotCopy {
            source,
            directory,
            info,
            intent,
        })
    }

    pub(crate) fn copy_disk(mut copy: SnapshotCopy) -> BoxliteResult<SnapshotCopy> {
        match crate::disk::copy_qcow2(&copy.source, copy.info.disk_info.as_path()) {
            Ok(info) => copy.info.disk_info = info,
            Err(error) => {
                if !copy.info.disk_info.as_path().exists() {
                    let _ = copy.intent.abort();
                }
                return Err(error);
            }
        }
        Ok(copy)
    }

    pub(crate) fn publish_copy(&self, copy: SnapshotCopy) -> BoxliteResult<SnapshotInfo> {
        let SnapshotCopy {
            directory,
            info,
            intent,
            ..
        } = copy;
        File::open(info.disk_info.as_path())?.sync_all()?;
        // Persist the entry at each level up to the already-created box directory.
        for dir in directory.path().ancestors().take(3) {
            File::open(dir)?.sync_all()?;
        }

        let directory = directory.keep();
        if let Err(error) = self.store.save(&info) {
            if matches!(self.get(&info.box_id, &info.name), Ok(None)) {
                if fs::remove_dir_all(&directory).is_ok() || !directory.exists() {
                    let _ = intent.abort();
                }
            }
            return Err(error);
        }
        intent.commit()?;
        Ok(info)
    }

    /// Move a stopped box's disk into its reserved snapshot directory and register it.
    pub(super) fn create(
        &self,
        box_home: &Path,
        snapshot_dir: &Path,
        name: &str,
        box_id: &str,
    ) -> BoxliteResult<SnapshotInfo> {
        let disks_dir = box_home.join("disks");
        let container_disk = disks_dir.join(disk_filenames::CONTAINER_DISK);

        if !container_disk.exists() {
            return Err(BoxliteError::Storage(format!(
                "Container disk not found at {}",
                container_disk.display()
            )));
        }

        // Move the disk into the snapshot and create a COW child at the original path.
        let snap_disk = snapshot_dir.join(disk_filenames::CONTAINER_DISK);
        let mut edges = vec![(
            snap_disk.to_string_lossy().into_owned(),
            container_disk.to_string_lossy().into_owned(),
        )];
        if let Some(parent) = crate::disk::read_backing_file_path(&container_disk)? {
            edges.push((parent, snap_disk.to_string_lossy().into_owned()));
        }
        let intent = self.backing.begin(
            &[
                container_disk.to_string_lossy().into_owned(),
                snap_disk.to_string_lossy().into_owned(),
            ],
            &edges,
        )?;
        let forked = crate::disk::fork_qcow2(&container_disk, &snap_disk)?;
        let disk_info = crate::disk::DiskInfo::from(&forked);
        // forked is persistent (won't be deleted on drop)

        // Register the new snapshot.
        let snapshot_id = nanoid::nanoid!(8);
        let now = chrono::Utc::now().timestamp();
        let info = SnapshotInfo {
            id: snapshot_id,
            box_id: box_id.to_string(),
            name: name.to_string(),
            created_at: now,
            disk_info,
        };
        self.store.save(&info)?;
        intent.commit()?;

        Ok(info)
    }

    /// Remove a snapshot. Refuses if any disk in the system depends on it.
    ///
    /// Walks full qcow2 backing chains to detect dependencies:
    /// 1. Box's current container disk
    /// 2. Other snapshot disks for this box
    /// 3. Clone base disks in `bases/`
    pub(crate) fn remove(
        &self,
        box_id: &str,
        name: &str,
        _container_disk: &Path,
        _bases_dir: &Path,
    ) -> BoxliteResult<()> {
        let info = self.store.find(box_id, name)?.ok_or_else(|| {
            BoxliteError::NotFound(format!(
                "snapshot '{}' not found for box '{}'",
                name, box_id
            ))
        })?;

        let snap_disk = info.disk_info.to_path_buf();
        let snap_exists = snap_disk.try_exists().map_err(|e| {
            BoxliteError::Storage(format!(
                "Cannot remove snapshot '{}': failed to inspect snapshot disk {}: {}",
                name,
                snap_disk.display(),
                e
            ))
        })?;
        if !snap_exists {
            // Snapshot disk already gone — just clean up DB record.
            self.store.delete(&info.id)?;
            return Ok(());
        }

        if self.backing.is_referenced(&snap_disk).map_err(|e| {
            BoxliteError::Storage(format!(
                "Cannot check snapshot '{}' dependencies: {e}",
                name
            ))
        })? {
            return Err(BoxliteError::InvalidState(
                "Cannot remove snapshot: a live disk depends on this snapshot".to_string(),
            ));
        }

        let intent = self
            .backing
            .begin(&[snap_disk.to_string_lossy().into_owned()], &[])?;
        self.store.delete(&info.id)?;
        let dir = snap_disk.parent().unwrap_or(Path::new(""));
        if !dir.exists() || std::fs::remove_dir_all(dir).is_ok() {
            intent.commit()?;
        }
        Ok(())
    }

    /// Restore disks from a snapshot (COW child of snapshot file).
    pub(crate) fn restore_disks(
        &self,
        box_id: &str,
        name: &str,
        disks_dir: &Path,
    ) -> BoxliteResult<()> {
        let info = self.store.find(box_id, name)?.ok_or_else(|| {
            BoxliteError::NotFound(format!(
                "snapshot '{}' not found for box '{}'",
                name, box_id
            ))
        })?;

        let snap_disk = info.disk_info.to_path_buf();
        if !snap_disk.exists() {
            return Err(BoxliteError::Storage(format!(
                "Snapshot container disk not found at {}",
                snap_disk.display()
            )));
        }

        // Replace current container disk with a COW child of the snapshot.
        let container_disk = disks_dir.join(disk_filenames::CONTAINER_DISK);
        let guest_disk = disks_dir.join(disk_filenames::GUEST_ROOTFS_DISK);
        let intent = self.backing.begin(
            &[
                container_disk.to_string_lossy().into_owned(),
                guest_disk.to_string_lossy().into_owned(),
            ],
            &[(
                snap_disk.to_string_lossy().into_owned(),
                container_disk.to_string_lossy().into_owned(),
            )],
        )?;
        if container_disk.exists() {
            std::fs::remove_file(&container_disk).map_err(|e| {
                BoxliteError::Storage(format!("Failed to remove current container disk: {}", e))
            })?;
        }

        Qcow2Helper::create_cow_child_disk(
            &snap_disk,
            BackingFormat::Qcow2,
            &container_disk,
            info.disk_info.container_disk_bytes,
        )?
        .leak();

        // Delete guest-rootfs.qcow2 so next start recreates it fresh from cache.
        if guest_disk.exists() {
            let _ = std::fs::remove_file(&guest_disk);
        }
        intent.commit()?;

        Ok(())
    }

    /// Remove all snapshots for a box (files + DB records).
    ///
    /// Best-effort: logs errors but doesn't fail. Used during box deletion.
    pub(crate) fn remove_all_for_box(&self, box_id: &str, box_home: &Path) {
        let snaps = match self.store.list(box_id) {
            Ok(snaps) => snaps,
            Err(error) => {
                tracing::warn!(%error, "Cannot list snapshots; retaining snapshot files");
                return;
            }
        };
        let home = crate::db::backing::canon(&box_home.join("snapshots"));
        let mut retained: Vec<String> = Vec::new();
        // Newest first: a retained child keeps its older parent on the same chain.
        for info in &snaps {
            let disk = info.disk_info.to_path_buf();
            let canonical = crate::db::backing::canon(&disk);
            if !disk.exists() {
                if let Ok(op) = self.backing.begin(std::slice::from_ref(&canonical), &[]) {
                    let _ = op.commit();
                }
                continue;
            }
            let keep = self
                .backing
                .any_reference(&disk, |owner| {
                    !Path::new(owner).starts_with(&home)
                        || retained.iter().any(|path| path == owner)
                })
                .unwrap_or(true);
            if keep {
                retained.push(canonical);
                continue;
            }
            let op = match self.backing.begin(std::slice::from_ref(&canonical), &[]) {
                Ok(op) => op,
                Err(error) => {
                    tracing::warn!(%error, path=%disk.display(), "Retaining snapshot");
                    retained.push(canonical);
                    continue;
                }
            };
            let dir = disk.parent().unwrap_or(Path::new(""));
            if !dir.exists() || fs::remove_dir_all(dir).is_ok() {
                let _ = op.commit();
            }
        }
        if let Err(error) = self.store.delete_all_for_box(box_id) {
            tracing::warn!(%error, "Cannot delete snapshot records for removed box");
        }

        let dir = box_home.join("snapshots");
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let canonical = crate::db::backing::canon(&path);
            if retained
                .iter()
                .any(|kept| Path::new(kept).starts_with(&canonical))
            {
                continue;
            }
            let disk = if entry.file_type().is_ok_and(|t| t.is_dir()) {
                path.join(disk_filenames::CONTAINER_DISK)
            } else if path.extension().is_some_and(|e| e == "qcow2") {
                path.clone()
            } else {
                continue;
            };
            if !disk.exists() {
                continue;
            }
            let owner = crate::db::backing::canon(&disk);
            let keep = self
                .backing
                .any_reference(&disk, |p| {
                    !Path::new(p).starts_with(&home) || retained.iter().any(|r| r == p)
                })
                .unwrap_or(true);
            if keep {
                continue;
            }
            let op = match self.backing.begin(std::slice::from_ref(&owner), &[]) {
                Ok(op) => op,
                Err(_) => continue,
            };
            let removed = if entry.file_type().is_ok_and(|t| t.is_dir()) {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
            if removed.is_ok() {
                let _ = op.commit();
            }
        }
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_snapshot_copy_publication_and_cleanup() {
        let home = tempfile::tempdir().unwrap();
        let manager = SnapshotManager::new(SnapshotStore::new(
            crate::db::Database::open(&home.path().join("boxlite.db")).unwrap(),
        ));
        let source = home
            .path()
            .join("disks")
            .join(disk_filenames::CONTAINER_DISK);
        Qcow2Helper::create_disk(&source, true).unwrap();

        let copy = manager
            .prepare_copy(home.path(), "published", "box")
            .unwrap();
        let copy = SnapshotManager::copy_disk(copy).unwrap();
        assert!(manager.get("box", "published").unwrap().is_none());
        let published = manager.publish_copy(copy).unwrap();
        assert_eq!(
            published.disk_info.as_path(),
            home.path().join("snapshots/published/disk.qcow2")
        );
        assert_eq!(
            manager.get("box", "published").unwrap().unwrap().id,
            published.id
        );

        let interrupted = manager
            .prepare_copy(home.path(), "interrupted", "box")
            .unwrap();
        let interrupted = SnapshotManager::copy_disk(interrupted).unwrap();
        let interrupted_path = interrupted
            .directory
            .keep()
            .join(disk_filenames::CONTAINER_DISK);
        assert!(manager.get("box", "interrupted").unwrap().is_none());
        assert!(matches!(
            manager.prepare_copy(home.path(), "interrupted", "box"),
            Err(BoxliteError::AlreadyExists(_))
        ));
        assert!(interrupted_path.is_file());
        assert!(published.disk_info.as_path().is_file());

        let copy = manager
            .prepare_copy(home.path(), "copy-error", "box")
            .unwrap();
        let obstructed_path = copy.info.disk_info.to_path_buf();
        fs::create_dir(&obstructed_path).unwrap();
        assert!(SnapshotManager::copy_disk(copy).is_err());
        assert!(!obstructed_path.exists());
        assert!(manager.get("box", "copy-error").unwrap().is_none());

        let copy = manager
            .prepare_copy(home.path(), "cancelled", "box")
            .unwrap();
        let copy = SnapshotManager::copy_disk(copy).unwrap();
        let cancelled_path = copy.info.disk_info.to_path_buf();
        drop(copy);
        assert!(manager.get("box", "cancelled").unwrap().is_none());
        assert!(!cancelled_path.exists());
        assert!(source.exists());
    }

    // ── validate_snapshot_name tests ──────────────────────────────────

    #[test]
    fn test_validate_snapshot_name_rejects_path_traversal() {
        assert!(validate_snapshot_name("../etc").is_err());
        assert!(validate_snapshot_name("../../root").is_err());
    }

    #[test]
    fn test_validate_snapshot_name_rejects_absolute() {
        assert!(validate_snapshot_name("/etc/shadow").is_err());
    }

    #[test]
    fn test_validate_snapshot_name_rejects_backslash() {
        assert!(validate_snapshot_name("foo\\bar").is_err());
    }

    #[test]
    fn test_validate_snapshot_name_rejects_null_byte() {
        assert!(validate_snapshot_name("foo\0bar").is_err());
    }

    #[test]
    fn test_validate_snapshot_name_rejects_dot_prefix() {
        assert!(validate_snapshot_name(".hidden").is_err());
    }

    #[test]
    fn test_validate_snapshot_name_rejects_empty() {
        assert!(validate_snapshot_name("").is_err());
    }

    #[test]
    fn test_validate_snapshot_name_rejects_long() {
        let long_name = "a".repeat(256);
        assert!(validate_snapshot_name(&long_name).is_err());
    }

    #[test]
    fn test_validate_snapshot_name_accepts_valid() {
        assert!(validate_snapshot_name("my-snap_v2.1").is_ok());
        assert!(validate_snapshot_name("UPPER").is_ok());
        assert!(validate_snapshot_name("123").is_ok());
        assert!(validate_snapshot_name(&"a".repeat(255)).is_ok());
    }

    #[test]
    fn test_remove_skips_subdirectory_in_bases_dir() {
        let home = tempfile::tempdir().unwrap();
        let manager = SnapshotManager::new(SnapshotStore::new(
            crate::db::Database::open(&home.path().join("boxlite.db")).unwrap(),
        ));
        let source = home
            .path()
            .join("disks")
            .join(disk_filenames::CONTAINER_DISK);
        Qcow2Helper::create_disk(&source, true).unwrap();

        let copy = manager.prepare_copy(home.path(), "snap-1", "box").unwrap();
        let copy = SnapshotManager::copy_disk(copy).unwrap();
        let published = manager.publish_copy(copy).unwrap();

        let bases_dir = home.path().join("bases");
        fs::create_dir_all(bases_dir.join("ignored.qcow2")).unwrap();

        manager
            .remove(
                "box",
                "snap-1",
                &home.path().join("disks/missing.qcow2"),
                &bases_dir,
            )
            .expect("subdirectories in bases_dir must be skipped");
        assert!(manager.get("box", "snap-1").unwrap().is_none());
        assert!(!published.disk_info.as_path().exists());
    }

    #[test]
    fn test_remove_ignores_untracked_corrupt_base_file() {
        let home = tempfile::tempdir().unwrap();
        let manager = SnapshotManager::new(SnapshotStore::new(
            crate::db::Database::open(&home.path().join("boxlite.db")).unwrap(),
        ));
        let source = home
            .path()
            .join("disks")
            .join(disk_filenames::CONTAINER_DISK);
        Qcow2Helper::create_disk(&source, true).unwrap();

        let copy = manager.prepare_copy(home.path(), "snap-1", "box").unwrap();
        let copy = SnapshotManager::copy_disk(copy).unwrap();
        let published = manager.publish_copy(copy).unwrap();

        let bases_dir = home.path().join("bases");
        fs::create_dir_all(&bases_dir).unwrap();
        fs::write(bases_dir.join("corrupted.qcow2"), b"QFI\xfb").unwrap();

        let result = manager.remove(
            "box",
            "snap-1",
            &home.path().join("disks/missing.qcow2"),
            &bases_dir,
        );

        result.unwrap();
        assert!(manager.get("box", "snap-1").unwrap().is_none());
        assert!(!published.disk_info.as_path().exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_remove_ignores_untracked_base_symlink() {
        let home = tempfile::tempdir().unwrap();
        let manager = SnapshotManager::new(SnapshotStore::new(
            crate::db::Database::open(&home.path().join("boxlite.db")).unwrap(),
        ));
        let source = home
            .path()
            .join("disks")
            .join(disk_filenames::CONTAINER_DISK);
        Qcow2Helper::create_disk(&source, true).unwrap();

        let copy = manager.prepare_copy(home.path(), "snap-1", "box").unwrap();
        let copy = SnapshotManager::copy_disk(copy).unwrap();
        let published = manager.publish_copy(copy).unwrap();

        let target_base = home.path().join("external-clone-base.qcow2");
        let _target_disk = Qcow2Helper::create_cow_child_disk(
            published.disk_info.as_path(),
            crate::disk::BackingFormat::Qcow2,
            &target_base,
            10 * 1024 * 1024 * 1024,
        )
        .unwrap();

        let bases_dir = home.path().join("bases");
        fs::create_dir_all(&bases_dir).unwrap();
        std::os::unix::fs::symlink(&target_base, bases_dir.join("linked-base.qcow2")).unwrap();

        let result = manager.remove(
            "box",
            "snap-1",
            &home.path().join("disks/missing.qcow2"),
            &bases_dir,
        );

        result.unwrap();
        assert!(manager.get("box", "snap-1").unwrap().is_none());
        assert!(!published.disk_info.as_path().exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_remove_ignores_untracked_dangling_symlink() {
        let home = tempfile::tempdir().unwrap();
        let manager = SnapshotManager::new(SnapshotStore::new(
            crate::db::Database::open(&home.path().join("boxlite.db")).unwrap(),
        ));
        let source = home
            .path()
            .join("disks")
            .join(disk_filenames::CONTAINER_DISK);
        Qcow2Helper::create_disk(&source, true).unwrap();

        let copy = manager.prepare_copy(home.path(), "snap-1", "box").unwrap();
        let copy = SnapshotManager::copy_disk(copy).unwrap();
        let published = manager.publish_copy(copy).unwrap();

        let bases_dir = home.path().join("bases");
        fs::create_dir_all(&bases_dir).unwrap();
        std::os::unix::fs::symlink(
            home.path().join("does-not-exist.qcow2"),
            bases_dir.join("dangling.qcow2"),
        )
        .unwrap();

        let result = manager.remove(
            "box",
            "snap-1",
            &home.path().join("disks/missing.qcow2"),
            &bases_dir,
        );

        result.unwrap();
        assert!(manager.get("box", "snap-1").unwrap().is_none());
        assert!(!published.disk_info.as_path().exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_remove_skips_dir_symlink_named_qcow2_in_bases_dir() {
        let home = tempfile::tempdir().unwrap();
        let manager = SnapshotManager::new(SnapshotStore::new(
            crate::db::Database::open(&home.path().join("boxlite.db")).unwrap(),
        ));
        let source = home
            .path()
            .join("disks")
            .join(disk_filenames::CONTAINER_DISK);
        Qcow2Helper::create_disk(&source, true).unwrap();

        let copy = manager.prepare_copy(home.path(), "snap-1", "box").unwrap();
        let copy = SnapshotManager::copy_disk(copy).unwrap();
        let published = manager.publish_copy(copy).unwrap();

        let target_dir = home.path().join("some-dir");
        fs::create_dir_all(&target_dir).unwrap();
        let bases_dir = home.path().join("bases");
        fs::create_dir_all(&bases_dir).unwrap();
        std::os::unix::fs::symlink(&target_dir, bases_dir.join("dir-link.qcow2")).unwrap();

        manager
            .remove(
                "box",
                "snap-1",
                &home.path().join("disks/missing.qcow2"),
                &bases_dir,
            )
            .expect("directory symlink named .qcow2 in bases_dir must be skipped");
        assert!(manager.get("box", "snap-1").unwrap().is_none());
        assert!(!published.disk_info.as_path().exists());
    }

    #[test]
    fn test_validate_snapshot_name_rejects_dot_and_dotdot() {
        assert!(validate_snapshot_name(".").is_err());
        assert!(validate_snapshot_name("..").is_err());
    }
}
