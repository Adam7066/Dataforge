//! SQLite, through the bundled library. A connection is a database file.
//!
//! SQLite calls block, so each runs on tokio's blocking pool. The session
//! keeps one connection, opened read-only, for the tree, the inspector, and
//! table pages; a query tab opens the file again for itself.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use dataforge_core::{ConnectionConfig, DbKind};
use rusqlite::{Connection, ErrorCode, InterruptHandle, OpenFlags, Statement, types::ValueRef};
use rust_i18n::t;
use tokio::sync::mpsc::UnboundedSender;

use crate::model::{
    Cell, ColumnInfo, FetchOptions, ForeignKeyInfo, IndexInfo, ResultColumn, ResultSet, TableRef,
    TableStructure, count_sql, quote, select_sql,
};
use crate::query::{Outcome, QueryEvent, RowSender};
use crate::{DriverError, TableInfo, TableKind};

/// How long a statement waits for another connection's lock on the file
/// before it fails with "database is locked".
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

impl From<rusqlite::Error> for DriverError {
    fn from(error: rusqlite::Error) -> Self {
        match error.sqlite_error_code() {
            Some(ErrorCode::OperationInterrupted) => DriverError::Cancelled,
            _ => DriverError::Sqlite(error.to_string()),
        }
    }
}

/// A connection shared between async callers, used one at a time.
#[derive(Clone)]
struct Shared {
    conn: Arc<Mutex<Connection>>,
    interrupt: Arc<InterruptHandle>,
}

impl Shared {
    fn new(conn: Connection) -> Self {
        Self {
            interrupt: Arc::new(conn.get_interrupt_handle()),
            conn: Arc::new(Mutex::new(conn)),
        }
    }

    /// Run `work` on the blocking pool. If the caller stops waiting (a
    /// timeout), the statement is interrupted rather than left running.
    async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Connection) -> Result<T, DriverError> + Send + 'static,
    ) -> Result<T, DriverError> {
        let conn = self.conn.clone();
        let guard = InterruptOnDrop(Some(self.interrupt.clone()));
        let result = tokio::task::spawn_blocking(move || {
            let conn = conn.lock().unwrap_or_else(PoisonError::into_inner);
            work(&conn)
        })
        .await;
        guard.disarm();
        result.map_err(|err| DriverError::Sqlite(err.to_string()))?
    }
}

/// Interrupts the connection when dropped, unless disarmed first.
struct InterruptOnDrop(Option<Arc<InterruptHandle>>);

impl InterruptOnDrop {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for InterruptOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.interrupt();
        }
    }
}

/// Create an empty database at `path` for a new connection. A file already
/// there is never replaced: if it is a database it is used as it is, so a
/// "Replace" answered in the save dialog cannot erase data.
pub fn create_database(path: &Path) -> Result<(), DriverError> {
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            return open(path, true).map(drop).map_err(|_| {
                DriverError::Sqlite(t!("sqlite.not_a_database", path = path.display()).into_owned())
            });
        }
        Err(err) => {
            return Err(DriverError::Sqlite(
                t!("sqlite.create_failed", path = path.display(), error = err).into_owned(),
            ));
        }
    }
    // Write the header, so the file reads as a database everywhere and not
    // only as SQLite's empty file.
    let written =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE).and_then(|conn| {
            conn.execute_batch("CREATE TABLE dataforge_new (x); DROP TABLE dataforge_new; VACUUM;")
        });
    if let Err(err) = written {
        let _ = std::fs::remove_file(path);
        return Err(err.into());
    }
    Ok(())
}

/// Open the existing file at `path`; SQLite would otherwise create an empty
/// database wherever a path is mistyped.
fn open(path: &Path, read_only: bool) -> Result<Connection, DriverError> {
    if !path.is_file() {
        return Err(DriverError::Sqlite(
            t!("sqlite.file_not_found", path = path.display()).into_owned(),
        ));
    }
    let access = if read_only {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    };
    let conn = Connection::open_with_flags(path, access | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    // Reading the schema fails here, not on first use, when the file is
    // not a database.
    conn.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))?;
    Ok(conn)
}

