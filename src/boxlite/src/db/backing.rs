//! Durable QCOW2 backing edges. `intent` is written before a file mutation;
//! `done` is written after it succeeds.
use std::path::{Path, PathBuf};

use rusqlite::OptionalExtension;

use super::{Database, db_err};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};

#[derive(Clone)]
pub(crate) struct BackingDb {
    db: Database,
}

pub(crate) struct Intent {
    db: BackingDb,
    owners: Vec<String>,
}

impl Intent {
    pub(crate) fn commit(self) -> BoxliteResult<()> {
        self.db.resolve_owners(self.owners).map(|_| ())
    }

    pub(crate) fn abort(self) -> BoxliteResult<()> {
        self.db.resolve_owners(self.owners).map(|_| ())
    }

    pub(crate) fn owners_are_gone(&self) -> bool {
        self.owners
            .iter()
            .all(|p| matches!(Path::new(p).try_exists(), Ok(false)))
    }
}

impl BackingDb {
    pub(crate) fn new(db: Database) -> Self {
        Self { db }
    }

    /// Mark existing edges for `owners` as intent and persist intended edges
    /// in the same FULL-sync transaction before any disk file is touched.
    pub(crate) fn begin(
        &self,
        owners: &[String],
        edges: &[(String, String)],
    ) -> BoxliteResult<Intent> {
        let mut affected: Vec<String> = owners.iter().map(|p| canon(Path::new(p))).collect();
        let edges: Vec<(String, String)> = edges
            .iter()
            .map(|(parent, owner)| (canon(Path::new(parent)), canon(Path::new(owner))))
            .collect();
        for (_, owner) in &edges {
            if !affected.contains(owner) {
                affected.push(owner.clone());
            }
        }
        let conn = self.db.conn();
        db_err!(conn.execute_batch("PRAGMA synchronous=FULL;"))?;
        let result: BoxliteResult<()> = (|| {
            let tx = db_err!(conn.unchecked_transaction())?;
            for owner in &affected {
                db_err!(tx.execute(
                    "UPDATE disk_backing SET state='intent' WHERE owner=?1",
                    [owner]
                ))?;
            }
            for (parent, owner) in &edges {
                db_err!(tx.execute(
                    "INSERT INTO disk_backing(parent,owner,state) VALUES(?1,?2,'intent') \
                     ON CONFLICT(parent,owner) DO UPDATE SET state='intent'",
                    rusqlite::params![parent, owner]
                ))?;
            }
            db_err!(tx.commit())?;
            Ok(())
        })();
        let restored = db_err!(conn.execute_batch("PRAGMA synchronous=NORMAL;"));
        result?;
        restored?;
        Ok(Intent {
            db: self.clone(),
            owners: affected,
        })
    }

    /// Resolve every intent on startup. Only the disks named by intent rows
    /// are inspected; an unreadable header keeps its intent for fail-closed
    /// dependency checks.
    pub(crate) fn recover(&self) -> BoxliteResult<usize> {
        let owners = {
            let conn = self.db.conn();
            let mut st = db_err!(
                conn.prepare("SELECT DISTINCT owner FROM disk_backing WHERE state='intent'")
            )?;
            let rows = db_err!(st.query_map([], |r| r.get(0)))?;
            rows.collect::<Result<Vec<String>, _>>()
                .map_err(|e| BoxliteError::Database(e.to_string()))?
        };
        self.resolve_owners(owners)
    }

    fn resolve_owners(&self, owners: impl IntoIterator<Item = String>) -> BoxliteResult<usize> {
        let mut n = 0;
        for owner in owners {
            let Some(actual) = actual_parent(Path::new(&owner))? else {
                continue;
            };
            let conn = self.db.conn();
            let tx = db_err!(conn.unchecked_transaction())?;
            db_err!(tx.execute("DELETE FROM disk_backing WHERE owner=?1", [&owner]))?;
            if let Some(parent) = actual {
                db_err!(tx.execute(
                    "INSERT INTO disk_backing(parent,owner,state) VALUES(?1,?2,'done')",
                    rusqlite::params![parent, owner]
                ))?;
            }
            db_err!(tx.commit())?;
            n += 1;
        }
        Ok(n)
    }

