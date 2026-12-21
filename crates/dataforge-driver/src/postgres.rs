use std::{collections::HashMap, sync::Arc};

use dataforge_core::{ConnectionConfig, DbKind, SslMode};
use futures_util::StreamExt as _;
use rust_i18n::t;
use tokio::sync::{Mutex, mpsc::UnboundedSender};
use tokio_postgres::{
    CancelToken, Client, SimpleQueryMessage, config::SslMode as PgSslMode, error::ErrorPosition,
    error::SqlState, types::Type,
};
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::model::{
    Cell, ColumnInfo, FetchOptions, ForeignKeyInfo, IndexInfo, ResultColumn, ResultSet, TableRef,
    TableStructure, count_sql, quote, select_sql,
};
use crate::query::{Outcome, QueryEvent, RowSender, describe_position};
use crate::{CONNECT_TIMEOUT, DriverError, TableInfo, TableKind, tls};

/// Database used when the connection names none. Every server has it, unlike
/// libpq's default of a database named after the user.
const MAINTENANCE_DB: &str = "postgres";

/// A Postgres connection is bound to one database, so the session opens one
/// client per database it is asked about, on first use.
pub(crate) struct Session {
    /// Everything but the database name.
    config: tokio_postgres::Config,
    /// The database the session first connected to.
    home: String,
    /// TLS with the connection's certificate files, read once.
    tls: MakeRustlsConnect,
    clients: Mutex<HashMap<String, Arc<Client>>>,
}

impl Session {
    /// Connect to `config`'s server, or through the SSH tunnel listening on
    /// loopback port `via`.
    pub(crate) async fn connect(
        config: &ConnectionConfig,
        password: Option<&str>,
        via: Option<u16>,
    ) -> Result<Self, DriverError> {
        let mut pg = tokio_postgres::Config::new();
        // Through a tunnel the host still names the server for TLS, while
        // the connection goes to the tunnel's address.
        pg.host(&config.host);
        if let Some(port) = via {
            pg.hostaddr(std::net::Ipv4Addr::LOCALHOST.into());
            pg.port(port);
        } else {
            pg.port(config.port);
        }
        pg.user(&config.username)
            .application_name("Dataforge")
            .connect_timeout(CONNECT_TIMEOUT)
            .ssl_mode(match config.ssl_mode {
                SslMode::Disable => PgSslMode::Disable,
                SslMode::Prefer => PgSslMode::Prefer,
                SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull => PgSslMode::Require,
            });
        if let Some(password) = password {
            pg.password(password);
        }
        let home = config
            .database
            .clone()
            .unwrap_or_else(|| MAINTENANCE_DB.to_owned());
        let files = tls::TlsFiles::load(config)?;
        let tls = MakeRustlsConnect::new(tls::client_config(config.ssl_mode, &files)?);
        let client = open(&pg, &home, &tls).await?;
        Ok(Self {
            config: pg,
            tls,
            clients: Mutex::new(HashMap::from([(home.clone(), client)])),
            home,
        })
    }

    /// The client for `database`, connecting (again) when there is none or
    /// the server closed it.
    async fn client(&self, database: &str) -> Result<Arc<Client>, DriverError> {
        let mut clients = self.clients.lock().await;
        if let Some(client) = clients.get(database)
            && !client.is_closed()
        {
            return Ok(client.clone());
        }
        let client = tokio::time::timeout(CONNECT_TIMEOUT, open(&self.config, database, &self.tls))
            .await
            .map_err(|_| DriverError::Timeout)??;
        clients.insert(database.to_owned(), client.clone());
        Ok(client)
    }

    async fn home(&self) -> Result<Arc<Client>, DriverError> {
        self.client(&self.home).await
    }

    pub(crate) async fn server_version(&self) -> Result<String, DriverError> {
        let messages = self
            .home()
            .await?
            .simple_query("SHOW server_version")
            .await?;
        Ok(messages
            .into_iter()
            .find_map(|message| match message {
                SimpleQueryMessage::Row(row) => row.get(0).map(str::to_owned),
                _ => None,
            })
            .unwrap_or_default())
    }

    pub(crate) async fn ping(&self) -> Result<(), DriverError> {
        self.home().await?.simple_query("SELECT 1").await?;
        Ok(())
    }

