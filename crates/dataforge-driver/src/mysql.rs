use dataforge_core::{ConnectionConfig, DbKind, SslMode};
use futures_util::StreamExt as _;
use mysql_async::{
    ClientIdentity, Column, Conn, OptsBuilder, Pool, PoolConstraints, PoolOpts, Row, SslOpts,
    Value, consts::ColumnType, prelude::Queryable as _,
};
use rust_i18n::t;
use tokio::sync::{Mutex, mpsc::UnboundedSender};

use crate::model::{
    Cell, ColumnInfo, FetchOptions, ForeignKeyInfo, IndexInfo, ResultColumn, ResultSet, TableRef,
    TableStructure, count_sql, select_sql,
};
use crate::query::{Outcome, QueryEvent, RowSender};
use crate::tls::{self, TlsFiles};
use crate::{CONNECT_TIMEOUT, DriverError, TableInfo, TableKind};

/// The server's code for a statement stopped by `KILL QUERY`.
const ER_QUERY_INTERRUPTED: u16 = 1317;

/// `TABLE_TYPE, ENGINE, TABLE_ROWS, TABLE_COMMENT` from `information_schema.TABLES`.
type TablesRow = (String, Option<String>, Option<u64>, Option<String>);
/// `COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_DEFAULT, COLUMN_KEY, EXTRA,
/// COLUMN_COMMENT` from `information_schema.COLUMNS`.
type ColumnsRow = (
    String,
    String,
    String,
    Option<String>,
    String,
    String,
    String,
);

/// Starts the transaction a table page or count runs in, so a filter typed
/// in a table tab only reads, even when it calls a function that would
/// write.
const BEGIN_READ_ONLY: &str = "START TRANSACTION READ ONLY";

/// End a [`BEGIN_READ_ONLY`] transaction. A connection that cannot is broken
/// and the pool drops it, so the error has nowhere useful to go.
async fn end_read_only(conn: &mut Conn) {
    let _ = conn.query_drop("ROLLBACK").await;
}

/// The character set number MySQL gives binary strings (and numbers).
const BINARY_CHARSET: u16 = 63;

/// Connections the pool may hold: enough for the tree and a few tabs to load
/// at once without opening a connection per click.
const POOL_MAX: usize = 4;

pub(crate) struct Session {
    pool: Pool,
    /// What the pool connects with, for query tabs' own connections.
    options: OptsBuilder,
}

impl Session {
    pub(crate) async fn connect(
        config: &ConnectionConfig,
        password: Option<&str>,
        via: Option<u16>,
    ) -> Result<Self, DriverError> {
        if !config.kind.ssl_modes().contains(&config.ssl_mode) {
            return Err(DriverError::Tls(
                t!("mysql.verify_ca_unsupported").into_owned(),
            ));
        }
        let files = tls::TlsFiles::load(config)?;
        let tls = Some(&files);
        let session = match config.ssl_mode {
            SslMode::Disable => Self::open(config, password, None, via).await?,
            SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull => {
                Self::open(config, password, tls, via).await?
            }
            // MySQL has no "prefer" handshake: try TLS, and fall back to plain
            // only when the server says it does not offer TLS at all.
            SslMode::Prefer => match Self::open(config, password, tls, via).await {
                Err(mysql_async::Error::Driver(
                    mysql_async::DriverError::NoClientSslFlagFromServer,
                )) => Self::open(config, password, None, via).await?,
                other => other?,
            },
        };
        Ok(session)
    }

    /// A pool with one connection already made, so a bad host or password
    /// fails here rather than on the first query.
    async fn open(
        config: &ConnectionConfig,
        password: Option<&str>,
        tls: Option<&TlsFiles>,
        via: Option<u16>,
    ) -> Result<Self, mysql_async::Error> {
        let options = options(config, password, tls, via);
        let pool = Pool::new(options.clone());
        match pool.get_conn().await {
            Ok(conn) => {
                drop(conn);
                Ok(Self { pool, options })
            }
            Err(err) => {
                let _ = pool.disconnect().await;
                Err(err)
            }
        }
    }