    /// True when `target` must be retained. Completed rows with a live owner
    /// answer without reading headers. Intent rows inspect only their owners.
    pub(crate) fn is_referenced(&self, target: &Path) -> BoxliteResult<bool> {
        self.any_reference(target, |_| true)
    }

    pub(crate) fn any_reference(
        &self,
        target: &Path,
        accept: impl Fn(&str) -> bool,
    ) -> BoxliteResult<bool> {
        let target = canon(target);
        let rows: Vec<(String, String)> = {
            let conn = self.db.conn();
            let mut st =
                db_err!(conn.prepare("SELECT owner,state FROM disk_backing WHERE parent=?1"))?;
            let rows = db_err!(st.query_map([&target], |r| Ok((r.get(0)?, r.get(1)?))))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| BoxliteError::Database(e.to_string()))?
        };
        for (owner, state) in rows {
            if !accept(&owner) {
                continue;
            }
            let exists = Path::new(&owner).try_exists().map_err(|e| {
                BoxliteError::Storage(format!("Cannot inspect backing owner {owner}: {e}"))
            })?;
            if state == "done" {
                if exists {
                    return Ok(true);
                }
                let conn = self.db.conn();
                let _ = db_err!(conn.execute(
                    "DELETE FROM disk_backing WHERE parent=?1 AND owner=?2 AND state='done'",
                    rusqlite::params![target, owner]
                ));
            } else {
                if !exists {
                    return Ok(true);
                }
                let owner = Path::new(&owner);
                if crate::disk::read_backing_file_path(owner)?
                    .is_some_and(|parent| canon(Path::new(&parent)) == target)
                    || crate::disk::is_backing_dependency(target.as_ref(), owner)?
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Completed direct parent of an owner, used to cascade base GC from DB.
    pub(crate) fn parent(&self, owner: &Path) -> BoxliteResult<Option<PathBuf>> {
        let conn = self.db.conn();
        let row: Option<String> = db_err!(
            conn.query_row(
                "SELECT parent FROM disk_backing WHERE owner=?1 AND state='done' LIMIT 1",
                [canon(owner)],
                |r| r.get(0),
            )
            .optional()
        )?;
        Ok(row.map(PathBuf::from))
    }

    pub(crate) fn all_parents(&self) -> BoxliteResult<Vec<PathBuf>> {
        let conn = self.db.conn();
        let mut st = db_err!(conn.prepare("SELECT DISTINCT parent FROM disk_backing"))?;
        let rows = db_err!(st.query_map([], |r| r.get::<_, String>(0)))?;
        let parents = rows
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| BoxliteError::Database(e.to_string()))?;
        Ok(parents.into_iter().map(PathBuf::from).collect())
    }

    pub(crate) fn owners_under(&self, dir: &Path) -> BoxliteResult<Vec<String>> {
        let prefix = canon(dir);
        let conn = self.db.conn();
        let mut st = db_err!(conn.prepare("SELECT DISTINCT owner FROM disk_backing"))?;
        let rows = db_err!(st.query_map([], |r| r.get(0)))?;
        let owners = rows
            .collect::<Result<Vec<String>, _>>()
            .map_err(|e| BoxliteError::Database(e.to_string()))?;
        Ok(owners
            .into_iter()
            .filter(|owner| Path::new(owner).starts_with(&prefix))
            .collect())
    }
}

fn actual_parent(owner: &Path) -> BoxliteResult<Option<Option<String>>> {
    match owner.try_exists() {
        Ok(false) => Ok(Some(None)),
        Err(e) => Err(BoxliteError::Storage(format!(
            "Cannot inspect backing owner {}: {e}",
            owner.display()
        ))),
        Ok(true) => match crate::disk::read_backing_file_path(owner) {
            Ok(parent) => Ok(Some(parent.map(|p| canon(Path::new(&p))))),
            Err(e) => {
                tracing::warn!(path=%owner.display(), %e, "Keeping intent: unreadable header");
                Ok(None)
            }
        },
    }
}

pub(crate) fn canon(path: &Path) -> String {
    if let Ok(p) = path.canonicalize() {
        return p.to_string_lossy().into_owned();
    }
    let mut tail = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(mut p) = parent.canonicalize() {
            for name in tail.iter().rev() {
                p.push(name);
            }
            return p.to_string_lossy().into_owned();
        }
        cur = parent;
    }
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{BackingFormat, Qcow2Helper};
    use tempfile::TempDir;