    pub(crate) async fn list_databases(&self) -> Result<Vec<String>, DriverError> {
        let rows = self
            .home()
            .await?
            .query(
                "SELECT datname FROM pg_database \
                 WHERE datallowconn AND NOT datistemplate",
                &[],
            )
            .await?;
        Ok(rows.iter().map(|row| row.get(0)).collect())
    }

    pub(crate) async fn list_schemas(&self, database: &str) -> Result<Vec<String>, DriverError> {
        // Toast and per-session temporary schemas are implementation detail.
        let rows = self
            .client(database)
            .await?
            .query(
                "SELECT nspname FROM pg_namespace \
                 WHERE nspname NOT LIKE 'pg\\_toast%' \
                   AND nspname NOT LIKE 'pg\\_temp\\_%'",
                &[],
            )
            .await?;
        Ok(rows.iter().map(|row| row.get(0)).collect())
    }

    pub(crate) async fn list_tables(
        &self,
        database: &str,
        schema: &str,
    ) -> Result<Vec<TableInfo>, DriverError> {
        let rows = self
            .client(database)
            .await?
            .query(
                "SELECT c.relname, c.relkind::text \
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = $1 \
                   AND c.relkind IN ('r', 'p', 'f', 'v', 'm') \
                   AND NOT c.relispartition \
                 ORDER BY c.relname",
                &[&schema],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|row| {
                let relkind: &str = row.get(1);
                TableInfo {
                    name: row.get(0),
                    kind: match relkind {
                        "v" | "m" => TableKind::View,
                        _ => TableKind::Table,
                    },
                }
            })
            .collect())
    }

    /// Dropping the clients ends their connection tasks.
    pub(crate) fn close(self) {}

    /// A connection of its own for a query tab, on `database` (the home
    /// database when `None`).
    pub(crate) async fn open_query(
        &self,
        database: Option<&str>,
        read_only: bool,
    ) -> Result<QueryClient, DriverError> {
        let database = database.unwrap_or(&self.home);
        let client = tokio::time::timeout(CONNECT_TIMEOUT, open(&self.config, database, &self.tls))
            .await
            .map_err(|_| DriverError::Timeout)??;
        if read_only {
            client
                .batch_execute("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY")
                .await?;
        }
        let cancel = Cancel {
            token: client.cancel_token(),
            tls: self.tls.clone(),
        };
        Ok(QueryClient { client, cancel })
    }

    pub(crate) async fn fetch_table(
        &self,
        table: &TableRef,
        options: &FetchOptions,
    ) -> Result<ResultSet, DriverError> {
        let client = self.client(&table.database).await?;
        let sql = select_sql(DbKind::Postgres, table, options);
        // Preparing first gives the column types, which the text protocol
        // leaves out, and refuses anything but one statement, so a filter
        // cannot carry a second one into `simple_query`.
        let statement = client.prepare(&sql).await?;
        let columns: Vec<_> = statement
            .columns()
            .iter()
            .map(|column| ResultColumn {
                name: column.name().to_owned(),
                type_name: column.type_().name().to_owned(),
                numeric: is_numeric(column.type_()),
            })
            .collect();
        let bytea: Vec<bool> = statement
            .columns()
            .iter()
            .map(|column| *column.type_() == Type::BYTEA)
            .collect();

        let rows = client
            .simple_query(&read_only(&sql))
            .await?
            .into_iter()
            .filter_map(|message| match message {
                SimpleQueryMessage::Row(row) => Some(
                    (0..row.len())
                        .map(|i| match row.get(i) {
                            None => Cell::Null,
                            Some(text) if bytea.get(i) == Some(&true) => {
                                Cell::Bytes(decode_bytea(text).into())
                            }
                            Some(text) => Cell::Text(text.into()),
                        })
                        .collect(),
                ),
                _ => None,
            })
            .collect();
        Ok(ResultSet { columns, rows })
    }

    pub(crate) async fn count_rows(
        &self,
        table: &TableRef,
        filter: Option<&str>,
    ) -> Result<u64, DriverError> {
        let client = self.client(&table.database).await?;
        let sql = count_sql(DbKind::Postgres, table, filter);
        // One statement only, as for a page.
        client.prepare(&sql).await?;
        let count = client
            .simple_query(&read_only(&sql))
            .await?
            .into_iter()
            .find_map(|message| match message {
                SimpleQueryMessage::Row(row) => row.get(0).map(str::to_owned),
                _ => None,
            })
            .and_then(|count| count.parse::<u64>().ok())
            .unwrap_or(0);
        Ok(count)
    }

    /// The relation's oid, kind, and the server's notes on it.
    async fn relation(&self, client: &Client, table: &TableRef) -> Result<Relation, DriverError> {
        let schema = table.schema.as_deref().unwrap_or("public");
        let row = client
            .query_opt(
                "SELECT c.oid, c.relkind::text, c.reltuples::float8, \
                        obj_description(c.oid, 'pg_class') \
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = $1 AND c.relname = $2",
                &[&schema, &table.name],
            )
            .await?
            .ok_or_else(|| {
                DriverError::Postgres(
                    t!(
                        "postgres.table_not_found",
                        table = format!("{schema}.{}", table.name)
                    )
                    .into_owned(),
                )
            })?;
        let reltuples: f64 = row.get(2);
        Ok(Relation {
            oid: row.get(0),
            relkind: row.get(1),
            // -1 until the table is first vacuumed or analyzed.
            estimated_rows: (reltuples >= 0.).then_some(reltuples as u64),
            comment: row.get(3),
        })
    }

    pub(crate) async fn table_structure(
        &self,
        table: &TableRef,
    ) -> Result<TableStructure, DriverError> {
        let client = self.client(&table.database).await?;
        let relation = self.relation(&client, table).await?;
        Ok(describe(&client, &relation).await?.structure)
    }

    pub(crate) async fn table_ddl(&self, table: &TableRef) -> Result<String, DriverError> {
        let client = self.client(&table.database).await?;
        let relation = self.relation(&client, table).await?;
        let name = table.qualified(DbKind::Postgres);
        match relation.relkind.as_str() {
            "v" | "m" => {
                let row = client
                    .query_one("SELECT pg_get_viewdef($1::oid, true)", &[&relation.oid])
                    .await?;
                let definition: String = row.get(0);
                let create = if relation.relkind == "m" {
                    "CREATE MATERIALIZED VIEW"
                } else {
                    "CREATE OR REPLACE VIEW"
                };
                Ok(format!("{create} {name} AS\n{}", definition.trim_end()))
            }
            _ => {
                let described = describe(&client, &relation).await?;
                let constraints: Vec<(String, String)> = client
                    .query(
                        "SELECT conname, pg_get_constraintdef(oid, true) FROM pg_constraint \
                         WHERE conrelid = $1 AND contype IN ('p', 'u', 'c', 'f', 'x') \
                         ORDER BY CASE contype WHEN 'p' THEN 0 WHEN 'u' THEN 1 \
                                  WHEN 'c' THEN 2 WHEN 'f' THEN 3 ELSE 4 END, conname",
                        &[&relation.oid],
                    )
                    .await?
                    .iter()
                    .map(|row| (row.get(0), row.get(1)))
                    .collect();
                let partition_key: Option<String> = if relation.relkind == "p" {
                    client
                        .query_one("SELECT pg_get_partkeydef($1::oid)", &[&relation.oid])
                        .await?
                        .get(0)
                } else {
                    None
                };
                Ok(table_ddl(
                    &name,
                    &described.structure,
                    &constraints,
                    partition_key.as_deref(),
                    &described.standalone_indexes,
                ))
            }
        }
    }
}

