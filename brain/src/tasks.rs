//! Task store (SQLite): active / queued / done tasks, notes and history.
//! The schema is unchanged, so an existing `tasks.sqlite` keeps working.

use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};

use crate::error::{Error, Result};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS tasks (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  title TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('active','queued','done')),
  created REAL NOT NULL,
  updated REAL NOT NULL
);
CREATE TABLE IF NOT EXISTS notes (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  task_id INTEGER,
  text TEXT NOT NULL,
  created REAL NOT NULL
);
CREATE TABLE IF NOT EXISTS history (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  task_id INTEGER,
  session TEXT,
  kind TEXT NOT NULL,
  text TEXT NOT NULL,
  created REAL NOT NULL
);
";

#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    pub id: i64,
    pub title: String,
    pub status: String,
}

pub struct TaskStore {
    db: Mutex<Connection>,
    pub session: String,
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn db_err(e: rusqlite::Error) -> Error {
    Error::new("OperationalError", e.to_string())
}

impl TaskStore {
    /// An in-memory store (tests, servers without a data dir).
    pub fn memory() -> Self {
        Self::open(":memory:", "").expect("in-memory sqlite")
    }

    pub fn open(path: impl AsRef<Path>, session: &str) -> Result<Self> {
        let path = path.as_ref();
        let conn = if path.as_os_str() == ":memory:" {
            Connection::open_in_memory().map_err(db_err)?
        } else {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                // Private like the brain's control socket, which shares this folder.
                create_private_dir(parent)?;
            }
            create_private_file(path)?;
            Connection::open(path).map_err(db_err)?
        };
        conn.execute_batch(SCHEMA).map_err(db_err)?;
        Ok(TaskStore { db: Mutex::new(conn), session: session.to_string() })
    }

    fn deactivate(db: &Connection) -> Result<()> {
        db.execute("UPDATE tasks SET status='queued', updated=? WHERE status='active'", params![now()]).map_err(db_err)?;
        Ok(())
    }

    pub fn add(&self, title: &str, activate: bool) -> Result<Task> {
        let t = now();
        let mut status = "queued";
        let id = {
            let db = self.db.lock().unwrap();
            if activate || Self::active_in(&db)?.is_none() {
                Self::deactivate(&db)?;
                status = "active";
            }
            db.execute("INSERT INTO tasks (title, status, created, updated) VALUES (?,?,?,?)", params![title, status, t, t])
                .map_err(db_err)?;
            db.last_insert_rowid()
        };
        self.log("task_add", title, Some(id))?;
        Ok(Task { id, title: title.to_string(), status: status.into() })
    }

    pub fn activate(&self, task_id: i64) -> Result<Option<Task>> {
        if self.get(task_id)?.is_none() {
            return Ok(None);
        }
        {
            let db = self.db.lock().unwrap();
            Self::deactivate(&db)?;
            db.execute("UPDATE tasks SET status='active', updated=? WHERE id=?", params![now(), task_id]).map_err(db_err)?;
        }
        self.log("task_activate", "", Some(task_id))?;
        self.get(task_id)
    }

    pub fn done(&self, task_id: i64) -> Result<Option<Task>> {
        if self.get(task_id)?.is_none() {
            return Ok(None);
        }
        self.db
            .lock()
            .unwrap()
            .execute("UPDATE tasks SET status='done', updated=? WHERE id=?", params![now(), task_id])
            .map_err(db_err)?;
        self.log("task_done", "", Some(task_id))?;
        self.get(task_id)
    }

    pub fn get(&self, task_id: i64) -> Result<Option<Task>> {
        let db = self.db.lock().unwrap();
        db.query_row("SELECT id, title, status FROM tasks WHERE id=?", params![task_id], |r| {
            Ok(Task { id: r.get(0)?, title: r.get(1)?, status: r.get(2)? })
        })
        .optional()
        .map_err(db_err)
    }

    fn active_in(db: &Connection) -> Result<Option<Task>> {
        db.query_row("SELECT id, title, status FROM tasks WHERE status='active' ORDER BY updated DESC", [], |r| {
            Ok(Task { id: r.get(0)?, title: r.get(1)?, status: r.get(2)? })
        })
        .optional()
        .map_err(db_err)
    }

    pub fn active(&self) -> Result<Option<Task>> {
        Self::active_in(&self.db.lock().unwrap())
    }

