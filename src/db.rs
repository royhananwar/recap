//! SQLite storage: schema migrations, events, projects, sessions, summaries.

use crate::config::{set_dir_permissions, set_file_permissions};
use crate::models::{Event, Project, Session, SessionSummary};
use crate::util::{basename, now_rfc3339, sha256_hex};
use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::{Path, PathBuf};

/// Forward-only migrations. Index + 1 is the resulting `PRAGMA user_version`.
const MIGRATIONS: &[&str] = &[
    // v1 — PRD §8.2 core schema
    r#"
CREATE TABLE IF NOT EXISTS events (
    id TEXT PRIMARY KEY,
    source TEXT NOT NULL,
    kind TEXT NOT NULL,
    started_at TEXT NOT NULL,
    ended_at TEXT,
    project_id TEXT,
    title TEXT,
    payload_json TEXT NOT NULL,
    confidence REAL NOT NULL DEFAULT 0.0,
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS sessions (
    id TEXT PRIMARY KEY,
    started_at TEXT NOT NULL,
    ended_at TEXT NOT NULL,
    project_id TEXT,
    summary_json TEXT,
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS session_events (
    session_id TEXT NOT NULL,
    event_id TEXT NOT NULL,
    PRIMARY KEY (session_id, event_id)
);
CREATE TABLE IF NOT EXISTS projects (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    root_path TEXT,
    aliases_json TEXT NOT NULL DEFAULT '[]',
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS summaries (
    id TEXT PRIMARY KEY,
    period_start TEXT NOT NULL,
    period_end TEXT NOT NULL,
    kind TEXT NOT NULL,
    markdown TEXT NOT NULL,
    model TEXT,
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS collector_state (
    source TEXT PRIMARY KEY,
    last_cursor TEXT,
    last_run_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_events_started_at ON events(started_at);
CREATE INDEX IF NOT EXISTS idx_events_project ON events(project_id);
CREATE INDEX IF NOT EXISTS idx_sessions_started_at ON sessions(started_at);
CREATE INDEX IF NOT EXISTS idx_session_events_event ON session_events(event_id);
CREATE UNIQUE INDEX IF NOT EXISTS idx_projects_root ON projects(root_path) WHERE root_path IS NOT NULL;
"#,
];

/// Rows removed by [`Db::purge_before`].
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct PurgeCounts {
    pub events: usize,
    pub sessions: usize,
    pub summaries: usize,
    pub session_events: usize,
}

pub struct Db {
    conn: Connection,
}

impl Db {
    /// Open (creating if needed) the database at `path` with owner-only permissions.
    pub fn open(path: &Path) -> Result<Db> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create data directory {}", parent.display()))?;
            set_dir_permissions(parent);
        }
        let existed = path.exists();
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open database {}", path.display()))?;
        if !existed {
            set_file_permissions(path);
        }
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        let _: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
        conn.execute_batch("PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;")?;
        let mut db = Db { conn };
        db.migrate()?;
        set_file_permissions(path);
        Ok(db)
    }

    #[allow(dead_code)]
    pub fn open_in_memory() -> Result<Db> {
        let conn = Connection::open_in_memory()?;
        let mut db = Db { conn };
        db.migrate()?;
        Ok(db)
    }

    fn migrate(&mut self) -> Result<()> {
        let current: i64 = self.conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        let target = MIGRATIONS.len() as i64;
        if current > target {
            anyhow::bail!(
                "database schema version {current} is newer than this build supports ({target}); upgrade recap"
            );
        }
        for (idx, sql) in MIGRATIONS.iter().enumerate().skip(current as usize) {
            let version = idx as i64 + 1;
            let tx = self.conn.transaction()?;
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", version)?;
            tx.commit()?;
        }
        Ok(())
    }

    pub fn schema_version(&self) -> Result<i64> {
        Ok(self.conn.query_row("PRAGMA user_version", [], |r| r.get(0))?)
    }

    // ---------------------------------------------------------------- events

    #[allow(dead_code)]
    pub fn upsert_event(&self, ev: &Event) -> Result<()> {
        self.conn.execute(
            r#"INSERT INTO events (id, source, kind, started_at, ended_at, project_id, title, payload_json, confidence, created_at)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
               ON CONFLICT(id) DO UPDATE SET
                 source = excluded.source, kind = excluded.kind, started_at = excluded.started_at,
                 ended_at = excluded.ended_at, project_id = excluded.project_id, title = excluded.title,
                 payload_json = excluded.payload_json, confidence = excluded.confidence"#,
            params![
                ev.id,
                ev.source,
                ev.kind,
                ev.started_at,
                ev.ended_at,
                ev.project_id,
                ev.title,
                ev.payload_json,
                ev.confidence,
                ev.created_at,
            ],
        )?;
        Ok(())
    }

    pub fn upsert_events(&mut self, events: &[Event]) -> Result<usize> {
        let tx = self.conn.transaction()?;
        for ev in events {
            tx.execute(
                r#"INSERT INTO events (id, source, kind, started_at, ended_at, project_id, title, payload_json, confidence, created_at)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                   ON CONFLICT(id) DO UPDATE SET
                     source = excluded.source, kind = excluded.kind, started_at = excluded.started_at,
                     ended_at = excluded.ended_at, project_id = excluded.project_id, title = excluded.title,
                     payload_json = excluded.payload_json, confidence = excluded.confidence"#,
                params![
                    ev.id,
                    ev.source,
                    ev.kind,
                    ev.started_at,
                    ev.ended_at,
                    ev.project_id,
                    ev.title,
                    ev.payload_json,
                    ev.confidence,
                    ev.created_at,
                ],
            )?;
        }
        tx.commit()?;
        Ok(events.len())
    }

    fn row_to_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<Event> {
        Ok(Event {
            id: row.get(0)?,
            source: row.get(1)?,
            kind: row.get(2)?,
            started_at: row.get(3)?,
            ended_at: row.get(4)?,
            project_id: row.get(5)?,
            title: row.get(6)?,
            payload_json: row.get(7)?,
            confidence: row.get(8)?,
            created_at: row.get(9)?,
        })
    }

    /// Events with `started_at` in `[start, end)`, ordered chronologically.
    pub fn events_between(&self, start: &str, end: &str) -> Result<Vec<Event>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, source, kind, started_at, ended_at, project_id, title, payload_json, confidence, created_at
             FROM events WHERE started_at >= ?1 AND started_at < ?2 ORDER BY started_at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![start, end], Self::row_to_event)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    #[allow(dead_code)]
    pub fn get_event(&self, id: &str) -> Result<Option<Event>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, source, kind, started_at, ended_at, project_id, title, payload_json, confidence, created_at
             FROM events WHERE id = ?1",
        )?;
        Ok(stmt
            .query_row(params![id], Self::row_to_event)
            .optional()?)
    }

    pub fn update_event_project(
        &self,
        event_id: &str,
        project_id: Option<&str>,
        confidence: f64,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE events SET project_id = ?1, confidence = ?2 WHERE id = ?3",
            params![project_id, confidence, event_id],
        )?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn count_events_between(&self, start: &str, end: &str) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM events WHERE started_at >= ?1 AND started_at < ?2",
            params![start, end],
            |r| r.get(0),
        )?)
    }

    pub fn count_events_by_source(&self) -> Result<Vec<(String, i64)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT source, COUNT(*) FROM events GROUP BY source ORDER BY source")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    // -------------------------------------------------------------- projects

    fn row_to_project(row: &rusqlite::Row<'_>) -> rusqlite::Result<Project> {
        let aliases_json: String = row.get(3)?;
        Ok(Project {
            id: row.get(0)?,
            name: row.get(1)?,
            root_path: row.get(2)?,
            aliases: serde_json::from_str(&aliases_json).unwrap_or_default(),
            created_at: row.get(4)?,
        })
    }

    pub fn list_projects(&self) -> Result<Vec<Project>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, root_path, aliases_json, created_at FROM projects ORDER BY name COLLATE NOCASE, id",
        )?;
        let rows = stmt.query_map([], Self::row_to_project)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Find a project by root path. Beyond exact string matches, existing paths
    /// are compared via `canonicalize` so `/Users/x/Projects/foo` and
    /// `/Users/x/projects/foo` (case-insensitive FS), or symlinked paths, resolve
    /// to the same project.
    pub fn find_project_by_root(&self, root: &str) -> Result<Option<Project>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, root_path, aliases_json, created_at FROM projects WHERE root_path = ?1",
        )?;
        if let Some(p) = stmt
            .query_row(params![root], Self::row_to_project)
            .optional()?
        {
            return Ok(Some(p));
        }
        let Ok(want) = std::fs::canonicalize(root) else {
            return Ok(None);
        };
        for p in self.list_projects()? {
            let Some(existing) = &p.root_path else {
                continue;
            };
            if let Ok(c) = std::fs::canonicalize(existing) {
                if c == want {
                    return Ok(Some(p));
                }
            }
        }
        Ok(None)
    }

    /// Find a project by exact id, name (case-insensitive) or alias (case-insensitive).
    pub fn find_project(&self, project_ref: &str) -> Result<Option<Project>> {
        let wanted = project_ref.trim();
        if wanted.is_empty() {
            return Ok(None);
        }
        let projects = self.list_projects()?;
        if let Some(p) = projects.iter().find(|p| p.id == wanted) {
            return Ok(Some(p.clone()));
        }
        if let Some(p) = projects
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(wanted))
        {
            return Ok(Some(p.clone()));
        }
        if let Some(p) = projects.iter().find(|p| {
            p.aliases
                .iter()
                .any(|a| a.eq_ignore_ascii_case(wanted) || crate::util::slugify(a) == crate::util::slugify(wanted))
        }) {
            return Ok(Some(p.clone()));
        }
        Ok(None)
    }

    /// Return the project for `root`, inserting it (with basename name + alias) when absent.
    pub fn upsert_project_by_root(&self, root: &str, name: &str) -> Result<Project> {
        if let Some(existing) = self.find_project_by_root(root)? {
            return Ok(existing);
        }
        let id = format!("proj_{}", &sha256_hex(root)[..12]);
        // Seeded names are the folder basename, which can collide (e.g.
        // ~/work/api and ~/personal/api). Disambiguate with the parent folder
        // and never steal a name or alias already used by another project.
        let others = self.list_projects()?;
        let taken = |candidate: &str| -> bool {
            others.iter().any(|p| {
                p.id != id
                    && (p.name.eq_ignore_ascii_case(candidate)
                        || p.aliases.iter().any(|a| a.eq_ignore_ascii_case(candidate)))
            })
        };
        let mut final_name = name.to_string();
        if taken(&final_name) {
            let parent = Path::new(root)
                .parent()
                .and_then(|p| p.file_name())
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let with_parent = if parent.is_empty() {
                format!("{}-{}", name, &id[5..9])
            } else {
                format!("{}-{}", parent, name)
            };
            final_name = if taken(&with_parent) {
                format!("{}-{}", with_parent, &id[5..9])
            } else {
                with_parent
            };
        }
        let alias = basename(Path::new(root));
        let aliases = if alias.is_empty() || alias == final_name || taken(&alias) {
            vec![]
        } else {
            vec![alias]
        };
        let now = now_rfc3339();
        let aliases_json = serde_json::to_string(&aliases)?;
        self.conn.execute(
            "INSERT INTO projects (id, name, root_path, aliases_json, created_at) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO NOTHING",
            params![id, final_name, root, aliases_json, now],
        )?;
        Ok(Project {
            id,
            name: final_name,
            root_path: Some(root.to_string()),
            aliases,
            created_at: now,
        })
    }

    pub fn add_alias(&self, project_ref: &str, alias: &str) -> Result<Project> {
        let alias = alias.trim();
        if alias.is_empty() {
            anyhow::bail!("alias must not be empty");
        }
        let mut project = self
            .find_project(project_ref)?
            .ok_or_else(|| anyhow::anyhow!("project '{project_ref}' not found (try `recap projects`)"))?;
        if project.name.eq_ignore_ascii_case(alias)
            || project.aliases.iter().any(|a| a.eq_ignore_ascii_case(alias))
        {
            return Ok(project);
        }
        for other in self.list_projects()? {
            if other.id == project.id {
                continue;
            }
            let clash = other.name.eq_ignore_ascii_case(alias)
                || other.aliases.iter().any(|a| a.eq_ignore_ascii_case(alias));
            if clash {
                anyhow::bail!(
                    "alias '{alias}' is already used by project '{}' ({})",
                    other.name,
                    other.id
                );
            }
        }
        project.aliases.push(alias.to_string());
        let aliases_json = serde_json::to_string(&project.aliases)?;
        self.conn.execute(
            "UPDATE projects SET aliases_json = ?1 WHERE id = ?2",
            params![aliases_json, project.id],
        )?;
        Ok(project)
    }

    pub fn rename_project(&self, project_ref: &str, new_name: &str) -> Result<Project> {
        let new_name = new_name.trim();
        if new_name.is_empty() {
            anyhow::bail!("project name must not be empty");
        }
        let mut project = self
            .find_project(project_ref)?
            .ok_or_else(|| anyhow::anyhow!("project '{project_ref}' not found (try `recap projects`)"))?;
        if project.name == new_name {
            return Ok(project);
        }
        for other in self.list_projects()? {
            if other.id != project.id && other.name.eq_ignore_ascii_case(new_name) {
                anyhow::bail!("project name '{new_name}' is already used by {}", other.id);
            }
        }
        let old_name = project.name.clone();
        project.name = new_name.to_string();
        // Keep the old name resolvable as an alias.
        if !old_name.is_empty()
            && !project.aliases.iter().any(|a| a.eq_ignore_ascii_case(&old_name))
        {
            project.aliases.push(old_name);
        }
        let aliases_json = serde_json::to_string(&project.aliases)?;
        self.conn.execute(
            "UPDATE projects SET name = ?1, aliases_json = ?2 WHERE id = ?3",
            params![project.name, aliases_json, project.id],
        )?;
        Ok(project)
    }

    // -------------------------------------------------------------- sessions

    /// Replace all sessions overlapping `[start, end)` with `sessions` (atomic).
    pub fn replace_sessions_for_range(
        &mut self,
        start: &str,
        end: &str,
        sessions: &[Session],
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM sessions WHERE ended_at >= ?1 AND started_at < ?2",
            params![start, end],
        )?;
        tx.execute(
            "DELETE FROM session_events WHERE session_id NOT IN (SELECT id FROM sessions)",
            [],
        )?;
        for s in sessions {
            let summary_json = match &s.summary {
                Some(sum) => Some(serde_json::to_string(sum)?),
                None => None,
            };
            tx.execute(
                "INSERT INTO sessions (id, started_at, ended_at, project_id, summary_json, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                   started_at = excluded.started_at, ended_at = excluded.ended_at,
                   project_id = excluded.project_id, summary_json = excluded.summary_json",
                params![
                    s.id,
                    s.started_at,
                    s.ended_at,
                    s.project_id,
                    summary_json,
                    s.created_at
                ],
            )?;
            for ev_id in &s.event_ids {
                tx.execute(
                    "INSERT OR IGNORE INTO session_events (session_id, event_id) VALUES (?1, ?2)",
                    params![s.id, ev_id],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Sessions with `started_at` in `[start, end)`, chronologically, with event ids attached.
    #[allow(dead_code)]
    pub fn sessions_between(&self, start: &str, end: &str) -> Result<Vec<Session>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, started_at, ended_at, project_id, summary_json, created_at
             FROM sessions WHERE started_at >= ?1 AND started_at < ?2 ORDER BY started_at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![start, end], |row| {
            let summary_json: Option<String> = row.get(4)?;
            let summary: Option<SessionSummary> = match summary_json {
                Some(j) => serde_json::from_str(&j).ok(),
                None => None,
            };
            Ok(Session {
                id: row.get(0)?,
                started_at: row.get(1)?,
                ended_at: row.get(2)?,
                project_id: row.get(3)?,
                summary,
                created_at: row.get(5)?,
                event_ids: Vec::new(),
            })
        })?;
        let mut sessions = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        let mut ev_stmt = self.conn.prepare(
            "SELECT se.event_id FROM session_events se
             LEFT JOIN events e ON e.id = se.event_id
             WHERE se.session_id = ?1 ORDER BY e.started_at ASC, se.event_id ASC",
        )?;
        for s in &mut sessions {
            let ids = ev_stmt.query_map(params![s.id], |r| r.get::<_, String>(0))?;
            s.event_ids = ids.collect::<rusqlite::Result<Vec<_>>>()?;
        }
        Ok(sessions)
    }

    // --------------------------------------------------------------- purge

    /// Delete events with `started_at < cutoff`, their `session_events` rows,
    /// any sessions left with no events after that (or that ended before the
    /// cutoff), their orphaned `session_events`, and summaries with
    /// `period_end <= cutoff`. Runs as one transaction.
    ///
    /// Takes `&self` (an unchecked transaction) so the CLI can pass the shared
    /// DB handle it opened for read-only commands.
    pub fn purge_before(&self, cutoff: &str) -> Result<PurgeCounts> {
        let tx = self.conn.unchecked_transaction()?;

        // 1. Links pointing at events that are about to be deleted. Must happen
        //    before step 3 so sessions whose events are all old look empty.
        let se_for_events = tx.execute(
            "DELETE FROM session_events
             WHERE event_id IN (SELECT id FROM events WHERE started_at < ?1)",
            params![cutoff],
        )?;
        // 2. The old events themselves.
        let events = tx.execute(
            "DELETE FROM events WHERE started_at < ?1",
            params![cutoff],
        )?;
        // 3. Sessions that ended before the cutoff, or have no events left.
        let sessions = tx.execute(
            "DELETE FROM sessions
             WHERE ended_at < ?1
                OR NOT EXISTS (
                    SELECT 1 FROM session_events se WHERE se.session_id = sessions.id
                )",
            params![cutoff],
        )?;
        // 4. Links belonging to the sessions deleted in step 3.
        let se_for_sessions = tx.execute(
            "DELETE FROM session_events
             WHERE NOT EXISTS (SELECT 1 FROM sessions s WHERE s.id = session_events.session_id)",
            [],
        )?;
        // 5. Summaries whose reporting period ended at or before the cutoff.
        let summaries = tx.execute(
            "DELETE FROM summaries WHERE period_end <= ?1",
            params![cutoff],
        )?;

        tx.commit()?;
        Ok(PurgeCounts {
            events,
            sessions,
            summaries,
            session_events: se_for_events + se_for_sessions,
        })
    }

    // -------------------------------------------------------------- summaries

    pub fn upsert_summary(
        &self,
        id: &str,
        kind: &str,
        period_start: &str,
        period_end: &str,
        markdown: &str,
        model: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO summaries (id, period_start, period_end, kind, markdown, model, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
               period_start = excluded.period_start, period_end = excluded.period_end,
               kind = excluded.kind, markdown = excluded.markdown, model = excluded.model,
               created_at = excluded.created_at",
            params![id, period_start, period_end, kind, markdown, model, now_rfc3339()],
        )?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn get_summary(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT markdown FROM summaries WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?)
    }

    // --------------------------------------------------------- collector state

    pub fn set_collector_state(&self, source: &str, cursor: Option<&str>) -> Result<()> {
        self.conn.execute(
            "INSERT INTO collector_state (source, last_cursor, last_run_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(source) DO UPDATE SET last_cursor = excluded.last_cursor, last_run_at = excluded.last_run_at",
            params![source, cursor, now_rfc3339()],
        )?;
        Ok(())
    }

    pub fn collector_states(&self) -> Result<Vec<(String, Option<String>, Option<String>)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT source, last_cursor, last_run_at FROM collector_state ORDER BY source")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    #[allow(dead_code)]
    pub fn db_file_hint(&self) -> Option<PathBuf> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_event(id: &str, ts: &str) -> Event {
        Event {
            id: id.to_string(),
            source: "claude_code".into(),
            kind: "prompt".into(),
            started_at: ts.to_string(),
            ended_at: None,
            project_id: None,
            title: Some("hello".into()),
            payload_json: "{}".into(),
            confidence: 0.0,
            created_at: now_rfc3339(),
        }
    }

    #[test]
    fn migrations_set_schema_version() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(db.schema_version().unwrap(), 1);
        let tables: Vec<String> = db
            .conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for t in [
            "events",
            "sessions",
            "session_events",
            "projects",
            "summaries",
            "collector_state",
        ] {
            assert!(tables.contains(&t.to_string()), "missing table {t}");
        }
    }

    #[test]
    fn migrations_are_idempotent_on_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recap.db");
        {
            let db = Db::open(&path).unwrap();
            assert_eq!(db.schema_version().unwrap(), 1);
        }
        let db = Db::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), 1);
        let version: i64 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 1);
    }

    #[test]
    fn event_upsert_is_idempotent_and_windowed() {
        let mut db = Db::open_in_memory().unwrap();
        let a = sample_event("evt_a", "2026-12-25T01:00:00Z");
        let b = sample_event("evt_b", "2026-12-25T03:00:00Z");
        db.upsert_events(&[a.clone(), b.clone()]).unwrap();
        db.upsert_events(&[a.clone()]).unwrap();
        let rows = db
            .events_between("2026-12-25T00:00:00Z", "2026-12-26T00:00:00Z")
            .unwrap();
        assert_eq!(rows.len(), 2);
        let rows = db
            .events_between("2026-12-25T00:00:00Z", "2026-12-25T02:00:00Z")
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "evt_a");
    }

    #[test]
    fn projects_resolve_by_root_name_and_alias() {
        let db = Db::open_in_memory().unwrap();
        let p = db.upsert_project_by_root("/x/billing-api", "billing-api").unwrap();
        assert_eq!(db.upsert_project_by_root("/x/billing-api", "other").unwrap().id, p.id);
        assert_eq!(db.find_project("billing-api").unwrap().unwrap().id, p.id);
        assert_eq!(db.find_project("BILLING-API").unwrap().unwrap().id, p.id);
        assert_eq!(db.find_project(&p.id).unwrap().unwrap().id, p.id);

        let renamed = db.rename_project("billing-api", "Billing API").unwrap();
        assert_eq!(renamed.name, "Billing API");
        assert!(renamed.aliases.iter().any(|a| a == "billing-api"));
        assert_eq!(db.find_project("billing-api").unwrap().unwrap().id, p.id);

        let with_alias = db.add_alias(&p.id, "acme/billing").unwrap();
        assert!(with_alias.aliases.contains(&"acme/billing".to_string()));
        assert_eq!(db.find_project("acme/billing").unwrap().unwrap().id, p.id);
        // Idempotent
        let again = db.add_alias(&p.id, "acme/billing").unwrap();
        assert_eq!(again.aliases.iter().filter(|a| *a == "acme/billing").count(), 1);
    }

    #[test]
    fn alias_conflicts_with_other_projects_are_rejected() {
        let db = Db::open_in_memory().unwrap();
        db.upsert_project_by_root("/x/a", "alpha").unwrap();
        let b = db.upsert_project_by_root("/x/b", "beta").unwrap();
        assert!(db.add_alias(&b.id, "alpha").is_err());
        assert!(db.find_project("nope").unwrap().is_none());
        assert!(db.add_alias("nope", "zzz").is_err());
    }

    #[test]
    fn sessions_are_replaced_by_range_and_loaded_with_events() {
        let mut db = Db::open_in_memory().unwrap();
        let events = vec![
            sample_event("evt_1", "2026-12-25T01:00:00Z"),
            sample_event("evt_2", "2026-12-25T01:05:00Z"),
        ];
        db.upsert_events(&events).unwrap();
        let s = Session {
            id: "ses_abc".into(),
            started_at: "2026-12-25T01:00:00Z".into(),
            ended_at: "2026-12-25T01:05:00Z".into(),
            project_id: Some("proj_x".into()),
            summary: Some(SessionSummary {
                goal: "g".into(),
                ..Default::default()
            }),
            created_at: now_rfc3339(),
            event_ids: vec!["evt_1".into(), "evt_2".into()],
        };
        db.replace_sessions_for_range("2026-12-25T00:00:00Z", "2026-12-26T00:00:00Z", &[s])
            .unwrap();
        let loaded = db
            .sessions_between("2026-12-25T00:00:00Z", "2026-12-26T00:00:00Z")
            .unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].event_ids, vec!["evt_1", "evt_2"]);
        assert_eq!(loaded[0].summary.as_ref().unwrap().goal, "g");

        // Replace with empty set clears overlapping sessions.
        db.replace_sessions_for_range("2026-12-25T00:00:00Z", "2026-12-26T00:00:00Z", &[])
            .unwrap();
        assert!(db
            .sessions_between("2026-12-25T00:00:00Z", "2026-12-26T00:00:00Z")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn summaries_roundtrip_and_collector_state_upserts() {
        let db = Db::open_in_memory().unwrap();
        db.upsert_summary("sum_1", "daily", "a", "b", "# hi", None).unwrap();
        db.upsert_summary("sum_1", "daily", "a", "b", "# hi2", Some("deterministic"))
            .unwrap();
        assert_eq!(db.get_summary("sum_1").unwrap().as_deref(), Some("# hi2"));
        db.set_collector_state("claude_code", Some("c1")).unwrap();
        db.set_collector_state("claude_code", Some("c2")).unwrap();
        let st = db.collector_states().unwrap();
        assert_eq!(st.len(), 1);
        assert_eq!(st[0].1.as_deref(), Some("c2"));
    }

    #[test]
    fn db_file_is_owner_only() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("sub").join("recap.db");
            let _db = Db::open(&path).unwrap();
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            let dmode = std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dmode, 0o700);
        }
    }

    fn sample_session(id: &str, started: &str, ended: &str, event_ids: &[&str]) -> Session {
        Session {
            id: id.to_string(),
            started_at: started.to_string(),
            ended_at: ended.to_string(),
            project_id: None,
            summary: None,
            created_at: now_rfc3339(),
            event_ids: event_ids.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn row_count(db: &Db, table: &str, filter: &str) -> i64 {
        db.conn
            .query_row(&format!("SELECT COUNT(*) FROM {table} {filter}"), [], |r| {
                r.get(0)
            })
            .unwrap()
    }

    #[test]
    fn purge_before_deletes_old_rows_and_is_idempotent() {
        let mut db = Db::open_in_memory().unwrap();
        let cutoff = "2026-12-01T00:00:00Z";

        let old1 = sample_event("evt_old1", "2026-11-30T10:00:00Z");
        let old2 = sample_event("evt_old2", "2026-11-30T23:30:00Z");
        let new = sample_event("evt_new", "2026-12-02T10:00:00Z");
        db.upsert_events(&[old1, old2, new]).unwrap();

        db.replace_sessions_for_range(
            "2026-11-01T00:00:00Z",
            "2026-12-31T00:00:00Z",
            &[
                // Ended before the cutoff with an old event.
                sample_session(
                    "ses_old_ended",
                    "2026-11-30T10:00:00Z",
                    "2026-11-30T11:30:00Z",
                    &["evt_old1"],
                ),
                // Crosses the cutoff but only held an old event → no events left.
                sample_session(
                    "ses_dangling",
                    "2026-11-30T23:00:00Z",
                    "2026-12-01T01:00:00Z",
                    &["evt_old2"],
                ),
                // Fresh session: kept with its event link.
                sample_session(
                    "ses_new",
                    "2026-12-02T10:00:00Z",
                    "2026-12-02T11:00:00Z",
                    &["evt_new"],
                ),
                // Never had events → removed as empty.
                sample_session(
                    "ses_empty",
                    "2026-12-02T11:00:00Z",
                    "2026-12-02T12:00:00Z",
                    &[],
                ),
                // Ended before cutoff yet links a fresh event: the fresh event
                // stays, but the session and its orphaned link go.
                sample_session(
                    "ses_stale",
                    "2026-11-30T11:00:00Z",
                    "2026-11-30T12:00:00Z",
                    &["evt_new"],
                ),
            ],
        )
        .unwrap();

        db.upsert_summary(
            "sum_old",
            "daily",
            "2026-11-30T00:00:00Z",
            "2026-11-30T23:59:59Z",
            "# old",
            None,
        )
        .unwrap();
        db.upsert_summary(
            "sum_exact",
            "daily",
            "2026-11-30T00:00:00Z",
            cutoff,
            "# exact",
            None,
        )
        .unwrap();
        db.upsert_summary(
            "sum_new",
            "daily",
            "2026-12-02T00:00:00Z",
            "2026-12-02T23:59:59Z",
            "# new",
            None,
        )
        .unwrap();

        let counts = db.purge_before(cutoff).unwrap();
        assert_eq!(
            counts,
            PurgeCounts {
                events: 2,
                sessions: 4,
                summaries: 2,
                // 2 links to old events + 1 orphaned link of ses_stale.
                session_events: 3,
            }
        );

        // Remaining state.
        assert_eq!(row_count(&db, "events", ""), 1);
        assert_eq!(db.get_event("evt_new").unwrap().unwrap().id, "evt_new");
        let sessions = db
            .sessions_between("2026-01-01T00:00:00Z", "2027-01-01T00:00:00Z")
            .unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "ses_new");
        assert_eq!(sessions[0].event_ids, vec!["evt_new"]);
        assert_eq!(row_count(&db, "session_events", ""), 1);
        let remaining_links = row_count(
            &db,
            "session_events",
            "WHERE session_id = 'ses_new' AND event_id = 'evt_new'",
        );
        assert_eq!(remaining_links, 1);
        assert_eq!(db.get_summary("sum_old").unwrap(), None);
        assert_eq!(db.get_summary("sum_exact").unwrap(), None);
        assert_eq!(db.get_summary("sum_new").unwrap().as_deref(), Some("# new"));

        // Idempotent: a second purge deletes nothing.
        let again = db.purge_before(cutoff).unwrap();
        assert_eq!(again, PurgeCounts::default());
        assert_eq!(row_count(&db, "events", ""), 1);
        assert_eq!(row_count(&db, "sessions", ""), 1);
        assert_eq!(row_count(&db, "session_events", ""), 1);
        assert_eq!(row_count(&db, "summaries", ""), 1);
    }
}