struct Relation {
    oid: u32,
    relkind: String,
    estimated_rows: Option<u64>,
    comment: Option<String>,
}

struct Described {
    structure: TableStructure,
    /// `CREATE INDEX` statements for indexes no constraint owns.
    standalone_indexes: Vec<String>,
}

async fn describe(client: &Client, relation: &Relation) -> Result<Described, DriverError> {
    let oid = &relation.oid;
    let columns = client
        .query(
            "SELECT a.attname::text, format_type(a.atttypid, a.atttypmod), NOT a.attnotnull, \
                    pg_get_expr(d.adbin, d.adrelid), col_description(a.attrelid, a.attnum), \
                    a.attidentity::text, a.attgenerated::text, \
                    COALESCE(a.attnum = ANY(pk.conkey), false) \
             FROM pg_attribute a \
             LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
             LEFT JOIN pg_constraint pk ON pk.conrelid = a.attrelid AND pk.contype = 'p' \
             WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped \
             ORDER BY a.attnum",
            &[oid],
        )
        .await?
        .iter()
        .map(|row| {
            let default: Option<String> = row.get(3);
            let identity: String = row.get(5);
            let generated: String = row.get(6);
            let (default, extra) = match (identity.as_str(), generated.as_str()) {
                ("a", _) => (None, Some("GENERATED ALWAYS AS IDENTITY".to_owned())),
                ("d", _) => (None, Some("GENERATED BY DEFAULT AS IDENTITY".to_owned())),
                (_, "s") => (
                    None,
                    default.map(|expr| format!("GENERATED ALWAYS AS ({expr}) STORED")),
                ),
                _ => (default, None),
            };
            ColumnInfo {
                name: row.get(0),
                data_type: row.get(1),
                nullable: row.get(2),
                default,
                primary_key: row.get(7),
                extra,
                comment: row.get(4),
            }
        })
        .collect();

    let mut standalone_indexes = Vec::new();
    let indexes = client
        .query(
            "SELECT i.relname::text, ix.indisunique, ix.indisprimary, \
                    ARRAY(SELECT pg_get_indexdef(ix.indexrelid, k, true) \
                          FROM generate_series(1, ix.indnkeyatts) k), \
                    pg_get_indexdef(ix.indexrelid), \
                    EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conindid = ix.indexrelid \
                            AND c.conrelid = ix.indrelid) \
             FROM pg_index ix JOIN pg_class i ON i.oid = ix.indexrelid \
             WHERE ix.indrelid = $1 ORDER BY ix.indisprimary DESC, i.relname",
            &[oid],
        )
        .await?
        .iter()
        .map(|row| {
            let owned_by_constraint: bool = row.get(5);
            if !owned_by_constraint {
                standalone_indexes.push(row.get(4));
            }
            IndexInfo {
                name: row.get(0),
                unique: row.get(1),
                primary: row.get(2),
                columns: row.get(3),
            }
        })
        .collect();

    let foreign_keys = client
        .query(
            "SELECT c.conname::text, \
                    ARRAY(SELECT a.attname::text FROM unnest(c.conkey) WITH ORDINALITY k(n, i) \
                          JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.n \
                          ORDER BY k.i), \
                    c.confrelid::regclass::text, \
                    ARRAY(SELECT a.attname::text FROM unnest(c.confkey) WITH ORDINALITY k(n, i) \
                          JOIN pg_attribute a ON a.attrelid = c.confrelid AND a.attnum = k.n \
                          ORDER BY k.i), \
                    c.confupdtype::text, c.confdeltype::text \
             FROM pg_constraint c WHERE c.conrelid = $1 AND c.contype = 'f' \
             ORDER BY c.conname",
            &[oid],
        )
        .await?
        .iter()
        .map(|row| {
            let update: String = row.get(4);
            let delete: String = row.get(5);
            ForeignKeyInfo {
                name: row.get(0),
                columns: row.get(1),
                referenced_table: row.get(2),
                referenced_columns: row.get(3),
                on_update: referential_action(&update),
                on_delete: referential_action(&delete),
            }
        })
        .collect();

    Ok(Described {
        structure: TableStructure {
            kind: match relation.relkind.as_str() {
                "v" | "m" => TableKind::View,
                _ => TableKind::Table,
            },
            estimated_rows: relation.estimated_rows,
            comment: relation.comment.clone(),
            engine: None,
            columns,
            indexes,
            foreign_keys,
        },
        standalone_indexes,
    })
}