    /// A connection of its own for a query tab, using `database` (the
    /// connection's default when `None`).
    pub(crate) async fn open_query(
        &self,
        database: Option<&str>,
        read_only: bool,
    ) -> Result<QueryConn, DriverError> {
        let mut options = self.options.clone();
        if let Some(database) = database {
            options = options.db_name(Some(database));
        }
        let mut conn = tokio::time::timeout(CONNECT_TIMEOUT, Conn::new(options))
            .await
            .map_err(|_| DriverError::Timeout)??;
        if read_only {
            conn.query_drop("SET SESSION TRANSACTION READ ONLY").await?;
        }
        Ok(QueryConn {
            id: conn.id(),
            conn: Mutex::new(conn),
            admin: self.pool.clone(),
        })
    }

    /// A connection of its own to write a table tab's edits on `database`.
    /// An `UPDATE` reports the rows it matched rather than the ones it
    /// changed, so a value set to what it already was still counts its
    /// row; backslashes in string literals are escapes, as the statements
    /// are written for.
    pub(crate) async fn open_edit(&self, database: &str) -> Result<QueryConn, DriverError> {
        let options = self
            .options
            .clone()
            .db_name(Some(database))
            .client_found_rows(true);
        let mut conn = tokio::time::timeout(CONNECT_TIMEOUT, Conn::new(options))
            .await
            .map_err(|_| DriverError::Timeout)??;
        conn.query_drop(
            "SET SESSION sql_mode = REPLACE(@@SESSION.sql_mode, 'NO_BACKSLASH_ESCAPES', '')",
        )
        .await?;
        Ok(QueryConn {
            id: conn.id(),
            conn: Mutex::new(conn),
            admin: self.pool.clone(),
        })
    }

    async fn conn(&self) -> Result<Conn, DriverError> {
        Ok(self.pool.get_conn().await?)
    }

    pub(crate) async fn server_version(&self) -> Result<String, DriverError> {
        let version: Option<String> = self.conn().await?.query_first("SELECT VERSION()").await?;
        Ok(version.unwrap_or_default())
    }

    pub(crate) async fn ping(&self) -> Result<(), DriverError> {
        Ok(self.conn().await?.ping().await?)
    }

    pub(crate) async fn list_databases(&self) -> Result<Vec<String>, DriverError> {
        Ok(self.conn().await?.query("SHOW DATABASES").await?)
    }

