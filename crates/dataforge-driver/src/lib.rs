//! Database drivers behind one [`Session`] type.
//!
//! A session is an open connection to one saved connection's server. Clone it
//! freely: clones share the same connections. Postgres keeps one client per
//! database (a Postgres connection is bound to one database); MySQL keeps a
//! small pool; SQLite keeps one read-only connection to the file.
//!
//! Everything here is async on tokio: call it from the app's I/O runtime,
//! never from the UI thread.

pub mod edit;
mod model;
mod mysql;
pub mod plan;
mod postgres;
mod query;
pub mod sql;
mod sqlite;
mod ssh;
mod tls;

// Error messages, in the locale the app sets.
rust_i18n::i18n!("locales", fallback = "en");

pub use edit::{Change, EditStatement, Field};
pub use model::{
    Cell, ColumnInfo, FetchOptions, ForeignKeyInfo, IndexInfo, ResultColumn, ResultSet, SortOrder,
    TableRef, TableStructure, order_by, quote, select_all_sql, select_sql,
};
pub use plan::{ExplainMode, Plan, PlanNode, PlanWarning};
pub use query::{Outcome, QueryEvent};
pub use sqlite::create_database as create_sqlite_database;
pub use ssh::host_aliases;

use std::{future::Future, sync::Arc, time::Duration};

use dataforge_core::{ConnectionConfig, DbKind};
use rust_i18n::t;

/// How long a connection attempt may take before we give up.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a metadata query (lists of databases, tables, …) may take.
pub const METADATA_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a statement still gets to wind down once it was told to stop at
/// its time limit; past this it is given up on without its answer.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// A failure, carrying the most specific message the server or client gave.
#[derive(Debug, thiserror::Error)]
pub enum DriverError {
    #[error("{}", t!("driver.connect_timeout", seconds = CONNECT_TIMEOUT.as_secs()))]
    Timeout,
    #[error("{}", t!("driver.query_timeout", seconds = .0.as_secs()))]
    QueryTimeout(Duration),
    #[error("{}", t!("driver.cancelled"))]
    Cancelled,
    #[error("{0}")]
    Postgres(String),
    #[error("{0}")]
    MySql(String),
    #[error("{0}")]
    Sqlite(String),
    /// A certificate file that cannot be read or used.
    #[error("{0}")]
    Tls(String),
    /// The SSH tunnel could not be started.
    #[error("{0}")]
    Ssh(String),
    /// An edit meant for one row touched `0` rows instead: the row was
    /// changed or removed since it was read.
    #[error("{}", if *.0 == 0 { t!("driver.row_gone") } else { t!("driver.rows_changed", count = .0) })]
    RowsChanged(u64),
    /// The connection is set to read-only.
    #[error("{}", t!("driver.read_only"))]
    ReadOnly,
}

/// Why a batch of edits was not written. Nothing of it was.
#[derive(Debug, thiserror::Error)]
#[error("{error}")]
pub struct ApplyError {
    /// The statement that failed, by index; `None` when the transaction
    /// itself did.
    pub statement: Option<usize>,
    pub error: DriverError,
}

impl From<DriverError> for ApplyError {
    fn from(error: DriverError) -> Self {
        Self {
            statement: None,
            error,
        }
    }
}

impl From<tokio_postgres::Error> for DriverError {
    fn from(error: tokio_postgres::Error) -> Self {
        // `Display` on this error is only "db error"; the server's own message
        // is what tells the user what to fix.
        let message = match error.as_db_error() {
            Some(db) => db.message().to_owned(),
            None => with_sources(&error),
        };
        DriverError::Postgres(message)
    }
}

impl From<mysql_async::Error> for DriverError {
    fn from(error: mysql_async::Error) -> Self {
        DriverError::MySql(with_sources(&error))
    }
}

/// `error` followed by each underlying cause, e.g.
/// "error connecting to server: Connection refused (os error 61)".
fn with_sources(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut current = error.source();
    while let Some(cause) = current {
        let text = cause.to_string();
        if !message.contains(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }
        current = cause.source();
    }
    message
}