/// `pg_constraint`'s one-letter actions; "no action" is the default and
/// left out.
fn referential_action(code: &str) -> Option<String> {
    Some(
        match code {
            "r" => "RESTRICT",
            "c" => "CASCADE",
            "n" => "SET NULL",
            "d" => "SET DEFAULT",
            _ => return None,
        }
        .to_owned(),
    )
}

/// A `CREATE TABLE` statement rebuilt from the catalog. Postgres has no
/// built-in way to print one; this covers columns, constraints, partitioning,
/// indexes, and comments.
fn table_ddl(
    name: &str,
    structure: &TableStructure,
    constraints: &[(String, String)],
    partition_key: Option<&str>,
    indexes: &[String],
) -> String {
    let mut lines: Vec<String> = structure
        .columns
        .iter()
        .map(|column| {
            let mut line = format!(
                "    {} {}",
                quote(DbKind::Postgres, &column.name),
                column.data_type
            );
            if let Some(extra) = &column.extra {
                line.push(' ');
                line.push_str(extra);
            }
            if let Some(default) = &column.default {
                line.push_str(" DEFAULT ");
                line.push_str(default);
            }
            if !column.nullable {
                line.push_str(" NOT NULL");
            }
            line
        })
        .collect();
    lines.extend(constraints.iter().map(|(constraint, definition)| {
        format!(
            "    CONSTRAINT {} {definition}",
            quote(DbKind::Postgres, constraint)
        )
    }));

    let mut ddl = format!("CREATE TABLE {name} (\n{}\n)", lines.join(",\n"));
    if let Some(key) = partition_key {
        ddl.push_str(" PARTITION BY ");
        ddl.push_str(key);
    }
    ddl.push_str(";\n");
    for index in indexes {
        ddl.push_str(&format!("\n{index};"));
    }
    if !indexes.is_empty() {
        ddl.push('\n');
    }
    let literal = |text: &str| format!("'{}'", text.replace('\'', "''"));
    if let Some(comment) = &structure.comment {
        ddl.push_str(&format!(
            "\nCOMMENT ON TABLE {name} IS {};",
            literal(comment)
        ));
    }
    for column in &structure.columns {
        if let Some(comment) = &column.comment {
            ddl.push_str(&format!(
                "\nCOMMENT ON COLUMN {name}.{} IS {};",
                quote(DbKind::Postgres, &column.name),
                literal(comment)
            ));
        }
    }
    ddl.trim_end().to_owned()
}