pub(crate) struct Session {
    path: PathBuf,
    /// Read-only, so nothing typed into a table tab's filter can write.
    meta: Shared,
}

impl Session {
    pub(crate) async fn connect(config: &ConnectionConfig) -> Result<Self, DriverError> {
        let path = PathBuf::from(config.host.trim());
        if path.as_os_str().is_empty() {
            return Err(DriverError::Sqlite(t!("sqlite.choose_file").into_owned()));
        }
        let meta = tokio::task::spawn_blocking({
            let path = path.clone();
            move || open(&path, true)
        })
        .await
        .map_err(|err| DriverError::Sqlite(err.to_string()))??;
        Ok(Self {
            path,
            meta: Shared::new(meta),
        })
    }

    pub(crate) fn server_version(&self) -> String {
        rusqlite::version().to_owned()
    }

    pub(crate) async fn ping(&self) -> Result<(), DriverError> {
        self.meta
            .run(|conn| {
                conn.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))?;
                Ok(())
            })
            .await
    }

    /// `main`, and any database attached to it. `temp` is left out: it is
    /// empty on a connection of the app's own.
    pub(crate) async fn list_databases(&self) -> Result<Vec<String>, DriverError> {
        self.meta
            .run(|conn| {
                let mut stmt =
                    conn.prepare("SELECT name FROM pragma_database_list ORDER BY seq")?;
                let names = stmt
                    .query_map([], |row| row.get::<_, String>(0))?
                    .filter(|name| !matches!(name.as_deref(), Ok("temp")))
                    .collect::<Result<_, _>>()?;
                Ok(names)
            })
            .await
    }

    /// Tables and views, without SQLite's own `sqlite_…` tables.
    pub(crate) async fn list_tables(&self, database: &str) -> Result<Vec<TableInfo>, DriverError> {
        let sql = format!(
            "SELECT name, type FROM {}.sqlite_schema \
             WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
             ORDER BY name",
            quote(DbKind::Sqlite, database)
        );
        self.meta
            .run(move |conn| {
                let mut stmt = conn.prepare(&sql)?;
                let tables = stmt
                    .query_map([], |row| {
                        Ok(TableInfo {
                            name: row.get(0)?,
                            kind: table_kind(&row.get::<_, String>(1)?),
                        })
                    })?
                    .collect::<Result<_, _>>()?;
                Ok(tables)
            })
            .await
    }

    pub(crate) async fn fetch_table(
        &self,
        table: &TableRef,
        options: &FetchOptions,
    ) -> Result<ResultSet, DriverError> {
        let sql = select_sql(DbKind::Sqlite, table, options);
        self.meta
            .run(move |conn| {
                // `prepare` refuses a second statement after the first, so a
                // filter cannot carry one along; the connection is read-only.
                let mut stmt = conn.prepare(&sql)?;
                let names = column_names(&stmt);
                let mut rows = stmt.query([])?;
                let mut cells: Vec<Box<[Cell]>> = Vec::new();
                let mut first: Vec<StorageClass> = Vec::new();
                while let Some(row) = rows.next()? {
                    let row = read_row(row, names.len())?;
                    if first.is_empty() {
                        first = row.iter().map(|(class, _)| *class).collect();
                    }
                    cells.push(row.into_iter().map(|(_, cell)| cell).collect());
                }
                Ok(ResultSet {
                    columns: result_columns(names, &first),
                    rows: cells,
                })
            })
            .await
    }

    pub(crate) async fn count_rows(
        &self,
        table: &TableRef,
        filter: Option<&str>,
    ) -> Result<u64, DriverError> {
        let sql = count_sql(DbKind::Sqlite, table, filter);
        self.meta
            .run(move |conn| {
                let count: i64 = conn.prepare(&sql)?.query_row([], |row| row.get(0))?;
                Ok(count.max(0) as u64)
            })
            .await
    }

    pub(crate) async fn table_structure(
        &self,
        table: &TableRef,
    ) -> Result<TableStructure, DriverError> {
        let table = table.clone();
        self.meta.run(move |conn| structure(conn, &table)).await
    }

    /// The `CREATE` statements SQLite keeps for the table: the table or
    /// view first, then its indexes and triggers.
    pub(crate) async fn table_ddl(&self, table: &TableRef) -> Result<String, DriverError> {
        let sql = format!(
            "SELECT sql FROM {}.sqlite_schema WHERE tbl_name = ?1 AND sql IS NOT NULL \
             ORDER BY type = 'table' DESC, type = 'view' DESC, type = 'index' DESC, name",
            quote(DbKind::Sqlite, &table.database)
        );
        let name = table.name.clone();
        self.meta
            .run(move |conn| {
                let mut stmt = conn.prepare(&sql)?;
                let statements: Vec<String> = stmt
                    .query_map([&name], |row| row.get(0))?
                    .collect::<Result<_, _>>()?;
                Ok(statements
                    .iter()
                    .map(|sql| format!("{sql};"))
                    .collect::<Vec<_>>()
                    .join("\n\n"))
            })
            .await
    }

    /// A connection of its own for a query tab. SQLite has one database per
    /// file, so `database` names nothing to switch to.
    pub(crate) async fn open_query(&self, read_only: bool) -> Result<QueryConn, DriverError> {
        let path = self.path.clone();
        let conn = tokio::task::spawn_blocking(move || {
            let conn = open(&path, read_only)?;
            // SQLite checks foreign keys only when asked, per connection.
            conn.execute_batch("PRAGMA foreign_keys = ON")?;
            Ok::<_, DriverError>(conn)
        })
        .await
        .map_err(|err| DriverError::Sqlite(err.to_string()))??;
        Ok(QueryConn {
            shared: Shared::new(conn),
        })
    }
}

