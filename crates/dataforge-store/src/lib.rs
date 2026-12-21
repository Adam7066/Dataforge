//! Local storage. Connection settings live in a SQLite file in the platform
//! data directory; passwords live in a [`SecretStore`], normally the OS
//! keyring. Every call here does blocking I/O: run it off the UI thread.

mod secrets;

// Error messages, in the locale the app sets.
rust_i18n::i18n!("locales", fallback = "en");

use std::path::{Path, PathBuf};

use dataforge_core::layout::Entry;
use dataforge_core::{
    ConnectionConfig, ConnectionFolder, ConnectionId, FolderId, Layout, QueryId, SavedQuery,
};
use rusqlite::{Connection, OptionalExtension as _, params};
use rust_i18n::t;

pub use secrets::{KeyringSecrets, MemorySecrets, SecretError, SecretStore};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("{}", t!("store.no_data_dir"))]
    NoDataDir,
    #[error("{}", t!("store.create_dir", path = .path.display(), error = .source))]
    CreateDir {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{}", t!("store.sqlite", error = .0))]
    Sqlite(#[from] rusqlite::Error),
    #[error("{}", t!("store.corrupt", error = .0))]
    Corrupt(#[from] serde_json::Error),
    #[error("{}", t!("store.too_new", found = .found, supported = .supported))]
    TooNew { found: i64, supported: i64 },
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// Each entry upgrades the schema by one version; `PRAGMA user_version`
/// records how many have run. Append only — never edit a shipped migration.
const MIGRATIONS: &[&str] = &[
    // 1: saved connections, their navigator folders, and a key/value table
    // for UI state. A folder and a top-level connection share `sort_order`;
    // inside a folder, it orders the folder's connections.
    "CREATE TABLE connection_folders (
        id         TEXT PRIMARY KEY,
        name       TEXT NOT NULL,
        sort_order INTEGER NOT NULL
    );
    CREATE TABLE connections (
        id          TEXT PRIMARY KEY,
        config_json TEXT NOT NULL,
        folder_id   TEXT REFERENCES connection_folders (id) ON DELETE SET NULL,
        sort_order  INTEGER NOT NULL,
        created_at  INTEGER NOT NULL,
        updated_at  INTEGER NOT NULL
    );
    CREATE TABLE kv (
        key   TEXT PRIMARY KEY,
        value TEXT NOT NULL
    );",
    // 2: every statement run from a query tab.
    "CREATE TABLE query_history (
        id            INTEGER PRIMARY KEY AUTOINCREMENT,
        connection_id TEXT,
        database_name TEXT,
        sql           TEXT NOT NULL,
        status        TEXT NOT NULL,
        elapsed_ms    INTEGER NOT NULL,
        rows          INTEGER,
        executed_at   INTEGER NOT NULL
    );
    CREATE INDEX query_history_executed_at ON query_history (executed_at);",
    // 3: named queries, optionally filed in a folder.
    "CREATE TABLE saved_queries (
        id            TEXT PRIMARY KEY,
        connection_id TEXT REFERENCES connections (id) ON DELETE SET NULL,
        database_name TEXT,
        folder        TEXT,
        name          TEXT NOT NULL,
        sql           TEXT NOT NULL,
        created_at    INTEGER NOT NULL,
        updated_at    INTEGER NOT NULL
    );",
];

/// How a statement in the history ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryStatus {
    Ok,
    Error,
    Cancelled,
}

impl HistoryStatus {
    fn as_str(self) -> &'static str {
        match self {
            HistoryStatus::Ok => "ok",
            HistoryStatus::Error => "error",
            HistoryStatus::Cancelled => "cancelled",
        }
    }

    fn parse(text: &str) -> Self {
        match text {
            "ok" => HistoryStatus::Ok,
            "cancelled" => HistoryStatus::Cancelled,
            _ => HistoryStatus::Error,
        }
    }
}

/// One statement that was run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    /// Assigned by the store; ignored on insert.
    pub id: i64,
    pub connection: Option<ConnectionId>,
    pub database: Option<String>,
    pub sql: String,
    pub status: HistoryStatus,
    pub elapsed_ms: u64,
    /// Rows returned or changed, when the statement got that far.
    pub rows: Option<u64>,
    /// Seconds since the Unix epoch; set by the store on insert.
    pub executed_at: i64,
}

pub struct Store {
    db: Connection,
}