/// Run a metadata query with [`METADATA_TIMEOUT`].
async fn metadata<T>(
    query: impl Future<Output = Result<T, DriverError>>,
) -> Result<T, DriverError> {
    within(METADATA_TIMEOUT, query).await
}

async fn within<T>(
    limit: Duration,
    query: impl Future<Output = Result<T, DriverError>>,
) -> Result<T, DriverError> {
    tokio::time::timeout(limit, query)
        .await
        .map_err(|_| DriverError::QueryTimeout(limit))?
}

/// Run `query`, failing with [`DriverError::QueryTimeout`] once it has taken
/// `limit`; `None` lets it take as long as it needs. The query is dropped at
/// the limit, not stopped on the server: for a statement the server must
/// stop, use [`QueryConnection::within`].
pub async fn time_limited<T>(
    limit: Option<Duration>,
    query: impl Future<Output = Result<T, DriverError>>,
) -> Result<T, DriverError> {
    match limit {
        Some(limit) => within(limit, query).await,
        None => query.await,
    }
}

/// What a successful connection test learned about the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerInfo {
    /// The server's own version string, e.g. `17.2` or `11.4.2-MariaDB`.
    pub version: String,
}

/// Whether a relation stores rows or is defined by a query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TableKind {
    /// Ordinary, partitioned, and foreign tables.
    Table,
    /// Views and Postgres materialized views.
    View,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TableInfo {
    pub name: String,
    pub kind: TableKind,
}

/// Databases (MySQL, MariaDB) and schemas (Postgres) the server itself keeps, listed
/// after the user's own.
pub fn is_system_namespace(kind: DbKind, name: &str) -> bool {
    match kind {
        DbKind::MySql | DbKind::MariaDb => matches!(
            name,
            "information_schema" | "mysql" | "performance_schema" | "sys"
        ),
        DbKind::Postgres => name == "information_schema" || name.starts_with("pg_"),
        DbKind::Sqlite => false,
    }
}

/// Sort `names` with the user's own first and system ones last, each part by
/// name.
fn user_first(kind: DbKind, mut names: Vec<String>) -> Vec<String> {
    names.sort_by(|a, b| (is_system_namespace(kind, a), a).cmp(&(is_system_namespace(kind, b), b)));
    names
}

// Lives behind an `Arc` in `Session`, allocated once per connection.
#[allow(clippy::large_enum_variant)]
enum Backend {
    Postgres(postgres::Session),
    MySql(mysql::Session),
    Sqlite(sqlite::Session),
}

/// An open connection to a server. See the module docs.
#[derive(Clone)]
pub struct Session {
    kind: DbKind,
    backend: Arc<Backend>,
    server_version: Arc<str>,
    /// Edits are refused, whatever the server allows.
    read_only: bool,
    /// Kept for as long as any clone or query connection uses it.
    tunnel: Option<Arc<ssh::Tunnel>>,
}

