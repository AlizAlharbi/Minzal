//! Storage. One SQLite file, read once at start and written through.

use crate::model::{Download, Id, Queue};
use crate::settings::Settings;
use crate::{Result, secret};
use minzal_engine::ResumeState;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Serialize, de::DeserializeOwned};
use std::path::Path;

pub struct Db(Connection);

/// Each entry upgrades the database by one version. Never edit an entry that
/// was released, only add new ones.
const MIGRATIONS: &[&str] = &["
    CREATE TABLE downloads (
        id       INTEGER PRIMARY KEY AUTOINCREMENT,
        data     TEXT NOT NULL,
        -- Written every few seconds, so it is kept apart from `data`.
        progress TEXT,
        secrets  BLOB
    );
    CREATE TABLE queues (id INTEGER PRIMARY KEY AUTOINCREMENT, data TEXT NOT NULL);
    CREATE TABLE store  (key TEXT PRIMARY KEY, value TEXT NOT NULL);
"];

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let db = Connection::open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        db.pragma_update(None, "journal_mode", "WAL")?;
        // With WAL this keeps the file consistent after a power cut.
        db.pragma_update(None, "synchronous", "NORMAL")?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        let version: usize = db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? as usize;
        if version > MIGRATIONS.len() {
            return Err(crate::Error::Database("it was made by a newer version of this app".into()));
        }
        for (i, sql) in MIGRATIONS.iter().enumerate().skip(version) {
            db.execute_batch(&format!("BEGIN; {sql}; PRAGMA user_version = {}; COMMIT;", i + 1))?;
        }
        Ok(Self(db))
    }

    pub fn load_downloads(&self) -> Result<Vec<(Download, Option<ResumeState>)>> {
        let mut q = self.0.prepare("SELECT id, data, progress, secrets FROM downloads")?;
        let rows = q.query_map([], |r| {
            Ok((
                r.get::<_, Id>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<Vec<u8>>>(3)?,
            ))
        })?;
        let mut list = Vec::new();
        for row in rows {
            let (id, data, progress, secrets) = row?;
            // One damaged entry must not make the whole list unreadable.
            let Ok(mut d) = serde_json::from_str::<Download>(&data) else {
                tracing::warn!(id, "skipping an unreadable entry");
                continue;
            };
            d.id = id;
            d.secrets = secrets
                .and_then(|s| secret::unprotect(&s))
                .and_then(|s| serde_json::from_slice(&s).ok())
                .unwrap_or_default();
            list.push((d, progress.and_then(|p| serde_json::from_str(&p).ok())));
        }
        Ok(list)
    }

    pub fn insert(&self, d: &Download) -> Result<Id> {
        let secrets = (d.secrets != Default::default())
            .then(|| serde_json::to_vec(&d.secrets).ok().and_then(|s| secret::protect(&s)))
            .flatten();
        self.0.execute(
            "INSERT INTO downloads (data, secrets) VALUES (?1, ?2)",
            params![serde_json::to_string(d)?, secrets],
        )?;
        Ok(self.0.last_insert_rowid())
    }

    pub fn update(&self, d: &Download) -> Result<()> {
        self.0.execute("UPDATE downloads SET data = ?2 WHERE id = ?1", params![d.id, serde_json::to_string(d)?])?;
        Ok(())
    }

    pub fn save_progress(&self, id: Id, state: Option<&ResumeState>) -> Result<()> {
        let text = state.map(serde_json::to_string).transpose()?;
        self.0.execute("UPDATE downloads SET progress = ?2 WHERE id = ?1", params![id, text])?;
        Ok(())
    }

    /// Cookies are of no use once the file is there.
    pub fn forget_secrets(&self, id: Id) -> Result<()> {
        self.0.execute("UPDATE downloads SET secrets = NULL WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn delete(&self, id: Id) -> Result<()> {
        self.0.execute("DELETE FROM downloads WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn load_queues(&self) -> Result<Vec<Queue>> {
        let mut q = self.0.prepare("SELECT id, data FROM queues ORDER BY id")?;
        let rows = q.query_map([], |r| Ok((r.get::<_, Id>(0)?, r.get::<_, String>(1)?)))?;
        let mut list = Vec::new();
        for row in rows {
            let (id, data) = row?;
            let mut queue: Queue = serde_json::from_str(&data).unwrap_or_default();
            queue.id = id;
            list.push(queue);
        }
        Ok(list)
    }

    pub fn insert_queue(&self, q: &Queue) -> Result<Id> {
        self.0.execute("INSERT INTO queues (data) VALUES (?1)", [serde_json::to_string(q)?])?;
        Ok(self.0.last_insert_rowid())
    }

    pub fn update_queue(&self, q: &Queue) -> Result<()> {
        self.0.execute("UPDATE queues SET data = ?2 WHERE id = ?1", params![q.id, serde_json::to_string(q)?])?;
        Ok(())
    }

    pub fn delete_queue(&self, id: Id) -> Result<()> {
        self.0.execute("DELETE FROM queues WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn get<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let text: Option<String> =
            self.0.query_row("SELECT value FROM store WHERE key = ?1", [key], |r| r.get(0)).optional()?;
        Ok(text.and_then(|t| serde_json::from_str(&t).ok()))
    }

    pub fn set<T: Serialize>(&self, key: &str, value: &T) -> Result<()> {
        self.0.execute(
            "INSERT INTO store VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![key, serde_json::to_string(value)?],
        )?;
        Ok(())
    }

    pub fn load_settings(&self) -> Result<Settings> {
        Ok(self.get("settings")?.unwrap_or_default())
    }
}