/// A query tab's own connection.
pub(crate) struct QueryConn {
    shared: Shared,
}

impl QueryConn {
    pub(crate) fn interrupt_handle(&self) -> Arc<InterruptHandle> {
        self.shared.interrupt.clone()
    }

    pub(crate) async fn run(
        &self,
        sql: &str,
        limit: usize,
        events: &UnboundedSender<QueryEvent>,
    ) -> Result<Outcome, DriverError> {
        let sql = sql.to_owned();
        let events = events.clone();
        let conn = self.shared.conn.clone();
        // A statement already running here is stopped by the canceller, not
        // by dropping this future.
        tokio::task::spawn_blocking(move || {
            let conn = conn.lock().unwrap_or_else(PoisonError::into_inner);
            run(&conn, &sql, limit, &events)
        })
        .await
        .map_err(|err| DriverError::Sqlite(err.to_string()))?
    }
}

fn run(
    conn: &Connection,
    sql: &str,
    limit: usize,
    events: &UnboundedSender<QueryEvent>,
) -> Result<Outcome, DriverError> {
    let mut stmt = conn.prepare(sql)?;
    if stmt.column_count() == 0 {
        let before = conn.total_changes();
        stmt.execute([])?;
        // `changes()` still holds the last INSERT, UPDATE, or DELETE's count
        // after a statement of another kind.
        let affected = if conn.total_changes() == before {
            0
        } else {
            conn.changes()
        };
        return Ok(Outcome {
            rows: 0,
            affected: Some(affected),
            truncated: false,
        });
    }

    let source = single_table(&stmt);
    let names = column_names(&stmt);
    let width = names.len();
    let mut rows = stmt.query([])?;
    let mut sender = RowSender::new(events, limit);
    // The first row tells the types of columns that declare none.
    let first = match rows.next()? {
        Some(row) => Some(read_row(row, width)?),
        None => None,
    };
    let classes: Vec<StorageClass> = first.iter().flatten().map(|(class, _)| *class).collect();
    if let Some(table) = source {
        let _ = events.send(QueryEvent::Source(table));
    }
    sender.columns(result_columns(names, &classes));
    let mut truncated = false;
    if let Some(first) = first {
        if sender.is_full() {
            truncated = true;
        } else {
            sender.push(first.into_iter().map(|(_, cell)| cell).collect());
        }
    }
    while !truncated {
        let row = match rows.next() {
            Ok(Some(row)) => row,
            Ok(None) => break,
            Err(err) => {
                sender.flush();
                return Err(err.into());
            }
        };
        if sender.is_full() {
            truncated = true;
            break;
        }
        let row = read_row(row, width)?;
        sender.push(row.into_iter().map(|(_, cell)| cell).collect());
    }
    sender.flush();
    Ok(Outcome {
        rows: sender.rows,
        affected: None,
        truncated,
    })
}

