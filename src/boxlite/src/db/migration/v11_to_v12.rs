//! Add the backing-edge index and backfill only disks with a real header parent.
use std::path::Path;

use rusqlite::Connection;

use super::{Migration, db_err};
use crate::db::{backing::canon, schema};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};

pub(crate) struct AddDiskBacking;

impl Migration for AddDiskBacking {
    fn source_version(&self) -> i32 {
        11
    }
    fn target_version(&self) -> i32 {
        12
    }
    fn description(&self) -> &str {
        "Index real QCOW2 backing edges"
    }

    fn run(&self, conn: &Connection, home: Option<&Path>) -> BoxliteResult<()> {
        db_err!(conn.execute_batch(schema::DISK_BACKING_TABLE))?;
        let Some(home) = home else { return Ok(()) };
        let boxes = home.join("boxes");
        let entries = match std::fs::read_dir(&boxes) {
            Ok(entries) => entries.collect::<Result<Vec<_>, _>>(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => {
                return Err(BoxliteError::Storage(format!(
                    "Backfill {}: {e}",
                    boxes.display()
                )));
            }
        }?;
        for entry in entries {
            let dir = entry.path();
            if dir.is_dir() {
                crate::litebox::local_snapshot::recover_pending_snapshot(&dir);
                self.index_tree(conn, &dir)?;
            }
        }
        self.index_dir(conn, &home.join("bases"))
    }
}

impl AddDiskBacking {
    fn index_tree(&self, conn: &Connection, root: &Path) -> BoxliteResult<()> {
        for entry in walkdir::WalkDir::new(root).into_iter() {
            let entry = entry
                .map_err(|e| BoxliteError::Storage(format!("Backfill {}: {e}", root.display())))?;
            if entry.path().is_file() {
                self.index(conn, entry.path())?;
            }
        }
        Ok(())
    }

    fn index_dir(&self, conn: &Connection, root: &Path) -> BoxliteResult<()> {
        let entries = match std::fs::read_dir(root) {
            Ok(entries) => entries.collect::<Result<Vec<_>, _>>(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => {
                return Err(BoxliteError::Storage(format!(
                    "Backfill {}: {e}",
                    root.display()
                )));
            }
        };
        for entry in entries? {
            if entry.path().is_file() {
                self.index(conn, &entry.path())?;
            }
        }
        Ok(())
    }

    fn index(&self, conn: &Connection, disk: &Path) -> BoxliteResult<()> {
        if disk.extension().is_none_or(|e| e != "qcow2")
            || disk
                .file_name()
                .is_some_and(|n| n == crate::disk::constants::filenames::GUEST_ROOTFS_DISK)
        {
            return Ok(());
        }
        let Some(parent) = crate::disk::read_backing_file_path(disk)? else {
            return Ok(());
        };
        db_err!(conn.execute(
            "INSERT OR IGNORE INTO disk_backing(parent,owner,state) VALUES(?1,?2,'done')",
            rusqlite::params![canon(Path::new(&parent)), canon(disk)]
        ))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{BackingFormat, Qcow2Helper};
    use tempfile::TempDir;

    #[test]
    fn backfills_only_real_backing_edges() {
        let home = TempDir::new().unwrap();
        let disks = home.path().join("boxes/b1/disks");
        std::fs::create_dir_all(&disks).unwrap();
        let base = home.path().join("bases/base.qcow2");
        std::fs::create_dir_all(base.parent().unwrap()).unwrap();
        Qcow2Helper::create_disk(&base, true).unwrap();
        let child = disks.join("disk.qcow2");
        Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Qcow2, &child, 1024 * 1024)
            .unwrap()
            .leak();
        Qcow2Helper::create_disk(&disks.join("standalone.qcow2"), true).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        AddDiskBacking.run(&conn, Some(home.path())).unwrap();
        let rows: Vec<(String, String)> = conn
            .prepare("SELECT parent, owner FROM disk_backing")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows, vec![(canon(&base), canon(&child))]);
    }
}