    pub(crate) async fn list_tables(&self, database: &str) -> Result<Vec<TableInfo>, DriverError> {
        let rows: Vec<(String, String)> = self
            .conn()
            .await?
            .exec(
                "SELECT TABLE_NAME, TABLE_TYPE FROM information_schema.TABLES \
                 WHERE TABLE_SCHEMA = ? ORDER BY TABLE_NAME",
                (database,),
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|(name, kind)| TableInfo {
                name,
                kind: match kind.as_str() {
                    "VIEW" | "SYSTEM VIEW" => TableKind::View,
                    _ => TableKind::Table,
                },
            })
            .collect())
    }

    pub(crate) async fn fetch_table(
        &self,
        table: &TableRef,
        options: &FetchOptions,
    ) -> Result<ResultSet, DriverError> {
        let sql = select_sql(DbKind::MySql, table, options);
        let mut conn = self.conn().await?;
        // A prepared statement holds exactly one statement, so a filter
        // cannot carry a second one along; the transaction keeps it from
        // writing.
        conn.query_drop(BEGIN_READ_ONLY).await?;
        let fetched = async {
            let mut result = conn.exec_iter(sql, ()).await?;
            let columns = result.columns().unwrap_or_else(|| Vec::new().into());
            let rows: Vec<Row> = result.collect().await?;
            Ok::<_, mysql_async::Error>((columns, rows))
        }
        .await;
        end_read_only(&mut conn).await;
        let (columns, rows) = fetched?;
        Ok(ResultSet {
            columns: columns
                .iter()
                .map(|column| ResultColumn {
                    name: column.name_str().into_owned(),
                    type_name: type_name(column),
                    numeric: is_numeric(column.column_type()),
                })
                .collect(),
            rows: rows
                .into_iter()
                .map(|row| {
                    row.unwrap()
                        .into_iter()
                        .zip(columns.iter())
                        .map(|(value, column)| cell(value, column))
                        .collect()
                })
                .collect(),
        })
    }

    pub(crate) async fn count_rows(
        &self,
        table: &TableRef,
        filter: Option<&str>,
    ) -> Result<u64, DriverError> {
        let mut conn = self.conn().await?;
        conn.query_drop(BEGIN_READ_ONLY).await?;
        let count: Result<Option<u64>, _> = conn
            .exec_first(count_sql(DbKind::MySql, table, filter), ())
            .await;
        end_read_only(&mut conn).await;
        Ok(count?.unwrap_or(0))
    }

    pub(crate) async fn table_structure(
        &self,
        table: &TableRef,
    ) -> Result<TableStructure, DriverError> {
        let mut conn = self.conn().await?;
        let key = (table.database.as_str(), table.name.as_str());

        let info: Option<TablesRow> = conn
            .exec_first(
                "SELECT TABLE_TYPE, ENGINE, TABLE_ROWS, TABLE_COMMENT \
                 FROM information_schema.TABLES WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?",
                key,
            )
            .await?;
        let (table_type, engine, estimated_rows, comment) = info.ok_or_else(|| {
            DriverError::MySql(
                t!(
                    "mysql.table_not_found",
                    table = format!("{}.{}", table.database, table.name)
                )
                .into_owned(),
            )
        })?;
        let kind = match table_type.as_str() {
            "VIEW" | "SYSTEM VIEW" => TableKind::View,
            _ => TableKind::Table,
        };

        let columns: Vec<ColumnsRow> = conn
            .exec(
                "SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_DEFAULT, COLUMN_KEY, \
                        EXTRA, COLUMN_COMMENT \
                 FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
                 ORDER BY ORDINAL_POSITION",
                key,
            )
            .await?;
        let columns = columns
            .into_iter()
            .map(
                |(name, data_type, nullable, default, key, extra, comment)| ColumnInfo {
                    name,
                    data_type,
                    nullable: nullable == "YES",
                    // MariaDB spells "no default" as the text NULL.
                    default: default.filter(|d| d != "NULL"),
                    primary_key: key == "PRI",
                    // MySQL 8 marks expression defaults; the default shows that.
                    extra: Some(extra.replace("DEFAULT_GENERATED", "").trim().to_owned())
                        .filter(|e| !e.is_empty()),
                    comment: Some(comment).filter(|c| !c.is_empty()),
                },
            )
            .collect();

        let index_rows: Vec<(String, i64, Option<String>)> = conn
            .exec(
                "SELECT INDEX_NAME, NON_UNIQUE, COLUMN_NAME FROM information_schema.STATISTICS \
                 WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
                 ORDER BY INDEX_NAME = 'PRIMARY' DESC, INDEX_NAME, SEQ_IN_INDEX",
                key,
            )
            .await?;
        let mut indexes: Vec<IndexInfo> = Vec::new();
        for (name, non_unique, column) in index_rows {
            let column = column.unwrap_or_else(|| t!("mysql.expression").into_owned());
            match indexes.last_mut() {
                Some(index) if index.name == name => index.columns.push(column),
                _ => indexes.push(IndexInfo {
                    primary: name == "PRIMARY",
                    unique: non_unique == 0,
                    name,
                    columns: vec![column],
                }),
            }
        }

        let fk_rows: Vec<(String, String, String, String, String, String, String)> = conn
            .exec(
                "SELECT k.CONSTRAINT_NAME, k.COLUMN_NAME, k.REFERENCED_TABLE_SCHEMA, \
                        k.REFERENCED_TABLE_NAME, k.REFERENCED_COLUMN_NAME, \
                        r.UPDATE_RULE, r.DELETE_RULE \
                 FROM information_schema.KEY_COLUMN_USAGE k \
                 JOIN information_schema.REFERENTIAL_CONSTRAINTS r \
                   ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA \
                  AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME AND r.TABLE_NAME = k.TABLE_NAME \
                 WHERE k.TABLE_SCHEMA = ? AND k.TABLE_NAME = ? \
                   AND k.REFERENCED_TABLE_NAME IS NOT NULL \
                 ORDER BY k.CONSTRAINT_NAME, k.ORDINAL_POSITION",
                key,
            )
            .await?;
        let action = |rule: String| Some(rule).filter(|r| r != "NO ACTION" && r != "RESTRICT");
        let mut foreign_keys: Vec<ForeignKeyInfo> = Vec::new();
        for (name, column, ref_schema, ref_table, ref_column, update, delete) in fk_rows {
            match foreign_keys.last_mut() {
                Some(fk) if fk.name == name => {
                    fk.columns.push(column);
                    fk.referenced_columns.push(ref_column);
                }
                _ => foreign_keys.push(ForeignKeyInfo {
                    name,
                    columns: vec![column],
                    referenced_table: if ref_schema == table.database {
                        ref_table
                    } else {
                        format!("{ref_schema}.{ref_table}")
                    },
                    referenced_columns: vec![ref_column],
                    on_update: action(update),
                    on_delete: action(delete),
                }),
            }
        }

        Ok(TableStructure {
            kind,
            estimated_rows: estimated_rows.filter(|_| kind == TableKind::Table),
            // Views carry the comment "VIEW".
            comment: comment.filter(|c| !c.is_empty() && kind == TableKind::Table),
            engine,
            columns,
            indexes,
            foreign_keys,
        })
    }

    pub(crate) async fn table_ddl(&self, table: &TableRef) -> Result<String, DriverError> {
        let row: Option<Row> = self
            .conn()
            .await?
            .query_first(format!(
                "SHOW CREATE TABLE {}",
                table.qualified(DbKind::MySql)
            ))
            .await?;
        let ddl: Option<String> = row.and_then(|row| row.get(1));
        Ok(ddl.map(|ddl| format!("{ddl};")).unwrap_or_default())
    }

    pub(crate) async fn close(self) {
        let _ = self.pool.disconnect().await;
    }
}