/// The one table every table column of the result comes from, if there is
/// one. Computed columns name no table.
fn single_table(stmt: &Statement<'_>) -> Option<TableRef> {
    let mut tables = stmt.columns_with_metadata().filter_map(|column| {
        Some((
            column.database_name()?.to_owned(),
            column.table_name()?.to_owned(),
        ))
    });
    let first = tables.next()?;
    if !tables.all(|table| table == first) {
        return None;
    }
    Some(TableRef {
        database: first.0,
        schema: None,
        name: first.1,
    })
}

fn table_kind(kind: &str) -> TableKind {
    match kind {
        "view" => TableKind::View,
        _ => TableKind::Table,
    }
}

/// Each result column's name and declared type.
fn column_names(stmt: &Statement<'_>) -> Vec<(String, Option<String>)> {
    stmt.columns()
        .map(|column| {
            (
                column.name().to_owned(),
                column
                    .decl_type()
                    .filter(|ty| !ty.trim().is_empty())
                    .map(str::to_owned),
            )
        })
        .collect()
}

/// How SQLite stored a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StorageClass {
    Null,
    Integer,
    Real,
    Text,
    Blob,
}

fn result_columns(
    names: Vec<(String, Option<String>)>,
    first_row: &[StorageClass],
) -> Vec<ResultColumn> {
    names
        .into_iter()
        .enumerate()
        .map(|(ix, (name, declared))| {
            let class = first_row.get(ix).copied().unwrap_or(StorageClass::Null);
            let numeric = match &declared {
                Some(declared) => has_numeric_affinity(declared),
                None => matches!(class, StorageClass::Integer | StorageClass::Real),
            };
            let type_name = declared.unwrap_or_else(|| {
                match class {
                    StorageClass::Null => "",
                    StorageClass::Integer => "integer",
                    StorageClass::Real => "real",
                    StorageClass::Text => "text",
                    StorageClass::Blob => "blob",
                }
                .to_owned()
            });
            ResultColumn {
                name,
                type_name,
                numeric,
            }
        })
        .collect()
}

/// Whether a declared type gives a column INTEGER, REAL, or NUMERIC
/// affinity, by SQLite's own rules (section 3.1 of "Datatypes In SQLite").
fn has_numeric_affinity(declared: &str) -> bool {
    let ty = declared.to_ascii_uppercase();
    if ty.contains("INT") {
        return true;
    }
    if ["CHAR", "CLOB", "TEXT", "BLOB"]
        .iter()
        .any(|word| ty.contains(word))
    {
        return false;
    }
    true
}

fn read_row(row: &rusqlite::Row<'_>, width: usize) -> rusqlite::Result<Vec<(StorageClass, Cell)>> {
    (0..width).map(|ix| Ok(cell(row.get_ref(ix)?))).collect()
}

/// A value printed the way the sqlite3 shell prints it.
fn cell(value: ValueRef<'_>) -> (StorageClass, Cell) {
    match value {
        ValueRef::Null => (StorageClass::Null, Cell::Null),
        ValueRef::Integer(n) => (StorageClass::Integer, Cell::Text(n.to_string().into())),
        ValueRef::Real(n) => (StorageClass::Real, Cell::Text(real(n).into())),
        ValueRef::Text(text) => (
            StorageClass::Text,
            Cell::Text(String::from_utf8_lossy(text).into()),
        ),
        ValueRef::Blob(bytes) => (StorageClass::Blob, Cell::Bytes(bytes.into())),
    }
}