    pub fn list(&self, status: Option<&str>) -> Result<Vec<Task>> {
        let db = self.db.lock().unwrap();
        let map = |r: &rusqlite::Row| Ok(Task { id: r.get(0)?, title: r.get(1)?, status: r.get(2)? });
        let rows: Vec<Task> = match status {
            Some(s) if !s.is_empty() => {
                let mut st = db.prepare("SELECT id, title, status FROM tasks WHERE status=? ORDER BY id").map_err(db_err)?;
                st.query_map(params![s], map).map_err(db_err)?.collect::<Result<_, _>>().map_err(db_err)?
            }
            _ => {
                let mut st = db.prepare("SELECT id, title, status FROM tasks ORDER BY id").map_err(db_err)?;
                st.query_map([], map).map_err(db_err)?.collect::<Result<_, _>>().map_err(db_err)?
            }
        };
        Ok(rows)
    }

    pub fn note(&self, text: &str, task_id: Option<i64>) -> Result<()> {
        let task_id = match task_id {
            Some(id) => Some(id),
            None => self.active()?.map(|t| t.id),
        };
        self.db
            .lock()
            .unwrap()
            .execute("INSERT INTO notes (task_id, text, created) VALUES (?,?,?)", params![task_id, text, now()])
            .map_err(db_err)?;
        Ok(())
    }

    pub fn notes(&self, task_id: Option<i64>, limit: i64) -> Result<Vec<String>> {
        let db = self.db.lock().unwrap();
        let mut out: Vec<String> = match task_id {
            None => {
                let mut st = db.prepare("SELECT text FROM notes ORDER BY id DESC LIMIT ?").map_err(db_err)?;
                st.query_map(params![limit], |r| r.get(0)).map_err(db_err)?.collect::<Result<_, _>>().map_err(db_err)?
            }
            Some(id) => {
                let mut st = db.prepare("SELECT text FROM notes WHERE task_id=? ORDER BY id DESC LIMIT ?").map_err(db_err)?;
                st.query_map(params![id, limit], |r| r.get(0)).map_err(db_err)?.collect::<Result<_, _>>().map_err(db_err)?
            }
        };
        out.reverse();
        Ok(out)
    }

    pub fn log(&self, kind: &str, text: &str, task_id: Option<i64>) -> Result<()> {
        self.db
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO history (task_id, session, kind, text, created) VALUES (?,?,?,?,?)",
                params![task_id, self.session, kind, text, now()],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub fn summary(&self) -> Result<String> {
        let lines: Vec<String> = self
            .list(None)?
            .into_iter()
            .filter(|t| t.status != "done")
            .map(|t| format!("#{} [{}] {}", t.id, t.status, t.title))
            .collect();
        Ok(if lines.is_empty() { "none".into() } else { lines.join("\n") })
    }
}

/// mkdir -p with mode 0700 for the new directories (an existing one keeps its mode).
pub fn create_private_dir(path: &Path) -> Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(path).map_err(|e| Error::new("OSError", e.to_string()))
}

/// Create the file owner-only if missing and tighten an existing one to 0600,
/// before SQLite opens it (its -wal/-shm files copy the main file's mode).
fn create_private_file(path: &Path) -> Result<()> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let f = o.open(path).map_err(|e| Error::new("OSError", e.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(0o600)).map_err(|e| Error::new("OSError", e.to_string()))?;
    }
    drop(f);
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(p: &Path) -> u32 {
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn new_db_is_owner_only() {
        let d = std::env::temp_dir().join(format!("rf-tasks-{}-new", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let p = d.join("tasks.sqlite");
        let s = TaskStore::open(&p, "").unwrap();
        s.add("x", true).unwrap();
        assert_eq!(mode(&p), 0o600);
        for ext in ["-wal", "-shm"] {
            let side = std::path::PathBuf::from(format!("{}{ext}", p.display()));
            if side.exists() {
                assert_eq!(mode(&side) & 0o077, 0);
            }
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn existing_db_is_tightened() {
        let d = std::env::temp_dir().join(format!("rf-tasks-{}-old", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("tasks.sqlite");
        drop(TaskStore::open(&p, "").unwrap());
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        drop(TaskStore::open(&p, "").unwrap());
        assert_eq!(mode(&p), 0o600);
        let _ = std::fs::remove_dir_all(&d);
    }
}