/// A query tab's own connection.
pub(crate) struct QueryConn {
    conn: Mutex<Conn>,
    /// The server's id for `conn`, which `KILL QUERY` takes.
    id: u32,
    /// Where `KILL QUERY` is sent from: the connection running the
    /// statement is busy.
    admin: Pool,
}

impl QueryConn {
    pub(crate) fn killer(&self) -> (u32, Pool) {
        (self.id, self.admin.clone())
    }

    /// Run one statement over the text protocol, which takes any statement
    /// the server does (prepared statements do not cover them all).
    pub(crate) async fn run(
        &self,
        sql: &str,
        limit: usize,
        events: &UnboundedSender<QueryEvent>,
    ) -> Result<Outcome, DriverError> {
        let mut conn = self.conn.lock().await;
        let mut result = conn.query_iter(sql).await.map_err(query_error)?;
        let columns = result.columns().unwrap_or_else(|| Vec::new().into());
        if columns.is_empty() {
            let affected = result.affected_rows();
            result.drop_result().await.map_err(query_error)?;
            return Ok(Outcome {
                rows: 0,
                affected: Some(affected),
                truncated: false,
            });
        }

        if let Some(table) = single_table(&columns) {
            let _ = events.send(QueryEvent::Source(table));
        }
        let mut sender = RowSender::new(events, limit);
        sender.columns(
            columns
                .iter()
                .map(|column| ResultColumn {
                    name: column.name_str().into_owned(),
                    type_name: type_name(column),
                    numeric: is_numeric(column.column_type()),
                })
                .collect(),
        );
        let mut truncated = false;
        if let Some(mut stream) = result.stream::<Row>().await.map_err(query_error)? {
            while let Some(row) = stream.next().await {
                let row = match row {
                    Ok(row) => row,
                    Err(err) => {
                        sender.flush();
                        return Err(query_error(err));
                    }
                };
                if sender.is_full() {
                    truncated = true;
                    break;
                }
                sender.push(
                    row.unwrap()
                        .into_iter()
                        .zip(columns.iter())
                        .map(|(value, column)| cell(value, column))
                        .collect(),
                );
            }
        }
        sender.flush();
        if truncated {
            // Stop the server instead of reading every remaining row; what
            // was already sent still has to be drained, and ends in an
            // "interrupted" error that is expected here.
            kill(self.id, &self.admin).await.ok();
            result.drop_result().await.ok();
        } else {
            result.drop_result().await.map_err(query_error)?;
        }
        Ok(Outcome {
            rows: sender.rows,
            affected: None,
            truncated,
        })
    }
}