impl Session {
    /// Connect with `config`, failing after [`CONNECT_TIMEOUT`] (and as long
    /// again for its SSH tunnel, when it has one).
    pub async fn connect(
        config: &ConnectionConfig,
        password: Option<&str>,
    ) -> Result<Self, DriverError> {
        // The tunnel has its own time limit, so a failure says what ssh
        // reported rather than only that time ran out.
        let tunnel = match config.tunnel() {
            Some(alias) => Some(ssh::Tunnel::open(alias, &config.host, config.port).await?),
            None => None,
        };
        let via = tunnel.as_ref().map(|tunnel| tunnel.local_port());
        let attempt = async {
            let (backend, version) = match config.kind {
                DbKind::Postgres => {
                    let session = postgres::Session::connect(config, password, via).await?;
                    let version = session.server_version().await?;
                    (Backend::Postgres(session), version)
                }
                DbKind::MySql | DbKind::MariaDb => {
                    let session = mysql::Session::connect(config, password, via).await?;
                    let version = session.server_version().await?;
                    (Backend::MySql(session), version)
                }
                DbKind::Sqlite => {
                    let session = sqlite::Session::connect(config).await?;
                    let version = session.server_version();
                    (Backend::Sqlite(session), version)
                }
            };
            Ok::<_, DriverError>((backend, version))
        };
        let connected = tokio::time::timeout(CONNECT_TIMEOUT, attempt)
            .await
            .map_err(|_| DriverError::Timeout)
            .and_then(|result| result);
        let (backend, version) = match (connected, &tunnel) {
            (Ok(connected), _) => connected,
            // Through a tunnel, a database the SSH host cannot reach shows
            // up only as a reset; ssh says why.
            (Err(err), Some(tunnel)) => {
                return Err(match tunnel.forward_error() {
                    Some(reason) => DriverError::Ssh(
                        t!(
                            "driver.ssh_unreachable",
                            host = config.host,
                            port = config.port,
                            reason = reason
                        )
                        .into_owned(),
                    ),
                    None => err,
                });
            }
            (Err(err), None) => return Err(err),
        };
        Ok(Self {
            kind: config.kind,
            backend: Arc::new(backend),
            server_version: version.into(),
            read_only: config.read_only,
            tunnel,
        })
    }

    pub fn kind(&self) -> DbKind {
        self.kind
    }

    /// The server's version string, read when the session connected.
    pub fn server_version(&self) -> &str {
        &self.server_version
    }

    /// Check the server still answers.
    pub async fn ping(&self) -> Result<(), DriverError> {
        metadata(async {
            match &*self.backend {
                Backend::Postgres(session) => session.ping().await,
                Backend::MySql(session) => session.ping().await,
                Backend::Sqlite(session) => session.ping().await,
            }
        })
        .await
    }

    /// Databases the user can connect to, their own before the system ones.
    pub async fn list_databases(&self) -> Result<Vec<String>, DriverError> {
        let names = metadata(async {
            match &*self.backend {
                Backend::Postgres(session) => session.list_databases().await,
                Backend::MySql(session) => session.list_databases().await,
                Backend::Sqlite(session) => session.list_databases().await,
            }
        })
        .await?;
        Ok(user_first(self.kind(), names))
    }

    /// Schemas in `database`, the user's own before the system ones. MySQL
    /// and SQLite have no level between database and table, so they return
    /// none.
    pub async fn list_schemas(&self, database: &str) -> Result<Vec<String>, DriverError> {
        let names = metadata(async {
            match &*self.backend {
                Backend::Postgres(session) => session.list_schemas(database).await,
                Backend::MySql(_) | Backend::Sqlite(_) => Ok(Vec::new()),
            }
        })
        .await?;
        Ok(user_first(self.kind(), names))
    }

    /// Tables and views in `database` (and `schema`, for Postgres), by name.
    /// Postgres partitions are left out: their parent table stands for them.
    pub async fn list_tables(
        &self,
        database: &str,
        schema: Option<&str>,
    ) -> Result<Vec<TableInfo>, DriverError> {
        metadata(async {
            match &*self.backend {
                Backend::Postgres(session) => {
                    session
                        .list_tables(database, schema.unwrap_or("public"))
                        .await
                }
                Backend::MySql(session) => session.list_tables(database).await,
                Backend::Sqlite(session) => session.list_tables(database).await,
            }
        })
        .await
    }

    /// One page of `table`'s rows.
    pub async fn fetch_table(
        &self,
        table: &TableRef,
        options: &FetchOptions,
    ) -> Result<ResultSet, DriverError> {
        match &*self.backend {
            Backend::Postgres(session) => session.fetch_table(table, options).await,
            Backend::MySql(session) => session.fetch_table(table, options).await,
            Backend::Sqlite(session) => session.fetch_table(table, options).await,
        }
    }

    /// The exact number of rows in `table` matching `filter`.
    pub async fn count_rows(
        &self,
        table: &TableRef,
        filter: Option<&str>,
    ) -> Result<u64, DriverError> {
        match &*self.backend {
            Backend::Postgres(session) => session.count_rows(table, filter).await,
            Backend::MySql(session) => session.count_rows(table, filter).await,
            Backend::Sqlite(session) => session.count_rows(table, filter).await,
        }
    }