/// A REAL keeps its decimal point even when whole, e.g. `2.0`.
fn real(n: f64) -> String {
    let text = n.to_string();
    if n.is_finite() && !text.contains(['.', 'e', 'E']) {
        format!("{text}.0")
    } else {
        text
    }
}

/// `name, type, notnull, dflt_value, pk, hidden` from `pragma_table_xinfo`.
type ColumnRow = (String, String, bool, Option<String>, i64, i64);

fn structure(conn: &Connection, table: &TableRef) -> Result<TableStructure, DriverError> {
    let schema = table.database.as_str();
    let name = table.name.as_str();
    let found: Option<(String, Option<String>)> = conn
        .prepare(&format!(
            "SELECT type, sql FROM {}.sqlite_schema WHERE name = ?1 AND type IN ('table', 'view')",
            quote(DbKind::Sqlite, schema)
        ))?
        .query_map([name], |row| Ok((row.get(0)?, row.get(1)?)))?
        .next()
        .transpose()?;
    let (kind, create) = found.ok_or_else(|| {
        DriverError::Sqlite(
            t!("sqlite.table_not_found", table = format!("{schema}.{name}")).into_owned(),
        )
    })?;
    let kind = table_kind(&kind);
    let autoincrement = create
        .as_deref()
        .is_some_and(|sql| sql.to_ascii_uppercase().contains("AUTOINCREMENT"));

    // Hidden columns (1) belong to virtual tables; 2 and 3 are generated.
    let rows: Vec<ColumnRow> = conn
        .prepare(
            "SELECT name, type, \"notnull\", dflt_value, pk, hidden \
             FROM pragma_table_xinfo(?1, ?2) WHERE hidden <> 1 ORDER BY cid",
        )?
        .query_map([name, schema], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })?
        .collect::<Result<_, _>>()?;
    let mut primary: Vec<(i64, String)> = rows
        .iter()
        .filter(|row| row.4 > 0)
        .map(|row| (row.4, row.0.clone()))
        .collect();
    primary.sort();
    let primary: Vec<String> = primary.into_iter().map(|(_, name)| name).collect();
    // Only a lone INTEGER PRIMARY KEY can be AUTOINCREMENT.
    let rowid_alias = primary.len() == 1
        && rows
            .iter()
            .any(|row| row.0 == primary[0] && row.1.eq_ignore_ascii_case("INTEGER"));
    let columns = rows
        .into_iter()
        .map(
            |(column, data_type, not_null, default, pk, hidden)| ColumnInfo {
                extra: match hidden {
                    2 => Some("VIRTUAL GENERATED".into()),
                    3 => Some("STORED GENERATED".into()),
                    _ if pk > 0 && rowid_alias && autoincrement => Some("AUTOINCREMENT".into()),
                    _ => None,
                },
                name: column,
                data_type,
                // A primary key column may hold NULL in SQLite unless it is
                // the rowid; that is a quirk, not something to show.
                nullable: !not_null && pk == 0,
                default,
                primary_key: pk > 0,
                comment: None,
            },
        )
        .collect();

    let listed: Vec<(String, bool, String)> = conn
        .prepare("SELECT name, \"unique\", origin FROM pragma_index_list(?1, ?2)")?
        .query_map([name, schema], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<Result<_, _>>()?;
    let mut indexes = Vec::new();
    // A rowid alias is the table's key without being an index.
    if !primary.is_empty() && !listed.iter().any(|(_, _, origin)| origin == "pk") {
        indexes.push(IndexInfo {
            name: "PRIMARY".into(),
            columns: primary.clone(),
            unique: true,
            primary: true,
        });
    }
    let mut info = conn.prepare("SELECT name FROM pragma_index_info(?1, ?2) ORDER BY seqno")?;
    let mut listed = listed;
    listed.sort_by(|a, b| (a.2 != "pk", &a.0).cmp(&(b.2 != "pk", &b.0)));
    for (index, unique, origin) in listed {
        let columns = info
            .query_map([index.as_str(), schema], |row| {
                row.get::<_, Option<String>>(0)
            })?
            .map(|column| column.map(|c| c.unwrap_or_else(|| t!("sqlite.expression").into_owned())))
            .collect::<Result<_, _>>()?;
        indexes.push(IndexInfo {
            primary: origin == "pk",
            name: index,
            columns,
            unique,
        });
    }

    let fk_rows: Vec<(i64, String, String, Option<String>, String, String)> = conn
        .prepare(
            "SELECT id, \"table\", \"from\", \"to\", on_update, on_delete \
             FROM pragma_foreign_key_list(?1, ?2) ORDER BY id, seq",
        )?
        .query_map([name, schema], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })?
        .collect::<Result<_, _>>()?;
    let action = |rule: String| Some(rule).filter(|r| r != "NO ACTION" && r != "RESTRICT");
    let mut foreign_keys: Vec<(i64, ForeignKeyInfo)> = Vec::new();
    for (id, referenced, from, to, update, delete) in fk_rows {
        let to = to.unwrap_or_default();
        match foreign_keys.last_mut() {
            Some((last, fk)) if *last == id => {
                fk.columns.push(from);
                fk.referenced_columns.push(to);
            }
            _ => foreign_keys.push((
                id,
                ForeignKeyInfo {
                    // SQLite does not report constraint names.
                    name: format!("fk_{}", id + 1),
                    columns: vec![from],
                    referenced_table: referenced,
                    referenced_columns: vec![to],
                    on_update: action(update),
                    on_delete: action(delete),
                },
            )),
        }
    }
    // A reference without columns means the referenced table's primary key.
    let mut foreign_keys: Vec<ForeignKeyInfo> =
        foreign_keys.into_iter().map(|(_, fk)| fk).collect();
    for fk in &mut foreign_keys {
        if fk.referenced_columns.iter().all(String::is_empty) {
            let mut keys: Vec<(i64, String)> = conn
                .prepare("SELECT pk, name FROM pragma_table_info(?1, ?2) WHERE pk > 0")?
                .query_map([fk.referenced_table.as_str(), schema], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect::<Result<_, _>>()?;
            keys.sort();
            if keys.len() == fk.columns.len() {
                fk.referenced_columns = keys.into_iter().map(|(_, name)| name).collect();
            }
        }
    }

    Ok(TableStructure {
        kind,
        estimated_rows: None,
        comment: None,
        engine: None,
        columns,
        indexes,
        foreign_keys,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_database_is_empty_and_opens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.db");
        create_database(&path).unwrap();
        let conn = open(&path, false).unwrap();
        let tables: i64 = conn
            .query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))
            .unwrap();
        assert_eq!(tables, 0);
        let header = std::fs::read(&path).unwrap();
        assert!(header.starts_with(b"SQLite format 3\0"));
    }

    #[test]
    fn an_existing_file_is_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kept.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE kept (x); INSERT INTO kept VALUES (1);")
            .unwrap();
        create_database(&path).unwrap();
        let rows: i64 = open(&path, true)
            .unwrap()
            .query_row("SELECT count(*) FROM kept", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 1);

        let notes = dir.path().join("notes.txt");
        std::fs::write(&notes, "not a database, and long enough to have no header").unwrap();
        let err = create_database(&notes).unwrap_err().to_string();
        assert!(err.contains("isn't a SQLite database"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&notes).unwrap(),
            "not a database, and long enough to have no header"
        );
    }

    #[test]
    fn declared_types_follow_sqlite_affinity() {
        for ty in [
            "INTEGER",
            "bigint",
            "REAL",
            "DOUBLE",
            "NUMERIC",
            "DECIMAL(10,2)",
            "date",
        ] {
            assert!(has_numeric_affinity(ty), "{ty}");
        }
        for ty in ["TEXT", "VARCHAR(20)", "BLOB", "clob"] {
            assert!(!has_numeric_affinity(ty), "{ty}");
        }
    }

    #[test]
    fn reals_keep_a_decimal_point() {
        assert_eq!(real(2.0), "2.0");
        assert_eq!(real(0.5), "0.5");
        assert_eq!(real(-3.0), "-3.0");
        assert_eq!(real(f64::INFINITY), "inf");
    }
}