/// The one table all of a result's table columns come from, if there is one.
/// Computed columns name no original table.
fn single_table(columns: &[mysql_async::Column]) -> Option<TableRef> {
    let mut tables = columns
        .iter()
        .filter(|column| !column.org_table_ref().is_empty())
        .map(|column| (column.schema_ref(), column.org_table_ref()));
    let first = tables.next()?;
    if first.0.is_empty() || !tables.all(|table| table == first) {
        return None;
    }
    Some(TableRef {
        database: String::from_utf8_lossy(first.0).into_owned(),
        schema: None,
        name: String::from_utf8_lossy(first.1).into_owned(),
    })
}

/// Stop the statement connection `id` is running.
pub(crate) async fn kill(id: u32, admin: &Pool) -> Result<(), DriverError> {
    let mut conn = admin.get_conn().await?;
    conn.query_drop(format!("KILL QUERY {id}")).await?;
    Ok(())
}

fn query_error(error: mysql_async::Error) -> DriverError {
    match &error {
        mysql_async::Error::Server(server) if server.code == ER_QUERY_INTERRUPTED => {
            DriverError::Cancelled
        }
        _ => error.into(),
    }
}

/// What to connect with; `tls` is `None` for an unencrypted connection, and
/// `via` the loopback port of an SSH tunnel to go through.
fn options(
    config: &ConnectionConfig,
    password: Option<&str>,
    tls: Option<&TlsFiles>,
    via: Option<u16>,
) -> OptsBuilder {
    let ssl = tls.map(|files| {
        let ssl = ssl_options(config.ssl_mode, files);
        // Through a tunnel the certificate still names the server, not
        // the loopback address the connection goes to.
        match via {
            Some(_) => ssl.with_danger_tls_hostname_override(Some(config.host.clone())),
            None => ssl,
        }
    });
    let (host, port) = match via {
        Some(port) => ("127.0.0.1".to_owned(), port),
        None => (config.host.clone(), config.port),
    };
    let constraints = PoolConstraints::new(0, POOL_MAX).expect("0 <= POOL_MAX");
    OptsBuilder::default()
        .ip_or_hostname(host)
        .tcp_port(port)
        .user(Some(config.username.clone()))
        .pass(password.map(str::to_owned))
        .db_name(config.database.clone())
        .prefer_socket(false)
        .ssl_opts(ssl)
        .pool_opts(PoolOpts::default().with_constraints(constraints))
}

/// mysql_async's TLS settings for `mode`, with the files already read and
/// checked by [`TlsFiles::load`]; it parses them again the same way.
fn ssl_options(mode: SslMode, files: &TlsFiles) -> SslOpts {
    let identity = files.identity.as_ref().map(|(cert, key)| {
        ClientIdentity::new(cert.bytes.clone().into(), key.bytes.clone().into())
    });
    let ssl = SslOpts::default().with_client_identity(identity);
    if !mode.verifies() {
        return ssl
            .with_danger_accept_invalid_certs(true)
            .with_danger_skip_domain_validation(true);
    }
    // Without a CA file, the Mozilla roots mysql_async builds in.
    let ssl = match &files.ca {
        Some(ca) => ssl
            .with_root_certs(vec![ca.bytes.clone().into()])
            .with_disable_built_in_roots(true),
        None => ssl,
    };
    // Only `VerifyFull` gets here: see `DbKind::ssl_modes`.
    ssl
}