    /// Columns, indexes, and foreign keys of `table`.
    pub async fn table_structure(&self, table: &TableRef) -> Result<TableStructure, DriverError> {
        metadata(async {
            match &*self.backend {
                Backend::Postgres(session) => session.table_structure(table).await,
                Backend::MySql(session) => session.table_structure(table).await,
                Backend::Sqlite(session) => session.table_structure(table).await,
            }
        })
        .await
    }

    /// The statement that creates `table`. MySQL prints its own and SQLite
    /// keeps the one it was created with; for Postgres it is rebuilt from
    /// the catalog.
    pub async fn table_ddl(&self, table: &TableRef) -> Result<String, DriverError> {
        metadata(async {
            match &*self.backend {
                Backend::Postgres(session) => session.table_ddl(table).await,
                Backend::MySql(session) => session.table_ddl(table).await,
                Backend::Sqlite(session) => session.table_ddl(table).await,
            }
        })
        .await
    }

    /// A connection of its own for a query tab, on `database` (the
    /// connection's default when `None`). With `read_only`, the server is
    /// told to refuse writes on it.
    pub async fn open_query(
        &self,
        database: Option<&str>,
        read_only: bool,
    ) -> Result<QueryConnection, DriverError> {
        let backend = match &*self.backend {
            Backend::Postgres(session) => {
                QueryBackend::Postgres(session.open_query(database, read_only).await?)
            }
            Backend::MySql(session) => {
                QueryBackend::MySql(session.open_query(database, read_only).await?)
            }
            Backend::Sqlite(session) => QueryBackend::Sqlite(session.open_query(read_only).await?),
        };
        Ok(QueryConnection {
            backend,
            dialect: self.plan_dialect(),
            _tunnel: self.tunnel.clone(),
        })
    }

    /// Run `statements`, a table tab's edits to a table in `database`, in
    /// one transaction on a connection of their own, stopping them once they
    /// have run `limit`. A statement that has to touch one row and touches
    /// none or several, or any failure, rolls them all back.
    pub async fn apply(
        &self,
        database: &str,
        statements: &[EditStatement],
        limit: Option<Duration>,
    ) -> Result<(), ApplyError> {
        if self.read_only {
            return Err(DriverError::ReadOnly.into());
        }
        let backend = match &*self.backend {
            Backend::Postgres(session) => {
                QueryBackend::Postgres(session.open_query(Some(database), false).await?)
            }
            Backend::MySql(session) => QueryBackend::MySql(session.open_edit(database).await?),
            Backend::Sqlite(session) => QueryBackend::Sqlite(session.open_query(false).await?),
        };
        let conn = QueryConnection {
            backend,
            dialect: self.plan_dialect(),
            _tunnel: self.tunnel.clone(),
        };
        let begin = match self.kind {
            DbKind::MySql | DbKind::MariaDb => "START TRANSACTION",
            DbKind::Postgres | DbKind::Sqlite => "BEGIN",
        };
        // Statements here return no rows; the channel only satisfies `run`.
        let (events, _received) = tokio::sync::mpsc::unbounded_channel();
        let failed_at = std::sync::atomic::AtomicUsize::new(usize::MAX);
        let work = async {
            conn.run(begin, 0, &events).await?;
            for (ix, statement) in statements.iter().enumerate() {
                failed_at.store(ix, std::sync::atomic::Ordering::Relaxed);
                let outcome = conn.run(&statement.sql, 0, &events).await?;
                let touched = outcome.affected.unwrap_or(0);
                if statement.one_row && touched != 1 {
                    return Err(DriverError::RowsChanged(touched));
                }
            }
            failed_at.store(usize::MAX, std::sync::atomic::Ordering::Relaxed);
            conn.run("COMMIT", 0, &events).await?;
            Ok(())
        };
        let result = conn.within(limit, work).await;
        let Err(error) = result else {
            return Ok(());
        };
        // Closing the connection rolls back too; saying so ends it sooner.
        let _ = tokio::time::timeout(STOP_GRACE, conn.run("ROLLBACK", 0, &events)).await;
        let statement = match failed_at.load(std::sync::atomic::Ordering::Relaxed) {
            usize::MAX => None,
            ix => Some(ix),
        };
        Err(ApplyError { statement, error })
    }