fn is_numeric(ty: &Type) -> bool {
    [
        Type::INT2,
        Type::INT4,
        Type::INT8,
        Type::FLOAT4,
        Type::FLOAT8,
        Type::NUMERIC,
        Type::OID,
        Type::MONEY,
    ]
    .contains(ty)
}

/// Postgres prints `bytea` as `\x` followed by hex digits.
fn decode_bytea(text: &str) -> Vec<u8> {
    let Some(hex) = text.strip_prefix("\\x") else {
        return text.as_bytes().to_vec();
    };
    hex.as_bytes()
        .chunks(2)
        .filter_map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect()
}

/// A query tab's own connection.
pub(crate) struct QueryClient {
    client: Arc<Client>,
    cancel: Cancel,
}

/// What stops a query client's statement: its token, and the TLS it
/// connected with, which a server requiring client certificates asks for
/// again on the cancel connection.
#[derive(Clone)]
pub(crate) struct Cancel {
    token: CancelToken,
    tls: MakeRustlsConnect,
}

impl QueryClient {
    pub(crate) fn canceller(&self) -> Cancel {
        self.cancel.clone()
    }

    /// Run one statement, streaming its rows to `events`.
    ///
    /// Values come over the text protocol, which leaves out column types;
    /// preparing the statement first supplies them. Preparing can fail where
    /// running does not (and the other way round), so a failed prepare only
    /// costs the types.
    pub(crate) async fn run(
        &self,
        sql: &str,
        limit: usize,
        events: &UnboundedSender<QueryEvent>,
    ) -> Result<Outcome, DriverError> {
        let (types, source): (Vec<Type>, _) = match self.client.prepare(sql).await {
            Ok(statement) => (
                statement
                    .columns()
                    .iter()
                    .map(|c| c.type_().clone())
                    .collect(),
                single_table(statement.columns()),
            ),
            Err(_) => (Vec::new(), None),
        };
        if let Some(oid) = source
            && let Some(table) = self.table_of(oid).await
        {
            let _ = events.send(QueryEvent::Source(table));
        }
        let stream = self
            .client
            .simple_query_raw(sql)
            .await
            .map_err(|err| query_error(err, sql))?;
        let mut stream = std::pin::pin!(stream);
        let mut sender = RowSender::new(events, limit);
        let mut returns_rows = false;
        let mut affected = None;
        let mut truncated = false;
        let mut bytea = Vec::new();
        while let Some(message) = stream.next().await {
            match message {
                Ok(SimpleQueryMessage::RowDescription(columns)) => {
                    returns_rows = true;
                    bytea = (0..columns.len())
                        .map(|i| types.get(i) == Some(&Type::BYTEA))
                        .collect();
                    sender.columns(
                        columns
                            .iter()
                            .enumerate()
                            .map(|(i, column)| ResultColumn {
                                name: column.name().to_owned(),
                                type_name: types
                                    .get(i)
                                    .map_or_else(String::new, |t| t.name().to_owned()),
                                numeric: types.get(i).is_some_and(is_numeric),
                            })
                            .collect(),
                    );
                }
                Ok(SimpleQueryMessage::Row(row)) => {
                    if truncated {
                        continue;
                    }
                    if sender.is_full() {
                        // Stop the server rather than read rows nobody sees;
                        // the rest of the stream drains what was in flight.
                        truncated = true;
                        cancel(&self.cancel).await.ok();
                        continue;
                    }
                    sender.push(
                        (0..row.len())
                            .map(|i| match row.get(i) {
                                None => Cell::Null,
                                Some(text) if bytea.get(i) == Some(&true) => {
                                    Cell::Bytes(decode_bytea(text).into())
                                }
                                Some(text) => Cell::Text(text.into()),
                            })
                            .collect(),
                    );
                }
                Ok(SimpleQueryMessage::CommandComplete(n)) => affected = Some(n),
                Ok(_) => {}
                Err(_) if truncated => {}
                Err(err) => {
                    sender.flush();
                    return Err(query_error(err, sql));
                }
            }
        }
        sender.flush();
        Ok(Outcome {
            rows: sender.rows,
            affected: if returns_rows { None } else { affected },
            truncated,
        })
    }
}

