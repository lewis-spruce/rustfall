//! Task store (SQLite): active / queued / done tasks, notes and history.
//! The schema is unchanged, so an existing `tasks.sqlite` keeps working.
//! "Paused" (running when the brain quit) is a queued task with a `paused`
//! history row, so the status check in the schema still holds.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};

use crate::error::{Error, Result};

/// Open tasks the planner is told about.
const SUMMARY_TASKS: i64 = 8;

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

/// A task from the last few minutes, for the planner's "recent tasks" hint.
#[derive(Debug, Clone, PartialEq)]
pub struct Recent {
    pub id: i64,
    pub title: String,
    pub ago_s: f64,
    /// `status: summary` of the run, or "finished" / "not finished"
    pub outcome: String,
    /// typed or spoken by the user (not added by the model)
    pub by_user: bool,
}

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

    /// Queue a task behind the running one, whatever the store holds.
    pub fn add_queued(&self, title: &str) -> Result<Task> {
        let t = now();
        let id = {
            let db = self.db.lock().unwrap();
            db.execute("INSERT INTO tasks (title, status, created, updated) VALUES (?,?,?,?)", params![title, "queued", t, t])
                .map_err(db_err)?;
            db.last_insert_rowid()
        };
        self.log("task_add", title, Some(id))?;
        Ok(Task { id, title: title.to_string(), status: "queued".into() })
    }

    /// Tasks that are not done, newest first, at most `limit`.
    pub fn unfinished(&self, limit: i64) -> Result<Vec<Task>> {
        let db = self.db.lock().unwrap();
        let mut st =
            db.prepare("SELECT id, title, status FROM tasks WHERE status != 'done' ORDER BY id DESC LIMIT ?").map_err(db_err)?;
        let mut rows: Vec<Task> = st
            .query_map(params![limit], |r| Ok(Task { id: r.get(0)?, title: r.get(1)?, status: r.get(2)? }))
            .map_err(db_err)?
            .collect::<Result<_, _>>()
            .map_err(db_err)?;
        rows.reverse();
        Ok(rows)
    }

    /// The `kind` rows of a task's history, oldest first (the last `limit`).
    pub fn history(&self, task_id: i64, kind: &str, limit: i64) -> Result<Vec<String>> {
        let db = self.db.lock().unwrap();
        let mut st =
            db.prepare("SELECT text FROM history WHERE task_id=? AND kind=? ORDER BY id DESC LIMIT ?").map_err(db_err)?;
        let mut out: Vec<String> = st
            .query_map(params![task_id, kind, limit], |r| r.get(0))
            .map_err(db_err)?
            .collect::<Result<_, _>>()
            .map_err(db_err)?;
        out.reverse();
        Ok(out)
    }

    /// Queued tasks that were running when the last brain quit and have not
    /// been picked up since. Never started again on their own.
    pub fn paused(&self) -> Result<HashSet<i64>> {
        let db = self.db.lock().unwrap();
        let mut st = db
            .prepare(
                "SELECT t.id FROM tasks t WHERE t.status='queued' AND EXISTS (
                   SELECT 1 FROM history p WHERE p.task_id=t.id AND p.kind='paused' AND p.id >
                   COALESCE((SELECT MAX(a.id) FROM history a WHERE a.task_id=t.id AND a.kind='task_activate'), 0))",
            )
            .map_err(db_err)?;
        let ids = st.query_map([], |r| r.get(0)).map_err(db_err)?.collect::<Result<_, _>>().map_err(db_err)?;
        Ok(ids)
    }

    /// App start: whatever was active when the last brain quit is paused,
    /// never resumed by itself. Paused or queued tasks untouched for over
    /// `stale_after_s` are closed so the list cannot grow for ever.
    /// Returns how many tasks were paused.
    pub fn recover(&self, stale_after_s: f64) -> Result<usize> {
        let t = now();
        let ids: Vec<i64> = {
            let db = self.db.lock().unwrap();
            db.execute(
                "UPDATE tasks SET status='done', updated=? WHERE status='queued' AND updated < ?",
                params![t, t - stale_after_s],
            )
            .map_err(db_err)?;
            let mut st = db.prepare("SELECT id FROM tasks WHERE status='active'").map_err(db_err)?;
            let ids = st.query_map([], |r| r.get(0)).map_err(db_err)?.collect::<Result<_, _>>().map_err(db_err)?;
            db.execute("UPDATE tasks SET status='queued', updated=? WHERE status='active'", params![t]).map_err(db_err)?;
            ids
        };
        for id in &ids {
            self.log("paused", "paused because rustfall quit", Some(*id))?;
            self.note("paused because rustfall quit", Some(*id))?;
        }
        Ok(ids.len())
    }

    /// Tasks touched in the last `window_s` seconds, newest first, apart from
    /// `exclude`: (id, title, seconds ago, how it ended, typed by the user).
    pub fn recent(&self, window_s: f64, limit: i64, exclude: Option<i64>) -> Result<Vec<Recent>> {
        let t = now();
        let db = self.db.lock().unwrap();
        let mut st = db
            .prepare(
                "SELECT t.id, t.title, t.status, t.updated,
                   (SELECT h.text FROM history h WHERE h.task_id=t.id AND h.kind='task_end' ORDER BY h.id DESC LIMIT 1),
                   EXISTS (SELECT 1 FROM history u WHERE u.task_id=t.id AND u.kind='task_user')
                 FROM tasks t WHERE t.updated >= ? AND t.id != ? ORDER BY t.updated DESC, t.id DESC LIMIT ?",
            )
            .map_err(db_err)?;
        let rows = st
            .query_map(params![t - window_s, exclude.unwrap_or(-1), limit], |r| {
                let status: String = r.get(2)?;
                let ended: Option<String> = r.get(4)?;
                let updated: f64 = r.get(3)?;
                Ok(Recent {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    ago_s: (t - updated).max(0.0),
                    outcome: ended.unwrap_or_else(|| if status == "done" { "finished".into() } else { "not finished".into() }),
                    by_user: r.get(5)?,
                })
            })
            .map_err(db_err)?
            .collect::<Result<_, _>>()
            .map_err(db_err)?;
        Ok(rows)
    }

    pub fn summary(&self) -> Result<String> {
        // The newest few only: a store that lives across restarts keeps old paused tasks.
        let lines: Vec<String> =
            self.unfinished(SUMMARY_TASKS)?.into_iter().map(|t| format!("#{} [{}] {}", t.id, t.status, t.title)).collect();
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