    /// How this server shows query plans.
    pub fn plan_dialect(&self) -> plan::Dialect {
        plan::Dialect::of(self.kind, &self.server_version)
    }

    /// Close the connections now instead of when the last clone drops.
    pub async fn close(self) {
        if let Ok(backend) = Arc::try_unwrap(self.backend) {
            match backend {
                Backend::Postgres(session) => session.close(),
                Backend::MySql(session) => session.close().await,
                Backend::Sqlite(session) => drop(session),
            }
        }
    }
}

enum QueryBackend {
    Postgres(postgres::QueryClient),
    MySql(mysql::QueryConn),
    Sqlite(sqlite::QueryConn),
}

/// A query tab's own connection; see [`Session::open_query`]. Statements run
/// one at a time, in the order [`Self::run`] is called. Dropping it closes
/// the connection, rolling back any transaction left open.
pub struct QueryConnection {
    backend: QueryBackend,
    dialect: plan::Dialect,
    /// A query tab can outlive its session's other users.
    _tunnel: Option<Arc<ssh::Tunnel>>,
}

impl QueryConnection {
    /// Run the single statement `sql`, sending its columns and rows to
    /// `events` as they arrive, at most `limit` rows.
    pub async fn run(
        &self,
        sql: &str,
        limit: usize,
        events: &tokio::sync::mpsc::UnboundedSender<QueryEvent>,
    ) -> Result<Outcome, DriverError> {
        match &self.backend {
            QueryBackend::Postgres(client) => client.run(sql, limit, events).await,
            QueryBackend::MySql(conn) => conn.run(sql, limit, events).await,
            QueryBackend::Sqlite(conn) => conn.run(sql, limit, events).await,
        }
    }

    /// The plan of the single statement `sql`, on this connection so the
    /// tab's session settings apply. [`ExplainMode::Analyze`] runs the
    /// statement; the caller decides whether that is safe. Fails on servers
    /// [`plan::supports`] says cannot give one.
    pub async fn explain(&self, sql: &str, mode: ExplainMode) -> Result<Plan, DriverError> {
        /// More plan rows than any real statement has.
        const PLAN_ROWS: usize = 100_000;
        let fail = |message: String| match self.backend {
            QueryBackend::Postgres(_) => DriverError::Postgres(message),
            QueryBackend::MySql(_) => DriverError::MySql(message),
            QueryBackend::Sqlite(_) => DriverError::Sqlite(message),
        };
        let Some(statement) = self.dialect.explain_sql(mode, sql) else {
            return Err(fail(t!("driver.plan_unsupported").into_owned()));
        };
        let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
        self.run(&statement, PLAN_ROWS, &events).await?;
        drop(events);
        let mut rows = Vec::new();
        while let Some(event) = received.recv().await {
            if let QueryEvent::Rows(batch) = event {
                rows.extend(batch);
            }
        }
        let text = |cell: Option<&Cell>| match cell {
            Some(Cell::Text(text)) => Some(text.clone()),
            Some(Cell::Bytes(bytes)) => Some(String::from_utf8_lossy(bytes).into()),
            _ => None,
        };
        let analyzed = mode == ExplainMode::Analyze;
        let parsed = match self.dialect {
            plan::Dialect::Sqlite => {
                let steps = rows
                    .iter()
                    .filter_map(|row| {
                        Some(plan::SqliteStep {
                            id: text(row.first())?.parse().ok()?,
                            parent: text(row.get(1))?.parse().ok()?,
                            detail: text(row.get(3))?.to_string(),
                        })
                    })
                    .collect::<Vec<_>>();
                return Ok(plan::parse_sqlite(&steps));
            }
            dialect => {
                // One row with the whole plan; some clients split it.
                let raw: String = rows
                    .iter()
                    .filter_map(|row| text(row.first()))
                    .collect::<Vec<_>>()
                    .join("\n");
                match dialect {
                    plan::Dialect::Postgres => plan::parse_postgres(&raw, analyzed),
                    plan::Dialect::MySqlTree { .. } => plan::parse_mysql_tree(&raw, analyzed),
                    _ => plan::parse_mysql_json(&raw, analyzed),
                }
            }
        };
        parsed.map_err(|err| fail(t!("driver.plan_unreadable", error = err).into_owned()))
    }

