use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub struct Database(Connection);

pub struct Job {
    pub id: i64,
    pub file_id: String,
    pub object_key: String,
    pub content_type: String,
    pub attempts: u32,
}

pub struct NewJob {
    pub file_id: String,
    pub object_key: String,
    pub content_type: String,
    pub too_large: bool,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let connection = Connection::open(path)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=FULL;
             CREATE TABLE IF NOT EXISTS metadata (key TEXT PRIMARY KEY, value INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS channels (
                 id INTEGER PRIMARY KEY, title TEXT NOT NULL, username TEXT
             );
             CREATE TABLE IF NOT EXISTS jobs (
                 id INTEGER PRIMARY KEY,
                 channel_id INTEGER NOT NULL,
                 file_id TEXT NOT NULL,
                 object_key TEXT NOT NULL UNIQUE,
                 content_type TEXT NOT NULL,
                 status TEXT NOT NULL DEFAULT 'pending',
                 attempts INTEGER NOT NULL DEFAULT 0,
                 retry_at INTEGER NOT NULL DEFAULT 0,
                 last_error TEXT
             );
             CREATE INDEX IF NOT EXISTS jobs_ready ON jobs(status, retry_at, id);",
        )?;
        Ok(Self(connection))
    }

    pub fn offset(&self) -> Result<i64> {
        Ok(self
            .0
            .query_row("SELECT value FROM metadata WHERE key = 'offset'", [], |r| {
                r.get(0)
            })
            .optional()?
            .unwrap_or(0))
    }

    pub fn record_update(
        &mut self,
        offset: i64,
        channel_id: i64,
        job: Option<NewJob>,
    ) -> Result<()> {
        let tx = self.0.transaction()?;
        if let Some(job) = job {
            let status = if job.too_large { "failed" } else { "pending" };
            let error = job
                .too_large
                .then_some("File exceeds Telegram's 20 MiB download limit");
            tx.execute(
                "INSERT INTO jobs (channel_id, file_id, object_key, content_type, status, last_error)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT(object_key) DO NOTHING",
                params![channel_id, job.file_id, job.object_key, job.content_type, status, error],
            )?;
        }
        tx.execute(
            "INSERT INTO metadata (key, value) VALUES ('offset', ?1)
                    ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [offset],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn subscribe(&self, id: i64, title: &str, username: Option<&str>) -> Result<()> {
        self.0.execute("INSERT INTO channels (id, title, username) VALUES (?1, ?2, ?3)
                        ON CONFLICT(id) DO UPDATE SET title = excluded.title, username = excluded.username",
                       params![id, title, username])?;
        Ok(())
    }

    pub fn subscribed(&self, id: i64) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM channels WHERE id = ?1)",
            [id],
            |r| r.get(0),
        )?)
    }

    pub fn unsubscribe(&mut self, target: &str) -> Result<bool> {
        let tx = self.0.transaction()?;
        let id: Option<i64> = tx
            .query_row(
                "SELECT id FROM channels WHERE id = ?1 OR username = ?2 COLLATE NOCASE",
                params![
                    target.parse::<i64>().unwrap_or(0),
                    target.trim_start_matches('@')
                ],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = id {
            tx.execute("DELETE FROM channels WHERE id = ?1", [id])?;
        }
        tx.commit()?;
        Ok(id.is_some())
    }

    pub fn channels(&self) -> Result<String> {
        let mut statement = self
            .0
            .prepare("SELECT id, title, username FROM channels ORDER BY id")?;
        let rows = statement
            .query_map([], |r| {
                let id: i64 = r.get(0)?;
                let title: String = r.get(1)?;
                let username: Option<String> = r.get(2)?;
                Ok(format!(
                    "{id} — {title}{}",
                    username.map(|u| format!(" (@{u})")).unwrap_or_default()
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(if rows.is_empty() {
            "No channels subscribed. Use /stalk @channel or /stalk -100…".into()
        } else {
            rows.join("\n")
        })
    }

    pub fn next_job(&self) -> Result<Option<Job>> {
        Ok(self
            .0
            .query_row(
                "SELECT id, file_id, object_key, content_type, attempts FROM jobs
             WHERE status = 'pending' AND retry_at <= ?1 ORDER BY retry_at, id LIMIT 1",
                [now()],
                |r| {
                    Ok(Job {
                        id: r.get(0)?,
                        file_id: r.get(1)?,
                        object_key: r.get(2)?,
                        content_type: r.get(3)?,
                        attempts: r.get(4)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn complete(&self, id: i64) -> Result<()> {
        self.0.execute(
            "UPDATE jobs SET status = 'done', last_error = NULL WHERE id = ?1",
            [id],
        )?;
        Ok(())
    }

    pub fn failed_attempt(&self, job: &Job, error: &str) -> Result<()> {
        let attempts = job.attempts.saturating_add(1);
        let delay = (5_i64 * (1_i64 << attempts.min(10))).min(3600);
        self.0.execute(
            "UPDATE jobs SET attempts = ?2, retry_at = ?3, last_error = ?4 WHERE id = ?1",
            params![job.id, attempts, now() + delay, error],
        )?;
        Ok(())
    }

    pub fn retry(&self) -> Result<usize> {
        Ok(self.0.execute(
            "UPDATE jobs SET status = 'pending', retry_at = 0, attempts = 0,
                           last_error = NULL WHERE status != 'done'",
            [],
        )?)
    }

    pub fn status(&self) -> Result<String> {
        let mut statement = self
            .0
            .prepare("SELECT status, COUNT(*) FROM jobs GROUP BY status ORDER BY status")?;
        let counts = statement
            .query_map([], |r| {
                Ok(format!(
                    "{}: {}",
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut result = if counts.is_empty() {
            "No images received yet.".into()
        } else {
            counts.join("\n")
        };
        let mut errors = self.0.prepare("SELECT object_key, last_error FROM jobs WHERE last_error IS NOT NULL ORDER BY id DESC LIMIT 3")?;
        for error in errors.query_map([], |r| {
            Ok(format!(
                "\n\n{}\n{}",
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?
            ))
        })? {
            result.push_str(&error?);
        }
        Ok(result)
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