impl Store {
    /// The SQLite file in the platform data directory:
    /// `~/Library/Application Support/Dataforge` on macOS,
    /// `$XDG_DATA_HOME/dataforge` on Linux.
    pub fn default_path() -> Result<PathBuf> {
        let dirs =
            directories::ProjectDirs::from("", "", "Dataforge").ok_or(StoreError::NoDataDir)?;
        Ok(dirs.data_dir().join("dataforge.db"))
    }

    /// Open (creating if needed) the store at [`Self::default_path`].
    pub fn open_default() -> Result<Self> {
        Self::open(&Self::default_path()?)
    }

    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|source| StoreError::CreateDir {
                path: dir.to_path_buf(),
                source,
            })?;
        }
        let db = Connection::open(path)?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "foreign_keys", true)?;
        let mut store = Self { db };
        store.migrate()?;
        Ok(store)
    }

    /// A store that lives only in memory, for when the file cannot be opened.
    pub fn open_in_memory() -> Result<Self> {
        let mut store = Self {
            db: Connection::open_in_memory()?,
        };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&mut self) -> Result<()> {
        let supported = MIGRATIONS.len() as i64;
        let current: i64 = self
            .db
            .pragma_query_value(None, "user_version", |row| row.get(0))?;
        if current > supported {
            return Err(StoreError::TooNew {
                found: current,
                supported,
            });
        }
        for (index, sql) in MIGRATIONS.iter().enumerate().skip(current as usize) {
            let tx = self.db.transaction()?;
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", index as i64 + 1)?;
            tx.commit()?;
        }
        Ok(())
    }

    /// All saved connections. Their order is in [`Self::layout`].
    pub fn connections(&self) -> Result<Vec<ConnectionConfig>> {
        let mut stmt = self
            .db
            .prepare("SELECT config_json FROM connections ORDER BY sort_order, created_at")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.map(|json| Ok(serde_json::from_str(&json?)?)).collect()
    }

    /// Insert a new connection at the end of the top level, or update an
    /// existing one where it is.
    pub fn save_connection(&self, config: &ConnectionConfig) -> Result<()> {
        let json = serde_json::to_string(config)?;
        let now = now();
        self.db.execute(
            "INSERT INTO connections (id, config_json, sort_order, created_at, updated_at)
             VALUES (?1, ?2, (SELECT MAX(n) + 1 FROM (
                 SELECT COALESCE(MAX(sort_order), 0) AS n FROM connections WHERE folder_id IS NULL
                 UNION ALL SELECT COALESCE(MAX(sort_order), 0) FROM connection_folders)), ?3, ?3)
             ON CONFLICT (id) DO UPDATE SET config_json = excluded.config_json,
                                            updated_at = excluded.updated_at",
            params![config.id.to_string(), json, now],
        )?;
        Ok(())
    }

    /// Where the connections and their folders sit.
    pub fn layout(&self) -> Result<Layout> {
        // (sort_order, created_at) orders the top level; a folder has no
        // created_at, so it sorts before a connection with the same order.
        let mut top: Vec<((i64, i64), Entry)> = Vec::new();
        let mut folders = self
            .db
            .prepare("SELECT id, name, sort_order FROM connection_folders")?;
        let folders = folders.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get(1)?, row.get(2)?))
        })?;
        for row in folders {
            let (id, name, order): (String, String, i64) = row?;
            let Ok(id) = id.parse() else { continue };
            let folder = ConnectionFolder {
                id: FolderId(id),
                name,
                connections: Vec::new(),
            };
            top.push(((order, i64::MIN), Entry::Folder(folder)));
        }
        let mut connections = self.db.prepare(
            "SELECT id, folder_id, sort_order, created_at FROM connections
             ORDER BY sort_order, created_at",
        )?;
        let connections = connections.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                (row.get(2)?, row.get(3)?),
            ))
        })?;
        let mut members: Vec<(FolderId, ConnectionId)> = Vec::new();
        for row in connections {
            let (id, folder, key) = row?;
            let Ok(id) = id.parse() else { continue };
            let connection = ConnectionId(id);
            match folder.and_then(|folder| folder.parse().ok()) {
                Some(folder) => members.push((FolderId(folder), connection)),
                None => top.push((key, Entry::Connection(connection))),
            }
        }
        top.sort_by_key(|(key, _)| *key);
        let mut layout = Layout {
            entries: top.into_iter().map(|(_, entry)| entry).collect(),
        };
        for (folder, connection) in members {
            if !layout.place(connection, Some(folder)) {
                // Its folder is gone: keep it at the top level.
                layout.place(connection, None);
            }
        }
        Ok(layout)
    }

    /// Save where everything sits. Folders missing from `layout` are
    /// deleted; connections missing from it are left alone.
    pub fn save_layout(&self, layout: &Layout) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        let mut kept = Vec::new();
        {
            let mut folder = tx.prepare(
                "INSERT INTO connection_folders (id, name, sort_order) VALUES (?1, ?2, ?3)
                 ON CONFLICT (id) DO UPDATE SET name = excluded.name,
                                                sort_order = excluded.sort_order",
            )?;
            let mut connection =
                tx.prepare("UPDATE connections SET folder_id = ?2, sort_order = ?3 WHERE id = ?1")?;
            for (index, entry) in layout.entries.iter().enumerate() {
                match entry {
                    Entry::Connection(id) => {
                        connection.execute(params![
                            id.to_string(),
                            None::<String>,
                            index as i64
                        ])?;
                    }
                    Entry::Folder(f) => {
                        let id = f.id.to_string();
                        folder.execute(params![id, f.name, index as i64])?;
                        for (index, member) in f.connections.iter().enumerate() {
                            connection.execute(params![member.to_string(), id, index as i64])?;
                        }
                        kept.push(id);
                    }
                }
            }
        }
        let existing: Vec<String> = tx
            .prepare("SELECT id FROM connection_folders")?
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        for id in existing.iter().filter(|id| !kept.contains(id)) {
            tx.execute("DELETE FROM connection_folders WHERE id = ?1", params![id])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Remove a connection. Removing one that does not exist is not an error.
    pub fn delete_connection(&self, id: ConnectionId) -> Result<()> {
        self.db.execute(
            "DELETE FROM connections WHERE id = ?1",
            params![id.to_string()],
        )?;
        Ok(())
    }

    /// Record a statement, then drop the oldest entries so `keep` remain.
    pub fn add_history(&self, entry: &HistoryEntry, keep: usize) -> Result<()> {
        self.db.execute(
            "INSERT INTO query_history
               (connection_id, database_name, sql, status, elapsed_ms, rows, executed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                entry.connection.map(|id| id.to_string()),
                entry.database,
                entry.sql,
                entry.status.as_str(),
                entry.elapsed_ms as i64,
                entry.rows.map(|n| n as i64),
                now(),
            ],
        )?;
        self.db.execute(
            "DELETE FROM query_history WHERE id <=
               (SELECT id FROM query_history ORDER BY id DESC LIMIT 1 OFFSET ?1)",
            params![keep as i64],
        )?;
        Ok(())
    }

    /// The newest `limit` entries whose SQL contains `search` (any case),
    /// newest first.
    pub fn history(&self, search: &str, limit: usize) -> Result<Vec<HistoryEntry>> {
        let pattern = format!(
            "%{}%",
            search
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        );
        let mut stmt = self.db.prepare(
            "SELECT connection_id, database_name, sql, status, elapsed_ms, rows, executed_at, id
             FROM query_history WHERE sql LIKE ?1 ESCAPE '\\'
             ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![pattern, limit as i64], |row| {
            let connection: Option<String> = row.get(0)?;
            let status: String = row.get(3)?;
            let elapsed: i64 = row.get(4)?;
            let count: Option<i64> = row.get(5)?;
            Ok(HistoryEntry {
                connection: connection
                    .and_then(|id| id.parse::<uuid::Uuid>().ok())
                    .map(ConnectionId),
                database: row.get(1)?,
                sql: row.get(2)?,
                status: HistoryStatus::parse(&status),
                elapsed_ms: elapsed.max(0) as u64,
                rows: count.map(|n| n.max(0) as u64),
                executed_at: row.get(6)?,
                id: row.get(7)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Saved queries, by name.
    pub fn saved_queries(&self) -> Result<Vec<SavedQuery>> {
        let mut stmt = self.db.prepare(
            "SELECT id, connection_id, database_name, folder, name, sql FROM saved_queries
             ORDER BY name COLLATE NOCASE, created_at",
        )?;
        let parse_id = |text: String| text.parse::<uuid::Uuid>().ok();
        let rows = stmt.query_map([], |row| {
            let id: String = row.get(0)?;
            let connection: Option<String> = row.get(1)?;
            Ok((
                id,
                connection,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, connection, database, folder, name, sql) = row?;
            // A row with a malformed id cannot be addressed; skip it.
            let Some(id) = parse_id(id) else { continue };
            out.push(SavedQuery {
                id: QueryId(id),
                connection: connection.and_then(parse_id).map(ConnectionId),
                database,
                folder,
                name,
                sql,
            });
        }
        Ok(out)
    }

    /// Insert a saved query or update it in place.
    pub fn save_query(&self, query: &SavedQuery) -> Result<()> {
        let now = now();
        self.db.execute(
            "INSERT INTO saved_queries
               (id, connection_id, database_name, folder, name, sql, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
             ON CONFLICT (id) DO UPDATE SET
               connection_id = excluded.connection_id,
               database_name = excluded.database_name,
               folder = excluded.folder,
               name = excluded.name,
               sql = excluded.sql,
               updated_at = excluded.updated_at",
            params![
                query.id.to_string(),
                query.connection.map(|id| id.to_string()),
                query.database,
                query.folder,
                query.name,
                query.sql,
                now
            ],
        )?;
        Ok(())
    }

    pub fn delete_query(&self, id: QueryId) -> Result<()> {
        self.db.execute(
            "DELETE FROM saved_queries WHERE id = ?1",
            params![id.to_string()],
        )?;
        Ok(())
    }

    pub fn get_value(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row("SELECT value FROM kv WHERE key = ?1", params![key], |row| {
                row.get(0)
            })
            .optional()?)
    }

    pub fn set_value(&self, key: &str, value: &str) -> Result<()> {
        self.db.execute(
            "INSERT INTO kv (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use dataforge_core::DbKind;

    use super::*;

    fn temp_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("nested/dataforge.db")).unwrap();
        (dir, store)
    }

    #[test]
    fn saves_lists_updates_and_deletes_connections_in_order() {
        let (_dir, store) = temp_store();
        let mut first = ConnectionConfig::new(DbKind::Postgres);
        first.name = "first".into();
        let mut second = ConnectionConfig::new(DbKind::MySql);
        second.name = "second".into();
        store.save_connection(&first).unwrap();
        store.save_connection(&second).unwrap();

        first.host = "changed".into();
        store.save_connection(&first).unwrap();
        let saved = store.connections().unwrap();
        assert_eq!(
            saved,
            vec![first.clone(), second.clone()],
            "update keeps position"
        );

        store.delete_connection(first.id).unwrap();
        store.delete_connection(first.id).unwrap();
        assert_eq!(store.connections().unwrap(), vec![second]);
    }

    #[test]
    fn reopening_keeps_data_and_does_not_rerun_migrations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dataforge.db");
        let config = ConnectionConfig::new(DbKind::Postgres);
        Store::open(&path)
            .unwrap()
            .save_connection(&config)
            .unwrap();
        assert_eq!(
            Store::open(&path).unwrap().connections().unwrap(),
            vec![config]
        );
    }

    #[test]
    fn refuses_a_database_from_a_newer_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dataforge.db");
        Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", 99)
            .unwrap();
        assert!(matches!(
            Store::open(&path),
            Err(StoreError::TooNew { found: 99, .. })
        ));
    }

    #[test]
    fn history_is_searchable_newest_first() {
        let (_dir, store) = temp_store();
        let entry = |sql: &str, status| HistoryEntry {
            id: 0,
            connection: Some(ConnectionId::new()),
            database: Some("app".into()),
            sql: sql.into(),
            status,
            elapsed_ms: 12,
            rows: Some(3),
            executed_at: 0,
        };
        store
            .add_history(&entry("SELECT 1", HistoryStatus::Ok), 10)
            .unwrap();
        store
            .add_history(&entry("select * from users", HistoryStatus::Error), 10)
            .unwrap();
        store
            .add_history(&entry("SELECT 100%_done", HistoryStatus::Cancelled), 10)
            .unwrap();

        let all = store.history("", 10).unwrap();
        assert_eq!(
            all.iter().map(|e| e.sql.as_str()).collect::<Vec<_>>(),
            ["SELECT 100%_done", "select * from users", "SELECT 1"]
        );
        assert_eq!(all[1].status, HistoryStatus::Error);
        assert_eq!(all[0].rows, Some(3));
        assert!(all[0].executed_at > 0);
        assert!(all[0].id > all[1].id);
        assert_eq!(store.history("USERS", 10).unwrap().len(), 1, "any case");
        assert_eq!(
            store.history("%_", 10).unwrap().len(),
            1,
            "wildcards are literal"
        );
        assert_eq!(store.history("select", 2).unwrap().len(), 2);

        // Past `keep`, the oldest go.
        store
            .add_history(&entry("SELECT 4", HistoryStatus::Ok), 2)
            .unwrap();
        let kept = store.history("", 10).unwrap();
        assert_eq!(
            kept.iter().map(|e| e.sql.as_str()).collect::<Vec<_>>(),
            ["SELECT 4", "SELECT 100%_done"]
        );
    }

    #[test]
    fn saved_queries_round_trip_and_outlive_their_connection() {
        let (_dir, store) = temp_store();
        let config = ConnectionConfig::new(DbKind::Postgres);
        store.save_connection(&config).unwrap();
        let mut report = SavedQuery {
            id: QueryId::new(),
            connection: Some(config.id),
            database: Some("app".into()),
            folder: Some("reports".into()),
            name: "report".into(),
            sql: "SELECT 1".into(),
        };
        let other = SavedQuery {
            id: QueryId::new(),
            connection: None,
            database: None,
            folder: None,
            name: "Adhoc".into(),
            sql: "SELECT 2".into(),
        };
        store.save_query(&report).unwrap();
        store.save_query(&other).unwrap();
        report.sql = "SELECT 3".into();
        store.save_query(&report).unwrap();
        assert_eq!(
            store.saved_queries().unwrap(),
            vec![other.clone(), report.clone()]
        );

        store.delete_connection(config.id).unwrap();
        let kept = store.saved_queries().unwrap();
        assert_eq!(kept[1].connection, None, "the query stays, unattached");

        store.delete_query(report.id).unwrap();
        assert_eq!(store.saved_queries().unwrap(), vec![other]);
    }

    #[test]
    fn layouts_round_trip_and_new_connections_go_last() {
        let (_dir, store) = temp_store();
        let configs: Vec<_> = (0..4)
            .map(|_| ConnectionConfig::new(DbKind::Postgres))
            .collect();
        for config in &configs[..3] {
            store.save_connection(config).unwrap();
        }
        let ids: Vec<_> = configs.iter().map(|c| c.id).collect();
        let mut layout = store.layout().unwrap();
        assert_eq!(layout.order(), ids[..3]);

        let prod = layout.add_folder("prod".into());
        layout.place(ids[0], Some(prod));
        let empty = layout.add_folder("empty".into());
        layout.move_item(
            dataforge_core::layout::Item::Folder(empty),
            dataforge_core::layout::Target::Before(dataforge_core::layout::Item::Connection(
                ids[1],
            )),
        );
        store.save_layout(&layout).unwrap();
        assert_eq!(store.layout().unwrap(), layout);

        // A new connection lands after everything at the top level.
        store.save_connection(&configs[3]).unwrap();
        layout.sync(&ids);
        assert_eq!(store.layout().unwrap(), layout);

        // A folder left out is deleted; its connections fall to the top.
        assert!(layout.delete_folder(prod));
        let mut stale = layout.clone();
        stale.add_folder("gone".into());
        store.save_layout(&stale).unwrap();
        store.save_layout(&layout).unwrap();
        assert_eq!(store.layout().unwrap(), layout);
        let folders: i64 = store
            .db
            .query_row("SELECT COUNT(*) FROM connection_folders", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(folders, 1);
    }

    #[test]
    fn key_values_round_trip() {
        let (_dir, store) = temp_store();
        assert_eq!(store.get_value("layout").unwrap(), None);
        store.set_value("layout", "a").unwrap();
        store.set_value("layout", "b").unwrap();
        assert_eq!(store.get_value("layout").unwrap().as_deref(), Some("b"));
    }
}

#[cfg(test)]
mod i18n_tests {
    #[test]
    fn every_text_is_translated() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let problems = dataforge_core::i18n_check::problems(&src, |locale| {
            crate::_rust_i18n_backend()
                .messages_for_locale(locale)
                .unwrap_or_default()
                .into_iter()
                .map(|(key, text)| (key.into_owned(), text.into_owned()))
                .collect()
        });
        assert!(problems.is_empty(), "{problems:#?}");
    }
}