impl QueryClient {
    /// The table with object id `oid`, unless it is one only this session
    /// sees (or a lookup fails, which costs only the hint).
    async fn table_of(&self, oid: u32) -> Option<TableRef> {
        let row = self
            .client
            .query_opt(
                "SELECT current_database()::text, n.nspname::text, c.relname::text
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE c.oid = $1 AND n.nspname NOT LIKE 'pg\\_temp\\_%'",
                &[&oid],
            )
            .await
            .ok()??;
        Some(TableRef {
            database: row.get(0),
            schema: Some(row.get(1)),
            name: row.get(2),
        })
    }
}

/// The one table all of a result's table columns come from, if there is one.
fn single_table(columns: &[tokio_postgres::Column]) -> Option<u32> {
    let mut tables = columns
        .iter()
        .filter_map(|column| column.table_oid().filter(|oid| *oid != 0));
    let first = tables.next()?;
    tables.all(|oid| oid == first).then_some(first)
}

/// Ask the server to stop whatever `token`'s connection is running.
pub(crate) async fn cancel(target: &Cancel) -> Result<(), DriverError> {
    Ok(target.token.cancel_query(target.tls.clone()).await?)
}

/// The server's message with where it points in `sql`, its detail, and its
/// hint.
fn query_error(error: tokio_postgres::Error, sql: &str) -> DriverError {
    let Some(db) = error.as_db_error() else {
        return error.into();
    };
    if *db.code() == SqlState::QUERY_CANCELED {
        return DriverError::Cancelled;
    }
    let mut message = db.message().to_owned();
    if let Some(ErrorPosition::Original(position)) = db.position()
        && let Some(at) = describe_position(sql, *position as usize)
    {
        message.push_str(&t!("postgres.at", at = at));
    }
    if let Some(detail) = db.detail() {
        message.push_str(&format!("\n{detail}"));
    }
    if let Some(hint) = db.hint() {
        message.push('\n');
        message.push_str(&t!("postgres.hint", hint = hint));
    }
    DriverError::Postgres(message)
}

async fn open(
    config: &tokio_postgres::Config,
    database: &str,
    tls: &MakeRustlsConnect,
) -> Result<Arc<Client>, DriverError> {
    let mut config = config.clone();
    config.dbname(database);
    let (client, connection) = config.connect(tls.clone()).await?;
    // Runs until the client is dropped or the server goes away; either way
    // the client reports `is_closed` and the next use reconnects.
    tokio::spawn(connection);
    Ok(Arc::new(client))
}

/// `sql`, a single statement already checked by preparing it, run in a
/// read-only transaction: a filter typed in a table tab only reads, even
/// when it calls a function that would write. The two statements go in one
/// simple query, which runs them in one implicit transaction that ends with
/// them, so the shared client is left as it was, error or not.
fn read_only(sql: &str) -> String {
    format!("SET TRANSACTION READ ONLY;\n{sql}")
}
