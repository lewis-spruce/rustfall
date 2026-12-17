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
/// Queued tasks older than this are left out of the planner's task list.
const SUMMARY_FRESH_S: f64 = 30.0 * 60.0;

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
CREATE INDEX IF NOT EXISTS history_task_kind ON history (task_id, kind);
CREATE INDEX IF NOT EXISTS notes_task ON notes (task_id);
CREATE INDEX IF NOT EXISTS tasks_status ON tasks (status);
";

/// History older than this is deleted when the store opens.
const HISTORY_KEEP_S: f64 = 30.0 * 86_400.0;

/// A line for the run history without what was typed or any credential:
/// `type "hunter2" (ok)` is kept as `type "[7 chars]" (ok)`. The history
/// is a plain file; a password must never land in it.
pub fn history_line(line: &str) -> String {
    let typed = line.starts_with("type ") || line.starts_with("type\t");
    let line = if typed {
        match line.find('"') {
            Some(open) => {
                let rest = &line[open + 1..];
                // the closing quote is the last one before the trailing "(status)"
                let close = rest.rfind("\" (").unwrap_or_else(|| rest.rfind('"').unwrap_or(rest.len()));
                format!("{}\"[{} chars]{}", &line[..open], rest[..close].chars().count(), &rest[close..])
            }
            None => "type [text hidden]".to_string(),
        }
    } else {
        line.to_string()
    };
    crate::redact::redact(&line)
}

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
            create_private_file(path)?;
            Connection::open(path).map_err(db_err)?
        };
        conn.execute_batch(SCHEMA).map_err(db_err)?;
        conn.execute("DELETE FROM history WHERE created < ?", params![now() - HISTORY_KEEP_S]).map_err(db_err)?;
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
        if status == "active" {
            self.log("owner", &std::process::id().to_string(), Some(id))?;
        }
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
        self.log("owner", &std::process::id().to_string(), Some(task_id))?;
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

    /// Unfinished tasks that are active or were touched after `since`, oldest first.
    fn unfinished_since(&self, limit: i64, since: f64) -> Result<Vec<Task>> {
        let db = self.db.lock().unwrap();
        let mut st = db
            .prepare(
                "SELECT id, title, status FROM tasks WHERE status = 'active' OR (status != 'done' AND updated >= ?) \
                 ORDER BY id DESC LIMIT ?",
            )
            .map_err(db_err)?;
        let mut rows: Vec<Task> = st
            .query_map(params![since, limit], |r| Ok(Task { id: r.get(0)?, title: r.get(1)?, status: r.get(2)? }))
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
            let active: Vec<i64> = st.query_map([], |r| r.get(0)).map_err(db_err)?.collect::<Result<_, _>>().map_err(db_err)?;
            let mut paused = Vec::new();
            for id in active {
                // Another live process (a CLI run, a second server) may still
                // own it: only what no live process claims is paused.
                let owner: Option<String> = db
                    .query_row(
                        "SELECT text FROM history WHERE task_id=? AND kind='owner' ORDER BY id DESC LIMIT 1",
                        params![id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(db_err)?;
                let other_alive = owner
                    .and_then(|o| o.trim().parse::<u32>().ok())
                    .is_some_and(|pid| pid != std::process::id() && process_alive(pid));
                if !other_alive {
                    db.execute("UPDATE tasks SET status='queued', updated=? WHERE id=?", params![t, id]).map_err(db_err)?;
                    paused.push(id);
                }
            }
            paused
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
        // The newest few only, and only the active task or ones queued
        // recently: a store that lives across restarts keeps old queued
        // requests, and listing them makes the model work on them.
        let since = now() - SUMMARY_FRESH_S;
        let lines: Vec<String> = self
            .unfinished_since(SUMMARY_TASKS, since)?
            .into_iter()
            .map(|t| format!("#{} [{}] {}", t.id, t.status, t.title))
            .collect();
        Ok(if lines.is_empty() { "none".into() } else { lines.join("\n") })
    }
}

/// Whether a process with this id exists (signal 0 checks without sending).
#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    // SAFETY: kill with signal 0 only tests that the process exists.
    let r = unsafe { libc::kill(pid as libc::pid_t, 0) };
    r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn process_alive(_pid: u32) -> bool {
    false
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
    b.create(path).map_err(|e| Error::new("OSError", e.to_string()))?;
    // A folder an older version made world-readable is tightened too.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_summary_leaves_out_requests_queued_long_ago() {
        let s = TaskStore::memory();
        let old = s.add_queued("show me a dry run").unwrap();
        s.db.lock().unwrap().execute("UPDATE tasks SET updated = ? WHERE id = ?", params![now() - 7200.0, old.id]).unwrap();
        let fresh = s.add_queued("open lichess").unwrap();
        let active = s.add("win a game of chess", true).unwrap();
        let summary = s.summary().unwrap();
        assert!(!summary.contains("dry run"), "{summary}");
        assert!(summary.contains(&format!("#{} [queued] open lichess", fresh.id)), "{summary}");
        assert!(summary.contains(&format!("#{} [active]", active.id)), "{summary}");
    }

    #[test]
    fn history_lines_never_keep_typed_text() {
        assert_eq!(history_line("type \"hunter2\" (ok)"), "type \"[7 chars]\" (ok)");
        assert_eq!(history_line("type #3 \"a \\\"quoted\\\" pw\" (ok)"), "type #3 \"[15 chars]\" (ok)");
        assert_eq!(history_line("click 4 6 (ok)"), "click 4 6 (ok)");
        assert!(!history_line("type \"sk-abcdefghijklmnop\"").contains("abcdef"));
    }

    fn tmp(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("rf-tasks-{tag}-{}-{}", std::process::id(), crate::telemetry::random_hex(6)))
    }

    #[cfg(unix)]
    #[test]
    fn the_folder_and_database_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp("perm");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let file = dir.join("tasks.sqlite");
        std::fs::write(&file, b"").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let t = TaskStore::open(&file, "s").unwrap();
        t.add("x", true).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&dir), mode(&file)), (0o700, 0o600));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn indexes_exist_and_old_history_is_pruned_on_open() {
        let dir = tmp("prune");
        let file = dir.join("tasks.sqlite");
        let t = TaskStore::open(&file, "s").unwrap();
        let task = t.add("x", true).unwrap();
        {
            let db = t.db.lock().unwrap();
            db.execute(
                "INSERT INTO history (task_id, session, kind, text, created) VALUES (?, 's', 'confirmed', 'old', ?)",
                params![task.id, now() - 40.0 * 86_400.0],
            )
            .unwrap();
            let n: i64 = db
                .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name IN ('history_task_kind','notes_task','tasks_status')", [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 3);
        }
        drop(t);
        let t = TaskStore::open(&file, "s").unwrap();
        assert!(t.history(task.id, "confirmed", 10).unwrap().is_empty(), "40-day-old rows are gone");
        assert!(!t.history(task.id, "task_add", 10).unwrap().is_empty(), "recent rows stay");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn recover_leaves_a_task_another_live_process_owns() {
        let t = TaskStore::memory();
        let mine = t.add("crashed earlier", true).unwrap();
        // The owner of a second active row is some other live process (the parent shell).
        #[cfg(unix)]
        let other_pid = unsafe { libc::getppid() } as u32;
        #[cfg(not(unix))]
        let other_pid = 0u32;
        let theirs = {
            let db = t.db.lock().unwrap();
            db.execute(
                "INSERT INTO tasks (title, status, created, updated) VALUES ('cli run','active',?,?)",
                params![now(), now()],
            )
            .unwrap();
            db.last_insert_rowid()
        };
        t.log("owner", &other_pid.to_string(), Some(theirs)).unwrap();
        t.recover(3600.0).unwrap();
        #[cfg(unix)]
        assert_eq!(t.get(theirs).unwrap().unwrap().status, "active", "a live owner keeps its task");
        assert_eq!(t.get(mine.id).unwrap().unwrap().status, "queued", "this process's old task is paused");
        // A dead owner's task is paused.
        let dead = {
            let db = t.db.lock().unwrap();
            db.execute("INSERT INTO tasks (title, status, created, updated) VALUES ('gone','active',?,?)", params![now(), now()])
                .unwrap();
            db.last_insert_rowid()
        };
        t.log("owner", "2147483646", Some(dead)).unwrap();
        t.recover(3600.0).unwrap();
        assert_eq!(t.get(dead).unwrap().unwrap().status, "queued");
    }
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
mod private_file_tests {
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