/// The wire type named the way SQL spells it. The protocol reports TEXT as
/// BLOB and VARCHAR as VAR_STRING, telling them apart only by charset.
fn type_name(column: &Column) -> String {
    use ColumnType::*;
    let binary = column.character_set() == BINARY_CHARSET;
    let name = match column.column_type() {
        MYSQL_TYPE_TINY_BLOB | MYSQL_TYPE_BLOB | MYSQL_TYPE_MEDIUM_BLOB | MYSQL_TYPE_LONG_BLOB
            if !binary =>
        {
            "text"
        }
        MYSQL_TYPE_VAR_STRING | MYSQL_TYPE_VARCHAR => {
            if binary {
                "varbinary"
            } else {
                "varchar"
            }
        }
        MYSQL_TYPE_STRING => {
            if binary {
                "binary"
            } else {
                "char"
            }
        }
        MYSQL_TYPE_TINY => "tinyint",
        MYSQL_TYPE_SHORT => "smallint",
        MYSQL_TYPE_INT24 => "mediumint",
        MYSQL_TYPE_LONG => "int",
        MYSQL_TYPE_LONGLONG => "bigint",
        MYSQL_TYPE_NEWDECIMAL => "decimal",
        other => {
            return format!("{other:?}")
                .trim_start_matches("MYSQL_TYPE_")
                .to_ascii_lowercase();
        }
    };
    name.to_owned()
}

fn is_numeric(ty: ColumnType) -> bool {
    use ColumnType::*;
    matches!(
        ty,
        MYSQL_TYPE_TINY
            | MYSQL_TYPE_SHORT
            | MYSQL_TYPE_INT24
            | MYSQL_TYPE_LONG
            | MYSQL_TYPE_LONGLONG
            | MYSQL_TYPE_FLOAT
            | MYSQL_TYPE_DOUBLE
            | MYSQL_TYPE_DECIMAL
            | MYSQL_TYPE_NEWDECIMAL
            | MYSQL_TYPE_YEAR
    )
}

/// Binary strings and blobs stay bytes; JSON is binary-flagged but text.
fn is_binary(column: &Column) -> bool {
    use ColumnType::*;
    column.character_set() == BINARY_CHARSET
        && matches!(
            column.column_type(),
            MYSQL_TYPE_TINY_BLOB
                | MYSQL_TYPE_BLOB
                | MYSQL_TYPE_MEDIUM_BLOB
                | MYSQL_TYPE_LONG_BLOB
                | MYSQL_TYPE_VAR_STRING
                | MYSQL_TYPE_STRING
                | MYSQL_TYPE_VARCHAR
                | MYSQL_TYPE_GEOMETRY
                | MYSQL_TYPE_BIT
        )
}

/// A value from the binary protocol, printed the way MySQL prints it.
fn cell(value: Value, column: &Column) -> Cell {
    let text = match value {
        Value::NULL => return Cell::Null,
        Value::Bytes(bytes) if is_binary(column) => return Cell::Bytes(bytes.into()),
        Value::Bytes(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Value::Int(n) => n.to_string(),
        Value::UInt(n) => n.to_string(),
        Value::Float(n) => n.to_string(),
        Value::Double(n) => n.to_string(),
        Value::Date(year, month, day, hour, minute, second, micros) => {
            if column.column_type() == ColumnType::MYSQL_TYPE_DATE {
                format!("{year:04}-{month:02}-{day:02}")
            } else {
                let mut text =
                    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}");
                push_fraction(&mut text, micros, column.decimals());
                text
            }
        }
        Value::Time(negative, days, hours, minutes, seconds, micros) => {
            let hours = days * 24 + u32::from(hours);
            let sign = if negative { "-" } else { "" };
            let mut text = format!("{sign}{hours:02}:{minutes:02}:{seconds:02}");
            push_fraction(&mut text, micros, column.decimals());
            text
        }
    };
    Cell::Text(text.into())
}

/// Append `.ffffff` cut to the column's declared precision.
fn push_fraction(text: &mut String, micros: u32, decimals: u8) {
    let digits = usize::from(decimals.min(6));
    if digits > 0 {
        let fraction = format!("{micros:06}");
        text.push('.');
        text.push_str(&fraction[..digits]);
    }
}