    /// Run `work`, a statement on this connection, stopping it on the server
    /// once it has run `limit` and then failing with
    /// [`DriverError::QueryTimeout`]. `None` lets it run until it ends.
    pub async fn within<T>(
        &self,
        limit: Option<Duration>,
        work: impl Future<Output = Result<T, DriverError>>,
    ) -> Result<T, DriverError> {
        let Some(limit) = limit else {
            return work.await;
        };
        tokio::pin!(work);
        tokio::select! {
            result = &mut work => return result,
            () = tokio::time::sleep(limit) => {}
        }
        // A stop that does not get through is covered by the grace period.
        let _ = self.canceller().cancel().await;
        // Let the statement end so the connection is free for the next one;
        // one that finished as it was stopped keeps its answer.
        match tokio::time::timeout(STOP_GRACE, work).await {
            Ok(Err(DriverError::Cancelled)) | Err(_) => Err(DriverError::QueryTimeout(limit)),
            Ok(result) => result,
        }
    }

    /// A handle that stops the statement this connection is running.
    pub fn canceller(&self) -> Canceller {
        Canceller(match &self.backend {
            QueryBackend::Postgres(client) => CancelTarget::Postgres(client.canceller()),
            QueryBackend::MySql(conn) => {
                let (id, admin) = conn.killer();
                CancelTarget::MySql(id, admin)
            }
            QueryBackend::Sqlite(conn) => CancelTarget::Sqlite(conn.interrupt_handle()),
        })
    }
}

#[derive(Clone)]
enum CancelTarget {
    Postgres(postgres::Cancel),
    MySql(u32, mysql_async::Pool),
    Sqlite(Arc<rusqlite::InterruptHandle>),
}

/// Stops the statement a [`QueryConnection`] is running. The statement then
/// fails with [`DriverError::Cancelled`]. Stopping an idle connection does
/// nothing.
#[derive(Clone)]
pub struct Canceller(CancelTarget);

impl Canceller {
    pub async fn cancel(&self) -> Result<(), DriverError> {
        within(METADATA_TIMEOUT, async {
            match &self.0 {
                CancelTarget::Postgres(target) => postgres::cancel(target).await,
                CancelTarget::MySql(id, admin) => mysql::kill(*id, admin).await,
                CancelTarget::Sqlite(handle) => {
                    handle.interrupt();
                    Ok(())
                }
            }
        })
        .await
    }
}

/// Open a connection with `config`, ask the server its version, and close it.
pub async fn test_connection(
    config: &ConnectionConfig,
    password: Option<&str>,
) -> Result<ServerInfo, DriverError> {
    let session = Session::connect(config, password).await?;
    let version = session.server_version().to_owned();
    session.close().await;
    Ok(ServerInfo { version })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_namespaces_sort_last() {
        let names = ["sys", "shop", "mysql", "analytics"].map(String::from);
        assert_eq!(
            user_first(DbKind::MySql, names.to_vec()),
            ["analytics", "shop", "mysql", "sys"]
        );
        let schemas = ["pg_catalog", "public", "information_schema", "analytics"].map(String::from);
        assert_eq!(
            user_first(DbKind::Postgres, schemas.to_vec()),
            ["analytics", "public", "information_schema", "pg_catalog"]
        );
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