    fn setup() -> (TempDir, BackingDb, PathBuf, PathBuf) {
        let dir = TempDir::new().unwrap();
        let db = BackingDb::new(Database::open(&dir.path().join("t.db")).unwrap());
        let parent = dir.path().join("parent.qcow2");
        Qcow2Helper::create_disk(&parent, true).unwrap();
        let child = dir.path().join("child.qcow2");
        Qcow2Helper::create_cow_child_disk(&parent, BackingFormat::Qcow2, &child, 1024 * 1024)
            .unwrap()
            .leak();
        (dir, db, parent, child)
    }

    fn states(db: &BackingDb, parent: &str) -> Vec<String> {
        let conn = db.db.conn();
        let mut st = conn
            .prepare("SELECT state FROM disk_backing WHERE parent=?1 ORDER BY state")
            .unwrap();
        st.query_map([parent], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn intent_reads_only_its_owner_and_recovery_follows_the_header() {
        let (dir, db, old, child) = setup();
        let old = canon(&old);
        let owner = canon(&child);
        db.begin(&[], &[(old.clone(), owner.clone())])
            .unwrap()
            .commit()
            .unwrap();
        let fresh = dir.path().join("fresh.qcow2");
        Qcow2Helper::create_disk(&fresh, true).unwrap();
        let fresh = canon(&fresh);
        let intent = db
            .begin(&[owner.clone()], &[(fresh.clone(), owner.clone())])
            .unwrap();
        assert_eq!(states(&db, &old), ["intent"]);
        assert_eq!(states(&db, &fresh), ["intent"]);
        assert!(db.is_referenced(Path::new(&old)).unwrap());
        assert!(!db.is_referenced(Path::new(&fresh)).unwrap());

        // Crash before the header changes: recovery rolls the intent back.
        db.recover().unwrap();
        assert_eq!(states(&db, &old), ["done"]);
        assert!(states(&db, &fresh).is_empty());
        assert!(intent.owners_are_gone() == false);

        // Executed mutation: the header now points at `fresh`, so recovery commits it.
        std::fs::remove_file(&child).unwrap();
        Qcow2Helper::create_cow_child_disk(
            Path::new(&fresh),
            BackingFormat::Qcow2,
            &child,
            1024 * 1024,
        )
        .unwrap()
        .leak();
        let _intent = db
            .begin(&[owner.clone()], &[(fresh.clone(), owner)])
            .unwrap();
        assert!(!db.is_referenced(Path::new(&old)).unwrap());
        assert!(db.is_referenced(Path::new(&fresh)).unwrap());
        db.recover().unwrap();
        assert!(states(&db, &old).is_empty());
        assert_eq!(states(&db, &fresh), ["done"]);
    }

    #[test]
    fn missing_intent_owner_blocks_until_completion() {
        let (dir, db, old, child) = setup();
        let old = canon(&old);
        let owner = canon(&child);
        db.begin(&[], &[(old.clone(), owner.clone())])
            .unwrap()
            .commit()
            .unwrap();
        let fresh = dir.path().join("fresh.qcow2");
        Qcow2Helper::create_disk(&fresh, true).unwrap();
        let fresh = canon(&fresh);
        let intent = db
            .begin(&[owner.clone()], &[(fresh.clone(), owner.clone())])
            .unwrap();
        std::fs::remove_file(&child).unwrap();
        assert!(
            db.is_referenced(Path::new(&old)).unwrap(),
            "missing intent owner must fail closed"
        );
        intent.commit().unwrap();
        assert!(states(&db, &old).is_empty());
        assert!(states(&db, &fresh).is_empty());
        assert!(!db.is_referenced(Path::new(&old)).unwrap());
    }

    #[test]
    fn unreadable_intent_owner_fails_closed() {
        let (dir, db, parent, child) = setup();
        let parent = canon(&parent);
        let owner = canon(&child);
        let intent = db.begin(&[], &[(parent.clone(), owner)]).unwrap();
        std::fs::write(&child, b"broken header").unwrap();
        assert!(db.is_referenced(Path::new(&parent)).is_err());
        assert_eq!(states(&db, &parent), ["intent"]);
        assert!(!intent.owners_are_gone());
        let _ = dir;
    }
}
